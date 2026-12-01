//! vt — 会话屏态的仿真底座（alacritty_terminal 0.26 适配层，R6 6b）。
//!
//! 对齐 Go `pkg/term/vt`（libghostty-vt cgo 绑定）的**读面**：视口网格、脏行、光标、
//! 模式位、回滚条、镜像窗口、绝对行号拉取。差异与归一化口径全部收在本文件
//! （设计 D-1..D-7，`docs/reviews/R6-design.md` §一）：
//!
//! - **坐标系**：alacritty `Line(0)` = 视口顶（负数进回滚）——与 Go render state 同向，
//!   换算只发生在「绝对行号 ⇔ Line」一处（`line_of_abs`）。
//! - **cell 归一化**：alacritty 空白格 = `' '` + Named 前景/背景 + 无样式位 ⇒ 归一化为
//!   Go 的「无字素空白格」（symbol 空、颜色 None）；zerowidth 组合字符并进 symbol。
//! - **模式位缺口**：X10 鼠标（DEC 9）/URXVT（1015）/光标闪烁独立位无对应 ⇒ 恒 false
//!   （D-4/D-7 登记）；kitty 键盘协议五位从 TermMode 拼装。
//! - **damage**：`Full`（滚动常态）⇒ 全视口行；`Partial` ⇒ 标脏行（含光标行 = 安全超集，
//!   D-6）。`reset_damage` 由调用方在载荷成功下发后调（乐观消费 + 全量兜底，同 Go）。
//!
//! 并发：本类型不带锁——由会话层的会话锁串行（同 Go 的 sessionVT 纪律）。

use alacritty_terminal::event::Event;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Cursor as AlacGridCursor;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::{Cell as AlacCell, Flags as AlacFlags};
use alacritty_terminal::term::{Config, Term, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{
    self as alac_ansi, Color as AlacColor, CursorShape as AlacCursorShape, NamedColor,
};
use std::sync::Arc;

use super::codec::{marker, symbol_prefix};
use super::keyenc;
use super::responder;
use super::size::Size;

/// 回滚行数上限默认值（Go `vt.DefaultScrollbackLines` 同值；env
/// `HOMEWAY_TERM_SCROLLBACK_LINES` 由会话层注入）。
pub const DEFAULT_SCROLLBACK_LINES: usize = 10_000;

/// 光标形状（wire 值 = Go `vt.CursorShape`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Bar = 0,
    Block = 1,
    Underline = 2,
    BlockHollow = 3,
}

/// 光标快照（视口坐标，回滚偏移已折算——本层 display_offset 恒 0）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cursor {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    pub blinking: bool,
    /// ghostty 的密码输入推断位：alacritty 无对应面 ⇒ 恒 false（D-7）。
    pub password: bool,
    pub wide_tail: bool,
    pub shape: CursorShape,
}

/// 回滚条（行号空间 = 绝对行 [0, total)，视口占 [offset, offset+len)）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Scrollbar {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

impl Scrollbar {
    /// 视口是否贴底（= 跟随输出）。
    pub fn at_bottom(&self) -> bool {
        self.offset + self.len >= self.total
    }
}

/// 当前活动屏。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    Primary = 0,
    Alternate = 1,
}

/// 鼠标上报事件面（门一评审 B5：**编码面是 last-set 单值语义**，与 wire 位的独立记账
/// 并存——ghostty `flags.mouse_event` 只记最后一次 set/reset 的模式；Go 实测
/// `?1000h ?1002h` 与 `?1002h ?1000h` 的 wire 位相同但 motion 上报行为不同）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseTracking {
    #[default]
    None,
    X10,        // DEC 9（ghostty 有独立位；alacritty 无 ⇒ 自管，D-18）
    Clicks,     // DEC 1000
    CellMotion, // DEC 1002
    AllMotion,  // DEC 1003
}

/// 鼠标上报字节格式（同 B5：last-set 单值；unset 回默认 X10 三字节）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseFormat {
    #[default]
    Default, // X10 三字节
    Utf8,    // DEC 1005
    Sgr,     // DEC 1006
    Urxvt,   // DEC 1015（D-18：alacritty 无位 ⇒ 自管）
}

/// 模式位快照（字段面对齐 Go `vt.Modes`；注释给 DEC/ANSI 模式号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modes {
    pub screen: Screen,

    pub cursor_keys_app: bool,  // DEC 1
    pub keypad_app: bool,       // DEC 66
    pub bracketed_paste: bool,  // DEC 2004
    pub focus_events: bool,     // DEC 1004

    pub mouse_x10: bool,   // DEC 9（alacritty 无位 ⇒ 恒 false，D-4）
    pub mouse_normal: bool, // DEC 1000
    pub mouse_button: bool, // DEC 1002
    pub mouse_any: bool,    // DEC 1003
    pub mouse_sgr: bool,    // DEC 1006
    pub mouse_utf8: bool,   // DEC 1005
    pub mouse_urxvt: bool,  // DEC 1015（alacritty 无位 ⇒ 恒 false，D-4）
    pub alt_scroll: bool,   // DEC 1007

    pub cursor_visible: bool, // DEC 25
    pub cursor_blink: bool,   // DEC 12（按光标样式带不带 blink 位近似）

    pub insert: bool,     // ANSI 4
    pub origin: bool,     // DEC 6
    pub wraparound: bool, // DEC 7

    /// kitty 键盘协议标志（位值 = 协议位：1/2/4/8/16）。
    pub kitty_flags: u8,
    /// xterm modifyOtherKeys mode 2（vendor 补丁 0002 暴露的查询面）。
    /// alacritty 不跟踪 ⇒ 由应答器侧记账后经 [`SessionVt::set_modify_other_keys`] 注入。
    pub modify_other_keys: bool,
}

impl Modes {
    /// 是否有任何鼠标上报模式激活（含 X10）。
    pub fn mouse_tracking(&self) -> bool {
        self.mouse_x10 || self.mouse_normal || self.mouse_button || self.mouse_any
    }
}

/// 颜色来源（cell 契约：调色板索引或 RGB，由客户端按主题解析）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    None,
    Palette(u8),
    Rgb(u8, u8, u8),
}

/// 属性位（u16 wire 掩码；下划线样式占 bit 8..11）。
pub mod attr {
    pub const BOLD: u16 = 1 << 0;
    pub const ITALIC: u16 = 1 << 1;
    pub const FAINT: u16 = 1 << 2;
    pub const BLINK: u16 = 1 << 3;
    pub const INVERSE: u16 = 1 << 4;
    pub const INVISIBLE: u16 = 1 << 5;
    pub const STRIKETHROUGH: u16 = 1 << 6;
    pub const OVERLINE: u16 = 1 << 7; // alacritty 无位 ⇒ 不可达（D-5）
    pub const UNDERLINE_SHIFT: u16 = 8;
    pub const UNDERLINE_MASK: u16 = 0xf << UNDERLINE_SHIFT;
}

/// 一个网格单元（wire cell 契约；symbol = 字素簇 UTF-8，空格/无文本为空串）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Cell {
    pub symbol: String,
    /// 显示宽度：1 窄、2 宽、0 = 占位格（不渲染）。编码侧由「symbol 空」派生，此处保留
    /// 语义字段供适配层与测试直读。
    pub width: u8,
    /// 差分跳过位（宽字符尾/软折行占位）。
    pub skip: bool,
    pub fg: Color,
    pub bg: Color,
    pub attr: u16,
}

/// 一行（视口坐标 Y，顶起 0）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    pub y: u16,
    pub dirty: bool,
    /// 软折行位（行尾 cell 带 WRAPLINE ⇒ 与下一物理行同属一条逻辑行——
    /// `plain_text` 的 unwrap 口径；编码面不读）。
    pub wraps: bool,
    pub cells: Vec<Cell>,
}

/// 脏度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dirty {
    None,
    Partial,
    Full,
}

/// 会话 vt 构造/改尺寸错误（仓规第 1 条：thiserror 类型；Display 文本与收敛前**逐字相同**
/// ——`service.rs` 把 `{e}` 拼进会话日志行，见单测 `vt_error_display_verbatim`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VtError {
    #[error("vt: 尺寸非法 {cols}x{rows}（须为 1..={}×1..={}）", Size::MAX_COLS, Size::MAX_ROWS)]
    BadSize { cols: u16, rows: u16 },
}

/// 一个会话的服务端仿真器。
pub struct SessionVt {
    term: Term<ClipSink>,
    processor: alac_ansi::Processor,
    cols: usize,
    rows: usize,
    modify_other_keys: bool,
    /// 鼠标上报模式独立记账（wire 位语义：ghostty 各自独立置/复位；alacritty 把三者做成
    /// 互斥单值——对齐 golden 模式位列在此自管）。
    mouse_flags: u8,
    /// 强制全量脏（门一评审 B1）：拦截 ED2 等替代 `mark_fully_damaged`（alacritty 私有
    /// API）的自管位——置位后 `update()=Full`，`clean()` 清零。
    force_full: bool,
    /// 每视口行「上拍已下发内容」的 FNV 指纹（门一评审 B3）：damage_cursor 无条件标脏
    /// 光标行 ⇒ 脏集恒非空；本表过滤「内容未变」的行，使空闲/纯光标移动的差分行为与
    /// Go（空闲 count=0）一致。消费即更新（乐观，同 Go SurfaceClean；背压兜底归 6e 的
    /// needSnapshot）。
    flushed: Vec<u64>,
    /// resize 后行数变化 ⇒ 指纹表整体失效，强制全量重建。
    flushed_cols: usize,
    /// ghostty 全 DEC 模式自管表（DECRQM 应答面；应答器 6c）。
    dec_modes: responder::DecModes,
    /// 动态色（OSC 10/11/12 set 与 SetDefaultColors 的合并存储；查询应答面）。
    colors: responder::DynamicColors,
    /// OSC 4 set 镜像（索引 → 最近 set 值；查询回显，未 set 回 ghostty 基表）。
    palette_mirror: [Option<[u8; 3]>; 256],
    /// B5：编码面 last-set 单值（与 wire 独立位并存）。
    mouse_tracking: MouseTracking,
    mouse_format: MouseFormat,
    /// DECSTBM 滚动区（0-based 视口行；Term.scroll_region 私有 ⇒ 拦截
    /// set_scrolling_region 自管记账——CPR 的 DECOM 折算与 DECRQSS DECSTBM 应答用）。
    scroll_top: i32,
    scroll_bottom: i32,
    /// 旁路扫描器的跨块续接尾（vte 0.15 的语义层不转发 `CSI ? 998 n` 与 DCS
    /// hook/put/unhook ⇒ 这两族在解析器里被静默丢弃；扫描器在喂入前按字节流识别，
    /// 尾巴 = 上一批结尾处「可能是模式前缀」的未决字节）。
    scan_tail: Vec<u8>,
    history: HistoryIdentity,
    color_overrides: [Option<[u8; 3]>; 259],
    theme_colors: [Option<[u8; 3]>; 2],
    /// 47/1047 进入备用屏前捕获的**主屏 DECSC 槽**（Q-L L2）：alacritty 的公开
    /// `Term::swap_alt()` 在进入时会把主屏 `grid.saved_cursor` 覆盖成当前光标（那是
    /// 1049 的实现痕迹），而 ghostty 的 47/1047 从不 `saveCursor`（`Terminal.zig:4800-4869`）。
    /// 公开 API 只能写**活动** grid ⇒ 进入前捕获存本字段、退出切回主屏后还原
    /// （设计门 B-2「进入前捕获、退出后还原」）。
    alt47_saved_decsc: Option<AlacGridCursor<AlacCell>>,
    /// OSC 52 事件积压（`write_collecting` 内同步产生；会话层在喂入后取走处理）。
    clip_events: Arc<std::sync::Mutex<Vec<ClipEvt>>>,
}

#[derive(Default)]
struct HistoryIdentity {
    epoch: u64,
    base: u64,
}

impl HistoryIdentity {
    fn invalidate(&mut self) {
        self.invalidate_material();
        self.base = 0;
    }

    fn invalidate_material(&mut self) {
        self.epoch = self.epoch.wrapping_add(2);
    }

    fn scroll(&mut self, before: usize, after: usize, lines: usize) {
        self.base = self.base.saturating_add(lines.saturating_sub(after.saturating_sub(before)) as u64);
    }
}

/// OSC 52 双向事件（alacritty 经 EventListener 上抛；Go 侧 = ghostty 的
/// clipboard write/read 回调面，任务 2.7）。**只收集 Clipboard**——primary
/// selection 没有客户端数据源（Go `clipboardReadRouter` 的 location≠0 拒绝同义）。
pub enum ClipEvt {
    /// 程序写剪贴板（会话层转 CLIPBOARD 帧发 surface 腿）。
    Store(String),
    /// 程序读剪贴板（会话层用 active 腿上报的缓存调 `answer` 产应答字节写 PTY）。
    Load(std::sync::Arc<dyn Fn(&str) -> String + Send + Sync>),
}

/// 会话级事件接收方（EventListener 面）：OSC 52 双向 + 其余丢弃
/// （alacritty 的 PtyWrite 类应答已被 [`SessionVt`] 的拦截面接管，不走事件）。
#[derive(Clone, Default)]
struct ClipSink {
    events: Arc<std::sync::Mutex<Vec<ClipEvt>>>,
}

impl EventListener for ClipSink {
    fn send_event(&self, event: Event) {
        use alacritty_terminal::term::ClipboardType;
        match event {
            Event::ClipboardStore(ClipboardType::Clipboard, text) => {
                if let Ok(mut ev) = self.events.lock() {
                    if ev.len() < 64 {
                        ev.push(ClipEvt::Store(text));
                    }
                }
            }
            Event::ClipboardLoad(ClipboardType::Clipboard, answer) => {
                if let Ok(mut ev) = self.events.lock() {
                    if ev.len() < 64 {
                        ev.push(ClipEvt::Load(answer));
                    }
                }
            }
            _ => {}
        }
    }
}

impl Default for SessionVt {
    fn default() -> Self {
        SessionVt::new(80, 24, DEFAULT_SCROLLBACK_LINES).expect("80x24 合法")
    }
}

/// 会话级事件接收方（EventListener 面）。term 服务的剪贴板/写回应答事件由 6f 接线；
/// 应答字节不经事件（TermProbe 拦截面直接产进 `responses`）。
impl SessionVt {
    /// 建 cols×rows 终端，回滚行数上限 scrollback（0 ⇒ 默认 10000）。
    ///
    /// **尺寸硬拒（F1a 末道门）**：只接受已归一尺寸（非 0 且 ≤ [`Size::MAX_COLS`]×
    /// [`Size::MAX_ROWS`]）。alacritty 的 `Term::new/resize` 对两屏按 `rows × cols` **即时
    /// 分配**且无上限——实测 `65535×65535` ≈96 GiB 起（分配失败 = abort，不是 unwind），
    /// 所以这里**在发起分配之前**拒绝。会话层的 [`Size`] 已保证入参合法，本门是组件层的
    /// 兜底（测试/未来调用点直连时同样安全）。
    pub fn new(cols: u16, rows: u16, scrollback: usize) -> Result<Self, VtError> {
        if !Size::is_exact(cols, rows) {
            return Err(VtError::BadSize { cols, rows });
        }
        let scrollback = if scrollback == 0 { DEFAULT_SCROLLBACK_LINES } else { scrollback };
        let config = Config {
            scrolling_history: scrollback,
            // kitty 协议的模式栈跟踪总开关：不开则 set/push/pop/query 全被忽略。
            kitty_keyboard: true,
            // OSC 52 双向（写=CLIPBOARD 帧转发、读=缓存应答；OnlyCopy 会拒掉读方向）。
            osc52: alacritty_terminal::term::Osc52::CopyPaste,
            ..Config::default()
        };
        let (cols, rows) = (cols as usize, rows as usize);
        let dims = SimpleDims { cols, rows };
        let sink = ClipSink::default();
        let clip_events = sink.events.clone();
        Ok(SessionVt {
            term: Term::new(config, &dims, sink),
            processor: alac_ansi::Processor::new(),
            cols,
            rows,
            modify_other_keys: false,
            mouse_flags: 0,
            force_full: false,
            flushed: vec![0; rows],
            flushed_cols: cols,
            dec_modes: responder::DecModes::default(),
            colors: responder::DynamicColors::default(),
            palette_mirror: [None; 256],
            mouse_tracking: MouseTracking::None,
            mouse_format: MouseFormat::Default,
            scroll_top: 0,
            scroll_bottom: rows as i32 - 1,
            scan_tail: Vec::new(),
            history: HistoryIdentity { epoch: 2, base: 0 },
            color_overrides: [None; 259],
            theme_colors: [None; 2],
            alt47_saved_decsc: None,
            clip_events,
        })
    }

    /// 取走积压的 OSC 52 事件（喂入后由会话层处理：Store → CLIPBOARD 帧、
    /// Load → 用 active 腿缓存产应答字节）。
    pub fn take_clip_events(&mut self) -> Vec<ClipEvt> {
        std::mem::take(&mut *self.clip_events.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// 设置客户端上报的主题色（Go `SetDefaultColors` 面；THEME 帧后由会话层调）。
    /// 设置后 OSC 10/11 查询按上报值应答（未设置 ⇒ 不答，V-2 定案）。
    pub fn set_default_colors(&mut self, fg: [u8; 3], bg: [u8; 3]) {
        self.theme_colors = [Some(fg), Some(bg)];
        if self.color_overrides[256].is_none() { self.colors.fg = Some(fg); }
        if self.color_overrides[257].is_none() { self.colors.bg = Some(bg); }
    }

    /// 喂入并收集应答分片（`write_pty` 面）：每个应答一片、顺序与流中触发一致。
    /// 对齐 Go `SetResponseSink` 的流中同步回调语义（同一次 write 内顺序不乱）。
    ///
    /// **旁路扫描器**（vte 0.15 表外形态）：`CSI ? 998 n`（可见性查询，门一评审 F2）
    /// 与 `DCS $q … ST`（DECRQSS 三态，F3）在 vte 语义层没有分发臂 ⇒ 解析器静默丢弃。
    /// 扫描器按字节流在喂入前识别，命中段的应答按流内位置与解析器应答交错；
    /// 未决尾巴（跨块的模式前缀）存 `scan_tail` 续接到下一批。
    pub fn write_collecting(&mut self, p: &[u8], sink: &mut impl FnMut(&[u8])) {
        self.flush_sync_timeout(sink);
        if p.is_empty() {
            return;
        }
        let mut responses: Vec<Vec<u8>> = Vec::new();
        let tail_len = self.scan_tail.len();
        // 热路径零拷贝（评审整改 r1-中④）：tail 空（绝大多数批）直接扫 p；
        // 跨块续接的罕见路径才拼接
        let mut combined_buf;
        let buf: &[u8] = if tail_len == 0 {
            p
        } else {
            combined_buf = Vec::with_capacity(tail_len + p.len());
            combined_buf.extend_from_slice(&self.scan_tail);
            combined_buf.extend_from_slice(p);
            &combined_buf
        };
        let mut fed = 0usize; // 本批 p 已喂入解析器的字节
        let mut i = 0usize; // buf 上的扫描游标（= 末次匹配结尾）
        while let Some((end, hit)) = scan_out_of_table(buf, i) {
            // 模式终点前的字节先喂解析器（应答顺序 = 流内位置序）
            let feed_until = end.saturating_sub(tail_len).min(p.len());
            if feed_until > fed {
                self.feed_parser(&mut responses, &p[fed..feed_until]);
                fed = feed_until;
            }
            let resp = match hit {
                OutOfTableHit::Visibility => b"\x1b[?999;1n".to_vec(), // 服务端恒「潜在可见」
                OutOfTableHit::Decrqss { ps, pe } => {
                    let view = self.decrqss_view();
                    responder::decrqss(&buf[ps..pe], &view)
                }
            };
            responses.push(resp);
            i = end;
        }
        if fed < p.len() {
            self.feed_parser(&mut responses, &p[fed..]);
        }
        // 续接尾 = 未消费段结尾处最长的「模式前缀」（完整模式已被上面消费，不会重触）
        self.scan_tail = carry_prefix(&buf[i..]);
        for r in &responses {
            sink(r);
        }
    }

    fn feed_parser(&mut self, responses: &mut Vec<Vec<u8>>, bytes: &[u8]) {
        let mut probe = TermProbe {
            term: &mut self.term,
            modify_other_keys: &mut self.modify_other_keys,
            mouse_flags: &mut self.mouse_flags,
            force_full: &mut self.force_full,
            dec_modes: &mut self.dec_modes,
            colors: &mut self.colors,
            palette_mirror: &mut self.palette_mirror,
            mouse_tracking: &mut self.mouse_tracking,
            mouse_format: &mut self.mouse_format,
            scroll_top: &mut self.scroll_top,
            scroll_bottom: &mut self.scroll_bottom,
            alt47_saved_decsc: &mut self.alt47_saved_decsc,
            responses,
            history: &mut self.history,
            color_overrides: &mut self.color_overrides,
            theme_colors: &self.theme_colors,
        };
        self.processor.advance(&mut probe, bytes);
    }

    /// 把一批 PTY 输出喂进 vt（屏态唯一入口；应答丢弃——收集应答用
    /// [`SessionVt::write_collecting`]）。经 [`TermProbe`] 双面分发器：查询应答
    /// （DA/DSR/DECRQM/OSC 颜色）与 ghostty 兼容位在分发器上拦截，其余全量委托。
    pub fn write(&mut self, p: &[u8]) {
        self.write_collecting(p, &mut |_| {});
    }

    /// 改尺寸（含主屏回滚重排；备用屏不重排——alacritty 语义与 ghostty 一致）。
    /// 尺寸未变时空操作。行列变化 ⇒ `flushed` 指纹表整体重置（下拍 `update()` 仍会
    /// Full——resize 走全量路径）。入参走与 [`SessionVt::new`] 相同的硬拒门（F1a）。
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), VtError> {
        if !Size::is_exact(cols, rows) {
            return Err(VtError::BadSize { cols, rows });
        }
        let (cols, rows) = (cols as usize, rows as usize);
        if self.cols == cols && self.rows == rows {
            return Ok(());
        }
        self.term.resize(SimpleDims { cols, rows });
        self.history.invalidate();
        self.cols = cols;
        self.rows = rows;
        self.flushed = vec![u64::MAX; rows];
        self.flushed_cols = cols;
        self.scroll_top = 0; // resize 清滚动区
        self.scroll_bottom = rows as i32 - 1;
        Ok(())
    }

    /// 当前网格尺寸。
    pub fn size(&self) -> (u16, u16) {
        (self.cols as u16, self.rows as u16)
    }

    pub fn history_epoch(&self) -> u64 {
        self.history.epoch + u64::from(self.term.mode().contains(TermMode::ALT_SCREEN))
    }

    pub fn history_base(&self) -> u64 {
        if self.term.mode().contains(TermMode::ALT_SCREEN) { 0 } else { self.history.base }
    }

    pub fn sync_deadline(&self) -> Option<std::time::Instant> {
        self.processor.sync_timeout().sync_timeout()
    }

    pub fn flush_sync_timeout(&mut self, sink: &mut impl FnMut(&[u8])) -> bool {
        if self.sync_deadline().is_none_or(|deadline| std::time::Instant::now() < deadline) {
            return false;
        }
        let mut responses = Vec::new();
        let mut probe = TermProbe {
            term: &mut self.term,
            modify_other_keys: &mut self.modify_other_keys,
            mouse_flags: &mut self.mouse_flags,
            force_full: &mut self.force_full,
            dec_modes: &mut self.dec_modes,
            colors: &mut self.colors,
            palette_mirror: &mut self.palette_mirror,
            mouse_tracking: &mut self.mouse_tracking,
            mouse_format: &mut self.mouse_format,
            scroll_top: &mut self.scroll_top,
            scroll_bottom: &mut self.scroll_bottom,
            alt47_saved_decsc: &mut self.alt47_saved_decsc,
            responses: &mut responses,
            history: &mut self.history,
            color_overrides: &mut self.color_overrides,
            theme_colors: &self.theme_colors,
        };
        self.processor.stop_sync(&mut probe);
        for response in responses { sink(&response); }
        true
    }

    /// 应答器侧的 modifyOtherKeys 记账回填（`CSI > 4;N m` 的解析在 6c 接线）。
    pub fn set_modify_other_keys(&mut self, on: bool) {
        self.modify_other_keys = on;
    }

    /// 键编码选项快照（`ghostty_key_encoder_setopt_from_terminal` 的等价面）：
    /// DECCKM/DECKPAM 取 TermMode（ESC 路径与 CSI 路径都会落到 alacritty 的模式位；
    /// 66 另见 dec_modes——CSI ?66h 不进 TermMode，与 ESC = 取或）；DECBKM/1035/1036
    /// 取自管 DECRQM 表（vte 表外模式）；mok2/kitty 取自管位/TermMode。
    pub fn key_options(&self) -> keyenc::KeyOptions {
        let mode = self.term.mode();
        keyenc::KeyOptions {
            cursor_key_application: mode.contains(TermMode::APP_CURSOR),
            keypad_key_application: self.dec_modes.get(66) || mode.contains(TermMode::APP_KEYPAD),
            backarrow_key_mode: self.dec_modes.get(67),
            ignore_keypad_with_numlock: self.dec_modes.get(1035),
            alt_esc_prefix: self.dec_modes.get(1036),
            modify_other_keys_state_2: self.modify_other_keys,
            kitty_flags: kitty_flags_of(*mode),
        }
    }

    /// raw回放尾的输入模式检查点。只设置编码所需模式，不选择/清除屏幕、移动光标或改尺寸。
    /// 终端程序的启用序列可能早已离开输出环；新接入的raw终端仍须正确编码粘贴/按键。
    pub fn input_mode_checkpoint(&self) -> Vec<u8> {
        use std::fmt::Write as _;
        let keys = self.key_options();
        let modes = self.modes();
        let mut sequence = String::new();
        for (number, enabled) in [
            (1, keys.cursor_key_application), (66, keys.keypad_key_application),
            (67, keys.backarrow_key_mode), (1035, keys.ignore_keypad_with_numlock),
            (1036, keys.alt_esc_prefix), (1004, modes.focus_events),
            (2004, modes.bracketed_paste),
        ] {
            let _ = write!(sequence, "\x1b[?{number}{}", if enabled { 'h' } else { 'l' });
        }
        // last-set tracking/format不能按独立位的固定顺序重播：先清，再设置唯一权威值。
        sequence.push_str("\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l");
        let tracking = match self.mouse_tracking {
            MouseTracking::None => None, MouseTracking::X10 => Some(9),
            MouseTracking::Clicks => Some(1000), MouseTracking::CellMotion => Some(1002),
            MouseTracking::AllMotion => Some(1003),
        };
        let format = match self.mouse_format {
            MouseFormat::Default => None, MouseFormat::Utf8 => Some(1005),
            MouseFormat::Sgr => Some(1006), MouseFormat::Urxvt => Some(1015),
        };
        for number in [tracking, format].into_iter().flatten() { let _ = write!(sequence, "\x1b[?{number}h"); }
        let _ = write!(sequence, "\x1b[>4;{}m\x1b[={}u", if keys.modify_other_keys_state_2 { 2 } else { 0 }, keys.kitty_flags);
        sequence.into_bytes()
    }

    /// 键编码（Go `Terminal.EncodeKey` 等价：选项按当前模式态现取现用）。
    /// `flavor` = 本腿平台口径（Q-J F1：由客户端 HELLO caps 声明，未声明 = 宿主推断；
    /// 必收参——无默认值，防「默认宿主隐式回潮」）。
    pub fn encode_key(&self, ev: &keyenc::KeyEvent, flavor: keyenc::KeyFlavor) -> Vec<u8> {
        keyenc::encode_key(ev, &self.key_options(), flavor)
    }

    /// 鼠标编码（Go `Terminal.EncodeMouse` 等价：B5 单值 + 1×1 虚拟网格几何）。
    pub fn encode_mouse(&self, ev: &keyenc::MouseEvent) -> Vec<u8> {
        keyenc::encode_mouse(
            ev,
            &keyenc::MouseOptions {
                tracking: self.mouse_tracking,
                format: self.mouse_format,
                cols: self.cols as u16,
                rows: self.rows as u16,
            },
        )
    }

    /// DECRQSS 应答所需的当前态快照（SGR 笔态 / DECSCUSR / DECSTBM）。
    fn decrqss_view(&self) -> responder::DecrqssView {
        responder::DecrqssView {
            sgr: self.sgr_pen_string(),
            decscusr: self.decscusr_value(),
            scroll_region: (
                (self.scroll_top + 1).max(1) as u32,
                (self.scroll_bottom + 1).max(1) as u32,
            ),
        }
    }

    /// 当前 SGR 笔态串（ghostty `printAttributes`：恒 "0" 起头 + 属性段 + 前景/背景）。
    /// alacritty 笔态无 blink/overline 位 ⇒ SGR 5/53 不可达（与 D-5/B7 同族登记）。
    fn sgr_pen_string(&self) -> String {
        use std::fmt::Write as _;
        let cell = &self.term.grid().cursor.template;
        let mut s = String::from("0");
        if cell.flags.contains(AlacFlags::BOLD) {
            let _ = write!(s, ";1");
        }
        if cell.flags.contains(AlacFlags::DIM) {
            let _ = write!(s, ";2");
        }
        if cell.flags.contains(AlacFlags::ITALIC) {
            let _ = write!(s, ";3");
        }
        // 下划线：single 编 "4"，样式位编 "4:N"（ghostty 的 4 特例分支）
        if cell.flags.contains(AlacFlags::UNDERLINE) {
            s.push_str(";4");
        } else if cell.flags.contains(AlacFlags::DOUBLE_UNDERLINE) {
            s.push_str(";4:2");
        } else if cell.flags.contains(AlacFlags::UNDERCURL) {
            s.push_str(";4:3");
        } else if cell.flags.contains(AlacFlags::DOTTED_UNDERLINE) {
            s.push_str(";4:4");
        } else if cell.flags.contains(AlacFlags::DASHED_UNDERLINE) {
            s.push_str(";4:5");
        }
        // ;53（overline）/;5（blink）不可达：alacritty Flags 无对应位
        if cell.flags.contains(AlacFlags::INVERSE) {
            let _ = write!(s, ";7");
        }
        if cell.flags.contains(AlacFlags::HIDDEN) {
            let _ = write!(s, ";8");
        }
        if cell.flags.contains(AlacFlags::STRIKEOUT) {
            let _ = write!(s, ";9");
        }
        for (which, c) in [("38", &cell.fg), ("48", &cell.bg)] {
            match c {
                AlacColor::Named(NamedColor::Foreground | NamedColor::Background) => {}
                AlacColor::Named(named) => push_palette_sgr(&mut s, which, *named as u8),
                AlacColor::Indexed(n) => push_palette_sgr(&mut s, which, *n),
                AlacColor::Spec(rgb) => {
                    let _ = write!(s, ";{which}:2::{}:{}:{}", rgb.r, rgb.g, rgb.b);
                }
            }
        }
        s
    }

    /// DECSCUSR 数值（blink=1/3/5，steady=2/4/6；blink 真源 = 模式 12〔含 DECSCUSR
    /// 的镜像写入与 `?12h/l` 直写〕，r1-低⑥）。
    fn decscusr_value(&self) -> u8 {
        let blink = self.dec_modes.get(12);
        match self.term.cursor_style().shape {
            alacritty_terminal::vte::ansi::CursorShape::Underline if blink => 3,
            alacritty_terminal::vte::ansi::CursorShape::Underline => 4,
            alacritty_terminal::vte::ansi::CursorShape::Beam if blink => 5,
            alacritty_terminal::vte::ansi::CursorShape::Beam => 6,
            _ if blink => 1,
            _ => 2,
        }
    }

    /// 模式位快照。
    pub fn modes(&self) -> Modes {
        let mode = self.term.mode();
        let style = self.term.cursor_style();
        Modes {
            screen: if mode.contains(TermMode::ALT_SCREEN) {
                Screen::Alternate
            } else {
                Screen::Primary
            },
            cursor_keys_app: mode.contains(TermMode::APP_CURSOR),
            keypad_app: mode.contains(TermMode::APP_KEYPAD),
            bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
            focus_events: mode.contains(TermMode::FOCUS_IN_OUT),
            mouse_x10: false,
            mouse_normal: self.mouse_flags & 1 != 0,
            mouse_button: self.mouse_flags & 2 != 0,
            mouse_any: self.mouse_flags & 4 != 0,
            mouse_sgr: mode.contains(TermMode::SGR_MOUSE),
            mouse_utf8: mode.contains(TermMode::UTF8_MOUSE),
            mouse_urxvt: false,
            alt_scroll: mode.contains(TermMode::ALTERNATE_SCROLL),
            cursor_visible: mode.contains(TermMode::SHOW_CURSOR),
            cursor_blink: style.blinking,
            insert: mode.contains(TermMode::INSERT),
            origin: mode.contains(TermMode::ORIGIN),
            wraparound: mode.contains(TermMode::LINE_WRAP),
            kitty_flags: kitty_flags_of(*mode),
            modify_other_keys: self.modify_other_keys,
        }
    }

    /// 消费脏状态并返回全局脏度（`Full` = 滚动/清屏/resize 等常态，视口全行脏）。
    /// force_full（B1 拦截位）等价 `mark_fully_damaged`（alacritty 私有 API 的自管替身）。
    pub fn update(&mut self) -> Dirty {
        if self.force_full {
            return Dirty::Full;
        }
        match self.term.damage() {
            TermDamage::Full => Dirty::Full,
            TermDamage::Partial(iter) => {
                if iter.into_iter().next().is_some() {
                    Dirty::Partial
                } else {
                    Dirty::None
                }
            }
        }
    }

    /// 取本拍需要重绘的视口行（`Full` 时 = 全视口行）。**必须先 [`SessionVt::update`]**。
    /// 只在「构建载荷」时调用；下发成功后 [`SessionVt::clean`]。
    /// Partial 路径按指纹过滤「内容未变」的行（B3：damage_cursor 会无条件标脏光标行，
    /// 空闲/纯光标移动的差分因此与 Go 的 count=0 对齐）。
    ///
    /// 指纹推进的唯一不变量（F2）：**`flushed[y]` 只在第 y 行内容进入一次下发载荷时推进**。
    /// 本函数返回的行 = 即将成帧的行 ⇒ 这里提交；`rows()`（采样/纯读面）**不**提交，
    /// 否则 1Hz 采样会静默吞掉后续差分（QD 证据 B）。
    ///
    /// damage 只取一次（F9）：`Term::damage()` 非纯读（刷新 last_cursor + damage_cursor），
    /// 旧实现的「先判 Full 再取 Partial」会调两次；未知形态按全量安全回落。
    pub fn dirty_rows(&mut self) -> Vec<Row> {
        if self.force_full {
            return self.rows_and_commit(); // 短路优先：不再调 damage()
        }
        let damaged: Option<std::collections::HashSet<usize>> = match self.term.damage() {
            TermDamage::Full => None, // None = 全视口（与安全回落同路）
            TermDamage::Partial(iter) => Some(iter.map(|l| l.line).collect()),
        };
        let Some(damaged) = damaged else {
            return self.rows_and_commit();
        };
        let mut out = Vec::new();
        for y in (0..self.rows).filter(|y| damaged.contains(y)) {
            let row = self.row_at(y);
            let fp = row_fingerprint(&row);
            if self.flushed[y] != fp {
                self.flushed[y] = fp;
                out.push(row);
            }
        }
        out
    }

    /// 全部视口行（**纯读**：不推进指纹；快照/采样/explain 面用）。
    /// 隐含消费脏状态（同 Go Rows 的隐含 Update）——`damage()` 的既有副作用保留，
    /// 但指纹不在此推进（F2：采样调用不得改变后续差分内容）。
    pub fn rows(&mut self) -> Vec<Row> {
        let _ = self.term.damage(); // 隐含 Update 保留；指纹不在此推进
        let mut out = Vec::with_capacity(self.rows);
        for y in 0..self.rows {
            out.push(self.row_at(y));
        }
        out
    }

    /// 全部视口行 + **提交指纹**（快照路径：全量确实要下发，提交后增量不重复带）。
    pub fn rows_and_commit(&mut self) -> Vec<Row> {
        let _ = self.term.damage(); // 隐含 Update（同 rows()）
        let mut out = Vec::with_capacity(self.rows);
        for y in 0..self.rows {
            let row = self.row_at(y);
            self.flushed[y] = row_fingerprint(&row);
            out.push(row);
        }
        out
    }

    /// 在载荷成功下发后消费脏标记。
    pub fn clean(&mut self) {
        self.force_full = false;
        self.term.reset_damage();
    }

    fn read_row(&self, grid: &alacritty_terminal::grid::Grid<AlacCell>, y: usize) -> Row {
        let line = Line(y as i32);
        let row = &grid[line];
        let mut cells = Vec::with_capacity(self.cols);
        for x in 0..self.cols {
            cells.push(self.cell_of(&row[Column(x)]));
        }
        Row { y: y as u16, dirty: false, wraps: line_wraps(row, self.cols), cells }
    }

    fn row_at(&self, y: usize) -> Row {
        let grid = self.term.grid();
        self.read_row(grid, y)
    }

    fn cell_of(&self, cell: &AlacCell) -> Cell {
        let mut result = cell_of(cell);
        let resolve = |color: &AlacColor, fallback: Color| {
            let index = match color {
                AlacColor::Named(value) => Some(*value as usize),
                AlacColor::Indexed(value) => Some(*value as usize),
                AlacColor::Spec(_) => None,
            };
            index.and_then(|index| self.color_overrides.get(index).copied().flatten())
                .map(|rgb| Color::Rgb(rgb[0], rgb[1], rgb[2])).unwrap_or(fallback)
        };
        result.fg = resolve(&cell.fg, result.fg);
        result.bg = resolve(&cell.bg, result.bg);
        result
    }

    /// 光标快照（视口坐标）。
    pub fn cursor(&mut self) -> Cursor {
        let grid = self.term.grid();
        let point: Point = grid.cursor.point; // 视口内（display_offset 恒 0）
        let style = self.term.cursor_style();
        let wide_tail = point.column.0 > 0
            && grid[point.line][Column(point.column.0 - 1)]
                .flags
                .contains(AlacFlags::WIDE_CHAR);
        let cur_cell = &grid[point.line][point.column];
        Cursor {
            x: point.column.0 as u16,
            y: point.line.0 as u16,
            visible: self.term.mode().contains(TermMode::SHOW_CURSOR),
            blinking: style.blinking,
            password: false,
            wide_tail: wide_tail && cur_cell.c == ' ',
            shape: match style.shape {
                alacritty_terminal::vte::ansi::CursorShape::Block => CursorShape::Block,
                alacritty_terminal::vte::ansi::CursorShape::Underline => CursorShape::Underline,
                alacritty_terminal::vte::ansi::CursorShape::Beam => CursorShape::Bar,
                _ => CursorShape::Block,
            },
        }
    }

    /// 回滚条状态（服务端恒贴底，v5 offset/total 为 epoch 内绝对行号）。
    pub fn scrollbar(&self) -> Scrollbar {
        let total = self.history_base() + self.term.total_lines() as u64;
        let len = self.term.screen_lines() as u64;
        Scrollbar { total, offset: total.saturating_sub(len), len }
    }

    /// 视口上方最多 `above` 行的回滚镜像窗口（最旧在前；备用屏/无回滚返回空）。
    pub fn mirror_rows(&self, above: usize) -> Vec<Row> {
        if above == 0 || self.modes_static().screen == Screen::Alternate {
            return Vec::new();
        }
        let sb = self.scrollbar();
        if sb.offset == 0 {
            return Vec::new();
        }
        let start = sb.offset.saturating_sub(above as u64).max(self.history_base());
        self.abs_rows((start - self.history_base()) as usize, (sb.offset - start) as usize)
    }

    /// 绝对行号区间 [from, from+count) 的行（FETCH-ROWS 应答；越界自动截断）。
    pub fn rows_at(&self, from: u64, count: usize) -> Vec<Row> {
        if count == 0 || self.modes_static().screen == Screen::Alternate {
            return Vec::new();
        }
        let total = self.scrollbar().total;
        if from < self.history_base() || from >= total {
            return Vec::new();
        }
        let end = from.saturating_add(count as u64).min(total);
        self.abs_rows((from - self.history_base()) as usize, (end - from) as usize)
    }

    fn modes_static(&self) -> Modes {
        // 供镜像/拉取路径的备用屏判定（不取 cursor_style，避免可变借用）。
        let mode = self.term.mode();
        Modes {
            screen: if mode.contains(TermMode::ALT_SCREEN) {
                Screen::Alternate
            } else {
                Screen::Primary
            },
            ..Modes::default()
        }
    }

    fn abs_rows(&self, from: usize, count: usize) -> Vec<Row> {
        let grid = self.term.grid();
        let total = self.term.total_lines();
        let cols = self.cols;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let abs = from + i;
            if abs >= total {
                break;
            }
            // 绝对行 a ⇔ Line(a - (total - rows))：Line(0)=视口顶、负数进回滚
            // （门一评审 B2：原 `a - total` 整体偏移 rows 行，debug panic / release 错行）。
            let top = total - self.rows;
            let line = Line(abs as i32 - top as i32);
            let row = &grid[line];
            let mut cells = Vec::with_capacity(cols);
            for x in 0..cols {
                cells.push(self.cell_of(&row[Column(x)]));
            }
            // 镜像/拉取行的 y 是**视口相对值**（服务端发的镜像 y 从视口顶起算——与 Go
            // 一致：客户端按返回顺序重排，不拿 y 当绝对行号）。wraps 按行读 WRAPLINE
            // （F8②：原实现回滚行恒 false ⇒ plain_text 的折行合并在回滚段断裂；
            // v5 cell 行头显式携带 wraps）。
            out.push(Row { y: 0, dirty: false, wraps: line_wraps(row, cols), cells });
        }
        out
    }

    /// 整屏 + 回滚的纯文本（Go `PlainText` = format(unwrap=true, trim=true) 口径——
    /// explain 的输入面：**软折行展开合并**（行尾 WRAPLINE 位 ⇒ 与下一物理行拼成
    /// 一条逻辑行，不插换行）再逐逻辑行裁尾；region 求值自尾部切「最近约一屏」，
    /// 回滚在前不改变判定，但 region_bytes/screenBytes 与 Go 逐字节可比——评审
    /// M2/P2）。
    ///
    /// 备用屏（F8①）：ghostty formatter **只格式化活动屏**（`formatter.zig:236-239`）
    /// ⇒ 备用屏下取视口行；主屏取整屏 + 回滚。
    ///
    /// 实现口径（Q-D 代码门 A1）：**流式**逐格写进输出串——不物化 `Vec<Row>`
    /// （上限处 `10500 × 1000` 格 ≈250 MB 材质 + 千万次 `String` 堆分配，且调用方
    /// `explain_json` 持服务锁）。输出与「先 `rows_at` 再合并」的参考实现逐字节等价
    /// （单测 `vt_plain_text_streaming_matches_reference` 钉住）。
    pub fn plain_text(&mut self) -> String {
        let _ = self.term.damage(); // 隐含 Update（与 rows() 同口径）
        let cols = self.cols;
        let rows = self.rows;
        let alt = self.modes_static().screen == Screen::Alternate;
        let grid = self.term.grid();
        // 备用屏 = Line 0..rows；主屏 = 从最旧回滚行（-(total-rows)）到视口底
        let total = self.term.total_lines();
        let first = if alt { 0i64 } else { rows as i64 - total as i64 };
        let mut out = String::new();
        let mut acc = String::new();
        let mut line_buf = String::new();
        let mut first_logical = true;
        for li in first..rows as i64 {
            let line = Line(li as i32);
            let row = &grid[line];
            line_buf.clear();
            for x in 0..cols {
                push_cell_text(&row[Column(x)], &mut line_buf);
            }
            acc.push_str(&line_buf);
            if line_wraps(row, cols) {
                continue; // 软折行：并进同一条逻辑行
            }
            if !first_logical {
                out.push('\n');
            }
            out.push_str(acc.trim_end_matches([' ', '\t', '\u{a0}']));
            acc.clear();
            first_logical = false;
        }
        if !acc.is_empty() {
            if !first_logical {
                out.push('\n');
            }
            out.push_str(acc.trim_end_matches([' ', '\t', '\u{a0}']));
        }
        out
    }

    /// 当前视口纯文本（检测引擎输入口径：跳占位格、空符号补空格、行尾裁空白）。
    pub fn screen_text(&mut self) -> String {
        text_of_rows(&self.rows())
    }
}

/// 行序列 → 纯文本（视口/整屏两个口径共用同一字符串化——Go format 同义）。
fn text_of_rows(rows: &[Row]) -> String {
    rows.iter()
        .map(|r| {
            let mut s = String::with_capacity(r.cells.len());
            for c in &r.cells {
                if c.skip {
                    continue;
                }
                if c.symbol.is_empty() {
                    s.push(' ');
                } else {
                    s.push_str(&c.symbol);
                }
            }
            s.trim_end_matches([' ', '\t', '\u{a0}']).to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// TermMode → kitty 协议五位（1/2/4/8/16；快照与查询应答共用一处拼装）。
fn kitty_flags_of(mode: TermMode) -> u8 {
    let mut kitty = 0u8;
    if mode.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
        kitty |= 1;
    }
    if mode.contains(TermMode::REPORT_EVENT_TYPES) {
        kitty |= 2;
    }
    if mode.contains(TermMode::REPORT_ALTERNATE_KEYS) {
        kitty |= 4;
    }
    if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
        kitty |= 8;
    }
    if mode.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
        kitty |= 16;
    }
    kitty
}

/// SGR 颜色段的调色板形态（ghostty printAttributes：0..7 → `;3N`/`;4N`、
/// 8..15 → `;9N`/`;10N`、≥16 → `{which}:5:N`）。
fn push_palette_sgr(s: &mut String, which: &str, idx: u8) {
    use std::fmt::Write as _;
    if idx < 8 {
        let c = if which == "38" { '3' } else { '4' };
        let _ = write!(s, ";{c}{idx}");
    } else if idx < 16 {
        let n = idx - 8;
        if which == "38" {
            let _ = write!(s, ";9{n}");
        } else {
            let _ = write!(s, ";10{n}");
        }
    } else {
        let _ = write!(s, ";{which}:5:{idx}");
    }
}

// ---------------------------------------------------------------------------
// 旁路扫描器（vte 表外形态：?998n 与 DCS $q；见 write_collecting 模块注）
// ---------------------------------------------------------------------------

/// 可见性查询的完整模式（`\x1b[?998n`）。
const VIS_QUERY: &[u8] = b"\x1b[?998n";
/// 续接尾的长度上限（`\x1bP` + 参数段 + `$q` + ≤2 载荷 + `\x1b\`；病态长参数放弃续接）。
const SCAN_CARRY_MAX: usize = 32;

/// 一次命中的形态（载荷区间指向 combined 里的 DECRQSS payload）。
enum OutOfTableHit {
    Visibility,
    Decrqss { ps: usize, pe: usize },
}

/// 在 `s[from..]` 找下一个完整命中（起始、结束、形态）。只认完整模式——
/// 结尾处的未决前缀由 [`carry_prefix`] 续接。
fn scan_out_of_table(s: &[u8], mut from: usize) -> Option<(usize, OutOfTableHit)> {
    while let Some(rel) = s[from..].iter().position(|&b| b == 0x1b) {
        let i = from + rel;
        if s.len() - i >= VIS_QUERY.len() && &s[i..i + VIS_QUERY.len()] == VIS_QUERY {
            return Some((i + VIS_QUERY.len(), OutOfTableHit::Visibility));
        }
        // DCS $q：`\x1bP` + [0-9;:]* + `$q` + ≤2 非 ESC 载荷 + `\x1b\`
        // （ghostty dcs.zig：参数不设限；载荷第 3 字节起丢弃且**不**应答——扫描器
        // 以「载荷 ≤2」为完整模式的一部分，3+ 载荷自然不匹配）。
        // 参数段门（6e 向量钉死 ghostty 实跑形态）：分号参数 >24 个（≥24 个 ';'）或
        // 出现冒号子参数 ⇒ 整条静默丢（不应答）；单参数不限字节长。
        if s.len() - i >= 3 && s[i + 1] == b'P' {
            let mut j = i + 2;
            let mut semis = 0usize;
            let mut colon = false;
            while j < s.len() && matches!(s[j], b'0'..=b'9' | b';' | b':') {
                if s[j] == b';' {
                    semis += 1;
                } else if s[j] == b':' {
                    colon = true;
                }
                j += 1;
            }
            if s.len() - j >= 2
                && s[j] == b'$'
                && s[j + 1] == b'q'
                && semis < 24
                && !colon
            {
                let mut k = j + 2;
                while k < s.len() && s[k] != 0x1b && k < j + 4 {
                    k += 1; // 载荷至多 2 字节
                }
                if k + 1 < s.len() && s[k] == 0x1b && s[k + 1] == b'\\' {
                    return Some((k + 2, OutOfTableHit::Decrqss { ps: j + 2, pe: k }));
                }
            }
        }
        from = i + 1;
    }
    None
}

/// `s` 结尾处最长的「模式真前缀」（跨块续接依据）。DCS 的参数段不设长度限
/// （评审整改 r1-低⑤：固定 32B 窗口会让 >32B 参数的跨块 DECRQSS 静默丢应答）——
/// VIS 候选在短窗口内找，DCS 候选回找**最后一个** `P`（更早的起点即使存在，
/// 其后缀到结尾也会含非参数字节、构不成合法前缀；4KiB 病态参数放弃续接）。
fn carry_prefix(s: &[u8]) -> Vec<u8> {
    for k in (1..=SCAN_CARRY_MAX.min(s.len())).rev() {
        let cand = &s[s.len() - k..];
        if cand.len() < VIS_QUERY.len() && VIS_QUERY.starts_with(cand) {
            return cand.to_vec();
        }
        if k <= 11 && is_dcs_prefix(cand) {
            return cand.to_vec(); // 短 DCS 前缀（含半截 ST）在窗口内直接命中
        }
    }
    let win = &s[s.len().saturating_sub(4096)..];
    if let Some(pos) = win.iter().rposition(|&b| b == 0x1b) {
        if win.get(pos + 1) == Some(&b'P') && is_dcs_prefix(&win[pos..]) {
            return win[pos..].to_vec();
        }
    }
    Vec::new()
}

/// DCS DECRQSS 模式的真前缀判定（参数段/载荷/半个 ST 都算未决）。
fn is_dcs_prefix(s: &[u8]) -> bool {
    if s.len() < 2 {
        return s == b"\x1b";
    }
    if s[0] != 0x1b || s[1] != b'P' {
        return false;
    }
    let mut j = 2;
    while j < s.len() && matches!(s[j], b'0'..=b'9' | b';' | b':') {
        j += 1;
    }
    if j == s.len() {
        return true; // 仍在参数段
    }
    if s[j] == b'$' {
        if j + 1 == s.len() {
            return true;
        }
        if s[j + 1] == b'q' {
            let payload = &s[j + 2..];
            let non_esc = payload.len() - usize::from(payload.last() == Some(&0x1b));
            return non_esc <= 2; // ≤2 载荷 + 可选半个 ST
        }
    }
    false
}

/// 一格的「纯文本贡献」直接写进 out（`plain_text` 的流式口径；与
/// `cell_of` + `text_of_rows` 的逐格结果逐字节等价）：占位格跳过、空格（含带样式空格）
/// 补 `' '`、非空格写 symbol，含 F5 的 ≤127 B UTF-8 边界截断。
fn push_cell_text(c: &AlacCell, out: &mut String) {
    if c.flags.contains(AlacFlags::WIDE_CHAR_SPACER)
        || c.flags.contains(AlacFlags::LEADING_WIDE_CHAR_SPACER)
    {
        return; // 占位格（cell_of 的 skip）
    }
    let is_space = c.c == ' ' && c.zerowidth().is_none_or(|z| z.is_empty());
    if is_space {
        out.push(' ');
        return;
    }
    let max = marker::SYM_LEN_MASK as usize;
    let mut used = c.c.len_utf8();
    if used > max {
        return; // 理论不可达（单码点 ≤ 4 B）
    }
    out.push(c.c);
    if let Some(zw) = c.zerowidth() {
        for ch in zw {
            if used + ch.len_utf8() > max {
                return; // 与 symbol_prefix 同口径：截到最后一个不越界的码点
            }
            used += ch.len_utf8();
            out.push(*ch);
        }
    }
}

/// 行尾 cell 的 WRAPLINE 位（软折行判定；视口行与绝对行共用同一判据——F8②）。
fn line_wraps(row: &alacritty_terminal::grid::Row<AlacCell>, cols: usize) -> bool {
    cols > 0 && row[Column(cols - 1)].flags.contains(AlacFlags::WRAPLINE)
}

/// 行内容指纹（B3 的过滤依据）：对全格逐字段 FNV-1a——symbol/width/skip/颜色/属性任一
/// 变化即不同；同内容行（如 damage_cursor 误标的光标行）指纹稳定。
fn row_fingerprint(row: &Row) -> u64 {
    use std::hash::Hasher;
    let mut h = fnv::FnvHasher::default();
    for c in &row.cells {
        h.write(c.symbol.as_bytes());
        h.write_u8(c.width);
        h.write_u8(u8::from(c.skip));
        h.write_u16(match c.fg {
            Color::None => 0,
            Color::Palette(i) => 1 + i as u16,
            Color::Rgb(r, g, b) => 2 + (((r as u16) << 8) ^ ((g as u16) << 4) ^ (b as u16)),
        });
        h.write_u16(match c.bg {
            Color::None => 0,
            Color::Palette(i) => 1 + i as u16,
            Color::Rgb(r, g, b) => 2 + (((r as u16) << 8) ^ ((g as u16) << 4) ^ (b as u16)),
        });
        h.write_u16(c.attr);
    }
    h.finish()
}

/// alacritty cell → wire cell（归一化见模块头）。
fn cell_of(c: &AlacCell) -> Cell {
    let mut symbol = String::new();
    // v5显式列宽：占位格为0，普通字素/空格1，宽字符头2。
    let mut width = 1u8;
    if c.flags.contains(AlacFlags::WIDE_CHAR) { width = 2; }
    let mut skip = false;
    if c.flags.contains(AlacFlags::WIDE_CHAR_SPACER)
        || c.flags.contains(AlacFlags::LEADING_WIDE_CHAR_SPACER)
    {
        width = 0;
        skip = true;
    }

    // 空白格归一化（V-1 实测定调，golden 逐格对拍裁决）：
    //   - 任何空格（含带样式）与占位格 ⇒ symbol 空（ghostty 的字素簇形态：未写格/
    //     带样式空格/占位格均无字素；「显式无样式空格」ghostty 保留 " "，但 alacritty
    //     无法区分显式空格与未写格——两者渲染/样式完全一致，编码侧统一走空白格，
    //     登记 D-13）；
    //   - 非空格字符 ⇒ symbol = 字符 + zerowidth 组合字符。
    let is_space = c.c == ' ' && c.zerowidth().is_none_or(|z| z.is_empty());
    if !is_space {
        symbol.push(c.c);
        if let Some(zw) = c.zerowidth() {
            for ch in zw {
                symbol.push(*ch);
            }
        }
        // F5：单格 symbol 收口 ≤ SYM_LEN_MASK（=127 B，wire 长度域真源）。
        // alacritty 的 push_zerowidth 无上限 ⇒ 200+ 组合字符的病态字素簇会让 7 位
        // 长度域回绕（hdr 写 len & 0x7f、体写全量 ⇒ 后续颜色/属性字段全部错位）。
        // 按 UTF-8 边界截断（绝不截半个码点——线协议是字节流，错位比截断更糟）。
        let max = marker::SYM_LEN_MASK as usize;
        if symbol.len() > max {
            symbol.truncate(symbol_prefix(&symbol, max).len());
        }
    }

    let mut attr_bits = 0u16;
    if c.flags.contains(AlacFlags::BOLD) {
        attr_bits |= attr::BOLD;
    }
    if c.flags.contains(AlacFlags::ITALIC) {
        attr_bits |= attr::ITALIC;
    }
    if c.flags.contains(AlacFlags::DIM) {
        attr_bits |= attr::FAINT;
    }
    if c.flags.contains(AlacFlags::INVERSE) {
        attr_bits |= attr::INVERSE;
    }
    if c.flags.contains(AlacFlags::HIDDEN) {
        attr_bits |= attr::INVISIBLE;
    }
    if c.flags.contains(AlacFlags::STRIKEOUT) {
        attr_bits |= attr::STRIKETHROUGH;
    }
    // 下划线样式：1..5 = single/double/curly/dotted/dashed（ghostty SGR 下划线值同序）。
    let underline: u16 = if c.flags.contains(AlacFlags::UNDERLINE) {
        1
    } else if c.flags.contains(AlacFlags::DOUBLE_UNDERLINE) {
        2
    } else if c.flags.contains(AlacFlags::UNDERCURL) {
        3
    } else if c.flags.contains(AlacFlags::DOTTED_UNDERLINE) {
        4
    } else if c.flags.contains(AlacFlags::DASHED_UNDERLINE) {
        5
    } else {
        0
    };
    attr_bits |= underline << attr::UNDERLINE_SHIFT;

    Cell {
        symbol,
        width,
        skip,
        fg: color_of(&c.fg, false),
        bg: color_of(&c.bg, true),
        attr: attr_bits,
    }
}

/// alacritty 颜色 → wire 颜色。Named(Foreground/Background) 归 None（终端默认色）；
/// Named 调色板名/Indexed(n) → Palette；Spec → Rgb。
fn color_of(c: &AlacColor, _background: bool) -> Color {
    match c {
        AlacColor::Named(NamedColor::Foreground | NamedColor::Background) => Color::None,
        AlacColor::Named(named) => Color::Palette(*named as u8),
        AlacColor::Indexed(idx) => Color::Palette(*idx),
        AlacColor::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

/// 最小 Dimensions（alacritty Term 构造/resize 用）。
struct SimpleDims {
    cols: usize,
    rows: usize,
}

impl alacritty_terminal::grid::Dimensions for SimpleDims {
    fn columns(&self) -> usize {
        self.cols
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn total_lines(&self) -> usize {
        self.rows
    }
}


/// 双面分发器：vte Handler 的全量委托 + 拦截面。
///
/// 为什么必须有它：libghostty-vt 在流中同步应答查询/维护若干自管位，而 alacritty 的
/// `Term` 对同一批序列要么自答（DA/DSR/DECRQM——**答案与 ghostty 不同**，如 DA1 是
/// `?6c` vs ghostty `?62;22c`）、要么不落状态（modifyOtherKeys）。分发器在委托前拦下
/// 这些序列，按 ghostty 语义处置（查询应答通道 6c 接线；此处先落两个 ghostty 兼容位）。
struct TermProbe<'a, T> {
    term: &'a mut Term<T>,
    modify_other_keys: &'a mut bool,
    mouse_flags: &'a mut u8,
    force_full: &'a mut bool,
    dec_modes: &'a mut responder::DecModes,
    colors: &'a mut responder::DynamicColors,
    palette_mirror: &'a mut [Option<[u8; 3]>; 256],
    mouse_tracking: &'a mut MouseTracking,
    mouse_format: &'a mut MouseFormat,
    scroll_top: &'a mut i32,
    scroll_bottom: &'a mut i32,
    /// 47/1047 进入备用屏前捕获的主屏 DECSC 槽（Q-L L2；详见 [`SessionVt::alt47_saved_decsc`]）。
    alt47_saved_decsc: &'a mut Option<AlacGridCursor<AlacCell>>,
    /// 本次 write 的应答分片（流中收集、批末由 [`SessionVt::write_collecting`] 投递）。
    responses: &'a mut Vec<Vec<u8>>,
    history: &'a mut HistoryIdentity,
    color_overrides: &'a mut [Option<[u8; 3]>; 259],
    theme_colors: &'a [Option<[u8; 3]>; 2],
}

impl<T: EventListener> TermProbe<'_, T> {
    fn scroll_origin(&self) -> Option<(usize, usize)> {
        if self.term.mode().contains(TermMode::ALT_SCREEN) || *self.scroll_top != 0 {
            return None;
        }
        Some((self.term.total_lines() - self.term.screen_lines(),
            std::ptr::from_ref(&self.term.grid()[Line(0)][Column(0)]) as usize))
    }

    fn finish_scroll(&mut self, before: Option<(usize, usize)>, lines: usize) {
        if let Some((history, _)) = before {
            let after = self.term.total_lines() - self.term.screen_lines();
            self.history.scroll(history, after, lines);
        }
    }

    fn finish_implicit_scroll(&mut self, before: Option<(usize, usize)>, forced: bool) {
        if let Some((_, top)) = before {
            let after = std::ptr::from_ref(&self.term.grid()[Line(0)][Column(0)]) as usize;
            if after != top || forced { self.finish_scroll(before, 1); }
        }
    }
    /// Q-L L2（代码门 高1）：还原捕获的主屏 DECSC 槽——**先按当前尺寸钳制**。捕获是跨
    /// resize 的克隆（alacritty 的 `Grid::resize` 只钳制 grid 内的 `cursor`/`saved_cursor`），
    /// 缩小后把未钳制的点写回会让后续 `ESC 8`（`restore_cursor_position` → `damage_cursor`）
    /// 越界 panic；ghostty `restoreCursor` 同为钳制口径（`Terminal.zig:2045-2048`）。
    fn restore_alt47_saved_decsc(&mut self) {
        let Some(mut saved) = self.alt47_saved_decsc.take() else { return };
        let max_line = self.term.screen_lines().saturating_sub(1) as i32;
        let max_col = self.term.columns().saturating_sub(1);
        saved.point.line = Line(saved.point.line.0.min(max_line));
        saved.point.column = Column(saved.point.column.0.min(max_col));
        self.term.grid_mut().saved_cursor = saved;
    }
}

impl<T: EventListener> alacritty_terminal::vte::ansi::Handler for TermProbe<'_, T> {
    #[inline]
    fn set_title(&mut self, _p0: Option<String>) { self.term.set_title(_p0) }
    /// DECSCUSR：镜像 ghostty（`setCursorStyle` 写 `modes.cursor_blinking`——
    /// 评审整改 r1-低⑥：模式 12 是 DECRQSS 应答的唯一真源，两来源 OR 在交错形态下答错；
    /// `CSI 0 q`（None）= 默认不闪）。委托 alacritty 之外同步自管表。
    fn set_cursor_style(&mut self, _p0: Option<alac_ansi::CursorStyle>) {
        self.dec_modes.set(12, _p0.is_some_and(|st| st.blinking));
        self.term.set_cursor_style(_p0)
    }
    #[inline]
    fn set_cursor_shape(&mut self, _shape: AlacCursorShape) { self.term.set_cursor_shape(_shape) }
    #[inline]
    fn input(&mut self, character: char) {
        let before = self.scroll_origin();
        let forced = character.is_ascii() && !character.is_control()
            && self.term.grid().cursor.input_needs_wrap
            && self.term.mode().contains(TermMode::LINE_WRAP)
            && self.term.grid().cursor.point.line.0 == *self.scroll_bottom;
        self.term.input(character);
        if (self.term.columns() == 1 || *self.scroll_bottom == 0) && !character.is_ascii() {
            self.history.invalidate();
        } else {
            self.finish_implicit_scroll(before, forced);
        }
    }
    #[inline]
    fn goto(&mut self, _line: i32, _col: usize) { self.term.goto(_line, _col) }
    #[inline]
    fn goto_line(&mut self, _line: i32) { self.term.goto_line(_line) }
    #[inline]
    fn goto_col(&mut self, _col: usize) { self.term.goto_col(_col) }
    #[inline]
    fn insert_blank(&mut self, _p0: usize) { self.term.insert_blank(_p0) }
    #[inline]
    fn move_up(&mut self, _p0: usize) { self.term.move_up(_p0) }
    #[inline]
    fn move_down(&mut self, _p0: usize) { self.term.move_down(_p0) }
    /// 应答器（6c）：DA 族按 ghostty 应答（alacritty 自答 `\x1b[?6c` ≠ ghostty `?62;22c`，
    /// 拦截不委托；其应答走 PtyWrite 事件，VoidListener 丢弃——本层直接产字节进 responses）。
    fn identify_terminal(&mut self, _intermediate: Option<char>) {
        let r = responder::device_attributes(_intermediate);
        if !r.is_empty() {
            self.responses.push(r);
        }
    }
    /// 应答器（6c）：DSR 族。CPR 按 DECOM 折算（ghostty：origin 态报滚动区相对坐标）。
    fn device_status(&mut self, _p0: usize) {
        let point = self.term.grid().cursor.point;
        let origin = self.term.mode().contains(TermMode::ORIGIN);
        let top = *self.scroll_top;
        let r = responder::device_status(_p0, (point.line.0, point.column.0), origin, top);
        if !r.is_empty() {
            self.responses.push(r);
        }
    }
    #[inline]
    fn move_forward(&mut self, _col: usize) { self.term.move_forward(_col) }
    #[inline]
    fn move_backward(&mut self, _col: usize) { self.term.move_backward(_col) }
    #[inline]
    fn move_down_and_cr(&mut self, _row: usize) { self.term.move_down_and_cr(_row) }
    #[inline]
    fn move_up_and_cr(&mut self, _row: usize) { self.term.move_up_and_cr(_row) }
    #[inline]
    fn put_tab(&mut self, _count: u16) { self.term.put_tab(_count) }
    #[inline]
    fn backspace(&mut self) { self.term.backspace() }
    #[inline]
    fn carriage_return(&mut self) { self.term.carriage_return() }
    #[inline]
    fn linefeed(&mut self) {
        let before = self.scroll_origin();
        let forced = self.term.grid().cursor.point.line.0 == *self.scroll_bottom;
        self.term.linefeed();
        self.finish_implicit_scroll(before, forced);
    }
    #[inline]
    fn bell(&mut self) { self.term.bell() }
    #[inline]
    fn substitute(&mut self) { self.term.substitute() }
    #[inline]
    fn newline(&mut self) {
        let before = self.scroll_origin();
        let forced = self.term.grid().cursor.point.line.0 == *self.scroll_bottom;
        self.term.newline();
        self.finish_implicit_scroll(before, forced);
    }
    #[inline]
    fn set_horizontal_tabstop(&mut self) { self.term.set_horizontal_tabstop() }
    #[inline]
    fn scroll_up(&mut self, lines: usize) {
        let before = self.scroll_origin();
        let count = lines.min((*self.scroll_bottom - *self.scroll_top + 1).max(0) as usize);
        self.term.scroll_up(lines);
        self.finish_scroll(before, count);
    }
    #[inline]
    fn scroll_down(&mut self, _p0: usize) { self.term.scroll_down(_p0) }
    #[inline]
    fn insert_blank_lines(&mut self, _p0: usize) { self.term.insert_blank_lines(_p0) }
    #[inline]
    fn delete_lines(&mut self, lines: usize) {
        let before = if self.term.grid().cursor.point.line == Line(0) { self.scroll_origin() } else { None };
        let count = lines.min((*self.scroll_bottom - *self.scroll_top + 1).max(0) as usize);
        self.term.delete_lines(lines);
        self.finish_scroll(before, count);
    }
    #[inline]
    fn erase_chars(&mut self, _p0: usize) { self.term.erase_chars(_p0) }
    #[inline]
    fn delete_chars(&mut self, _p0: usize) { self.term.delete_chars(_p0) }
    #[inline]
    fn move_backward_tabs(&mut self, _count: u16) { self.term.move_backward_tabs(_count) }
    #[inline]
    fn move_forward_tabs(&mut self, _count: u16) { self.term.move_forward_tabs(_count) }
    #[inline]
    fn save_cursor_position(&mut self) { self.term.save_cursor_position() }
    #[inline]
    fn restore_cursor_position(&mut self) { self.term.restore_cursor_position() }
    #[inline]
    fn clear_line(&mut self, _mode: alac_ansi::LineClearMode) { self.term.clear_line(_mode) }
    #[inline]
    fn clear_tabs(&mut self, _mode: alac_ansi::TabulationClearMode) { self.term.clear_tabs(_mode) }
    #[inline]
    fn set_tabs(&mut self, _interval: u16) { self.term.set_tabs(_interval) }
    /// RIS 全复位：自管位（mouse_flags/modifyOtherKeys，D-17/§二）随 ghostty 语义归零，
    /// DECRQM 模式表、调色板镜像与滚动区记账同样复位；theme（客户端上报）保留。
    /// 其余委托 alacritty。
    fn reset_state(&mut self) {
        *self.mouse_flags = 0;
        *self.modify_other_keys = false;
        *self.mouse_tracking = MouseTracking::None;
        *self.mouse_format = MouseFormat::Default;
        *self.dec_modes = responder::DecModes::default();
        *self.palette_mirror = [None; 256];
        *self.scroll_top = 0;
        *self.scroll_bottom = self.term.screen_lines() as i32 - 1;
        // RIS 全复位（含 alacritty 的 `grid.reset()` 清 DECSC 槽）⇒ 47/1047 的捕获作废
        *self.alt47_saved_decsc = None;
        self.history.invalidate();
        *self.color_overrides = [None; 259];
        self.colors.fg = self.theme_colors[0];
        self.colors.bg = self.theme_colors[1];
        self.colors.cursor = None;
        self.term.reset_state();
    }
    #[inline]
    fn reverse_index(&mut self) { self.term.reverse_index() }
    #[inline]
    fn terminal_attribute(&mut self, _attr: alac_ansi::Attr) { self.term.terminal_attribute(_attr) }
    #[inline]
    fn set_mode(&mut self, _mode: alac_ansi::Mode) { self.term.set_mode(_mode) }
    #[inline]
    fn unset_mode(&mut self, _mode: alac_ansi::Mode) { self.term.unset_mode(_mode) }
    #[inline]
    fn report_mode(&mut self, _mode: alac_ansi::Mode) { self.term.report_mode(_mode) }
    /// ghostty 兼容位（D-17 + B5）：wire 位独立记账（模式 1000/1002/1003 各自置/复位）；
    /// **编码面单值**（mouse_tracking/mouse_format 只记最后一次 set/reset——ghostty
    /// `flags.mouse_event/format` 语义，门一评审 B5）；DECRQM 面 = dec_modes 全表记账。
    /// X10（9）/URXVT（1015）/1016/47/1047 走 `PrivateMode::Unknown`（vte 表外，D-18）。
    fn set_private_mode(&mut self, mode: alac_ansi::PrivateMode) {
        use alac_ansi::{NamedPrivateMode, PrivateMode};
        if matches!(mode, PrivateMode::Named(NamedPrivateMode::ColumnMode)) { self.history.invalidate(); }
        if let PrivateMode::Named(m) = mode {
            match m {
                NamedPrivateMode::ReportMouseClicks => {
                    *self.mouse_flags |= 1;
                    *self.mouse_tracking = MouseTracking::Clicks;
                    self.dec_modes.set(1000, true);
                    return;
                }
                NamedPrivateMode::ReportCellMouseMotion => {
                    *self.mouse_flags |= 2;
                    *self.mouse_tracking = MouseTracking::CellMotion;
                    self.dec_modes.set(1002, true);
                    return;
                }
                NamedPrivateMode::ReportAllMouseMotion => {
                    *self.mouse_flags |= 4;
                    *self.mouse_tracking = MouseTracking::AllMotion;
                    self.dec_modes.set(1003, true);
                    return;
                }
                NamedPrivateMode::Utf8Mouse => {
                    *self.mouse_format = MouseFormat::Utf8;
                }
                NamedPrivateMode::SgrMouse => {
                    *self.mouse_format = MouseFormat::Sgr;
                }
                _ => {}
            }
            self.dec_modes.set(m as u16, true);
        } else if let PrivateMode::Unknown(n) = mode {
            match n {
                9 => *self.mouse_tracking = MouseTracking::X10,
                1015 => *self.mouse_format = MouseFormat::Urxvt,
                // Q-L L2：备用屏内容面（B6 登记残余收口）。ghostty 语义真源
                // `Terminal.zig:4800-4869`：47/1047 = **真切屏**、不清屏、进出双向拷光标
                // （1047 另有「退出时在 alt 上 eraseDisplay(complete)」——见 unset 分支）。
                // vte 0.15 只把 1049 收进 `NamedPrivateMode`，47/1047 落 `PrivateMode::Unknown`
                // 被 alacritty 忽略（`term/mod.rs:1936-1940`）⇒ 切屏由本分支驱动公开
                // `Term::swap_alt()`（`term/mod.rs:714`）。
                47 | 1047 if !self.term.mode().contains(TermMode::ALT_SCREEN) => {
                    // alacritty 进入时会用当前光标覆盖主屏 `grid.saved_cursor`（DECSC 槽，
                    // `term/mod.rs:723` 的 1049 痕迹）；ghostty 的 47/1047 从不 saveCursor
                    // ⇒ 进入前捕获、退出后还原（见 unset 分支）。
                    *self.alt47_saved_decsc = Some(self.term.grid().saved_cursor.clone());
                    self.term.swap_alt(); // 公开 API：alt 光标 ← 主屏光标（ghostty 同向）
                }
                _ => {}
            }
            self.dec_modes.set(n, true);
        }
        self.term.set_private_mode(mode);
    }

    /// ghostty 兼容位（D-15，门一评审 B4 补全）：未配对 `CSI ? 1049 l`（不在备用屏时收到
    /// 1049 退出）ghostty 按 DECRC 的「从未保存 ⇒ 恢复初始态」处理——复位 SGR 样式、清
    /// DECOM、光标归 (0,0)（golden session-styles 夹具的光标形态钉住）。alacritty 对此
    /// no-op；真实 TUI 的 1049h/l 成对，两者无差——本分支只钉未配对形态。
    /// charset G0/G1 与 protected аттр 的复位无公开 API，残余差异登记（门一评审 B4）。
    fn unset_private_mode(&mut self, mode: alac_ansi::PrivateMode) {
        use alac_ansi::{Attr, NamedPrivateMode, PrivateMode};
        if matches!(mode, PrivateMode::Named(NamedPrivateMode::ColumnMode)) { self.history.invalidate(); }
        if let PrivateMode::Named(m) = mode {
            match m {
                NamedPrivateMode::ReportMouseClicks => {
                    *self.mouse_flags &= !1;
                    // B5 单值 reset = 无条件归零（评审整改 r1-中③：ghostty 对 9/1000/1002/1003
                    // 的 reset 一律 `mouse_event = .none`——「当前值 == 该模式才清」在
                    // `?1000h ?1002h ?1000l` 形态下会把 normal 误判成仍在报）
                    *self.mouse_tracking = MouseTracking::None;
                    self.dec_modes.set(1000, false);
                    return;
                }
                NamedPrivateMode::ReportCellMouseMotion => {
                    *self.mouse_flags &= !2;
                    *self.mouse_tracking = MouseTracking::None;
                    self.dec_modes.set(1002, false);
                    return;
                }
                NamedPrivateMode::ReportAllMouseMotion => {
                    *self.mouse_flags &= !4;
                    *self.mouse_tracking = MouseTracking::None;
                    self.dec_modes.set(1003, false);
                    return;
                }
                NamedPrivateMode::Utf8Mouse => {
                    // 格式面同款：reset 一律回落 x10 三字节（ghostty `mouse_format = .x10`）
                    *self.mouse_format = MouseFormat::Default;
                }
                NamedPrivateMode::SgrMouse => {
                    *self.mouse_format = MouseFormat::Default;
                }
                NamedPrivateMode::SwapScreenAndSetRestoreCursor
                    if !self.term.mode().contains(TermMode::ALT_SCREEN) =>
                {
                    self.term.terminal_attribute(Attr::Reset);
                    self.term.unset_private_mode(PrivateMode::Named(NamedPrivateMode::Origin));
                    self.term.goto(0, 0);
                    // 落到末尾继续 unset 1049（no-op，但保持序列语义完整）
                }
                _ => {}
            }
            self.dec_modes.set(m as u16, false);
        } else if let PrivateMode::Unknown(n) = mode {
            match n {
                9 => *self.mouse_tracking = MouseTracking::None,
                1015 => *self.mouse_format = MouseFormat::Default,
                // Q-L L2：47/1047 退出（ghostty `Terminal.zig:4800-4869`）——切回主屏 +
                // 把 alt 的**整个光标**（含 SGR 样式；ghostty `cursorCopy` 除 hyperlink）
                // 拷回主屏（两个方向都拷，不能只拷 point）。1047 的「退出前在 alt 上
                // `eraseDisplay(complete)`」由 alacritty 下次进入时复位 alt 内容等价覆盖
                // （`swap_alt` 进入分支 `reset_region`；alt 无回滚历史）——该等价性依赖
                // 「进入即复位」这一登记差异（见 INTEROP-CRITERIA 已知口径注记）。
                47 | 1047 if self.term.mode().contains(TermMode::ALT_SCREEN) => {
                    let c = self.term.grid().cursor.clone();
                    self.term.swap_alt();
                    self.term.grid_mut().cursor = c;
                    self.restore_alt47_saved_decsc();
                }
                _ => {}
            }
            self.dec_modes.set(n, false);
        }
        self.term.unset_private_mode(mode);
        // Q-L L2（混合形态防陈旧）：1049 退出时若 47/1047 的捕获仍待还原（= 曾以 47h 进入、
        // 未走 47l 就经 1049 退出），把主屏 DECSC 槽还回「未被 47 污染」的值——ghostty 的
        // 47/1047 从不 saveCursor，1049 退出语义应以该槽为准（alacritty 的 1049 退出只换屏、
        // 不读槽，故此处显式补；正常 1049 会话捕获为 None ⇒ 零影响）。
        if let PrivateMode::Named(NamedPrivateMode::SwapScreenAndSetRestoreCursor) = mode {
            self.restore_alt47_saved_decsc();
        }
    }
    /// 应答器（6c）：DECRQM 按自管全模式表（alacritty 只认它有位的模式且自答格式不同）。
    fn report_private_mode(&mut self, _mode: alac_ansi::PrivateMode) {
        use alac_ansi::PrivateMode;
        let n = match _mode {
            PrivateMode::Named(m) => m as u16,
            PrivateMode::Unknown(n) => n,
        };
        let state = self.dec_modes.decrqm_state(n);
        self.responses.push(responder::decrqm(n, state));
    }
    fn set_scrolling_region(&mut self, _top: usize, _bottom: Option<usize>) {
        // 拦截记账（0-based 顶/底）：vte 传 1-based（`CSI 5;20r` → top=5，alacritty 内部
        // 减 1）；bottom None/0 = 全屏。CPR 的 DECOM 折算与 DECRQSS DECSTBM 应答用同基准。
        *self.scroll_top = _top as i32 - 1;
        *self.scroll_bottom = match _bottom {
            Some(b) => b as i32 - 1,
            None => self.term.screen_lines() as i32 - 1,
        };
        self.term.set_scrolling_region(_top, _bottom)
    }
    #[inline]
    fn set_keypad_application_mode(&mut self) { self.term.set_keypad_application_mode() }
    #[inline]
    fn unset_keypad_application_mode(&mut self) { self.term.unset_keypad_application_mode() }
    #[inline]
    fn set_active_charset(&mut self, _p0: alac_ansi::CharsetIndex) { self.term.set_active_charset(_p0) }
    #[inline]
    fn configure_charset(&mut self, _p0: alac_ansi::CharsetIndex, _p1: alac_ansi::StandardCharset) { self.term.configure_charset(_p0, _p1) }
    #[inline]
    /// 应答器（6c）：OSC 颜色查询（10/11/12 未设主题不答、12 回落 fg；OSC 4 = 镜像/基表；
    /// 终止符跟随查询）。委托版只会把应答发进 VoidListener ⇒ 拦截自行产字节。
    fn dynamic_color_sequence(&mut self, _p0: String, _p1: usize, _p2: &str) {
        let answer: Option<[u8; 3]> = if let Some(idx) = _p0.strip_prefix("4;") {
            // OSC 4：镜像值优先，未 set 回 ghostty 内置基表
            let idx: usize = idx.parse().unwrap_or(256);
            (idx < 256).then(|| {
                self.palette_mirror[idx]
                    .unwrap_or(responder::ghostty_palette()[idx])
            })
        } else {
            _p0.parse::<u16>().ok().and_then(|c| self.colors.answer(c))
        };
        if let Some(rgb) = answer {
            self.responses
                .push(format!("\x1b]{};{}{}", _p0, responder::color_report(rgb), _p2).into_bytes());
        }
    }
    /// OSC 颜色 set：委托（alacritty 自身色面）+ 记账（调色板镜像 / 动态色分量）。
    fn set_color(&mut self, _p0: usize, _p1: alac_ansi::Rgb) {
        let rgb = [_p1.r, _p1.g, _p1.b];
        if let Some(slot) = self.color_overrides.get_mut(_p0) {
            if *slot != Some(rgb) {
                *slot = Some(rgb);
                self.history.invalidate_material();
                *self.force_full = true;
            }
        }
        if let Some(i) = _p0.checked_sub(256) {
            // NamedColor::Foreground=256 / Background=257 / Cursor=258
            self.colors.set(10 + i as u16, rgb);
        } else if _p0 < 256 {
            self.palette_mirror[_p0] = Some(rgb);
        }
        self.term.set_color(_p0, _p1);
    }
    #[inline]
    /// OSC 104/110-119 颜色复位：委托 + 清镜像/分量（theme 由 SetDefaultColors 设定的
    /// 分量随 RIS 保留——客户端上报主题是会话属性，非终端态；OSC 104 复位只清程序 set 面）。
    fn reset_color(&mut self, _p0: usize) {
        if let Some(slot) = self.color_overrides.get_mut(_p0) {
            if slot.take().is_some() {
                self.history.invalidate_material();
                *self.force_full = true;
            }
        }
        if let Some(i) = _p0.checked_sub(256) {
            match 10 + i as u16 {
                10 => self.colors.fg = self.theme_colors[0],
                11 => self.colors.bg = self.theme_colors[1],
                12 => self.colors.cursor = None,
                _ => {}
            }
        } else if _p0 < 256 {
            self.palette_mirror[_p0] = None;
        }
        self.term.reset_color(_p0);
    }
    #[inline]
    fn clipboard_store(&mut self, _p0: u8, _p1: &[u8]) { self.term.clipboard_store(_p0, _p1) }
    #[inline]
    fn clipboard_load(&mut self, _p0: u8, _p1: &str) { self.term.clipboard_load(_p0, _p1) }
    #[inline]
    fn decaln(&mut self) { self.term.decaln() }
    #[inline]
    fn push_title(&mut self) { self.term.push_title() }
    #[inline]
    fn pop_title(&mut self) { self.term.pop_title() }
    #[inline]
    fn text_area_size_pixels(&mut self) { self.term.text_area_size_pixels() }
    #[inline]
    fn text_area_size_chars(&mut self) { self.term.text_area_size_chars() }
    #[inline]
    fn set_hyperlink(&mut self, _p0: Option<alac_ansi::Hyperlink>) { self.term.set_hyperlink(_p0) }
    // CursorIcon 在 vte 0.15 是私有类型：本方法不委托（Term 的默认实现即 no-op，
    // 鼠标光标形状由客户端自理——服务端无 UI 面）。
    /// 应答器（6c）：kitty 键盘查询 `\x1b[?{flags}u`（flags 从 TermMode 拼装；0 也显式）。
    fn report_keyboard_mode(&mut self) {
        self.responses.push(responder::kitty_query(kitty_flags_of(*self.term.mode())));
    }
    #[inline]
    fn push_keyboard_mode(&mut self, _mode: alac_ansi::KeyboardModes) { self.term.push_keyboard_mode(_mode) }
    #[inline]
    fn pop_keyboard_modes(&mut self, _to_pop: u16) { self.term.pop_keyboard_modes(_to_pop) }
    #[inline]
    fn set_keyboard_mode(&mut self, _mode: alac_ansi::KeyboardModes, _behavior: alac_ansi::KeyboardModesApplyBehavior) { self.term.set_keyboard_mode(_mode, _behavior) }
    #[inline]
    /// 应答器（6c）：XTQMODKEYS 不答（实测向量 mok_query_*；拦截丢弃 alacritty 的自答事件）。
    fn report_modify_other_keys(&mut self) {}
    #[inline]
    fn set_scp(&mut self, _char_path: alac_ansi::ScpCharPath, _update_mode: alac_ansi::ScpUpdateMode) { self.term.set_scp(_char_path, _update_mode) }

    /// ghostty 兼容位（D-16）：`CSI 2J`（ED2）在主屏上 alacritty 走 `clear_viewport`
    /// ——把当前视口推入回滚（xterm 形态）；ghostty 只清视口、不增回滚（golden
    /// session-styles 的回滚 total=32 即此语义）。Go 出口的回滚条/镜像语义跟 ghostty，
    /// 此处对齐：主屏 ED2 = 重置视口区（不进历史）。**置 force_full**（门一评审 B1）：
    /// `reset_region` 不碰 damage，若不置位则 update()=Partial 且脏集只有光标行 ⇒
    /// 服务端屏已清空而差分只送一行。
    fn clear_screen(&mut self, mode: alac_ansi::ClearMode) {
        use alac_ansi::ClearMode;
        if matches!(mode, ClearMode::Saved) { self.history.invalidate(); }
        if matches!(mode, ClearMode::All) && !self.term.mode().contains(TermMode::ALT_SCREEN) {
            self.term.grid_mut().reset_region(..);
            *self.force_full = true;
            return;
        }
        self.term.clear_screen(mode);
    }

    /// modifyOtherKeys 记账（alacritty 的 Term 不落状态）：mode 2（EnableAll）置位、
    /// 其余（Reset/EnableExceptWellDefined）清零——ghostty 只认「other_keys_numeric」。
    fn set_modify_other_keys(&mut self, mode: alac_ansi::ModifyOtherKeys) {
        *self.modify_other_keys = matches!(mode, alac_ansi::ModifyOtherKeys::EnableAll);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::testutil::{fnv_hex, golden_manifest, style_of, text_of};

    #[test]
    fn input_checkpoint_restores_encoding_without_touching_screen_or_cursor() {
        let mut source = SessionVt::new(80, 24, 10).unwrap();
        source.write(b"\x1b[?1h\x1b[?2004h\x1b[?1004h\x1b[?1003h\x1b[?1000h\x1b[?1006h\x1b[>15u\x1b[>4;2m");
        let checkpoint = source.input_mode_checkpoint();
        assert!(!checkpoint.windows(4).any(|bytes| bytes == b"?47h"));
        let mut target = SessionVt::new(80, 24, 10).unwrap();
        target.write(b"MAIN\x1b[?1049hKEEP-ALT\x1b[5;9H");
        let before = (target.rows(), target.cursor(), target.scrollbar(), target.size(), target.history_epoch());
        target.write(&checkpoint);
        assert_eq!(target.key_options(), source.key_options());
        assert_eq!(target.mouse_tracking, source.mouse_tracking);
        assert_eq!(target.mouse_format, source.mouse_format);
        assert!(target.modes().bracketed_paste && target.modes().focus_events);
        assert_eq!(target.modes().screen, Screen::Alternate);
        assert_eq!((target.rows(), target.cursor(), target.scrollbar(), target.size(), target.history_epoch()), before);
    }

    #[test]
    fn shell_history_reflows_without_resurrecting_exited_tui() {
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let long = "shell-output-".repeat(9);
        vt.write(format!("BEFORE\r\n{long}\r\n$ codex\r\n").as_bytes());
        vt.write(b"\x1b[?1049h\x1b[HOLD-TUI\r\nOLD-TUI-2");
        vt.resize(38, 34).unwrap(); // 改尺寸时主屏在后台，也必须正确重排。
        vt.write(b"\x1b[?1049l$ READY");
        for (cols, rows) in [(38, 34), (100, 20), (23, 12), (80, 24)] {
            vt.resize(cols, rows).unwrap();
            let text = vt.plain_text();
            let lines: Vec<_> = text.lines().filter(|line| !line.is_empty()).collect();
            assert_eq!(lines, ["BEFORE", &long, "$ codex", "$ READY"], "{cols}x{rows}");
            assert!(!text.contains("OLD-TUI"));
            assert!(vt.rows_at(vt.history_base(), vt.scrollbar().total as usize)
                .iter().all(|row| row.cells.len() <= cols as usize));
        }
    }

    #[test]
    fn history_identity_survives_capacity_and_real_exit_row_rewrite() {
        let mut vt = SessionVt::new(12, 2, 3).unwrap();
        for line in 0..12 { vt.write(format!("L{line}\r\n").as_bytes()); }
        let base = vt.history_base();
        let epoch = vt.history_epoch();
        let stable = vt.scrollbar().offset - 1;
        let before = vt.rows_at(stable, 1);
        vt.write(b"NEW\r\n");
        assert_eq!(vt.history_epoch(), epoch);
        assert_eq!(vt.history_base(), base + 1);
        assert_eq!(vt.rows_at(stable, 1), before);
        assert!(vt.rows_at(base, 1).is_empty());

        let mut vt = SessionVt::new(2, 3, 10).unwrap();
        vt.write(b"A\r\nB\r\nC");
        vt.write(b"\x1b[1;1HX\x1b[3;1H\n");
        assert_eq!(vt.rows_at(0, 1)[0].cells[0].symbol, "X");
        assert_eq!(vt.scrollbar().offset, 1);
    }

    #[test]
    fn history_epoch_invalidates_reflow_and_separates_alternate_screen() {
        let mut vt = SessionVt::new(6, 3, 10).unwrap();
        vt.write(b"abcdefghi\r\njkl\r\nmno");
        let epoch = vt.history_epoch();
        vt.write(b"\x1b[?1049h");
        assert_ne!(vt.history_epoch(), epoch);
        assert_eq!(vt.history_base(), 0);
        vt.write(b"\x1b[?1049l");
        assert_eq!(vt.history_epoch(), epoch);
        vt.resize(4, 3).unwrap();
        vt.resize(6, 3).unwrap();
        assert_ne!(vt.history_epoch(), epoch);
        let resized = vt.history_epoch();
        vt.write(b"\x1b[3J");
        assert_ne!(vt.history_epoch(), resized);
    }

    #[test]
    fn synchronized_update_timeout_applies_pending_output_without_new_pty_bytes() {
        let mut vt = SessionVt::new(20, 2, 3).unwrap();
        vt.write(b"OLD\r\x1b[?2026hNEW");
        assert_eq!(vt.rows()[0].cells[0].symbol, "O");
        std::thread::sleep(std::time::Duration::from_millis(180));
        assert!(vt.flush_sync_timeout(&mut |_| {}));
        assert_eq!(vt.rows()[0].cells[0].symbol, "N");
        assert!(vt.sync_deadline().is_none());
    }

    #[test]
    fn single_row_without_history_tracks_scroll_even_when_storage_does_not_rotate() {
        let mut vt = SessionVt::new(2, 1, 0).unwrap();
        vt.term.grid_mut().update_history(0);
        vt.write(b"abc");
        assert_eq!(vt.history_base(), 1);
        vt.write(b"\r\n");
        assert_eq!(vt.history_base(), 2);
        assert_eq!(vt.scrollbar().offset, 2);
    }

    #[test]
    fn program_default_color_override_survives_host_theme_until_reset() {
        let mut vt = SessionVt::new(4, 2, 0).unwrap();
        vt.set_default_colors([1, 2, 3], [4, 5, 6]);
        vt.write(b"\x1b]10;rgb:12/34/56\x07X");
        vt.set_default_colors([7, 8, 9], [10, 11, 12]);
        let mut answer = Vec::new();
        vt.write_collecting(b"\x1b]10;?\x07", &mut |bytes| answer.extend_from_slice(bytes));
        assert_eq!(vt.rows()[0].cells[0].fg, Color::Rgb(0x12, 0x34, 0x56));
        assert!(String::from_utf8(answer).unwrap().contains("1212/3434/5656"));
        vt.write(b"\x1b]110\x07");
        let mut answer = Vec::new();
        vt.write_collecting(b"\x1b]10;?\x07", &mut |bytes| answer.extend_from_slice(bytes));
        assert!(String::from_utf8(answer).unwrap().contains("0707/0808/0909"));
    }

    #[test]
    fn cell_width_wrap_and_osc_palette_are_expressed_in_surface_cells() {
        let mut vt = SessionVt::new(4, 3, 10).unwrap();
        vt.write("中abc".as_bytes());
        let rows = vt.rows();
        assert_eq!((rows[0].cells[0].width, rows[0].cells[1].width), (2, 0));
        assert!(rows[0].wraps);
        vt.write(b"\x1b[31mR\x1b]4;1;rgb:12/34/56\x07");
        assert!(vt.rows().iter().flat_map(|row| &row.cells).any(|cell| cell.fg == Color::Rgb(0x12, 0x34, 0x56)));
        vt.write(b"\x1b]104;1\x07");
        assert!(vt.rows().iter().flat_map(|row| &row.cells).any(|cell| cell.fg == Color::Palette(1)));
    }

    #[test]
    fn history_palette_material_epoch_changes_preserve_absolute_row_identity() {
        let mut vt = SessionVt::new(4, 2, 2).unwrap();
        vt.write(b"\x1b[31mA\r\nB\r\nC\r\nD\r\nE\r\nF");
        let base = vt.history_base();
        let scroll = vt.scrollbar();
        assert!(base > 0);
        let original = vt.rows_at(base, 1);
        assert_eq!(original[0].cells[0].fg, Color::Palette(1));
        let epoch = vt.history_epoch();
        vt.write(b"\x1b]4;1;rgb:12/34/56\x07");
        let primary_epoch = vt.history_epoch();
        assert_ne!(primary_epoch, epoch);
        assert_eq!(vt.history_base(), base);
        assert_eq!(vt.scrollbar(), scroll);
        let recolored = vt.rows_at(base, 1);
        assert_eq!(recolored[0].cells[0].symbol, original[0].cells[0].symbol);
        assert_eq!(recolored[0].cells[0].fg, Color::Rgb(0x12, 0x34, 0x56));
        vt.write(b"\x1b]4;1;rgb:12/34/56\x07");
        assert_eq!(vt.history_epoch(), primary_epoch, "重复同值不使缓存换代");
        vt.write(b"\x1b[?1049h");
        let alternate_epoch = vt.history_epoch();
        vt.write(b"\x1b]4;1;rgb:65/43/21\x07");
        assert_ne!(vt.history_epoch(), alternate_epoch);
        vt.write(b"\x1b[?1049l");
        assert_ne!(vt.history_epoch(), primary_epoch, "备用屏改共享调色板也令主屏历史失效");
        assert_eq!(vt.history_base(), base);
        assert_eq!(vt.rows_at(base, 1)[0].cells[0].fg, Color::Rgb(0x65, 0x43, 0x21));
        let changed_epoch = vt.history_epoch();
        vt.write(b"\x1b]104;1\x07");
        let reset_epoch = vt.history_epoch();
        assert_ne!(reset_epoch, changed_epoch);
        assert_eq!(vt.history_base(), base);
        assert_eq!(vt.rows_at(base, 1)[0].cells[0].fg, Color::Palette(1));
        vt.write(b"\x1b]104;1\x07");
        assert_eq!(vt.history_epoch(), reset_epoch);
    }

    #[test]
    fn history_default_color_reset_changes_material_epoch_but_restores_theme_query() {
        let mut vt = SessionVt::new(4, 2, 2).unwrap();
        vt.set_default_colors([1, 2, 3], [4, 5, 6]);
        vt.write(b"A\r\nB\r\nC\r\nD\r\nE\r\nF");
        let base = vt.history_base();
        let epoch = vt.history_epoch();
        vt.write(b"\x1b]10;rgb:12/34/56\x07");
        let override_epoch = vt.history_epoch();
        assert_ne!(override_epoch, epoch);
        assert_eq!(vt.history_base(), base);
        assert_eq!(vt.rows_at(base, 1)[0].cells[0].fg, Color::Rgb(0x12, 0x34, 0x56));
        vt.write(b"\x1b]10;rgb:12/34/56\x07");
        assert_eq!(vt.history_epoch(), override_epoch);
        vt.write(b"\x1b]110\x07");
        let reset_epoch = vt.history_epoch();
        assert_ne!(reset_epoch, override_epoch);
        assert_eq!(vt.history_base(), base);
        assert_eq!(vt.rows_at(base, 1)[0].cells[0].fg, Color::None);
        let mut answer = Vec::new();
        vt.write_collecting(b"\x1b]10;?\x07", &mut |bytes| answer.extend_from_slice(bytes));
        assert!(String::from_utf8(answer).unwrap().contains("0101/0202/0303"));
        vt.write(b"\x1b]110\x07");
        assert_eq!(vt.history_epoch(), reset_epoch);
        vt.write(b"\x1b]11;rgb:65/43/21\x07");
        assert_ne!(vt.history_epoch(), reset_epoch);
        assert_eq!(vt.rows_at(base, 1)[0].cells[0].bg, Color::Rgb(0x65, 0x43, 0x21));
        vt.write(b"\x1b]111\x07");
        let background_reset_epoch = vt.history_epoch();
        assert_eq!(vt.history_base(), base);
        assert_eq!(vt.rows_at(base, 1)[0].cells[0].bg, Color::None);
        let mut answer = Vec::new();
        vt.write_collecting(b"\x1b]11;?\x07", &mut |bytes| answer.extend_from_slice(bytes));
        assert!(String::from_utf8(answer).unwrap().contains("0404/0505/0606"));
        vt.write(b"\x1b]111\x07");
        assert_eq!(vt.history_epoch(), background_reset_epoch);
    }

    fn fixture(p: &str) -> Vec<u8> {
        let base = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
        std::fs::read(format!("{base}/{p}")).unwrap_or_else(|e| panic!("夹具 {p}: {e}"))
    }

    /// 6b 自检①：三个会话夹具喂底座——damage 有值、screen_text 非空且含语义锚点。
    #[test]
    fn vt_fixture_damage_and_text() {
        for (name, anchor) in [
            ("session-cjk.bin", "文件"),
            ("session-git-log.bin", "* a991c02"),
            ("session-hexdump.bin", "|"),
        ] {
            let data = fixture(&format!("term-vt/{name}"));
            let mut vt = SessionVt::new(100, 32, 5000).unwrap();
            vt.write(&data);
            let d = vt.update();
            assert!(d != Dirty::None, "{name}: damage 为空");
            let text = vt.screen_text();
            assert!(!text.is_empty(), "{name}: 屏幕文本为空");
            assert!(text.contains(anchor), "{name}: 文本缺锚点 {anchor}（截取：{}）", text[..text.len().min(200)].escape_default());
        }
    }

    #[test]
    fn current_width_identity_includes_styled_spaces_and_combining_clusters() {
        let mut vt = SessionVt::new(8, 3, 10).unwrap();
        vt.write("\u{1b}[31;44m \u{1b}[0m\u{301}中".as_bytes());
        let rows = vt.rows();
        assert_eq!(rows[0].cells[0].width, 1);
        assert!(!rows[0].cells[0].skip);
        assert!(rows[0].cells[0].symbol.contains('\u{301}'));
        assert_ne!(rows[0].cells[0].bg, Color::None);
        assert_eq!((rows[0].cells[1].width, rows[0].cells[2].width), (2, 0));
        for cell in rows.iter().flat_map(|row| &row.cells) {
            assert_eq!(cell.skip, cell.width == 0);
            assert!(cell.width <= 2);
        }
        let mut leading = SessionVt::new(4, 1, 10).unwrap();
        leading.write("\u{301}".as_bytes());
        assert_eq!(leading.rows()[0].cells[0].width, 1);
        assert!(leading.rows()[0].cells[0].symbol.contains('\u{301}'));
    }

    /// 当前 ANSI 会话的文本、真实列宽与样式摘要对拍 surface-current/manifest.tsv。
    #[test]
    fn vt_current_fixture_digest() {
        let manifest = golden_manifest();
        assert!(manifest.len() >= 8, "golden manifest 行数 {}", manifest.len());
        let cases = [
            "session-cjk",
            "session-git-log",
            "session-hexdump",
            // 样式专项：内联序列（Go goldenStylesSession 同款）
            "session-styles",
        ];
        for key in cases {
            let row = manifest
                .iter()
                .find(|r| r[0] == key)
                .unwrap_or_else(|| panic!("manifest 缺 {key}"));
            let data = if key == "session-styles" {
                "\u{1b}[2J\u{1b}[H\u{1b}[1;3;4;7mBOLD\u{1b}[0m\u{1b}[2;9mDIM-STRIKE\u{1b}[0m\u{1b}[38;5;196mPAL256\u{1b}[0m \u{1b}[48;2;10;20;30mRGBBG\u{1b}[0m \u{1b}[31;44mRED-BLUE\u{1b}[0m \u{5bbd}\u{5b57}\r\n\u{1b}[?1000h\u{1b}[?1002h\u{1b}[?1006h\u{1b}[?2004h\u{1b}[?1049lSTYLES-OK".as_bytes().to_vec()
            } else {
                fixture(&format!("term-vt/{key}.bin"))
            };
            let mut vt = SessionVt::new(100, 32, 5000).unwrap();
            vt.write(&data);
            let rows = vt.rows();
            let text = fnv_hex(text_of(&rows).as_bytes());
            let style = fnv_hex(style_of(&rows, 100).as_bytes());
            assert_eq!(text, row[5], "{key}: 文本 digest 不一致（仿真等价/归一化漂移，见 V-1）");
            assert_eq!(style, row[15], "{key}: 样式向量 digest 不一致（V-1）");
        }
    }

    /// RIS 全复位清自管位（D-17 mouse_flags + modifyOtherKeys）——golden 模式位列之外
    /// 的行为钉子：`CSI ? 1000h` + `CSI > 4;2m` + RIS 后三位快照全归零。
    #[test]
    fn vt_ris_resets_self_managed_flags() {
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        vt.write(b"\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[>4;2m");
        let m = vt.modes();
        assert!(m.mouse_normal && m.mouse_button && m.mouse_sgr);
        vt.set_modify_other_keys(true); // 记账路径（6c 接线前的直接面）
        vt.write(b"\x1bc"); // RIS
        let m = vt.modes();
        assert!(!m.mouse_normal && !m.mouse_button && !m.mouse_sgr, "RIS 须清 mouse_flags");
        assert!(!m.modify_other_keys, "RIS 须清 modifyOtherKeys");
        assert!(!m.bracketed_paste && m.cursor_visible, "RIS 须复位常规模式");
    }

    /// 门一评审 B2：绝对行号拉取的正确性（原实现整体偏移 rows 行）。
    /// 10×3 视口写 6 行：回滚 3 行（绝对 0-2）+ 视口 3 行（绝对 3-5）。
    #[test]
    fn vt_rows_at_absolute_lines() {
        fn text_of(row: &Row) -> String {
            row.cells.iter().map(|c| c.symbol.as_str()).collect::<String>()
        }
        let mut vt = SessionVt::new(10, 3, 100).unwrap();
        vt.write(b"line0\r\nline1\r\nline2\r\nline3\r\nline4\r\nline5");
        let sb = vt.scrollbar();
        assert_eq!((sb.total, sb.len, sb.offset), (6, 3, 3), "6 行进 3 视口 ⇒ 回滚 3");
        // rows_at(0,3) = 最旧三行（回滚区）
        let rows = vt.rows_at(0, 3);
        assert_eq!(rows.len(), 3);
        assert!(text_of(&rows[0]).starts_with("line0"), "绝对行 0 = 最旧回滚行");
        assert!(text_of(&rows[2]).starts_with("line2"));
        // rows_at(3,3) = 视口三行
        let rows = vt.rows_at(3, 3);
        assert!(text_of(&rows[0]).starts_with("line3"), "绝对行 3 = 视口顶");
        assert!(text_of(&rows[2]).starts_with("line5"), "绝对行 5 = 视口底");
        // 跨界 + 越界截断
        let rows = vt.rows_at(4, 99);
        assert_eq!(rows.len(), 2, "越界截断到 total");
        let rows = vt.rows_at(99, 2);
        assert!(rows.is_empty(), "from ≥ total 返回空");
        // 镜像窗口：offset 之上最多 above 行
        let mirror = vt.mirror_rows(2);
        assert_eq!(mirror.len(), 2);
        assert!(text_of(&mirror[0]).starts_with("line1"), "镜像最旧在前");
    }

    /// 门一评审 B1：主屏 ED2 后本拍必须全视口脏（reset_region 不碰 damage 的补偿）。
    #[test]
    fn vt_ed2_forces_full_damage() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"full\r\nfull\r\nfull\r\nfull\r\nfull");
        let _ = vt.rows(); // 建立指纹基线并消费
        vt.clean();
        vt.write(b"\x1b[H\x1b[2J"); // 主屏 ED2
        assert_eq!(vt.update(), Dirty::Full, "ED2 后必须 Full（B1）");
        let rows = vt.dirty_rows();
        assert_eq!(rows.len(), 5, "Full = 全视口行");
        assert!(vt.screen_text().trim().is_empty(), "屏已清空");
        vt.clean();
        // clean 后 alacritty 侧仍恒 Partial（B3 机制），但差分集必须空
        let _ = vt.update();
        assert!(vt.dirty_rows().is_empty(), "clean 后差分空（update 的 Partial 由内容过滤兜住）");
    }

    /// 门一评审 B3：空闲拍差分为空（damage_cursor 误标光标行被指纹过滤）。
    #[test]
    fn vt_idle_dirty_rows_empty() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"hello world");
        let _ = vt.update();
        let first = vt.dirty_rows();
        assert!(!first.is_empty(), "首拍有真脏行");
        vt.clean();
        // 空闲：无新字节 ⇒ damage_cursor 仍标脏光标行，但内容未变 ⇒ 差分空
        assert_eq!(vt.update(), Dirty::Partial, "alacritty 侧恒 Partial（damage_cursor）");
        assert!(vt.dirty_rows().is_empty(), "内容未变的行必须被过滤（B3）");
        // 纯光标移动：行内容不变 ⇒ 差分仍空（光标走 DIFF 的 cursor 字段，6e 编码）
        vt.write(b"\x1b[2;3H");
        let _ = vt.update();
        assert!(vt.dirty_rows().is_empty(), "纯光标移动无行差分（B3）");
        // 真实输出恢复差分
        vt.write(b"X");
        let _ = vt.update();
        assert_eq!(vt.dirty_rows().len(), 1, "新输出 ⇒ 对应行脏");
    }

    /// 门一评审 B4：未配对 1049l 的完整复位（样式/origin/光标）。
    #[test]
    fn vt_unpaired_1049l_resets_state() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        // 反色 + origin + 定位到滚动区内 ⇒ 未配对 1049l 后全复位
        vt.write(b"\x1b[7m\x1b[2;4r\x1b[?6h\x1b[2;3H");
        let cur = vt.cursor();
        assert_eq!((cur.x, cur.y), (2, 2), "origin 态光标（滚动区顶 1 + 行 2 - 1）");
        vt.write(b"\x1b[?1049l");
        let cur = vt.cursor();
        assert_eq!((cur.x, cur.y), (0, 0), "未配对 1049l ⇒ 光标归 (0,0)");
        assert!(!vt.modes().origin, "DECOM 一并复位（B4）");
        let rows = vt.rows();
        assert_eq!(rows[0].cells[0].attr & attr::INVERSE, 0, "SGR 反相须复位（B4）");
    }

    /// 评审整改 r1-中③回归：B5 单值的 reset = 无条件覆盖（交错 set/unset 形态）。
    /// ghostty 实测：`?1000h ?1002h ?1000l` ⇒ mouse_event=none（press 不报）；
    /// `?1000h ?1006h ?1005l` ⇒ 格式回落 x10 三字节。
    #[test]
    fn vt_b5_reset_overwrites_unconditionally() {
        use crate::term::keyenc::{MouseAction, MouseButton, MouseEvent};
        let press = MouseEvent { action: MouseAction::Press, button: MouseButton::LEFT, mods: Default::default(), x: 5, y: 3 };
        let mut vt = SessionVt::new(100, 32, 100).unwrap();
        vt.write(b"\x1b[?1000h\x1b[?1002h\x1b[?1000l");
        assert!(vt.encode_mouse(&press).is_empty(), "reset 后单值归零（原实现误按 CellMotion 报）");
        vt.write(b"\x1b[?1002h");
        assert!(!vt.encode_mouse(&press).is_empty(), "再 set 恢复上报");
        let mut vt = SessionVt::new(100, 32, 100).unwrap();
        vt.write(b"\x1b[?1000h\x1b[?1006h\x1b[?1005l");
        assert_eq!(vt.encode_mouse(&press), b"\x1b[M\x20\x26\x24", "格式 reset 回落 x10 三字节（原实现仍 SGR）");
        // ?9（X10）的 reset 同款：set 后 reset ⇒ 不再报
        let mut vt = SessionVt::new(100, 32, 100).unwrap();
        vt.write(b"\x1b[?9h\x1b[?9l\x1b[?1000h");
        assert!(!vt.encode_mouse(&press).is_empty(), "9 的 reset 归零后 1000 生效");
    }

    /// 评审整改 r1-低⑤回归：DCS 参数段超 32B 的跨块 DECRQSS 仍应答（续接不限窗口）。
    #[test]
    fn vt_dcs_long_params_cross_chunk() {
        let params = "5".repeat(40);
        let query = format!("\x1bP{params}$qm\x1b\\");
        let qb = query.as_bytes();
        // 整块喂：有应答（基线）
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let mut got = Vec::new();
        vt.write_collecting(qb, &mut |p| got.extend_from_slice(p));
        assert_eq!(got, b"\x1bP1$r0m\x1b\\");
        // 跨块（参数段中间切开）：同样应答
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let mut got = Vec::new();
        let split = 20; // \x1bP + 18 个参数字符
        vt.write_collecting(&qb[..split], &mut |p| got.extend_from_slice(p));
        assert!(got.is_empty(), "半截查询不应答");
        vt.write_collecting(&qb[split..], &mut |p| got.extend_from_slice(p));
        assert_eq!(got, b"\x1bP1$r0m\x1b\\", ">32B 参数跨块续接不丢（r1-低⑤）");
    }

    /// 评审整改 r1-低⑥回归：DECSCUSR 应答的 blink 真源 = 模式 12（DECSCUSR 镜像写入）。
    #[test]
    fn vt_decscusr_blink_source_is_mode12() {
        // `?12h` 后发 steady 样式 ⇒ 模式被 DECSCUSR 覆写为不闪 ⇒ 答 2 q
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        vt.write(b"\x1b[?12h\x1b[2 q");
        let mut got = Vec::new();
        vt.write_collecting(b"\x1bP$q q\x1b\\", &mut |p| got.extend_from_slice(p));
        assert_eq!(got, b"\x1bP1$r2 q\x1b\\", "DECSCUSR 覆写模式 12（原 OR 实现答 1 q）");
        // 反向：blink 样式后 `?12l` ⇒ 不闪
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        vt.write(b"\x1b[1 q\x1b[?12l");
        let mut got = Vec::new();
        vt.write_collecting(b"\x1bP$q q\x1b\\", &mut |p| got.extend_from_slice(p));
        assert_eq!(got, b"\x1bP1$r2 q\x1b\\");
    }

    /// 门一评审 F2/F3 补充：旁路扫描器的跨块续接与流内应答顺序。
    #[test]
    fn vt_bypass_scanner_continuation_and_order() {
        // ① ?998n 跨三块拆分：应答 `\x1b[?999;1n` 且只应一次
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let mut got: Vec<u8> = Vec::new();
        for chunk in [&b"\x1b["[..], &b"?99"[..], &b"8n"[..]] {
            vt.write_collecting(chunk, &mut |p| got.extend_from_slice(p));
        }
        assert_eq!(got, b"\x1b[?999;1n");
        // ② DA1 在前 + 998n 在后：应答顺序 = 流内顺序（解析器应答先出）
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let mut got: Vec<u8> = Vec::new();
        vt.write_collecting(b"\x1b[c\x1b[?998n", &mut |p| got.extend_from_slice(p));
        assert_eq!(got, b"\x1b[?62;22c\x1b[?999;1n");
        // ③ DECRQSS 跨块（`\x1bP` 与 `$qm` 与 ST 各自一块）+ 应答反映查询时刻笔态
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        vt.write(b"\x1b[1;31;4m"); // BOLD + 红 fg + 单下划线
        let mut got: Vec<u8> = Vec::new();
        for chunk in [&b"\x1bP"[..], &b"$q"[..], &b"m"[..], &b"\x1b\\"[..]] {
            vt.write_collecting(chunk, &mut |p| got.extend_from_slice(p));
        }
        // "0;1;4;3;31m"（0 起头 + bold + 单下划线 4 + fg palette 1 → ";31"）
        assert_eq!(got, b"\x1bP1$r0;1;4;31m\x1b\\");
        // ④ 3+ 字节载荷不构成完整模式（ghostty 第 3 个 put 即丢弃、不应答）
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let mut got: Vec<u8> = Vec::new();
        vt.write_collecting(b"\x1bP$qzzz\x1b\\", &mut |p| got.extend_from_slice(p));
        assert!(got.is_empty());
        // ⑤ 未决尾巴在后续不成立时自然消解（不误触）
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let mut got: Vec<u8> = Vec::new();
        vt.write_collecting(b"\x1b[?9", &mut |p| got.extend_from_slice(p));
        vt.write_collecting(b"xyz", &mut |p| got.extend_from_slice(p));
        assert!(got.is_empty());
    }

    /// DECRQSS 的 DECSCUSR/DECSTBM 态（样式与滚动区折算）。
    #[test]
    fn vt_decrqss_decscusr_and_decstbm() {
        // 默认块形不闪 ⇒ "2 q"
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let mut got: Vec<u8> = Vec::new();
        vt.write_collecting(b"\x1bP$q q\x1b\\", &mut |p| got.extend_from_slice(p));
        assert_eq!(got, b"\x1bP1$r2 q\x1b\\");
        // DECSCUSR 3（闪下划线）⇒ "3 q"
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        vt.write(b"\x1b[3 q");
        let mut got: Vec<u8> = Vec::new();
        vt.write_collecting(b"\x1bP$q q\x1b\\", &mut |p| got.extend_from_slice(p));
        assert_eq!(got, b"\x1bP1$r3 q\x1b\\");
        // DECSTBM 5..20 ⇒ "5;20r"
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        vt.write(b"\x1b[5;20r");
        let mut got: Vec<u8> = Vec::new();
        vt.write_collecting(b"\x1bP$qr\x1b\\", &mut |p| got.extend_from_slice(p));
        assert_eq!(got, b"\x1bP1$r5;20r\x1b\\");
        // DECSLRM 恒 invalid（alacritty 无边距面）
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let mut got: Vec<u8> = Vec::new();
        vt.write_collecting(b"\x1bP$qs\x1b\\", &mut |p| got.extend_from_slice(p));
        assert_eq!(got, b"\x1bP0$r\x1b\\");
    }

    /// F1a：尺寸硬拒——超大/0 值在**发起分配之前**被拒（绝不让 alacritty 分配 96 GiB）。
    /// 本测试只用受控尺寸，不构造真实巨型分配。
    #[test]
    fn vt_size_gate_rejects_oversize_and_zero() {
        for (c, r) in [(0u16, 24u16), (80, 0), (0, 0), (1001, 24), (80, 501), (1000, 132), (u16::MAX, u16::MAX)] {
            let err = SessionVt::new(c, r, 100).err().unwrap_or_else(|| panic!("{c}x{r} 应被拒"));
            assert!(err.to_string().contains("尺寸非法"), "{c}x{r}: 错误文案：{err}");
        }
        // 边界合法值原样接受（上限内不夹取）
        let mut vt = SessionVt::new(1000, 131, 100).expect("上限值合法");
        assert_eq!(vt.size(), (1000, 131));
        // resize 同门：被拒后尺寸不变（不发起分配）
        assert!(vt.resize(u16::MAX, 8).is_err());
        assert!(vt.resize(0, 0).is_err());
        assert_eq!(vt.size(), (1000, 131), "被拒的 resize 不得改尺寸");
        assert!(vt.resize(999, 130).is_ok());
        assert_eq!(vt.size(), (999, 130));
    }

    /// Q-L L1：`VtError` 的 Display 文本与 thiserror 收敛前**逐字相同**——`service.rs`
    /// 把 `{e}` 拼进会话日志行（`term: 会话 {name} 无服务端 vt（{e}）…`），文本漂移 = 日志行漂移。
    #[test]
    fn vt_error_display_verbatim() {
        let e = VtError::BadSize { cols: 0, rows: 0 };
        assert_eq!(
            e.to_string(),
            "vt: 尺寸非法 0x0（须为 1..=1000×1..=500）",
            "Display 逐字（收敛前格式串）"
        );
        assert_eq!(VtError::BadSize { cols: 65535, rows: 65535 }.to_string(),
            "vt: 尺寸非法 65535x65535（须为 1..=1000×1..=500）");
        // 生产构造点同源：new/resize 拒时返回同变体同字段
        assert!(matches!(
            SessionVt::new(80, 0, 100),
            Err(VtError::BadSize { cols: 80, rows: 0 })
        ));
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        assert!(matches!(vt.resize(0, 24), Err(VtError::BadSize { cols: 0, rows: 24 })));
    }

    /// F2 回归（证据 B 转正）：1Hz 采样（screen_text）插在 update 与 dirty_rows 之间，
    /// 不得吞掉差分——修复前 `rows()` 无条件提交指纹 ⇒ 该行被静默剔除、永久不再下发。
    #[test]
    fn vt_screen_text_does_not_consume_fingerprint() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"hello");
        let _ = vt.update();
        let first = vt.dirty_rows();
        assert!(!first.is_empty(), "首拍有真脏行");
        vt.clean();
        vt.write(b"X");
        let _ = vt.update();
        // 采样面（1Hz）插在中间：修复前这里提交指纹
        let text = vt.screen_text();
        assert!(text.contains("helloX"), "采样文本：{text:?}");
        let rows = vt.dirty_rows();
        assert_eq!(rows.len(), 1, "采样不得吞掉差分（F2）");
        let got: String = rows[0].cells.iter().map(|c| c.symbol.as_str()).collect();
        assert!(got.contains('X'), "补发的行须含新字节：{got:?}");
    }

    /// F2②：快照路径提交全屏指纹后，单行改动只差分一行（不重复带已发过的行）。
    #[test]
    fn vt_snapshot_commit_then_diff_no_repeat() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"abc");
        let snap = vt.rows_and_commit();
        assert_eq!(snap.len(), 5, "快照 = 全视口行");
        vt.clean();
        vt.write(b"Z");
        let _ = vt.update();
        assert_eq!(vt.dirty_rows().len(), 1, "快照后增量只带改动行");
    }

    /// F9：force_full 短路 = 全视口行（单次 damage() 形态下的既有语义回归）。
    #[test]
    fn vt_force_full_dirty_rows_all() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"x");
        let _ = vt.dirty_rows();
        vt.clean();
        vt.force_full = true; // B1 拦截位（同 ED2 路径置位）
        let rows = vt.dirty_rows();
        assert_eq!(rows.len(), 5, "force_full ⇒ 全视口行");
        assert!(vt.force_full, "clean 前 force_full 仍置位");
        vt.clean();
        assert!(!vt.force_full);
    }

    /// F5①：200×U+0301 的病态字素簇按 UTF-8 边界截到 ≤127 B。
    #[test]
    fn vt_symbol_cluster_truncated_at_boundary() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        let mut seq = String::from("a");
        for _ in 0..200 {
            seq.push('\u{301}'); // 每个 2 B ⇒ 总长 401 B
        }
        vt.write(seq.as_bytes());
        let rows = vt.rows();
        let sym = &rows[0].cells[0].symbol;
        assert!(sym.starts_with('a'), "字素簇首字符保留：{sym:?}");
        assert!(sym.len() <= 127, "symbol 须 ≤127 B（实得 {}）", sym.len());
        assert!(sym.len() > 1, "不应整簇丢弃");
        assert!(sym.is_char_boundary(sym.len()), "截断须落在 UTF-8 边界");
        // 末字符是完整码点（U+0301 = CC 81 两字节）
        assert!(sym.ends_with('\u{301}'), "边界截断保留完整码点");
    }

    /// F8①：备用屏 plain_text 取活动屏（ghostty formatter 语义）；退出备用屏恢复主屏。
    #[test]
    fn vt_plain_text_alternate_screen() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"primary-text");
        assert!(vt.plain_text().contains("primary-text"));
        vt.write(b"\x1b[?1049h");
        vt.write(b"ALT-ANCHOR");
        let t = vt.plain_text();
        assert!(t.contains("ALT-ANCHOR"), "备用屏 plain_text 非空（修复前恒空串）：{t:?}");
        assert!(!t.contains("primary-text"), "备用屏只格式化活动屏：{t:?}");
        vt.write(b"\x1b[?1049l");
        let t = vt.plain_text();
        assert!(t.contains("primary-text"), "退出备用屏恢复主屏口径：{t:?}");
    }

    /// Q-L L2 ①（内容面）：`?47h` **真切屏**（修前落 `PrivateMode::Unknown` 被 alacritty
    /// 忽略 ⇒ 屏不切、内容留主屏）；写入落 alt、主屏内容原样保留（47 不清屏——
    /// ghostty `Terminal.zig:4800-4869`）；`?47l` 回主屏且主屏内容逐字还在。
    #[test]
    fn vt_alt47_switch_and_content() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"primary-line");
        vt.write(b"\x1b[?47h");
        assert_eq!(vt.modes().screen, Screen::Alternate, "47h 须真切屏（修前屏不切）");
        vt.write(b"alt-line");
        let t = vt.plain_text();
        assert!(t.contains("alt-line"), "47h 后写入落 alt：{t:?}");
        assert!(!t.contains("primary-line"), "备用屏只格式化活动屏：{t:?}");
        vt.write(b"\x1b[?47l");
        assert_eq!(vt.modes().screen, Screen::Primary, "47l 须切回主屏");
        let t = vt.plain_text();
        assert!(t.contains("primary-line"), "主屏内容原样保留（47 不清屏）：{t:?}");
        assert!(!t.contains("alt-line"), "退出后活动屏 = 主屏：{t:?}");
    }

    /// Q-L L2 ②（光标面）：进出**双向整光标拷贝**（含 SGR 样式；ghostty `cursorCopy`
    /// 除 hyperlink）——进入时主屏→alt，退出时 alt→主屏（不能只拷 point）。
    #[test]
    fn vt_alt47_cursor_copy_both_ways() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"abc\x1b[31m"); // 主屏落红笔（cursor template fg=Red）
        vt.write(b"\x1b[?47h");
        assert_eq!(
            vt.term.grid().cursor.template.fg,
            AlacColor::Named(NamedColor::Red),
            "进入时主屏 → alt 拷样式"
        );
        assert_eq!((vt.cursor().x, vt.cursor().y), (3, 0), "进入时主屏 → alt 拷位置");
        // alt 上改样式 + 移光标（CUP 2;4 ⇒ 0-based (1,3)）
        vt.write(b"\x1b[2;4H\x1b[44m");
        vt.write(b"\x1b[?47l");
        assert_eq!((vt.cursor().x, vt.cursor().y), (3, 1), "退出时 alt → 主屏 拷位置");
        assert_eq!(
            vt.term.grid().cursor.template.bg,
            AlacColor::Named(NamedColor::Blue),
            "退出时 alt → 主屏 拷样式（ghostty 整光标口径）"
        );
    }

    /// Q-L L2 ③（幂等守卫）：连续 `47h` 不二次切换（不重入复位）；不在 alt 时 `47l` no-op。
    #[test]
    fn vt_alt47_idempotent_guards() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"MAIN");
        // 不在 alt 时 47l = no-op（无守卫会误走「进入」分支）
        vt.write(b"\x1b[?47l");
        assert_eq!(vt.modes().screen, Screen::Primary, "主屏上 47l 不得切屏");
        assert!(vt.plain_text().contains("MAIN"));
        // 连续 47h：第二次不得切回主屏、也不得复位 alt 内容
        vt.write(b"\x1b[?47h");
        vt.write(b"ALT-KEEP");
        vt.write(b"\x1b[?47h");
        assert_eq!(vt.modes().screen, Screen::Alternate, "重复 47h 不二次切换");
        assert!(vt.plain_text().contains("ALT-KEEP"), "重复 47h 不复位 alt 内容");
        // 连续 47l：第二次不得误切进 alt
        vt.write(b"\x1b[?47l");
        vt.write(b"\x1b[?47l");
        assert_eq!(vt.modes().screen, Screen::Primary, "重复 47l 不二次切换");
    }

    /// Q-L L2 ④（DECSC 槽钉子）：`47h` 不得覆盖主屏 DECSC 槽——先 `ESC 7` 定位，再 47h/47l，
    /// `ESC 8` 须回到原位置（alacritty `swap_alt` 进入时会把 `grid.saved_cursor` 覆盖成当前
    /// 光标〔1049 痕迹〕；本实现进入前捕获、退出后还原——设计门 B-2）。
    #[test]
    fn vt_alt47_preserves_primary_decsc_slot() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"AAAA\r\nBBBB\r\n\x1b[3;2H"); // 光标 (1,2)
        vt.write(b"\x1b7"); // DECSC：主屏 saved_cursor = (1,2)
        vt.write(b"\x1b[H"); // 挪走光标（进入 47h 时的「当前光标」= (0,0)）
        vt.write(b"\x1b[?47h");
        vt.write(b"\x1b[?47l");
        vt.write(b"\x1b8"); // DECRC ⇒ 须回 ESC 7 的位置，而非 47h 时的光标
        assert_eq!(
            (vt.cursor().x, vt.cursor().y),
            (1, 2),
            "47h/47l 不得覆盖主屏 DECSC 槽（修前被 swap_alt 覆盖成 (0,0)）"
        );
    }

    /// Q-L L2 ⑤（1047 族）：`1047h/l` 同 ①/②（切屏 + 双向整光标 + 主屏保留）；**重入清空**
    /// 为登记差异的钉子——alacritty 进入即复位 alt 内容（ghostty 的 47 重入保留旧内容；
    /// 1047 的「退出前在 alt 上 eraseDisplay(complete)」由该复位等价覆盖）。
    #[test]
    fn vt_alt1047_same_and_reentry_clears() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"P1");
        vt.write(b"\x1b[?1047h");
        assert_eq!(vt.modes().screen, Screen::Alternate, "1047h 真切屏");
        vt.write(b"ALT-ONE\x1b[32m");
        assert!(vt.plain_text().contains("ALT-ONE"));
        vt.write(b"\x1b[?1047l");
        assert_eq!(vt.modes().screen, Screen::Primary);
        assert!(vt.plain_text().contains("P1"), "1047 退出后主屏内容保留");
        assert_eq!(
            vt.term.grid().cursor.template.fg,
            AlacColor::Named(NamedColor::Green),
            "1047 退出同拷整光标（含样式）"
        );
        // 重入：alacritty 进入即复位 alt 内容（登记差异钉子）
        vt.write(b"\x1b[?1047h");
        assert!(
            !vt.plain_text().contains("ALT-ONE"),
            "重入清空（alacritty 进入复位；ghostty 的 47 重入保留旧内容——已登记差异）"
        );
    }

    /// Q-L L2 ⑧（代码门 高1 回归）：捕获的 DECSC 槽跨 resize 缩小后还原必须**按当前尺寸
    /// 钳制**——修前直接写回未钳制的捕获点，后续 `ESC 8`（`restore_cursor_position` →
    /// `damage_cursor`）越界 panic（会话被终结）。行缩小/列缩小各一。
    #[test]
    fn vt_alt47_decsc_restore_clamped_after_resize_shrink() {
        // 行缩小：ESC 7 在末行 ⇒ 47h ⇒ resize 缩到 5 行 ⇒ 47l ⇒ ESC 8
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        vt.write(b"\x1b[24;80H\x1b7");
        vt.write(b"\x1b[?47h");
        vt.resize(20, 5).unwrap();
        vt.write(b"\x1b[?47l");
        vt.write(b"\x1b8"); // 修前：damage 越界 panic（len 5 / index 23）
        let c = vt.cursor();
        assert!(c.y < 5 && c.x < 20, "还原须按当前尺寸钳制（实得 {}x{}）", c.x, c.y);
        // 列缩小：同形态窄屏（列钳制面）
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        vt.write(b"\x1b[24;80H\x1b7");
        vt.write(b"\x1b[?47h");
        vt.resize(10, 24).unwrap();
        vt.write(b"\x1b[?47l");
        vt.write(b"\x1b8");
        let c = vt.cursor();
        assert!(c.x < 10, "列须钳到新宽（实得 x={}）", c.x);
    }

    /// Q-L L2 ⑦（混合形态防陈旧）：`47h → 1049l` 把槽还回「未被 47 污染」的值；
    /// `1049h → 47l` 的 47 退出不得把 1049 保存的槽改坏（捕获按不变量此时已为 None）。
    #[test]
    fn vt_alt47_capture_not_stale_across_1049() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"\x1b[1;1H\x1b7"); // ESC 7 @ (0,0)
        vt.write(b"\x1b[5;5H"); // 光标 (4,4)
        vt.write(b"\x1b[?47h"); // 捕获 (0,0)；进 alt
        vt.write(b"\x1b[?1049l"); // 经 1049 回主屏（此时槽应还原为 (0,0)）
        vt.write(b"\x1b8");
        assert_eq!((vt.cursor().x, vt.cursor().y), (0, 0), "47h → 1049l 后槽 = 未被 47 污染的值");
        vt.write(b"\x1b[3;3H"); // 光标 (2,2)
        vt.write(b"\x1b[?1049h"); // 1049：保存 (2,2) + 清屏 + 进 alt（陈旧捕获作废）
        vt.write(b"\x1b[1;1H"); // alt 上挪走
        vt.write(b"\x1b[?47l"); // 47 退出：不得还原陈旧捕获 (0,0)
        vt.write(b"\x1b8"); // DECRC ⇒ 须回 1049 保存的 (2,2)
        assert_eq!(
            (vt.cursor().x, vt.cursor().y),
            (2, 2),
            "陈旧捕获不得覆盖 1049 保存的 DECSC 槽"
        );
    }

    /// Q-L L2 ⑥（1049 路径回归）：`1049h/l` 语义不受本批影响——进入保存光标 + 清屏，
    /// 退出恢复主屏内容与保存的光标（既有 `vt_plain_text_alternate_screen` 与
    /// session-styles golden 同族钉住）。
    #[test]
    fn vt_alt1049_path_unaffected_by_l2() {
        let mut vt = SessionVt::new(20, 5, 100).unwrap();
        vt.write(b"MAIN\r\n\r\n\x1b[3;5H"); // 光标 (2,4)
        vt.write(b"\x1b[?1049h");
        assert_eq!(vt.modes().screen, Screen::Alternate);
        assert!(!vt.plain_text().contains("MAIN"), "1049 进入清屏");
        vt.write(b"\x1b[?1049l");
        assert_eq!(vt.modes().screen, Screen::Primary);
        assert!(vt.plain_text().contains("MAIN"), "1049 退出恢复主屏内容");
        assert_eq!((vt.cursor().x, vt.cursor().y), (4, 2), "1049 退出恢复保存的光标");
    }

    /// F8②：滚入回滚的软折行段在 plain_text 里合并为单条逻辑行（wraps 位随行读）。
    #[test]
    fn vt_plain_text_rollback_wrap_merge() {
        let mut vt = SessionVt::new(10, 3, 100).unwrap();
        vt.write(b"AAAAAAAAAABBBBBBBBBBCCCCC"); // 25 字符 ⇒ 10/10/5 三物理行、两处折行
        vt.write(b"\r\n\r\n\r\n"); // 把三段推入回滚
        assert!(vt.scrollbar().offset >= 3, "回滚至少 3 行（实得 {}）", vt.scrollbar().offset);
        let text = vt.plain_text();
        assert!(
            text.lines().any(|l| l.trim_end() == "AAAAAAAAAABBBBBBBBBBCCCCC"),
            "折行段合并为单条逻辑行（修复前回滚行 wraps 恒 false ⇒ 断行）：{text:?}"
        );
    }

    /// A1（代码门）：`plain_text` 的流式实现与「rows_at + 合并」参考实现逐字节等价
    /// （主屏含回滚/折行/空行、备用屏、F5 截断簇三个形态）。
    #[test]
    fn vt_plain_text_streaming_matches_reference() {
        fn reference(rows: &[Row]) -> String {
            let mut logical: Vec<String> = Vec::new();
            let mut acc = String::new();
            for r in rows {
                for c in &r.cells {
                    if c.skip {
                        continue;
                    }
                    if c.symbol.is_empty() {
                        acc.push(' ');
                    } else {
                        acc.push_str(&c.symbol);
                    }
                }
                if r.wraps {
                    continue;
                }
                logical.push(std::mem::take(&mut acc).trim_end_matches([' ', '\t', '\u{a0}']).to_string());
            }
            if !acc.is_empty() {
                logical.push(acc.trim_end_matches([' ', '\t', '\u{a0}']).to_string());
            }
            logical.join("\n")
        }
        // 主屏：折行 + 空行 + 回滚
        let mut vt = SessionVt::new(10, 3, 100).unwrap();
        vt.write(b"AAAAAAAAAABBBBBBBBBBCCCCC\r\n\r\nx\r\ny");
        let total = vt.term.total_lines() as u64;
        let want = reference(&vt.rows_at(0, total as usize));
        assert_eq!(vt.plain_text(), want, "主屏流式 == 参考");
        // 备用屏（活动屏口径）
        vt.write(b"\x1b[?1049h");
        vt.write(b"ALT1\r\nALT2");
        let want = reference(&vt.rows());
        assert_eq!(vt.plain_text(), want, "备用屏流式 == 参考");
        // F5 截断簇
        let mut vt = SessionVt::new(20, 3, 100).unwrap();
        let mut seq = String::from("a");
        for _ in 0..200 {
            seq.push('\u{301}');
        }
        vt.write(seq.as_bytes());
        let total = vt.term.total_lines() as u64;
        let want = reference(&vt.rows_at(0, total as usize));
        assert_eq!(vt.plain_text(), want, "截断簇流式 == 参考");
    }

    /// 光标/回滚条/模式位列对拍（快照语义的另一半）。
    #[test]
    fn vt_current_fixture_cursor_scroll_modes() {
        let manifest = golden_manifest();
        for key in ["session-cjk", "session-git-log", "session-hexdump", "session-styles"] {
            let row = manifest.iter().find(|r| r[0] == key).unwrap();
            let data = if key == "session-styles" {
                "\u{1b}[2J\u{1b}[H\u{1b}[1;3;4;7mBOLD\u{1b}[0m\u{1b}[2;9mDIM-STRIKE\u{1b}[0m\u{1b}[38;5;196mPAL256\u{1b}[0m \u{1b}[48;2;10;20;30mRGBBG\u{1b}[0m \u{1b}[31;44mRED-BLUE\u{1b}[0m \u{5bbd}\u{5b57}\r\n\u{1b}[?1000h\u{1b}[?1002h\u{1b}[?1006h\u{1b}[?2004h\u{1b}[?1049lSTYLES-OK".as_bytes().to_vec()
            } else {
                fixture(&format!("term-vt/{key}.bin"))
            };
            let mut vt = SessionVt::new(100, 32, 5000).unwrap();
            vt.write(&data);
            let cur = vt.cursor();
            let sb = vt.scrollbar();
            let m = vt.modes();
            assert_eq!(cur.x.to_string(), row[8], "{key}: 光标 X");
            assert_eq!(cur.y.to_string(), row[9], "{key}: 光标 Y");
            assert_eq!(sb.total.to_string(), row[12], "{key}: 回滚 total");
            assert_eq!(sb.offset.to_string(), row[13], "{key}: 回滚 offset");
            assert_eq!(sb.len.to_string(), row[14], "{key}: 回滚 len");
            // 模式位（wire u32：DECCKM=1|M1000=2|M1002=4|M1003=8|M1006=16|Focus=32|Bracketed=64|Alt=128）
            let mut bits = 0u32;
            let mm = vt.modes();
            if mm.cursor_keys_app { bits |= 1; }
            if mm.mouse_normal { bits |= 2; }
            if mm.mouse_button { bits |= 4; }
            if mm.mouse_any { bits |= 8; }
            if mm.mouse_sgr { bits |= 16; }
            if mm.focus_events { bits |= 32; }
            if mm.bracketed_paste { bits |= 64; }
            if mm.screen == Screen::Alternate { bits |= 128; }
            let _ = m;
            assert_eq!(bits.to_string(), row[16], "{key}: 模式位");
        }
    }

    #[test]
    fn osc52_clipboard_store_handles_bel_st_empty_split_and_sync() {
        let mut vt = SessionVt::new(80, 24, 100).unwrap();
        let take_stores = |vt: &mut SessionVt| -> Vec<String> {
            vt.take_clip_events()
                .into_iter()
                .filter_map(|ev| match ev {
                    ClipEvt::Store(s) => Some(s),
                    ClipEvt::Load(_) => None,
                })
                .collect()
        };

        // BEL 终结 + ST 终结 + 空写（清空剪贴板）+ primary 选择忽略
        vt.write(b"\x1b]52;c;aGVsbG8=\x07");
        vt.write(b"\x1b]52;c;5Lit5paH\x1b\\");
        vt.write(b"\x1b]52;c;\x07");
        vt.write(b"\x1b]52;p;aWdub3Jl\x07");
        assert_eq!(
            take_stores(&mut vt),
            vec!["hello".to_string(), "中文".to_string(), String::new()]
        );

        // 跨块分片 + ?2026h 同步输出包裹
        vt.write(b"\x1b]52;c;c3Bs");
        assert!(take_stores(&mut vt).is_empty());
        vt.write(b"aXQ=\x07");
        vt.write(b"\x1b[?2026h\x1b]52;c;c3luYw==\x1b\\\x1b[?2026l");
        assert_eq!(
            take_stores(&mut vt),
            vec!["split".to_string(), "sync".to_string()]
        );
    }
}
