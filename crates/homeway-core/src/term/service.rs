//! service — term 服务装配（R6 6f-3b）。行为真源 = baseline 克隆
//! `pkg/term/{service.go,term_leg.go,term_surface_session.go,term_surface_leg.go}`。
//!
//! 八模块装配：[`frames`]（帧）+ [`session`]（注册表纯状态机——多腿全序/选举/ENDED
//! 词表）+ [`codec`]（surface 体）+ [`manifest`]（检测规则）+ [`scan`]（旁路扫描器）+
//! [`agent`]（检测融合/卫生）+ [`pty`]（子进程）+ [`ring`]（输出环）。
//!
//! # 并发模型（自管线程 + poll(2)；Go goroutine 面的语义等价收敛）
//!
//! - **每连接一线程**（`serve_conn`：GREETING → HELLO 门 → 读循环）；**每腿一个写者
//!   线程**（有界队列 + [`wire::FrameIo`] 断尾续写——会话级生产者只入队、永不碰
//!   socket，慢腿不影响子进程与其它腿，design D5/B'；conn 的关闭权归写者）；
//! - **每会话**：pump 线程（PTY 读 → 环/扫描器/vt 喂入 + 唤醒）+ 应答写者线程
//!   （查询应答独占写 PTY，FIX-25）+ surface 投递线程（合并窗 16–33ms）；
//!   服务级 sample 线程 1s 一拍；
//! - **锁纪律**（Go「每会话一把锁 × 服务锁」的收敛）：全部会话/腿状态在**一把服务锁**
//!   （[`State`]）内。锁内**不做阻塞 I/O**——socket 写帧/PTY 读/gzip/分片/`ps` 全在
//!   锁外（PTY 写经 [`PtyShared`] 的独立小锁，只包 write 本身；PTY 读归 pump 线程
//!   独占——reader 在 spawn 时被移走）。刻意的例外（微秒级、Go 会话锁内同款）：
//!   PTY setsize（ioctl）、日志行、manifest 求值与 `screen_text`（正则/文本切片）。
//!
//! # HOMEWAY_TERM=off
//!
//! [`disabled_by_env`] 是唯一关闭面（engine 据此不打就绪行、不挂 socket）；
//! 调参变量族 [`TermConfig::from_env`]（非法值回落默认 + 一行告警，同 Go）。

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;

use homeway_quic::ServiceIntake;
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::SyncSender;
use std::sync::mpsc::TrySendError;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use super::agent;
use super::agent::ProcInfo;
use super::codec::DiffBody;
use super::codec::ScrollbarWire;
use super::codec::SnapshotBody;
use super::frames;
use super::frames::create_flags;
use super::frames::hello_flags;
use super::frames::Frame;
use super::frames::Op;
use super::legout::LegOut;
use super::legout::WriteItem;
use super::manifest;
use super::ring::OutputRing;
use super::ring::ReplayEpoch;
use super::scan::TermScan;
use super::session::FinishReason;
use super::session::LegDescriptor;
use super::session::LegEnd;
use super::session::LegKey;
use super::session::LegKind;
use super::session::LegView;
use super::session::SessionRegistry;
use super::session::TermError;
use super::session_watch;
use super::size::Size;
use super::vt::ClipEvt;
use super::vt::SessionVt;
use super::wire::FrameIo;
use super::wire::WriteFail;
use crate::Logf;

const DEFAULT_HISTORY: usize = 1 << 20;
const DEFAULT_REPLAY: usize = 256 << 10;
const REPLAY_BUDGET: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const HELLO_TIMEOUT: Duration = Duration::from_secs(15);
const KILL_GRACE: Duration = Duration::from_millis(500);
/// 间隔哨兵的第二跳延迟（真源；`HOMEWAY_TERM_SENTINEL_GAP`〔毫秒〕可调）。
/// 背靠背双 resize 的两次 SIGWINCH 会被内核合并、App 读到「尺寸未变」跳过重绘
/// （opencode 实测背靠背 0 字节输出 / 间隔 300ms 全屏重绘 14732B；vim 无条件
/// 重绘不受影响）——真源实验记录见 docs/reviews/term-attach-resilience-design.md。
const SENTINEL_GAP: Duration = Duration::from_millis(300);
const SAMPLE_PERIOD: Duration = Duration::from_secs(1);
const RAW_STALL_LIMIT: Duration = Duration::from_secs(60);
const RAW_STALL_RETRY: Duration = Duration::from_secs(1);
/// 应答队列长度（FIX-25：一问一答短序列，16 条吸收突发；满即丢弃计数，绝不阻塞）。
const RESP_QUEUE_LEN: usize = 16;
/// 单帧（未压缩体）默认上限（背压失败模式一）。
const PENDING_CAP: usize = 4 << 20;
/// 每腿队列默认上限（背压失败模式二）。
const QUEUE_BYTES: usize = 8 << 20;
/// 差分合并窗（design D2 的 16–33ms）。
const MERGE_WINDOW_MIN: Duration = Duration::from_millis(16);
const MERGE_WINDOW_MAX: Duration = Duration::from_millis(33);
/// 快照镜像窗口的**行数预算**（F1c；按 48 B/格保守折算成字节口径）：材质 `Vec<Row>`
/// 在旧口径（`rows × MIRROR_VIEWPORTS` = 10 视口）下上限处最坏 5000 行 × 1000 列
/// ≈ 120 MiB（24 B/格）且反复 RESIZE 可反复触发 ⇒ 改为按列反推行数。
///
/// 口径注记（Q-D 代码门 M2/A3）：① 48 B/格只对**常态内容**保守（空白/短 symbol）；
/// 病态内容（F5 截断后单格 127 B 字素簇）材质可达 ~127 B/格 ⇒ 本预算在极端形态下
/// 低估，兜底 = 发送侧 `pending_cap`（超限快照打回重试，不会 abort）。② 组帧峰值
/// ≈3× 材质（`enc_snapshot_body` 的 grid/mirror `clone()` + gzip 临时缓冲，见
/// `flush_surface` 的 `snapshot_mat`）。
const MIRROR_BYTES_BUDGET: usize = 32 << 20;
/// 单次 FETCH-ROWS 行数上限。
const FETCH_ROWS_MAX: u16 = 512;
/// 剪贴板读缓存上限（与 Go 的 clipMaxBytes 同值：载荷 u16 长度域的精确上限）。
const CLIP_MAX_BYTES: usize = super::frames::MAX_PAYLOAD - 3;

/// 会话几何真变时注入 raw 腿的清屏序（清屏 + 归位；**不含 `3J`**——回滚条是合法
/// 历史，不是残影，与 attach「换屏前序」的差别就在这）。
const RESIZE_CLEAR_SEQ: &[u8] = b"\x1b[2J\x1b[H";

/// 快照镜像窗口行数预算（F1c）：`MIRROR_BYTES_BUDGET / (cols × 48)`，下限 64 行。
/// 与视口的 `rows × MIRROR_VIEWPORTS` 取 min 在调用点（[`mirror_window_rows`]）。
/// 下限 64 是**纯防御**：仅 `cols > ~10922` 才触发，生产被 `Size::MAX_COLS`（1000）
/// 封住 ⇒ 恒不触发（留给直连调用点/未来放宽上限）。窄屏（80/100 列）结果与旧行为
/// 一致；宽屏变小——客户端仍可经 FETCH-ROWS 按需拉更多（规格场景不变）。
fn mirror_rows_budget(cols: usize) -> usize {
    (MIRROR_BYTES_BUDGET / (cols.max(1) * 48)).max(64)
}

/// 会话名词法（Go `termNameRx` 同串面）。
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// 服务端 vt 逃生口（HOMEWAY_TERM_VT=off：本会话全部退化为 raw-only——
/// surface 腿得 surface_unavailable；Go `vtGloballyDisabled` 同款）。
pub fn vt_disabled_by_env() -> bool {
    std::env::var("HOMEWAY_TERM_VT")
        .map(|v| v.trim().eq_ignore_ascii_case("off"))
        .unwrap_or(false)
}

/// HOMEWAY_TERM=off 是唯一关闭方式（刻意不做 CLI 旗标）。
pub fn disabled_by_env() -> bool {
    std::env::var("HOMEWAY_TERM")
        .map(|v| v.trim().eq_ignore_ascii_case("off"))
        .unwrap_or(false)
}

fn env_int(name: &str, def: usize) -> usize {
    match std::env::var(name) {
        Ok(v) => {
            let t = v.trim().to_string();
            if t.is_empty() {
                return def;
            }
            match t.parse::<usize>() {
                Ok(n) if n > 0 => n,
                _ => def,
            }
        }
        Err(_) => def,
    }
}

fn env_str(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// 服务配置（全部来自环境变量，默认值即可用；Go `termConfigFromEnv` 同面）。
#[derive(Debug, Clone)]
pub struct TermConfig {
    pub shell: Option<String>,
    pub history: usize,
    pub replay: usize,
    pub replay_epoch: ReplayEpoch,
    pub max_sessions: usize,
    pub max_clients: usize,
    pub write_timeout: Duration,
    pub raw_stall_limit: Duration,
    /// 间隔哨兵的第二跳延迟（真源 = [`SENTINEL_GAP`]；env 覆盖走毫秒值）。
    pub sentinel_gap: Duration,
    pub pending_cap: usize,
    pub queue_bytes: usize,
    pub detect: bool,
    pub scrollback_lines: usize,
}

impl Default for TermConfig {
    fn default() -> Self {
        TermConfig {
            shell: None,
            history: DEFAULT_HISTORY,
            replay: DEFAULT_REPLAY,
            replay_epoch: ReplayEpoch::Whole,
            max_sessions: super::session::DEFAULT_MAX_SESSIONS,
            max_clients: super::session::DEFAULT_MAX_CLIENTS,
            write_timeout: WRITE_TIMEOUT,
            raw_stall_limit: RAW_STALL_LIMIT,
            sentinel_gap: SENTINEL_GAP,
            pending_cap: PENDING_CAP,
            queue_bytes: QUEUE_BYTES,
            detect: true,
            scrollback_lines: super::vt::DEFAULT_SCROLLBACK_LINES,
        }
    }
}

impl TermConfig {
    pub fn from_env() -> Self {
        let mut cfg = TermConfig {
            shell: env_str("HOMEWAY_TERM_SHELL"),
            history: env_int("HOMEWAY_TERM_HISTORY", DEFAULT_HISTORY),
            replay: env_int("HOMEWAY_TERM_REPLAY", DEFAULT_REPLAY),
            replay_epoch: match std::env::var("HOMEWAY_TERM_REPLAY_EPOCH") {
                Ok(v) if v.trim().eq_ignore_ascii_case("last") => ReplayEpoch::Last,
                _ => ReplayEpoch::Whole,
            },
            max_sessions: env_int("HOMEWAY_TERM_MAX_SESSIONS", super::session::DEFAULT_MAX_SESSIONS),
            max_clients: env_int("HOMEWAY_TERM_MAX_CLIENTS", super::session::DEFAULT_MAX_CLIENTS),
            write_timeout: Duration::from_millis(env_int(
                "HOMEWAY_TERM_WRITE_TIMEOUT_MS",
                WRITE_TIMEOUT.as_millis() as usize,
            ) as u64),
            raw_stall_limit: Duration::from_millis(env_int(
                "HOMEWAY_TERM_STALL_LIMIT_MS",
                RAW_STALL_LIMIT.as_millis() as usize,
            ) as u64),
            sentinel_gap: Duration::from_millis(env_int(
                "HOMEWAY_TERM_SENTINEL_GAP",
                SENTINEL_GAP.as_millis() as usize,
            ) as u64),
            pending_cap: env_int("HOMEWAY_TERM_PENDING_CAP_BYTES", PENDING_CAP),
            queue_bytes: env_int("HOMEWAY_TERM_QUEUE_BYTES", QUEUE_BYTES),
            detect: !std::env::var("HOMEWAY_TERM_DETECT")
                .map(|v| v.trim().eq_ignore_ascii_case("off"))
                .unwrap_or(false),
            scrollback_lines: env_int(
                "HOMEWAY_TERM_SCROLLBACK_LINES",
                super::vt::DEFAULT_SCROLLBACK_LINES,
            ),
        };
        if cfg.replay > cfg.history {
            cfg.replay = cfg.history;
        }
        // 低9（exec-r1）防御性夹取：误配置在配置层就不可达
        if cfg.max_clients < 1 {
            cfg.max_clients = super::session::DEFAULT_MAX_CLIENTS;
        }
        if cfg.pending_cap < 1024 {
            cfg.pending_cap = PENDING_CAP;
        }
        if cfg.queue_bytes < 4096 {
            cfg.queue_bytes = QUEUE_BYTES;
        }
        cfg
    }
}

/// 「设置了但非法」的调参给一行提示（普通用户至少能在日志里看到被忽略了）。
fn warn_invalid_term_env(logf: &Logf) {
    const CHECKS: &[(&str, usize)] = &[
        ("HOMEWAY_TERM_MAX_CLIENTS", 1),
        ("HOMEWAY_TERM_WRITE_TIMEOUT_MS", 1),
        ("HOMEWAY_TERM_STALL_LIMIT_MS", 1),
        ("HOMEWAY_TERM_SENTINEL_GAP", 1),
        ("HOMEWAY_TERM_PENDING_CAP_BYTES", 1024),
        ("HOMEWAY_TERM_QUEUE_BYTES", 4096),
    ];
    for (name, min) in CHECKS {
        if let Ok(v) = std::env::var(name) {
            let t = v.trim();
            if t.is_empty() {
                continue;
            }
            let bad = match t.parse::<usize>() {
                Ok(n) => n < *min,
                Err(_) => true,
            };
            if bad {
                logf(&format!("term: ⚠️ {name}={v:?} 非法（需 ≥{min}），已忽略、用默认值"));
            }
        }
    }
}

/// 现在的 Unix 毫秒（LIST JSON 的时间面）。
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 线程 panic 兜底（F7）：角色 → 处置表 + 统一 catch
// ---------------------------------------------------------------------------

/// 生产线程角色（处置表按 enum 匹配；评审 5.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadRole {
    /// 服务级 1s 采样（按会话 catch——单会话 panic 不停摆全线）。
    Sample,
    /// 每连接线程（GREETING/HELLO/读循环）。
    Conn,
    /// 每腿写者（raw/surface）。
    LegWriter,
    /// 每会话 PTY 泵。
    Pump,
    /// 每会话应答写者。
    Resp,
    /// 每会话 surface 投递。
    Surface,
}

impl ThreadRole {
    const fn as_str(self) -> &'static str {
        match self {
            ThreadRole::Sample => "term-sample",
            ThreadRole::Conn => "term-conn",
            ThreadRole::LegWriter => "term-leg-writer",
            ThreadRole::Pump => "term-pump",
            ThreadRole::Resp => "term-resp",
            ThreadRole::Surface => "term-surface",
        }
    }
}

/// panic 后的处置（F7 处置表；纯函数——单测钉住）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanicAction {
    /// pump：走既有收尾（wait_bounded + finalize_exit）——无 reader 的会话必死，不留僵尸。
    FinalizePump,
    /// leg writer：裸断该腿（leg_write_failed），单腿失败不拖垮会话。
    BreakLeg,
    /// surface：全 surface 腿 finish_quit + 裸断（app 见断连可重连）。
    DropSurface,
    /// resp：线程退出（查询应答降级），会话主体不受影响。
    DropResp,
    /// conn：单连接隔离（drop conn）。
    DropConn,
    /// sample：跳过该会话本拍，下一拍继续。
    SkipSession,
}

fn panic_action(role: ThreadRole) -> PanicAction {
    match role {
        ThreadRole::Pump => PanicAction::FinalizePump,
        ThreadRole::LegWriter => PanicAction::BreakLeg,
        ThreadRole::Surface => PanicAction::DropSurface,
        ThreadRole::Resp => PanicAction::DropResp,
        ThreadRole::Conn => PanicAction::DropConn,
        ThreadRole::Sample => PanicAction::SkipSession,
    }
}

/// panic 载荷 → 一行文本（String/&str 都吃；其余给占位）。
fn panic_payload_text(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "非字符串载荷".to_string()
    }
}

/// 线程体包装（参考 `facade/tun_exec.rs:1243-1258` 先例）：捕获 panic → 日志 →
/// 返回处置（None = 正常退出）。**处理器自身不得 panic**（只做 downcast + 日志）。
/// 前提已核：全链无 `panic = "abort"`（根 manifest / `.cargo/config.toml` / capi crate /
/// tier `build-core.sh` 全无）。
fn guard_thread(role: ThreadRole, ctx: &str, logf: &Logf, body: impl FnOnce()) -> Option<PanicAction> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(()) => None,
        Err(p) => {
            logf(&format!(
                "term: {ctx}{} 线程 panic（已兜住）：{}",
                role.as_str(),
                panic_payload_text(&*p)
            ));
            Some(panic_action(role))
        }
    }
}

/// 测试注入点（`#[cfg(test)]`）：命中 `(role, 会话名)` 即 panic，**单次消费**；
/// 会话名用既有 `tmp_name` 唯一化。生产构建 = 空函数。
#[cfg(test)]
mod panic_inject {
    use super::ThreadRole;
    use std::sync::Mutex;

    static INJECT: Mutex<Vec<(ThreadRole, String)>> = Mutex::new(Vec::new());

    pub(super) fn arm(role: ThreadRole, name: &str) {
        INJECT.lock().unwrap_or_else(|e| e.into_inner()).push((role, name.to_string()));
    }

    pub(super) fn hit(role: ThreadRole, name: &str) {
        let mut g = INJECT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = g.iter().position(|(r, n)| *r == role && n == name) {
            g.remove(i);
            drop(g);
            panic!("测试注入 panic（{}）", role.as_str());
        }
    }
}

#[cfg(test)]
fn maybe_inject_panic(role: ThreadRole, name: &str) {
    panic_inject::hit(role, name);
}

#[cfg(not(test))]
#[inline]
fn maybe_inject_panic(_role: ThreadRole, _name: &str) {}

// ---------------------------------------------------------------------------
// PTY 共享面（reader 归 pump 线程独占；master/writer/child 在独立小锁内）
// ---------------------------------------------------------------------------

/// PTY 小锁的中毒恢复口径（F7③，与 `lock_state` 统一）：持锁线程 panic 后
/// `PtyCore`/writer 的**可接受不一致面**（例：writer 半写后中断）不影响其余调用可用；
/// 处置保守——上层把「写失败/尺寸应用失败」按既有失败路径处理（断腿/重试），
/// 而不是让整个 term 面级联崩溃。
///
/// 控制面与输入写面分锁：写锁保证输入顺序，core 锁只包控制操作。
/// 输入由 PTY 非阻塞短写 + poll 保持背压；收工先设独立取消标志，写者最多在
/// 一拍 poll 后醒来，不依赖 SIGHUP/子进程退出解除内核 write 阻塞。
struct PtyShared {
    pid: i32,
    input_stopped: Arc<AtomicBool>,
    writer: Mutex<Box<dyn std::io::Write + Send>>,
    core: Mutex<super::pty::PtyCore>,
}

impl PtyShared {
    /// 从 spawn 产物装配共享面；reader 移交 pump 线程独占。
    fn new(s: super::pty::PtySession) -> (Self, Box<dyn std::io::Read + Send>) {
        let (core, writer, reader) = s.into_parts();
        let pid = core.pid;
        let input_stopped = core.input_stop_flag();
        (
            Self {
                pid,
                input_stopped,
                writer: Mutex::new(writer),
                core: Mutex::new(core),
            },
            reader,
        )
    }

    fn resize(&self, cols: u16, rows: u16) {
        let _ = self.core.lock().unwrap_or_else(|e| e.into_inner()).resize(cols, rows);
    }

    /// 当前 PTY 实际尺寸（间隔哨兵观测面：区分「PTY 当前值」与「会话记账 rt.size()」）。
    #[cfg(test)]
    fn tty_size(&self) -> (u16, u16) {
        self.core.lock().unwrap_or_else(|e| e.into_inner()).tty_size()
    }

    fn write_input(&self, p: &[u8]) -> bool {
        use std::io::Write as _;
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        w.write_all(p).and_then(|()| w.flush()).is_ok()
    }

    fn foreground_pgid(&self) -> i32 {
        self.core.lock().unwrap_or_else(|e| e.into_inner()).foreground_pgid()
    }

    fn pid(&self) -> i32 {
        self.pid
    }

    fn cancel_input(&self) {
        self.input_stopped.store(true, Ordering::Release);
    }

    /// SIGHUP **不取任何锁**（见结构体注释：写背压下仍必须能立即发出）。
    fn kill_start(&self) {
        self.cancel_input();
        super::agent::signal_pgid(self.pid, libc::SIGHUP);
    }

    /// 在控制面锁内确认 Child 尚未收尸，再升级组与单进程信号，避免复用 PID。
    fn kill_force(&self) {
        self.cancel_input();
        self.core.lock().unwrap_or_else(|e| e.into_inner()).kill_force();
    }

    fn wait_bounded(&self, grace: Duration) -> Result<i32, super::pty::ReapError> {
        self.cancel_input();
        self.core.lock().unwrap_or_else(|e| e.into_inner()).wait_bounded(grace)
    }

    /// 只由既有 pump/失败清理拥有者调用；每轮释放 core 锁，不新增脱离的 wait 线程。
    fn reap_until_done(&self, logf: &(dyn Fn(&str) + Send + Sync), name: &str) -> i32 {
        let mut attempts = 0u64;
        loop {
            match self.wait_bounded(Duration::from_secs(2)) {
                Ok(code) => return code,
                Err(error) => {
                    attempts = attempts.saturating_add(1);
                    if attempts == 1 || attempts.is_multiple_of(16) {
                        logf(&format!("term: 会话 {name} 收尸未完成（{error}）——保留子进程句柄并重试"));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    /// 收尾拥有者统一终止/收尸；已收尸的自然退出不再向可复用的 PID 发信号。
    fn stop_and_wait(&self, grace: Duration) -> Result<i32, super::pty::ReapError> {
        self.cancel_input();
        let mut core = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if core.try_wait_result()?.is_none() {
            core.kill_start();
        }
        core.wait_bounded(grace)
    }
}

// ---------------------------------------------------------------------------
// surface 腿的投递状态（Go term_surface_leg.go）
// ---------------------------------------------------------------------------

/// wire 屏态（基线对账面：光标/模式位/回滚条/备用屏）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct SurfState {
    cursor: super::codec::SurfaceCursor,
    modes: u32,
    total: u64,
    offset: u64,
    len: u16,
    alt: bool,
    history_epoch: u64,
    history_base: u64,
}

/// surface 腿观测计数器（断开日志用；Go surfaceStats 同面，writeTimeout 计数合入
/// 断腿路径）。
#[derive(Debug, Clone, Copy, Default)]
struct SurfStats {
    snapshots: u64,
    diffs: u64,
    degrades: u64,
    backpressure: u64,
    queue_overflow: u64,
    encode_failed: u64,
    fragments: u64,
    bytes_out: u64,
    fetch_hits: u64,
    fetch_miss: u64,
    trims: u64,
    shifts: u64,
    write_timeout: u64,
}

/// 一条 surface 腿的投递状态（基线/世代/背压都在腿上——掉队腿全量重建、健康腿继续差分）。
#[derive(Debug, Default)]
struct SurfaceLeg {
    revision: u32,
    seq: u64,
    need_snapshot: bool,
    has_base: bool,
    base: SurfState,
    last_write_cost: Duration,
    /// 回滚条基线 = **上一帧已告知客户端**的回滚条（随成功入队的帧推进，快照与差分都算）；
    /// 非「快照时刻的 total」——输出增长期的回落会漏判（基线 8167cb7）。
    has_last_sent: bool,
    last_sent: ScrollbarWire,
    stats: SurfStats,
}

impl SurfaceLeg {
    fn new() -> Self {
        SurfaceLeg { need_snapshot: true, ..Default::default() }
    }

    fn mark_need_snapshot(&mut self, reason: &str) {
        self.need_snapshot = true;
        match reason {
            "backpressure" => self.stats.backpressure += 1,
            "queue_overflow" => self.stats.queue_overflow += 1,
            "encode_failed" => self.stats.encode_failed += 1,
            _ => {}
        }
    }

    fn take_snapshot_flag(&mut self) -> bool {
        std::mem::take(&mut self.need_snapshot)
    }

    fn next_revision(&mut self) -> u32 {
        self.revision += 1;
        self.revision
    }

    fn state_unchanged(&self, st: &SurfState) -> bool {
        self.has_base
            && st.cursor == self.base.cursor
            && st.modes == self.base.modes
            && st.total == self.base.total
            && st.offset == self.base.offset
            && st.len == self.base.len
            && st.history_epoch == self.base.history_epoch
            && st.history_base == self.base.history_base
    }

    /// 回滚回落检测（基线 8167cb7 平移判据）：total 回落分两类——
    /// 平移型（len 不变且距底 total-offset 不变：真裁剪/清回滚/erase 前缀）不再强制
    /// 全量，客户端自己平移缓存，差分照发；非平移（距底/len 变化，行号语义不再纯平移）
    /// ⇒ 强制全量重建。返回 true = 触发了非平移回落。
    fn note_scrollbar(&mut self, sb: ScrollbarWire) -> bool {
        if !self.has_last_sent {
            return false; // 还没告知过客户端任何回滚条：首次 attach 本来就走全量
        }
        let prev = self.last_sent;
        if sb.total >= prev.total {
            return false; // 增长/持平 = 输出推进，不是回落
        }
        let pure_shift = sb.len == prev.len && (prev.total - prev.offset) == (sb.total - sb.offset);
        if pure_shift {
            self.stats.shifts += 1;
            return false;
        }
        self.need_snapshot = true;
        self.stats.trims += 1;
        true
    }
}

/// raw 腿的握手计划（写者执行；锁内构建）。
struct RawHandshake {
    attached: Vec<u8>,
    input_modes: Vec<u8>,
    start: u64,
    starts_in_alt_screen: bool,
    end: u64,
    truncated: bool,
    epochs: Vec<u64>,
    budget: Duration,
    nudge_focus: bool,
}

// ---------------------------------------------------------------------------
// 会话运行态（服务锁内）
// ---------------------------------------------------------------------------

/// 一条腿的运行态（连接归写者线程——`out` 与 surface 状态共享）。
struct LegRt {
    key: LegKey,
    kind: LegKind,
    /// 本腿键编码平台口径由当前HELLO明确声明，不按出口宿主推断。
    key_flavor: super::keyenc::KeyFlavor,
    /// 本腿最近上报的网格尺寸（HELLO / RESIZE；registry `LegState.size` 的运行态
    /// 镜像——会话几何真变时据此判「本腿本地网格 ≠ 会话网格」的 raw 腿需要清屏）。
    size: Size,
    /// 环游标低水位：几何切换清屏时抬到当时的环尾——写者跳过**清屏前积压**的
    /// 旧几何画面（清屏帧只清屏幕，随后涌出的积压字节会把残留重新画上）。
    /// 单调递增，消费后无需复位（off ≥ 该值后恒不生效）。
    skip_to: u64,
    out: Arc<LegOut>,
    surface: Option<SurfaceLeg>,
    theme_known: bool,
    theme: ([u8; 3], [u8; 3]),
    clip_cache: Option<String>,
}

/// 一秒输出桶（输出腿数据源）。
#[derive(Clone, Copy, Default)]
struct OutBucket {
    sec: i64,
    n: i64,
}

/// 每会话 PTY 注入队列的条目（F3）：查询应答（FIX-25）与焦点 nudge 共用
/// `resp_tx` 这一**每会话唯一 PTY 写者**——队列序 = 状态迁移序。
enum PtyInject {
    /// 查询应答字节（服务端代答；让位规则见 pump 的 suppress）。
    Resp(Vec<u8>),
    /// 焦点 nudge（`\x1b[I`/`\x1b[O`；写失败的行文与旧实现同串）。
    /// `&'static [u8]` 而非 `Vec<u8>`——两个字节常量零堆分配（代码门 L3）。
    Nudge(&'static [u8]),
}

struct PasteTransaction {
    owner: LegKey,
    bracketed: bool,
    updated: Instant,
    bytes: Vec<u8>,
}

/// 会话运行态。
struct SessRt {
    name: String,
    /// 会话代数（同名重建 +1；旧线程回查的身份面，见 [`rt_of`]）。
    gen: u64,
    created_ms: u64,
    pty: Arc<PtyShared>,
    ring: OutputRing,
    scan: TermScan,
    /// None = 本会话无服务端 vt（raw-only；surface attach 得明确错误）。
    vt: Option<SessionVt>,
    legs: Vec<LegRt>,
    writers: usize,
    // 采样/检测态
    agent: u8,
    /// 本拍前台manifest身份原文；兼容LIST标签，固定wire枚举不变。
    agent_label: String,
    /// Latest successful native cwd probe of this generation's PTY shell PID.
    observed_cwd: Option<std::path::PathBuf>,
    state_v2: u8,
    hygiene: agent::Hygiene,
    prev_cpu: Option<i64>,
    prev_quiet: i32,
    content_seq: u64,
    last_scan_seq: u64,
    last_scan_proc: String,
    out_buckets: [OutBucket; 4],
    last_active_ms: u64,
    sentinel_count: usize,
    last_notified: String,
    /// active 腿上报的剪贴板读缓存（OSC 52 读请求的应答源）。
    clip_cache: Option<String>,
    paste: Option<PasteTransaction>,
    resp_tx: SyncSender<PtyInject>,
    /// 观测面（F6）：查询应答/剪贴板写/PTY 注入（nudge）的丢弃计数（队列满）。
    resp_dropped: Arc<AtomicU64>,
    clip_dropped: Arc<AtomicU64>,
    nudge_dropped: Arc<AtomicU64>,
    /// `RESIZE 0×0` 忽略计数（F1a 的 0 值面观测；节流日志用）。
    zero_resize_ignored: u64,
    /// 非 active 腿应答丢弃计数（应答让位收窄到 active 腿；节流日志用）。
    replies_dropped: u64,
    /// surface 唤醒（pump/attach → 投递线程；u32 代数 + Condvar）。
    surf_wake: Arc<(Mutex<u32>, Condvar)>,
    /// 剪贴板写投递（vt 事件面 → surface 投递线程；只发 surface 腿）。
    clip_tx: SyncSender<String>,
    /// 会话收工位（surface/应答线程的退出节拍）。
    stopped: Arc<AtomicBool>,
}

impl SessRt {
    fn count_out(&mut self, n: usize, now_ms: u64) {
        let sec = (now_ms / 1000) as i64;
        for b in &mut self.out_buckets {
            if b.sec == sec {
                b.n += n as i64;
                return;
            }
        }
        let mut oldest = 0;
        for i in 0..self.out_buckets.len() {
            if self.out_buckets[i].sec < self.out_buckets[oldest].sec {
                oldest = i;
            }
        }
        self.out_buckets[oldest] = OutBucket { sec, n: n as i64 };
    }

    fn out_bytes(&self, now_ms: u64) -> i64 {
        let floor = (now_ms / 1000) as i64 - agent::OUT_WINDOW_SEC as i64 + 1;
        self.out_buckets.iter().filter(|b| b.sec >= floor).map(|b| b.n).sum()
    }

    fn any_surface(&self) -> bool {
        self.legs.iter().any(|l| l.surface.is_some())
    }

    fn wake_surface(&self) {
        wake_surf(&self.surf_wake);
    }

    /// 会话当前尺寸（epoch 表尾——note_size 恒在尺寸变化时记录；类型保证非 0 且在限内）。
    fn size(&self) -> Size {
        self.ring
            .epochs
            .last()
            .map(|e| e.size)
            .unwrap_or(Size::DEFAULT)
    }
}

fn wake_surf(wake: &(Mutex<u32>, Condvar)) {
    let (m, cv) = wake;
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    *g = g.wrapping_add(1);
    cv.notify_all();
}

/// 服务全局状态（一把锁；Go「会话锁 × N + 服务锁」的收敛面——锁内不做任何 I/O）。
struct State {
    registry: SessionRegistry,
    sessions: HashMap<String, SessRt>,
    manifests: Option<manifest::Loader>,
    /// 会话代数发号器：同名会话重建后旧线程（pump/写者/投递）按（名字, 代）回查，
    /// 代不符即视为 Gone——等价 Go `remove(name, who)` 的身份比对（评审 N1）。
    next_sess_gen: u64,
    /// Only sidebar metadata changes advance this service-local revision.
    metadata_revision: u64,
}

/// 按身份（名字 + 代数）取会话运行态；代不符 = 已被同名重建顶掉（None）。
fn rt_of<'a>(st: &'a State, name: &str, gen: u64) -> Option<&'a SessRt> {
    st.sessions.get(name).filter(|rt| rt.gen == gen)
}

/// 同 [`rt_of`] 的可变版。
fn rt_of_mut<'a>(st: &'a mut State, name: &str, gen: u64) -> Option<&'a mut SessRt> {
    st.sessions.get_mut(name).filter(|rt| rt.gen == gen)
}

// ---------------------------------------------------------------------------
// TermService
// ---------------------------------------------------------------------------

/// 出口侧终端服务。
pub struct TermService {
    cfg: TermConfig,
    logf: Logf,
    state: Mutex<State>,
    stop: Arc<AtomicBool>,
    /// F1 观测面：`handle_input` 查不到腿（`end_leg` 竞态）而丢弃输入的计数。
    leg_missing_input_drops: AtomicU64,
    /// **连接级在册计数**（M3 §1.7 设计门 2-4 的闸；容量见 [`Self::conn_capacity`]）——
    /// 占位在 accept 处原子取，线程退出（含 panic/隔离）即归还。
    active_conns: Arc<AtomicUsize>,
    /// 连接级超限被收线的累计（观测面；行文节流首 3 + 每 100）。
    conn_over_cap: AtomicU64,
    metadata_changed: Condvar,
    subscriptions: Arc<AtomicUsize>,
    /// 测试身份（panic 注入表按服务唯一化——并发测试的其它服务 tick 不会误消费；
    /// 生产构建无此字段）。
    #[cfg(test)]
    svc_id: u64,
}

/// 连接级名额的归还卫兵（线程退出即 `Drop`；`spawn` 失败时由调用侧显式归还）。
struct ConnGuard {
    n: Arc<AtomicUsize>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.n.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 测试服务的身份发号器（`#[cfg(test)]`）。
#[cfg(test)]
fn next_svc_id() -> u64 {
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

impl TermService {
    /// 起服务。`state_dir` = 出口 state 目录（manifest 覆盖目录在
    /// `<state_dir>/agent-detection/`；None = 只用内嵌 manifest）。
    pub fn new(logf: Logf, state_dir: Option<&std::path::Path>) -> Arc<Self> {
        let cfg = TermConfig::from_env();
        warn_invalid_term_env(&logf);
        let mut manifests = None;
        if cfg.detect {
            let override_dir = state_dir.map(|d| d.join(super::manifest::OVERRIDE_DIR_NAME));
            let l = manifest::Loader::new(override_dir.as_deref());
            for w in l.warnings() {
                logf(&format!("term: ⚠️ 检测规则加载告警：{w}"));
            }
            let desc = match &override_dir {
                Some(d) => d.display().to_string(),
                None => "无（只用内嵌）".to_string(),
            };
            logf(&format!("term: 检测规则已加载 {} 份（覆盖目录 {}）", l.ids().len(), desc));
            manifests = Some(l);
        }
        let registry = SessionRegistry::new(cfg.max_sessions, cfg.max_clients);
        let svc = Arc::new(TermService {
            cfg,
            logf,
            state: Mutex::new(State {
                registry,
                sessions: HashMap::new(),
                manifests,
            next_sess_gen: 1,
                metadata_revision: 1,
            }),
            stop: Arc::new(AtomicBool::new(false)),
            leg_missing_input_drops: AtomicU64::new(0),
            active_conns: Arc::new(AtomicUsize::new(0)),
            conn_over_cap: AtomicU64::new(0),
            metadata_changed: Condvar::new(),
            subscriptions: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            svc_id: next_svc_id(),
        });
        // sample 线程（服务级 1s 一拍；Go sampleLoop）
        let tick_svc = Arc::clone(&svc);
        std::thread::Builder::new()
            .name("term-sample".into())
            .spawn(move || tick_svc.sample_loop())
            .ok();
        svc
    }

    /// 会话数上限（`HOMEWAY_TERM_MAX_SESSIONS`，缺省 16）——服务入口容量 = 它 + K
    /// （M3 §1.7 设计门 2-4：term 今天**没有**连接级在册闸，入口容量按会话上限 + K 取，
    /// 是**新引入的连接级上限**，行为变化见 `docs/reviews/M3-design.md` §8.2-16）。
    pub fn max_sessions(&self) -> usize {
        self.cfg.max_sessions
    }

    /// **连接级在册上限**（= 会话上限 + `INTAKE_K`，缺省 16+4=20；§1.7 设计门 2-4）。
    ///
    /// 代码门 r18（C2-1）的整改：S2 只把该值用作**出口 intake 的队列容量**（取出即释放名额），
    /// 而 term 的 accept 循环对每条连接 spawn 一个 `term-conn` 线程、**从不计数** ⇒ 登记里
    /// 「20 = 新引入的连接级上限，防一条设备开满 bidi 流把 term 线程数打成无界」当时是空头承诺。
    /// 现在 accept 处**原子占名额**、线程退出即归还（含 panic），超限 ⇒ 收线 + 一行 + 计数。
    pub fn conn_capacity(&self) -> usize {
        homeway_quic::tuning::service_defaults::intake_capacity(self.cfg.max_sessions)
    }

    /// 当刻连接级在册数（观测面；测试判据同源）。
    pub fn active_conns(&self) -> usize {
        self.active_conns.load(Ordering::Relaxed)
    }

    /// 连接级超限被收线的累计（观测面）。
    pub fn conn_over_cap(&self) -> u64 {
        self.conn_over_cap.load(Ordering::Relaxed)
    }

    /// **受理一条连接**（两源共用；连接级闸先于 spawn）。
    ///
    /// 超限 ⇒ **收线**（普通 close：客户端见 EOF，与「服务未启用」同面）+ 节流行 + 计数；
    /// 不排队（排队会把「已受理但无会话」的连接与在册语义搅在一起；QUIC 侧还有 intake
    /// 队列作为第二道缓冲）。
    fn serve_one(self: &Arc<Self>, stream: UnixStream) {
        let cap = self.conn_capacity();
        // 先占名额（占位发生在 spawn 之前 ⇒ 上限不被 spawn 延迟漏掉）
        let mut cur = self.active_conns.load(Ordering::Relaxed);
        loop {
            if cur >= cap {
                let n = self.conn_over_cap.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 3 || n.is_multiple_of(100) {
                    (*self.logf)(&format!(
                        "term: ⚠️ 连接超限（在册 {cur}/{cap}）—— 收线（连接级上限；M3 §1.7 设计门 2-4；第 {n} 次）"
                    ));
                }
                drop(stream); // 普通 close ⇒ 对端 EOF（不占线程、不占会话）
                return;
            }
            if self
                .active_conns
                .compare_exchange_weak(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
            cur = self.active_conns.load(Ordering::Relaxed);
        }
        let svc = Arc::clone(self);
        let n = Arc::clone(&self.active_conns);
        let spawned = std::thread::Builder::new()
            .name("term-conn".into())
            .spawn(move || {
                // 名额随线程退出归还（含 panic / `guard_thread` 的单连接隔离面）
                let _guard = ConnGuard { n };
                // F7：单连接隔离——panic 只 drop 该连接（stream 随闭包 drop）
                let _ = guard_thread(ThreadRole::Conn, "", &svc.logf, || {
                    svc.serve_conn(stream)
                });
            });
        if let Err(e) = spawned {
            self.active_conns.fetch_sub(1, Ordering::Relaxed); // 线程未起 ⇒ 名额立即归还
            crate::syncutil::log_spawn_failed(&self.logf, "term-conn", &e, "连接被丢弃（名额已归还）");
        }
    }

    /// 登录 shell 文本（就绪行用）。
    pub fn shell_text(&self) -> String {
        super::pty::login_shell()
    }

    /// 历史窗口文本（就绪行用；Go `%dKiB`）。
    pub fn history_text(&self) -> String {
        format!("{}KiB", self.cfg.history >> 10)
    }

    /// 本构建能力位文本（就绪行用；Go FeaturesText——本面恒全开）。
    pub fn features_text(&self) -> &'static str {
        "list,replay,modes,agent,title,surface"
    }

    /// 服务端 vt 现状文本（就绪行用；HOMEWAY_TERM_VT 逃生口的判据面）。
    pub fn vt_text(&self) -> &'static str {
        if vt_disabled_by_env() {
            "off（HOMEWAY_TERM_VT）"
        } else {
            "on"
        }
    }

    /// UDS 监听循环（每连接一线程；engine 挂在 term.sock 上；阻塞 accept 形态——
    /// 测试面用；engine 用 [`Self::serve_stoppable`] 纳入 stop_flags 收口）。
    pub fn serve(self: &Arc<Self>, ln: UnixListener) {
        for conn in ln.incoming() {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            match conn {
                Ok(stream) => self.serve_one(stream),
                Err(_) => return, // listener 已关
            }
        }
    }

    /// 同 [`Self::serve`]，但 accept 走**两源入口**（[`ServiceIntake`]）+ 停止位轮询——
    /// 服务收工时监听线程可退出（不陪跑到进程结束；Go Shutdown 里的 `s.termLn.Close()` 同效）。
    ///
    /// **M3 S2 的重写点（设计 §2.2）**：形参 `UnixListener → ServiceIntake`，poll 目标改成
    /// intake 登记的**就绪 fd 集**（⑤：UDS 监听 fd + QUIC 唤醒读端）——两条性质逐条保住：
    /// ①「poll 到达即 accept——**无 200ms 空闲延迟**」（评审 P7；唤醒面由 intake 的
    /// 自唤醒管道承担，QUIC 入队写 1B 即刻可读）；②停止位在窗内可查（200ms 节拍不变）。
    /// `ServiceIntake::from_listener` = 改前的单 UDS 形态（既有 P7 用例走它，语义零改）。
    pub fn serve_stoppable(self: &Arc<Self>, intake: ServiceIntake, stop: Arc<AtomicBool>) {
        loop {
            if stop.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
                return;
            }
            // poll 就绪 fd 集（连接**到达即返回**——纯 sleep 轮询会给空闲期连接加
            // 平均 100ms 延迟；200ms 只是空闲醒来看停止位的节拍，评审 P7）
            let mut pfds: Vec<libc::pollfd> = intake
                .ready_fds()
                .into_iter()
                .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
                .collect();
            let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 200) };
            if r < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if r == 0 {
                continue; // 空闲：只查停止位
            }
            match intake.accept() {
                Ok(stream) => self.serve_one(stream),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => return,
            }
        }
    }

    /// 关停服务：全部会话 ENDED(service_stopped) + 收尸（不影响其它服务）。
    pub fn close(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.metadata_changed.notify_all();
        let sessions: Vec<(String, u64)> = {
            let st = self.lock_state();
            st.registry.session_names().into_iter().filter_map(|name| {
                st.sessions.get(name).map(|rt| (name.to_string(), rt.gen))
            }).collect()
        };
        // 并发收工（Go FIX-33：finish 每条会话最多等子进程 2s，串行收 16 条最坏 32s——
        // 关停路径不该被线性放大）
        std::thread::scope(|scope| {
            for (name, sess_gen) in &sessions {
                scope.spawn(|| self.finish_session(name, *sess_gen, FinishReason::ServiceStopped));
            }
        });
    }

    // ---- 连接处理（Go ServeConn）----

    fn serve_conn(self: &Arc<Self>, stream: UnixStream) {
        let mut io = FrameIo::new(stream);
        if io.write_frame(Op::GREETING, &frames::enc_greeting(), WRITE_TIMEOUT).is_err() {
            return;
        }
        let first = match io.read_frame_deadline(HELLO_TIMEOUT) {
            Ok(f) => f,
            Err(_) => return,
        };
        match first.op {
            Op::SUBSCRIBE => self.serve_subscription(first, io),
            Op::LIST => {
                let json = self.list_json();
                let _ = io.write_frame(Op::LIST, json.as_bytes(), WRITE_TIMEOUT);
            }
            Op::EXPLAIN => {
                let name = match dec_name_or(&first) {
                    Ok(n) => n,
                    Err(payload) => {
                        let _ = io.write_frame(Op::ERROR, &payload, WRITE_TIMEOUT);
                        return;
                    }
                };
                match self.explain_json(&name) {
                    Ok(out) => {
                        let _ = io.write_frame(Op::EXPLAIN, out.as_bytes(), WRITE_TIMEOUT);
                    }
                    Err(e) => {
                        let _ =
                            io.write_frame(Op::ERROR, &frames::enc_error(e.code.as_str(), &e.msg), WRITE_TIMEOUT);
                    }
                }
            }
            Op::KILL => {
                let name = match dec_name_or(&first) {
                    Ok(n) => n,
                    Err(payload) => {
                        let _ = io.write_frame(Op::ERROR, &payload, WRITE_TIMEOUT);
                        return;
                    }
                };
                match self.kill(&name) {
                    Ok(()) => {
                        let _ = io.write_frame(Op::OK, &[], WRITE_TIMEOUT);
                    }
                    Err(e) => {
                        let _ =
                            io.write_frame(Op::ERROR, &frames::enc_error(e.code.as_str(), &e.msg), WRITE_TIMEOUT);
                    }
                }
            }
            Op::CREATE => {
                // 创建不接入（任务 6.2）：不动 PTY 尺寸、不产生腿、不触发哨兵/焦点
                let (flags, name) = match frames::dec_create(&first.payload) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = io
                            .write_frame(Op::ERROR, &frames::enc_error("bad_create", &e.to_string()), WRITE_TIMEOUT);
                        return;
                    }
                };
                if !valid_name(&name) {
                    let _ = io.write_frame(
                        Op::ERROR,
                        &frames::enc_error("invalid_name", "会话名只能是 [A-Za-z0-9._-]{1,64}"),
                        WRITE_TIMEOUT,
                    );
                    return;
                }
                match self.create_only(&name, flags & create_flags::REUSE_IF_EXISTS != 0) {
                    Ok(()) => {
                        let _ = io.write_frame(Op::OK, &[], WRITE_TIMEOUT);
                    }
                    Err(e) => {
                        let _ =
                            io.write_frame(Op::ERROR, &frames::enc_error(e.code.as_str(), &e.msg), WRITE_TIMEOUT);
                    }
                }
            }
            Op::HELLO => self.serve_hello(first, io),
            op => {
                let _ = io.write_frame(
                    Op::ERROR,
                    &frames::enc_error("bad_op", &format!("首帧必须是 HELLO/LIST/KILL/CREATE（收到 0x{:02x}）", op.0)),
                    WRITE_TIMEOUT,
                );
            }
        }
    }

    /// HELLO：能力协商/版本门 → attachOrCreate → 注册腿 + 写者 + 读循环。
    fn serve_hello(self: &Arc<Self>, hello: Frame, mut io: FrameIo) {
        let (cols, rows, flags, name, tail) = match frames::dec_hello(&hello.payload) {
            Ok(v) => v,
            Err(e) => {
                let _ = io.write_frame(Op::ERROR, &frames::enc_error("bad_hello", &e.to_string()), WRITE_TIMEOUT);
                return;
            }
        };
        let ht = match frames::dec_hello_tail(tail) {
            Ok(t) => t,
            Err(e) => {
                let _ = io.write_frame(Op::ERROR, &frames::enc_error("bad_capability", &e.to_string()), WRITE_TIMEOUT);
                return;
            }
        };
        // 服务端版本门（FIX-29）：声明版本 ≠ 本出口 ⇒ 拒腿 + 可行动文案
        if ht.ver != frames::PROTO_VER {
            let _ = io.write_frame(
                Op::ERROR,
                &frames::enc_error(
                    "term_version",
                    &format!(
                        "客户端终端协议版本 {} 与本出口 {} 不符：请把 App / homeway term 与出口升到同一版本",
                        ht.ver,
                        frames::PROTO_VER
                    ),
                ),
                WRITE_TIMEOUT,
            );
            return;
        }
        let kind = match ht.caps & (frames::caps::SURFACE | frames::caps::RAW_TERMINAL) {
            frames::caps::SURFACE => LegKind::App,
            frames::caps::RAW_TERMINAL => LegKind::Host,
            _ => unreachable!("当前HELLO已校验终端类型"),
        };
        let surface = kind == LegKind::App;
        let key_flavor = if ht.caps & frames::caps::KEY_ALT_NO_ESC_PREFIX != 0 {
            super::keyenc::KeyFlavor::AltNoEscPrefix
        } else {
            super::keyenc::KeyFlavor::AltEscPrefix
        };
        if !valid_name(&name) {
            let _ = io.write_frame(
                Op::ERROR,
                &frames::enc_error("invalid_name", "会话名只能是 [A-Za-z0-9._-]{1,64}"),
                WRITE_TIMEOUT,
            );
            return;
        }
        let create = flags & hello_flags::CREATE != 0;
        let only_if_absent = flags & hello_flags::ONLY_IF_ABSENT != 0;
        let takeover = flags & hello_flags::TAKEOVER != 0;
        let observer = flags & hello_flags::OBSERVER != 0;
        if observer && (!surface || takeover) {
            let _ = io.write_frame(Op::ERROR, &frames::enc_error("bad_hello", "观察接入只支持 surface，且不能同时显式接管"), WRITE_TIMEOUT);
            return;
        }
        if Size::exceeds_cell_budget(cols, rows) {
            let _ = io.write_frame(Op::ERROR, &frames::enc_error("bad_hello", "终端视口超过 131072 格上限，请缩小网格"), self.cfg.write_timeout);
            return;
        }
        if let Err(e) = self.attach_or_create(&name, cols, rows, create, only_if_absent) {
            let _ = io.write_frame(Op::ERROR, &frames::enc_error(e.code.as_str(), &e.msg), WRITE_TIMEOUT);
            return;
        }
        // surface 腿门：本会话无 vt ⇒ 明确报错（不静默降级）
        if surface {
            let has_vt = {
                let st = self.lock_state();
                st.sessions.get(&name).is_some_and(|s| s.vt.is_some())
            };
            if !has_vt {
                let _ = io.write_frame(
                    Op::ERROR,
                    &frames::enc_error(
                        "surface_unavailable",
                        "本出口没有服务端 vt（HOMEWAY_TERM_VT=off 或平台不支持）",
                    ),
                    WRITE_TIMEOUT,
                );
                return;
            }
        }
        // 尺寸归一（Go spawnLocked 的 80/24 缺省；HELLO 0x0 不产生退化几何——评审 L8；
        // 超限**夹取** = F1a/P0-3：`HELLO 65535x65535` 不再让 alacritty 发起 96 GiB 起
        // 的分配——分配失败走 handle_alloc_error（abort），必须在入径拦下）
        let size = Size::normalized(cols, rows);
        let clamped = !Size::is_exact(cols, rows);
        // 注册腿（全序：同实例替换 → 接管 → 腾位 → 入表即活动）
        let desc = LegDescriptor {
            client_id: ht.client_id.clone(),
            kind,
            size,
            observer,
        };
        let (out, hs, reg, sess_gen) = {
            let mut guard = self.lock_state();
            let st = &mut *guard;
            // ATTACHED/回放计划用**选举前**的会话尺寸（Go registerLegLocked 同序）
            let prev_size = st.registry.session(&name).map(|s| s.size).unwrap_or(size);
            let Some(sess_gen) = st.sessions.get(&name).map(|rt| rt.gen) else {
                return;
            };
            // 实时停滞快照（F4：淘汰排序真源 = 各腿 LegOut；服务锁内取——锁序
            // state → legout 与 end_leg 的既有取序一致，无死锁环）
            let stalled: Vec<(LegKey, Duration)> = st
                .sessions
                .get(&name)
                .map(|rt| {
                    rt.legs
                        .iter()
                        .filter_map(|l| l.out.stalled_snapshot().map(|d| (l.key, d)))
                        .collect()
                })
                .unwrap_or_default();
            let regres = st.registry.register_leg(&name, desc, takeover, now_ms(), &stalled);
            let reg = match regres {
                Ok(o) => o,
                Err(e) => {
                    let payload = frames::enc_error(e.code.as_str(), &e.msg);
                    drop(guard); // 先出锁再写错误帧
                    let _ = io.write_frame(Op::ERROR, &payload, WRITE_TIMEOUT);
                    return;
                }
            };
            let rt = st
                .sessions
                .get_mut(&name)
                .expect("注册成功的会话必在运行态（同一把锁内插入）");
            // 注册引发的腿断（替换/接管/腾位）落运行态：ENDED/裸断经各自写者送达
            for e in &reg.ended {
                apply_end_to_leg_rt(&self.logf, rt, e);
            }
            let out = Arc::new(LegOut::new());
            rt.legs.push(LegRt {
                key: reg.key,
                kind,
                key_flavor,
                size,
                skip_to: 0,
                out: Arc::clone(&out),
                surface: surface.then(SurfaceLeg::new),
                theme_known: false,
                theme: ([0, 0, 0], [0, 0, 0]),
                clip_cache: None,
            });
            self.logf(&reg.log);
            // 夹取日志（评审 1.4：只在**真发生夹取且尺寸真被应用**时打——同一超限值重复
            // 上报走「尺寸未变 ⇒ size_applied=None」天然不刷屏）
            if clamped && reg.size_applied.is_some() {
                self.logf(&format!(
                    "term: 会话 {name} 尺寸夹取 {cols}x{rows} → {size}（上限 {}x{}）",
                    Size::MAX_COLS,
                    Size::MAX_ROWS
                ));
            }
            // 接入即活动的尺寸应用（H2：注册表只改记账，PTY/vt/环 epoch 在这里跟上；
            // 哨兵不在注册路径注入——stream 统一一次）
            if let Some(sz) = reg.size_applied {
                self.logf(&format!("term: 会话 {name} 几何切换 → {sz}（腿 {key:?} 接入）", key = reg.key));
                apply_size_locked(rt, sz);
            }
            // 活动切换的主题/剪贴板回落（评审 P3：注册即活动——Go noteActivityLocked
            // 内建；新腿无上报时把会话缓存清成它的（空）值）
            apply_active_theme_locked(rt, st.registry.session(&name).and_then(|sm| sm.active));
            // ATTACHED/握手计划（锁内构建；ATTACHED 先入队——此刻腿已在表内且锁在手）
            let attached_size = if observer { rt.vt.as_ref().map(SessionVt::size).unwrap_or((prev_size.cols(), prev_size.rows())) }
                else { (prev_size.cols(), prev_size.rows()) };
            let attached = frames::enc_attached(
                attached_size.0,
                attached_size.1,
                rt.scan.modes(),
                rt.agent,
                rt.state_v2,
                &rt.name,
            );
            let hs = if surface {
                out.enqueue(WriteItem::new(Op::ATTACHED, attached), 0);
                if let Some(s) = rt.legs.last_mut().and_then(|l| l.surface.as_mut()) {
                    s.mark_need_snapshot("attach");
                }
                None
            } else {
                let (start, truncated) = rt.ring.replay_start(self.cfg.replay, self.cfg.replay_epoch);
                Some(RawHandshake {
                    attached,
                    input_modes: rt.vt.as_ref().map(SessionVt::input_mode_checkpoint).unwrap_or_default(),
                    start,
                    starts_in_alt_screen: rt.ring.replay_modes(start) & super::codec::mode_bits::ALT_SCREEN != 0,
                    end: rt.ring.written(),
                    truncated,
                    epochs: rt.ring.epochs.iter().map(|e| e.off).collect(),
                    budget: REPLAY_BUDGET,
                    nudge_focus: reg.first,
                })
            };
            (out, hs, reg, sess_gen)
        };
        // 写者线程（conn 的写半归它；读半留在本线程）。起不来 ⇒ 摘腿收线
        // （writers 计数只在 spawn 成功后 +1——评审 L6：失败的写者永不回收）。
        let wstream = match io.try_clone_stream() {
            Ok(s) => s,
            Err(_) => {
                self.logf(&format!("term: 会话 {name} 写者流克隆失败，腿收线"));
                self.end_leg(&name, reg.key, i32::MIN, "", "client_closed");
                return;
            }
        };
        let wio = FrameIo::new(wstream);
        // 记账先加后滚：自增在 spawn **之前**（spawn 后才加存在「子线程先Exited 减到
        // 0、父线程再 +1」的幽灵写者竞态——评审 P4a；自增在 spawn 前则子线程尚未
        // 存在、无竞态，Err 时回滚即可）
        {
            let mut st = self.lock_state();
            if let Some(rt) = rt_of_mut(&mut st, &name, sess_gen) {
                rt.writers += 1;
            }
        }
        let spawned = {
            let svc = Arc::clone(self);
            let tname = name.clone();
            let tkey = reg.key;
            let tout = Arc::clone(&out);
            std::thread::Builder::new()
                .name("term-leg-writer".into())
                .spawn(move || {
                    let ctx = format!("会话 {tname} ");
                    let svc2 = Arc::clone(&svc);
                    let tname2 = tname.clone();
                    let body = move || {
                        if let Some(hs) = hs {
                            svc2.run_raw_writer(&tname2, sess_gen, tkey, wio, tout, hs);
                        } else {
                            svc2.run_surface_writer(&tname2, sess_gen, tkey, wio, tout);
                        }
                    };
                    if let Some(action) = guard_thread(ThreadRole::LegWriter, &ctx, &svc.logf, body) {
                        debug_assert_eq!(action, PanicAction::BreakLeg);
                        // 裸断该腿（单腿失败不拖垮会话）+ 写者计数回收
                        // （panic 可能发生在 writer_exited 之前，不补会让运行态永驻）
                        svc.leg_write_failed(&tname, tkey, "panicked");
                        svc.writer_exited(&tname, sess_gen);
                    }
                })
        };
        if let Err(e) = spawned {
            self.logf(&format!("term: 会话 {name} 写者线程起不来（{e}）——腿收线"));
            // 与已启动写者共用减计数/回收：spawn 失败也可能晚于会话收尸。
            self.writer_exited(&name, sess_gen);
            self.end_leg(&name, reg.key, i32::MIN, "", "client_closed");
            return;
        }
        // surface 从权威 VT 快照接入，无需让程序重画。人工中间列宽会令
        // shell/TUI 输出按与 VT 不同的几何解释，永久污染主屏历史。
        // raw 字节回放仍需要原有重画哨兵（同尺寸间隔、真实尺寸变化背靠背）。
        if !surface {
            self.sentinel_repaint(&name, sess_gen, reg.size_applied.is_none());
        }
        if surface {
            let st = self.lock_state();
            if let Some(rt) = rt_of(&st, &name, sess_gen) {
                rt.wake_surface();
            }
        }
        // 读循环（连接存续期间）
        self.stream_read_loop(&name, sess_gen, reg.key, io, Arc::clone(&out));
        // 正常断开：摘腿（裸断——客户端已关）
        self.end_leg(&name, reg.key, i32::MIN, "", "client_closed");
    }

    /// 腿读循环（Go stream 的读半）：输入/尺寸/上行帧 → 会话面。
    fn stream_read_loop(
        self: &Arc<Self>,
        name: &str,
        sess_gen: u64,
        key: LegKey,
        mut io: FrameIo,
        out: Arc<LegOut>,
    ) {
        loop {
            let f = match io.read_frame() {
                Ok(f) => f,
                Err(_) => return,
            };
            match f.op {
                Op::DATA => {
                    let (pty, discard_reply) = {
                        let mut st = self.lock_state();
                        if rt_of(&st, name, sess_gen).is_some_and(|rt| rt.paste.is_some()) {
                            out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_input", "另一个客户端正在粘贴，请稍后重试")), self.cfg.queue_bytes);
                            continue;
                        }
                        // 非用户操作的自动上行不记活动：① `?1003` hover 流（鼠标划过
                        // 窗口不点击）；② 终端应答（本地终端对程序查询的自动回投——
                        // 双 raw 腿下应答在两腿间搬几何成反馈环）；③ 焦点**失去**
                        // （`?1004` 的 focus-out——离开窗口不是使用它，且焦点切换的
                        // out/in 经两条腿上行、到达顺序不保证，out 记活动会在乱序时
                        // 把几何翻回刚离开的窗口）。三者都不搬几何、不动 active
                        // （判定保守，识别不出的字节按真输入照记；判据变更已登记）。
                        let is_reply = pure_terminal_reply(&f.payload);
                        let sz = if pure_mouse_motion(&f.payload)
                            || is_reply
                            || pure_focus_out(&f.payload)
                            || (st.registry.leg_is_observer(name, key) && f.payload == b"\x1b[I")
                        {
                            None
                        } else {
                            st.registry.note_activity(name, key, now_ms())
                        };
                        let active = st.registry.session(name).and_then(|s| s.active);
                        let Some(rt) = rt_of_mut(&mut st, name, sess_gen) else { return };
                        // 已被收尾/腾位的腿不得再向 PTY 注入（评审 H3：写者收线后
                        // 读循环可能还有在途帧）
                        if !rt.legs.iter().any(|l| l.key == key) {
                            return;
                        }
                        // 应答让位收窄到 active 腿（判据变更 2026-10-14）：多 raw 腿
                        // 在场时程序的每次查询会收到多个矛盾答案（两套颜色/像素尺寸/
                        // 能力表，程序取哪个取决于到达顺序）——**非 active 腿的纯应答
                        // 帧丢弃**（不写 PTY），active 腿照常透传；hover/focus-out
                        // 不丢（程序需要焦点/悬停事件，丢弃破坏其状态）。已知代价：
                        // 查询与应答间 active 切换时该轮查询程序侧超时（TUI 有降级）。
                        let discard_reply = is_reply && response_owner(rt, active) != Some(key);
                        if discard_reply {
                            rt.replies_dropped += 1;
                            let n = rt.replies_dropped;
                            if n <= 3 || n.is_multiple_of(100) {
                                self.logf(&format!(
                                    "term: 会话 {name} 丢弃非活动腿应答 {n} 次（多腿应答竞态防护）"
                                ));
                            }
                        }
                        apply_active_theme_locked(rt, active);
                        if let Some(sz) = sz {
                            // 几何切换观测（多腿异宽排查）：触发帧的字节证据随行打出
                            //——hover/应答/focus-out 修复后仍跳变时，日志直接指认搬几何者。
                            let hex: String =
                                f.payload.iter().take(48).map(|b| format!("{b:02x}")).collect();
                            self.logf(&format!(
                                "term: 会话 {name} 几何切换 → {sz}（腿 {key:?} 输入 {}B: {hex}）",
                                f.payload.len()
                            ));
                            apply_size_locked(rt, sz);
                            if rt.legs.iter().any(|l| l.key == key && l.surface.is_none()) {
                                self.sentinel_repaint_locked(rt, false);
                            }
                        }
                        (Arc::clone(&rt.pty), discard_reply)
                    };
                    if discard_reply {
                        continue; // 非 active 腿的应答已丢弃（锁内计数 + 节流日志）
                    }
                    if !f.payload.is_empty() && !pty.write_input(&f.payload) {
                        return; // PTY 写失败：收尾走 client_closed 同款摘腿
                    }
                }
                Op::RESIZE => {
                    let (cols, rows) = match frames::dec_resize(&f.payload) {
                        Ok(v) => v,
                        Err(e) => {
                            out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_resize", &e.to_string())), 0);
                            continue;
                        }
                    };
                    if cols != 0 && rows != 0 && Size::exceeds_cell_budget(cols, rows) {
                        out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_resize", "终端视口超过 131072 格上限，请缩小网格")), 0);
                        continue;
                    }
                    // F1b：`RESIZE 0×0` 忽略本次上报（Go 的会话尺寸写点在 0 门**之后**；
                    // 旧实现先写会话几何再被 apply 的 0 门放空 ⇒ 几何被污染成 0×0，
                    // LIST/ATTACHED/surface 体全 0 而格流仍按 vt 宽编 = 客户端错位）。
                    // 超限夹取（F1a）：不发起巨型分配。
                    let Some(size) = Size::from_report(cols, rows) else {
                        let mut st = self.lock_state();
                        if let Some(rt) = rt_of_mut(&mut st, name, sess_gen) {
                            rt.zero_resize_ignored += 1;
                            let n = rt.zero_resize_ignored;
                            if n <= 3 || n.is_multiple_of(100) {
                                self.logf(&format!(
                                    "term: 会话 {name} 忽略 RESIZE 0×0 上报 {n} 次（会话几何保持）"
                                ));
                            }
                        }
                        continue;
                    };
                    let clamped = !Size::is_exact(cols, rows);
                    let mut st = self.lock_state();
                    let _ = st.registry.leg_resize(name, key, size);
                    let sz = st.registry.note_resize_activity(name, key, now_ms());
                    let active = st.registry.session(name).and_then(|s| s.active);
                    if let Some(rt) = rt_of_mut(&mut st, name, sess_gen) {
                        // 腿尺寸镜像（LegRt.size）无条件跟进——会话尺寸不变时也要记，
                        // 后续他腿引发的几何变化据此判「本腿 ≠ 会话」。
                        if let Some(l) = rt.legs.iter_mut().find(|l| l.key == key) {
                            l.size = size;
                        }
                        apply_active_theme_locked(rt, active);
                        if let Some(sz) = sz {
                            self.logf(&format!(
                                "term: 会话 {name} 几何切换 → {sz}（腿 {key:?} RESIZE 上报）"
                            ));
                            apply_size_locked(rt, sz);
                            if rt.legs.iter().any(|l| l.key == key && l.surface.is_none()) {
                                self.sentinel_repaint_locked(rt, false);
                            }
                            if clamped {
                                self.logf(&format!(
                                    "term: 会话 {name} 尺寸夹取 {cols}x{rows} → {sz}（上限 {}x{}）",
                                    Size::MAX_COLS,
                                    Size::MAX_ROWS
                                ));
                            }
                        }
                    }
                }
                // surface 族上行帧只认 surface 腿（Go 同款 `if client.surface` 门——
                // raw 腿可注入按键/抢占 FETCH 应答，评审 A4）
                Op::INPUT if self.leg_is_surface(name, key) => {
                    self.handle_input(name, sess_gen, key, &f.payload, &out)
                }
                Op::THEME if self.leg_is_surface(name, key) => self.handle_theme(name, key, &f.payload),
                Op::CLIPBOARD if self.leg_is_surface(name, key) => {
                    self.handle_clipboard_answer(name, key, &f.payload)
                }
                Op::FETCH_ROWS if self.leg_is_surface(name, key) => {
                    self.handle_fetch_rows(name, key, &f.payload, &out)
                }
                Op::FETCH_SNAPSHOT if self.leg_is_surface(name, key) => {
                    self.handle_fetch_snapshot(name, key)
                }
                // 非 surface 腿的 surface 族帧：**静默丢弃**（Go 只有 `if client.surface`
                // 无 else——评审 P5：多回一帧 ERROR 是 Go 没有的行为）
                Op::INPUT | Op::THEME | Op::CLIPBOARD | Op::FETCH_ROWS | Op::FETCH_SNAPSHOT => {}
                Op::KILL => {
                    let name_k = match frames::dec_name(&f.payload) {
                        Ok(n) => n,
                        Err(e) => {
                            out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_name", &e.to_string())), 0);
                            continue;
                        }
                    };
                    match self.kill(&name_k) {
                        Ok(()) => {
                            out.enqueue(WriteItem::new(Op::OK, Vec::new()), 0);
                        }
                        Err(e) => {
                            out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error(e.code.as_str(), &e.msg)), 0);
                        }
                    }
                }
                Op::LIST => {
                    let json = self.list_json();
                    out.enqueue(WriteItem::new(Op::LIST, json.into_bytes()), 0);
                }
                Op::EXPLAIN => {
                    let name_e = match frames::dec_name(&f.payload) {
                        Ok(n) => n,
                        Err(e) => {
                            out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_name", &e.to_string())), 0);
                            continue;
                        }
                    };
                    match self.explain_json(&name_e) {
                        Ok(json) => {
                            out.enqueue(WriteItem::new(Op::EXPLAIN, json.into_bytes()), 0);
                        }
                        Err(e) => {
                            out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error(e.code.as_str(), &e.msg)), 0);
                        }
                    }
                }
                op => {
                    // 错误回执也走腿队列（每腿唯一写者 = 帧组原子性）
                    out.enqueue(
                        WriteItem::new(Op::ERROR, frames::enc_error("bad_op", &format!("未知帧 0x{:02x}", op.0))),
                        0,
                    );
                }
            }
        }
    }

    // ---- 上行帧处理（surface 族）----

    /// 抽象输入：按 vt 真实模式编码写 PTY（任务 2.7；输入 = 活动，不注入哨兵）。
    fn handle_input(self: &Arc<Self>, name: &str, sess_gen: u64, key: LegKey, payload: &[u8], out: &Arc<LegOut>) {
        let ev = match frames::dec_input(payload) {
            Ok(e) => e,
            Err(e) => {
                out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_input", &e.to_string())), 0);
                return;
            }
        };
        let (pty, encoded) = {
            let mut st = self.lock_state();
            let observer = st.registry.leg_is_observer(name, key);
            let inactive = st.registry.session(name).is_none_or(|session| session.active != Some(key));
            if observer && inactive && matches!(&ev, frames::InputEvent::Text { flags, text }
                if flags & frames::text_bits::PASTE == 0 && pure_terminal_reply(text.as_bytes())) {
                if let Some(rt) = rt_of_mut(&mut st, name, sess_gen) {
                    rt.replies_dropped += 1;
                    let n = rt.replies_dropped;
                    if n <= 3 || n.is_multiple_of(100) {
                        self.logf(&format!("term: 会话 {name} 丢弃非活动腿应答 {n} 次（多腿应答竞态防护）"));
                    }
                }
                return;
            }
            if rt_of(&st, name, sess_gen).and_then(|rt| rt.paste.as_ref()).is_some_and(|paste| paste.owner != key) {
                out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_input", "另一个客户端正在粘贴，请稍后重试")), self.cfg.queue_bytes);
                return;
            }
            if rt_of(&st, name, sess_gen).is_some_and(|rt| rt.paste.is_some())
                && !matches!(ev, frames::InputEvent::Text { .. }) { return; }
            let passive = if observer {
                !observer_input_is_activity(&ev)
            } else {
                matches!(ev, frames::InputEvent::Focus { gained: false }
                    | frames::InputEvent::Mouse { action: 2, button: 0, .. }
                    | frames::InputEvent::Key { action: 0, .. })
            };
            let sz = if passive { None } else { st.registry.note_activity(name, key, now_ms()) };
            let active = st.registry.session(name).and_then(|s| s.active);
            let Some(rt) = rt_of_mut(&mut st, name, sess_gen) else { return };
            apply_active_theme_locked(rt, active);
            if let Some(sz) = sz {
                // 输入也可能改会话尺寸（另一条不同尺寸的腿刚改过——FIX-26），但不注入哨兵
                apply_size_locked(rt, sz);
            }
            if rt.stopped.load(Ordering::Relaxed) {
                return;
            }
            // F1：按腿取本腿键编码口径（与 `leg_is_surface` 同形态）。查不到腿 =
            // `end_leg` 竞态 ⇒ 丢弃该输入 + 计数；任何路径不得推断出口宿主平台
            //（防「默认宿主隐式回潮」——纪律见设计 F1-③）。
            let leg_flavor = rt.legs.iter().find(|l| l.key == key).map(|l| l.key_flavor);
            let Some(leg_flavor) = leg_flavor else {
                // 代码门 L5：丢弃面可观测（首 1 次 + 每 100 次——有界、可归因）
                let n = self.leg_missing_input_drops.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n.is_multiple_of(100) {
                    self.logf(&format!(
                        "term: 会话 {name} 收到无主腿输入（腿已断——end_leg 竞态），已丢弃 n={n}"
                    ));
                }
                return;
            };
            let Some(vt) = rt.vt.as_ref() else { return };
            let enc = match &ev {
                frames::InputEvent::Key { key, mods, action, text } => {
                    let Some(action) = super::keyenc::KeyAction::from_wire(*action) else {
                        return;
                    };
                    vt.encode_key(
                        &super::keyenc::KeyEvent {
                            key: super::keyenc::Key(*key),
                            action,
                            mods: super::keyenc::Mods(*mods),
                            text,
                            composing: false,
                        },
                        leg_flavor,
                    )
                }
                frames::InputEvent::Text { flags, text } => {
                    let paste = flags & frames::text_bits::PASTE != 0;
                    let more = flags & frames::text_bits::MORE != 0;
                    let cont = flags & frames::text_bits::CONT != 0;
                    let bracketed = rt.paste.as_ref().map(|paste| paste.bracketed).unwrap_or(paste && vt.modes().bracketed_paste);
                    if cont != rt.paste.as_ref().is_some_and(|pending| pending.owner == key) {
                        out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_input", "粘贴分片顺序错误")), self.cfg.queue_bytes);
                        return;
                    }
                    if more || cont {
                        let pending = rt.paste.get_or_insert_with(|| PasteTransaction {
                            owner: key, bracketed, updated: Instant::now(), bytes: Vec::new(),
                        });
                        if pending.bytes.len().saturating_add(text.len()) > 1 << 20 {
                            rt.paste = None;
                            out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_input", "粘贴超过 1MiB 上限")), self.cfg.queue_bytes);
                            return;
                        }
                        pending.bytes.extend_from_slice(text.as_bytes());
                        pending.updated = Instant::now();
                        if more {
                            Vec::new()
                        } else {
                            let complete = rt.paste.take().expect("paste transaction");
                            super::keyenc::encode_paste_part(&complete.bytes, complete.bracketed, true, true).unwrap_or_default()
                        }
                    } else if !bracketed {
                        text.clone().into_bytes()
                    } else {
                        super::keyenc::encode_paste_part(text.as_bytes(), true, true, true)
                            .unwrap_or_default()
                    }
                }
                frames::InputEvent::Mouse { action, button, mods, x, y } => {
                    let Some(action) = super::keyenc::MouseAction::from_wire(*action) else {
                        return;
                    };
                    vt.encode_mouse(&super::keyenc::MouseEvent {
                        action,
                        button: super::keyenc::MouseButton(*button),
                        mods: super::keyenc::Mods(*mods),
                        x: *x,
                        y: *y,
                    })
                }
                frames::InputEvent::Focus { gained } => {
                    if !vt.modes().focus_events {
                        Vec::new() // 程序没开焦点上报：写进去就是垃圾字节
                    } else {
                        super::keyenc::encode_focus(*gained)
                    }
                }
            };
            (Arc::clone(&rt.pty), enc)
        };
        if !encoded.is_empty() && !pty.write_input(&encoded) {
            self.end_leg(name, key, i32::MIN, "", "ptmx_write_failed");
        }
    }

    /// 主题上报：记到腿上，active 腿的主题落到会话 vt。
    fn handle_theme(&self, name: &str, key: LegKey, payload: &[u8]) {
        let Ok((fg, bg, _dark)) = super::codec::dec_theme(payload) else {
            return; // 主题是尽力而为的通道：坏帧不报错
        };
        let mut st = self.lock_state();
        let is_active = st.registry.session(name).is_some_and(|s| s.active == Some(key));
        let Some(rt) = st.sessions.get_mut(name) else { return };
        if let Some(l) = rt.legs.iter_mut().find(|l| l.key == key) {
            l.theme_known = true;
            l.theme = (fg, bg);
        }
        if is_active {
            if let Some(vt) = rt.vt.as_mut() {
                vt.set_default_colors(fg, bg);
            }
        }
    }

    /// 客户端对剪贴板读请求的应答：记缓存，active 腿的缓存即读请求的应答源。
    fn handle_clipboard_answer(&self, name: &str, key: LegKey, payload: &[u8]) {
        let Ok(text) = super::codec::dec_clipboard_answer(payload) else {
            return;
        };
        let text = String::from_utf8_lossy(&text[..text.len().min(CLIP_MAX_BYTES)]).into_owned();
        let mut st = self.lock_state();
        let is_active = st.registry.session(name).is_some_and(|s| s.active == Some(key));
        let Some(rt) = st.sessions.get_mut(name) else { return };
        if let Some(l) = rt.legs.iter_mut().find(|l| l.key == key) {
            l.clip_cache = Some(text.clone());
        }
        if is_active {
            rt.clip_cache = Some(text);
        }
    }

    /// FETCH-ROWS：锁内取行、锁外建帧入队（应答走同一队列——帧组原子性）。
    fn handle_fetch_rows(self: &Arc<Self>, name: &str, key: LegKey, payload: &[u8], out: &Arc<LegOut>) {
        let mut req = match super::codec::dec_fetch_rows_req(payload) {
            Ok(r) => r,
            Err(e) => {
                out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_fetch", &e.to_string())), 0);
                return;
            }
        };
        if req.count > FETCH_ROWS_MAX {
            req.count = FETCH_ROWS_MAX;
        }
        let built = {
            let mut guard = self.lock_state();
            let st = &mut *guard;
            let Some(rt) = st.sessions.get_mut(name) else { return };
            if rt.stopped.load(Ordering::Relaxed) {
                None
            } else if let Some(vt) = rt.vt.as_mut() {
                let (cols, rows) = vt.size();
                let geom = Size::normalized(cols, rows);
                let surface = rt
                    .legs
                    .iter()
                    .find(|l| l.key == key)
                    .and_then(|l| l.surface.as_ref())
                    .map(|s| (s.revision, s.seq))
                    .unwrap_or_default();
                let epoch = vt.history_epoch();
                if epoch != req.history_epoch {
                    if let Some(leg) = rt.legs.iter_mut().find(|leg| leg.key == key) {
                        if let Some(surface) = leg.surface.as_mut() { surface.mark_need_snapshot("client"); }
                    }
                    rt.wake_surface();
                    return;
                }
                let wire_budget = if self.cfg.queue_bytes == 0 { self.cfg.pending_cap } else {
                    self.cfg.pending_cap.min(self.cfg.queue_bytes.saturating_sub(self.cfg.queue_bytes / 1000 + 128))
                };
                let (rows_enc, count) = bounded_history_rows(vt, req.from, req.count as usize, wire_budget.saturating_sub(64));
                Some((geom, surface, epoch, vt.history_base(), rows_enc, count))
            } else {
                None
            }
        };
        let Some((geom, (revision, seq), history_epoch, history_base, rows_enc, count)) = built else {
            out.enqueue(
                WriteItem::new(Op::ERROR, frames::enc_error("surface_unavailable", "本会话没有服务端 vt")),
                0,
            );
            return;
        };
        let reply = super::codec::FetchRowsReply {
            revision,
            cols: geom.cols(),
            rows: geom.rows(),
            seq,
            history_epoch,
            history_base,
            from: req.from,
            count,
            row_bytes: rows_enc,
        };
        let gz = super::codec::gzip_bytes(&super::codec::enc_fetch_rows_reply(&reply));
        let items: Vec<WriteItem> = super::codec::fragment_payload(&gz)
            .into_iter()
            .map(|frag| WriteItem::new(Op::FETCH_ROWS, frag))
            .collect();
        let hit = !reply.row_bytes.is_empty(); // Go noteFetchRows(len(enc)>0)：判行字节非空
        let cap = self.cfg.queue_bytes;
        let ok = {
            let st = self.lock_state();
            match st.sessions.get(name).and_then(|rt| rt.legs.iter().find(|l| l.key == key)) {
                Some(l) => l.out.enqueue_group(items, cap),
                None => false,
            }
        };
        let mut st = self.lock_state();
        if let Some(rt) = st.sessions.get_mut(name) {
            if let Some(l) = rt.legs.iter_mut().find(|l| l.key == key) {
                if let Some(s) = l.surface.as_mut() {
                    if ok {
                        if hit {
                            s.stats.fetch_hits += 1;
                        } else {
                            s.stats.fetch_miss += 1;
                        }
                    } else {
                        s.mark_need_snapshot("queue_overflow");
                    }
                }
            }
        }
    }

    /// FETCH-SNAPSHOT：revision 断档/病态补丁被拒后客户端要全量。
    fn handle_fetch_snapshot(&self, name: &str, key: LegKey) {
        let mut st = self.lock_state();
        let Some(rt) = st.sessions.get_mut(name) else { return };
        if let Some(l) = rt.legs.iter_mut().find(|l| l.key == key) {
            if let Some(s) = l.surface.as_mut() {
                s.mark_need_snapshot("client");
            }
        }
        rt.wake_surface();
    }

    // ---- 会话生命周期 ----

    /// HELLO 接入语义（Go attachOrCreate 四象限；创建路径先起运行态再进注册表，
    /// spawn 失败不留半截状态）。尺寸入径已归一（[`Size::normalized`]）。
    fn attach_or_create(
        self: &Arc<Self>,
        name: &str,
        cols: u16,
        rows: u16,
        create: bool,
        only_if_absent: bool,
    ) -> Result<(), TermError> {
        let size = Size::normalized(cols, rows);
        let mut st = self.lock_state();
        if st.registry.session(name).is_none() && create {
            if st.registry.session_names().len() >= self.cfg.max_sessions {
                return Err(TermError::new(
                    super::session::TermErrorCode::TooMany,
                    format!("会话数已达上限 {}，请先关闭一些会话", self.cfg.max_sessions),
                ));
            }
            self.spawn_session_locked(&mut st, name, size)?;
            // 注册表建立（80x24 归一——Go spawnLocked 同款；此后腿接入尺寸归选举）
            let result = st.registry.attach_or_create(name, size, true, false).map(|_| ());
            if result.is_ok() { self.publish_metadata(&mut st); }
            return result;
        }
        st.registry.attach_or_create(name, size, create, only_if_absent).map(|_| ())
    }

    /// `CREATE` 不接入（Go createOnly，`new -d`）：不动尺寸、不产生腿、不触发哨兵/焦点。
    fn create_only(self: &Arc<Self>, name: &str, reuse_if_exists: bool) -> Result<(), TermError> {
        let mut st = self.lock_state();
        if st.registry.session(name).is_some() {
            return st.registry.create_only(name, reuse_if_exists);
        }
        if st.registry.session_names().len() >= self.cfg.max_sessions {
            return st.registry.create_only(name, false);
        }
        self.spawn_session_locked(&mut st, name, Size::DEFAULT)?;
        let r = st.registry.attach_or_create(name, Size::DEFAULT, true, false).map(|_| ());
        if r.is_ok() {
            self.logf(&format!("term: 创建会话 {name}（不接入，默认尺寸）"));
            self.publish_metadata(&mut st);
        }
        r
    }

    /// 起一个会话（调用方持服务锁；PTY spawn 是毫秒级 fork——Go spawnLocked 同在锁内）。
    fn spawn_session_locked(
        self: &Arc<Self>,
        st: &mut State,
        name: &str,
        size: Size,
    ) -> Result<(), TermError> {
        let (cols, rows) = (size.cols(), size.rows());
        let spawned = super::pty::spawn(name, cols, rows, self.cfg.shell.as_deref()).map_err(|e| {
            TermError::new(super::session::TermErrorCode::SpawnFailed, e)
        })?;
        let (cols, rows) = (spawned.core.cols, spawned.core.rows);
        let shell = spawned.core.shell.clone();
        let pid = spawned.core.pid;
        // PTY 拆分：reader 归 pump 线程；控制面/写面分锁进共享面（见 PtyShared 注释）
        let (pty, reader) = PtyShared::new(spawned);
        let pty = Arc::new(pty);

        let (resp_tx, resp_rx) = std::sync::mpsc::sync_channel::<PtyInject>(RESP_QUEUE_LEN);
        let (clip_tx, clip_rx) = std::sync::mpsc::sync_channel::<String>(8);
        let vt = if vt_disabled_by_env() {
            self.logf(&format!("term: 会话 {name} 无服务端 vt（HOMEWAY_TERM_VT=off）→ 该会话仅 raw 原始字节模式"));
            None
        } else {
            match SessionVt::new(cols, rows, self.cfg.scrollback_lines) {
                Ok(v) => Some(v),
                // 归一后本分支**不可达**（`Size::normalized` 入径 + `pty::spawn` 的 0→80/24
                // 归一回填）：设计 §2 F1a（评审 1.7）的 raw-only 退化只对**未来直连
                // 调用点**是活路径；组件层硬拒由 vt.rs 单测直接覆盖（代码门 M1）。
                Err(e) => {
                    self.logf(&format!("term: 会话 {name} 无服务端 vt（{e}）→ 该会话仅 raw 原始字节模式"));
                    None
                }
            }
        };
        let sess_gen = st.next_sess_gen;
        st.next_sess_gen += 1;
        let mut rt = SessRt {
            name: name.to_string(),
            gen: sess_gen,
            created_ms: now_ms(),
            pty: Arc::clone(&pty),
            ring: OutputRing::new(self.cfg.history),
            scan: TermScan::new(),
            vt,
            legs: Vec::new(),
            writers: 0,
            agent: frames::agent::UNKNOWN,
            agent_label: String::new(),
            observed_cwd: None,
            state_v2: frames::state_v2::UNKNOWN,
            hygiene: agent::Hygiene::default(),
            prev_cpu: None,
            prev_quiet: 0,
            content_seq: 0,
            last_scan_seq: 0,
            last_scan_proc: String::new(),
            out_buckets: Default::default(),
            last_active_ms: now_ms(),
            sentinel_count: 0,
            last_notified: String::new(),
            clip_cache: None,
            paste: None,
            resp_tx,
            resp_dropped: Arc::new(AtomicU64::new(0)),
            clip_dropped: Arc::new(AtomicU64::new(0)),
            nudge_dropped: Arc::new(AtomicU64::new(0)),
            zero_resize_ignored: 0,
            replies_dropped: 0,
            surf_wake: Arc::new((Mutex::new(0), Condvar::new())),
            clip_tx,
            stopped: Arc::new(AtomicBool::new(false)),
        };
        rt.ring.note_size(Size::normalized(cols, rows));
        let surf_wake = Arc::clone(&rt.surf_wake);
        let stopped = Arc::clone(&rt.stopped);
        st.sessions.insert(name.to_string(), rt);
        self.logf(&format!("term: 新建会话 {name}（pid={pid} {cols}x{rows} shell={shell}）"));

        // 会话线程：pump（PTY 读）/ 应答写者 / surface 投递。
        // pump 起不来 = 无 reader（会话必死）——立即回收；另两条失败只降功能不致命
        //（应答尽力、surface 腿会被 surface_unavailable 门挡住），打告警行（评审 L6）。
        let svc = Arc::clone(self);
        let tname = name.to_string();
        let pump_spawn = std::thread::Builder::new()
            .name("term-pump".into())
            .spawn(move || {
                let ctx = format!("会话 {tname} ");
                if let Some(action) = guard_thread(ThreadRole::Pump, &ctx, &svc.logf, || {
                    svc.pump_loop(&tname, sess_gen, reader)
                }) {
                    debug_assert_eq!(action, PanicAction::FinalizePump);
                    // 主动收尾：无 reader 的会话必死（子进程可能未真退出——wait_bounded
                    // 超时内含 kill_force 兜底），不留僵尸；客户端可重建会话
                    svc.finalize_panicked_pump(&tname, sess_gen);
                }
            });
        if pump_spawn.is_err() {
            self.logf(&format!("term: 会话 {name} pump 线程起不来——立即回收"));
            st.sessions.remove(name);
            // 收尸挪出锁（调用方持服务锁——锁内不做 2s 阻塞等待；评审 P4b）
            let cleanup_logf = Arc::clone(&self.logf);
            let cleanup_name = name.to_owned();
            std::thread::spawn(move || {
                pty.kill_start();
                pty.reap_until_done(cleanup_logf.as_ref(), &cleanup_name);
            });
            return Err(TermError::new(
                super::session::TermErrorCode::SpawnFailed,
                format!("会话 {name} 的读泵线程起不来"),
            ));
        }
        let resp_pty = Arc::clone(&pty);
        let resp_stopped = Arc::clone(&stopped);
        let resp_logf = Arc::clone(&self.logf);
        let resp_name = name.to_string();
        if std::thread::Builder::new()
            .name("term-resp".into())
            .spawn(move || {
                let ctx = format!("会话 {resp_name} ");
                let inner_logf = Arc::clone(&resp_logf);
                let inner_name = resp_name.clone();
                if let Some(action) = guard_thread(ThreadRole::Resp, &ctx, &resp_logf, || {
                    Self::response_writer_loop(resp_rx, resp_pty, resp_stopped, inner_logf, inner_name)
                }) {
                    debug_assert_eq!(action, PanicAction::DropResp);
                    // 线程退出：查询应答降级（会话主体不受影响）
                }
            })
            .is_err()
        {
            self.logf(&format!("term: 会话 {name} 应答写者线程起不来（查询应答将不代答）"));
        }
        let svc = Arc::clone(self);
        let tname = name.to_string();
        if std::thread::Builder::new()
            .name("term-surface".into())
            .spawn(move || {
                let ctx = format!("会话 {tname} ");
                if let Some(action) = guard_thread(ThreadRole::Surface, &ctx, &svc.logf, || {
                    svc.surface_loop(&tname, sess_gen, clip_rx, surf_wake, stopped)
                }) {
                    debug_assert_eq!(action, PanicAction::DropSurface);
                    // surface 唯一投递面已死：全 surface 腿 finish_quit + 裸断（无 ENDED），
                    // 线程退出——app 见断连可重连
                    svc.surface_panicked(&tname, sess_gen);
                }
            })
            .is_err()
        {
            self.logf(&format!("term: 会话 {name} surface 投递线程起不来（surface 腿不可用）"));
        }
        Ok(())
    }

    /// 尺寸哨兵（外部入口）：sentinel → 真实尺寸，两次 SIGWINCH 逼 TUI 重绘。
    /// 带会话代数——注册与哨兵之间同名重建时不打新会话（评审 P8）。
    ///
    /// 两种形态：`spaced = false`（几何真变路径，现状）两跳锁内背靠背——真实 SIGWINCH
    /// 本身已足以逼重绘，合并落在终值上无害；`spaced = true`（**几何未变的 attach**）
    /// 第一跳原位、第二跳延迟 `sentinel_gap` 由独立线程执行——背靠背会被内核合并成
    /// 一次 SIGWINCH，App 读到「尺寸未变」直接跳过重绘（opencode 类差分渲染 TUI）。
    fn sentinel_repaint(self: &Arc<Self>, name: &str, sess_gen: u64, spaced: bool) {
        let base = {
            let mut guard = self.lock_state();
            let st = &mut *guard;
            if st.registry.session(name).is_none_or(|s| s.done) {
                return;
            }
            let Some(rt) = st.sessions.get_mut(name).filter(|rt| rt.gen == sess_gen) else { return };
            self.sentinel_repaint_locked(rt, spaced)
        };
        if let Some(base) = base {
            // 间隔形态：第二跳延迟执行。线程起不来 = 锁外立即兜底（释放锁后重跑
            // 五重验恢复——比锁内裸 resize 更稳）；绝不停在 sentinel 列宽上跑
            // （后果重于 KILL_GRACE 忽略 Err 的先例）。
            let svc = Arc::clone(self);
            let tname = name.to_string();
            let gap = self.cfg.sentinel_gap;
            let spawned = std::thread::Builder::new()
                .name("term-sentinel-restore".into())
                .spawn(move || {
                    std::thread::sleep(gap);
                    // panic 防护（r2 补3，guard_thread 同义的最小面）：恢复线程 panic 时
                    // 兜底再恢复一次——不留 sentinel 列宽、不静默。
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        svc.sentinel_restore(&tname, sess_gen, base)
                    }))
                    .is_err()
                    {
                        svc.logf(&format!("term: 会话 {tname} 哨兵恢复线程 panic——兜底恢复"));
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            svc.sentinel_restore(&tname, sess_gen, base)
                        }));
                    }
                });
            if let Err(e) = spawned {
                self.logf(&format!(
                    "term: 会话 {name} 哨兵恢复线程起不来（{e}）——立即恢复真实尺寸"
                ));
                self.sentinel_restore(name, sess_gen, base);
            }
        }
    }

    /// 间隔哨兵的第二跳（延迟执行）：五重验全过才恢复真实尺寸。
    fn sentinel_restore(self: &Arc<Self>, name: &str, sess_gen: u64, base: Size) {
        let mut guard = self.lock_state();
        let st = &mut *guard;
        if st.registry.session(name).is_none_or(|s| s.done) {
            return; // ① 会话不在册/已收工
        }
        let Some(rt) = st.sessions.get_mut(name).filter(|rt| rt.gen == sess_gen) else {
            return; // ② 同名重建（换代）
        };
        if rt.stopped.load(Ordering::Relaxed) {
            return; // ③ 会话已停
        }
        if rt.size() != base {
            return; // ④ 间隔期间真实 resize 已让位——不覆盖新尺寸
        }
        resize_pty_vt_locked(rt, base); // ⑤ 两者同几何恢复；同值 TIOCSWINSZ 不产生信号
    }

    /// 同上（调用方持锁 + rt 在手）。间隔形态返回 `Some(base)`（第二跳由延迟线程执行）。
    ///
    /// 不变量（恢复重验④的前提）：第一跳同步 PTY/VT——**不写 ring epoch、不改 `rt.size()`**；
    /// 若改用 `apply_size_locked` 做第一跳，重验会恒让位 ⇒ PTY 永远停在 sentinel 列宽。
    fn sentinel_repaint_locked(&self, rt: &mut SessRt, spaced: bool) -> Option<Size> {
        if rt.stopped.load(Ordering::Relaxed) {
            return None;
        }
        rt.sentinel_count += 1; // 低7 判据计数器：一次 attach 只应 +1（分档只改两跳时序）
        let size = rt.size();
        let (cols, rows) = (size.cols(), size.rows());
        let sentinel = if cols > 1 { cols - 1 } else { cols + 1 };
        resize_pty_vt_locked(rt, Size::normalized(sentinel, rows));
        if spaced {
            return Some(size);
        }
        resize_pty_vt_locked(rt, size);
        None
    }

    /// 摘腿（幂等「只摘一次」）：注册表 + 运行态 + 派生（重选举/末腿 focus-out）+ 日志。
    fn end_leg(&self, name: &str, key: LegKey, code: i32, reason: &str, why: &'static str) {
        let mut guard = self.lock_state();
        let st = &mut *guard;
        let Some(outcome) = st.registry.end_leg(name, key, code, reason, why, now_ms()) else {
            return;
        };
        let Some(rt) = st.sessions.get_mut(name) else { return };
        if rt.paste.as_ref().is_some_and(|paste| paste.owner == key) { rt.paste = None; }
        let idx = rt.legs.iter().position(|l| l.key == key);
        let mut leg_kind = outcome.end.kind;
        let mut surf_stats: Option<SurfStats> = None;
        if let Some(i) = idx {
            let l = &rt.legs[i];
            leg_kind = l.kind;
            surf_stats = l.surface.as_ref().map(|s| s.stats);
            let l = rt.legs.remove(i);
            match &outcome.end.ended {
                Some((c, r)) => {
                    l.out.finish_ended(WriteItem::new(Op::ENDED, frames::enc_ended(*c, r)));
                }
                None => l.out.finish_quit(),
            }
        }
        match surf_stats {
            Some(s) => self.logf(&format!(
                "term: 会话 {} 腿断开（kind={} 原因={}）｜快照={} 差分={} 降级={} 背压={} 队列溢出={} 编码失败={} 分片={} 下行={}B FETCH 命中={} 落空={}",
                rt.name, leg_kind.as_str(), why, s.snapshots, s.diffs, s.degrades, s.backpressure,
                s.queue_overflow, s.encode_failed, s.fragments, s.bytes_out, s.fetch_hits, s.fetch_miss
            )),
            None => {
                self.logf(&format!("term: 会话 {} 腿断开（kind={} 原因={}）", rt.name, leg_kind.as_str(), why))
            }
        }
        // afterLegsChanged 派生面
        if outcome.focus_out {
            // 末腿离开 → focus-out（TUI 停动画）。F3：入每会话 PTY 注入队列（锁内 try_send，
            // 顺序 = 状态迁移序；实际写在 response_writer_loop 锁外做——锁内不做阻塞 I/O）
            if let Some(bytes) = Self::focus_nudge_bytes(rt, false) {
                enqueue_pty_inject(rt, bytes, &self.logf);
            }
        }
        // 摘腿重选举 ⇒ 新 active 腿的主题/剪贴板回落（评审 P3：re_elected 的读者；
        // 旧腿已摘出 rt.legs，正好取到新 active）
        if outcome.re_elected.is_some() {
            let active = {
                // rt 是 st.sessions 的可变借用——active 经临时拆借（先算好再进 rt 块）
                let reg = st.registry.session(name).and_then(|sm| sm.active);
                reg
            };
            apply_active_theme_locked(rt, active);
        }
        if let Some(sz) = outcome.size_applied {
            apply_size_locked(rt, sz);
            if rt.legs.iter().any(|l| Some(l.key) == outcome.re_elected && l.surface.is_none()) {
                self.sentinel_repaint_locked(rt, false);
            }
        }
    }

    /// 焦点事件注入的**判据**（调用方持锁）：需要注入时返回字节（F3）。
    ///
    /// 仅当 TUI 开了 `?1004`（不开的程序读到这些字节只会当普通输入）。字节**不在这里写**
    /// ——写经每会话 PTY 注入队列（`resp_tx`，由 `response_writer_loop` 锁外消费），
    /// 入队由调用方在锁内 `try_send`（非阻塞）⇒ 队列序 = 状态迁移序（消除「出锁写」的
    /// 时序竞态：末腿 focus-out 与并发 attach 的 focus-in 不会交错）。
    /// 队列满时丢弃并计数（F6 观测面）；focus-in 被丢的降级 = 尺寸哨兵兜底
    /// （少数 TUI 需按键恢复），focus-out 被丢只影响省电语义。
    fn focus_nudge_bytes(rt: &SessRt, focus_in: bool) -> Option<&'static [u8]> {
        nudge_bytes_for(
            rt.stopped.load(Ordering::Relaxed),
            rt.scan.modes() & super::codec::mode_bits::FOCUS != 0,
            focus_in,
        )
    }

    /// kill 主动结束（SIGHUP → 宽限 → SIGKILL）；ENDED 由 pump 收尾路径发。
    fn kill(&self, name: &str) -> Result<(), TermError> {
        let pty = {
            let mut st = self.lock_state();
            st.registry.kill_mark(name)?;
            match st.sessions.get(name) {
                Some(rt) => Arc::clone(&rt.pty),
                None => {
                    // kill_mark 已过（存在且未结束）⇒ 运行态必在——防御面按 no_session 报
                    return Err(TermError::new(
                        super::session::TermErrorCode::NoSession,
                        format!("会话 {name} 不存在"),
                    ));
                }
            }
        };
        pty.kill_start();
        let grace_pty = Arc::clone(&pty);
        let grace_stopped = {
            let st = self.lock_state();
            st.sessions.get(name).map(|rt| Arc::clone(&rt.stopped))
        };
        std::thread::spawn(move || {
            std::thread::sleep(KILL_GRACE);
            // 会话已收工（子进程已死、宽限内自然退出）则不补发——pid 回收误伤面（D1）
            if let Some(stopped) = &grace_stopped {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
            }
            grace_pty.kill_force();
        });
        self.logf(&format!("term: 关闭会话 {name}（pid={}）", pty.pid()));
        Ok(())
    }

    /// 会话收尾（ENDED 送达 + 资源回收四步：等子进程 → 关 master → 删注册表 → 释放历史）。
    fn finish_session(&self, name: &str, sess_gen: u64, reason: FinishReason) {
        let pty = {
            let mut st = self.lock_state();
            let Some(rt) = rt_of_mut(&mut st, name, sess_gen) else { return };
            // 收尾所有权与 ENDED 接收者个数无关：CREATE(-d)/末腿先退也必须收尸。
            // 锁内领取所有权，重复调用只退出，不重复发信号/等待子进程。
            if rt.stopped.swap(true, Ordering::Relaxed) {
                return;
            }
            rt.pty.cancel_input();
            rt.wake_surface();
            let pty = Arc::clone(&rt.pty);
            let ends = st.registry.finish(name, reason);
            let rt = rt_of_mut(&mut st, name, sess_gen).expect("持锁期间运行态不会换代");
            for e in &ends {
                apply_end_to_leg_rt(&self.logf, rt, e);
            }
            self.publish_metadata(&mut st);
            pty
        };
        // 子进程收尸（有界 + SIGKILL 兜底）——锁外；master 随 PtyShared 释放。
        // 已收尸时不补发组信号（pid/pgid 可能已回收，见评审 D1）。
        if let Err(error) = pty.stop_and_wait(Duration::from_secs(2)) {
            self.logf(&format!("term: 会话 {name} 收尸未完成（{error}）——保留运行态，由既有读泵继续回收"));
            return;
        }
        self.complete_reap(name, sess_gen);
    }

    /// 只有已取得真实退出状态才可卸载；与最后写者并发、重复调用和换代均幂等。
    fn complete_reap(&self, name: &str, sess_gen: u64) {
        // 注册表保留到收尸结束；写者在此之前归零也不能提前删运行态。
        // 不用收尸前的 writers 快照：最后写者可能已在锁外等待期间退出。
        let mut st = self.lock_state();
        let Some(rt) = rt_of(&st, name, sess_gen) else { return };
        if !rt.stopped.load(Ordering::Relaxed) { return; }
        let remove_now = rt.writers == 0;
        st.registry.remove_session(name);
        if remove_now {
            st.sessions.remove(name);
        }
    }

    /// pump 的自然退出收尾（子进程已死）：ENDED = 退出码 / killed ⇒ -2。
    fn finalize_exit(self: &Arc<Self>, name: &str, sess_gen: u64, code: i32) {
        let (killed, stopped) = {
            let st = self.lock_state();
            let Some(rt) = rt_of(&st, name, sess_gen) else { return };
            (st.registry.session(name).is_some_and(|s| s.killed), rt.stopped.load(Ordering::Relaxed))
        };
        if stopped {
            self.complete_reap(name, sess_gen);
            return;
        }
        let reason = if killed { FinishReason::Killed } else { FinishReason::Exit(code) };
        self.finish_session(name, sess_gen, reason);
    }

    /// pump 线程 panic 后的主动收尾（F7 处置表）：无 reader 的会话必死——有界收尸
    /// （超时内含 SIGKILL 兜底）后走统一 finish（ENDED 经各腿写者送达），不留僵尸。
    fn finalize_panicked_pump(self: &Arc<Self>, name: &str, sess_gen: u64) {
        let pty = {
            let st = self.lock_state();
            rt_of(&st, name, sess_gen).map(|rt| Arc::clone(&rt.pty))
        };
        let Some(pty) = pty else { return };
        let code = pty.reap_until_done(self.logf.as_ref(), name);
        self.finalize_exit(name, sess_gen, code);
    }

    /// surface 投递线程 panic 后的收尾（F7 处置表）：surface 唯一投递面已死 ⇒
    /// 全 surface 腿 finish_quit + 裸断（无 ENDED——客户端见断连可重连），线程退出。
    fn surface_panicked(&self, name: &str, sess_gen: u64) {
        let keys: Vec<LegKey> = {
            let st = self.lock_state();
            rt_of(&st, name, sess_gen)
                .map(|rt| rt.legs.iter().filter(|l| l.surface.is_some()).map(|l| l.key).collect())
                .unwrap_or_default()
        };
        for key in keys {
            self.leg_write_failed(name, key, "panicked");
        }
    }

    /// 写者退出计数；会话已收尾且这是最后一个写者 ⇒ 释放运行态（r5 M1：ENDED 前排干
    /// 窗口里环还在）。
    fn writer_exited(&self, name: &str, sess_gen: u64) {
        let mut st = self.lock_state();
        // 注册表仍在表示收尾拥有者尚未完成收尸；此时只减计数，让它最终复核。
        let reaped = st.registry.session(name).is_none();
        if let Some(rt) = rt_of_mut(&mut st, name, sess_gen) {
            rt.writers = rt.writers.saturating_sub(1);
            if reaped && rt.stopped.load(Ordering::Relaxed) && rt.writers == 0 {
                st.sessions.remove(name);
            }
        }
    }

    // ---- pump / 应答写者 / surface 投递 ----

    /// pump 常驻读 PTY：写历史、喂扫描器与 vt（收集应答/剪贴板事件）、唤醒各腿写者。
    /// 锁内只做入队/唤醒（design D5/B'）。
    fn pump_loop(self: &Arc<Self>, name: &str, sess_gen: u64, mut reader: Box<dyn Read + Send>) {
        let mut buf = vec![0u8; 32 << 10];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            // 注入点放在首次读**成功之后**：测试要求腿已接入（ENDED 可达）才触发
            maybe_inject_panic(ThreadRole::Pump, name);
            let mut responses: Vec<Vec<u8>> = Vec::new();
            let mut clip_store: Option<String> = None;
            type ClipLoad = Arc<dyn Fn(&str) -> String + Send + Sync>;
            let mut clip_loads: Vec<ClipLoad> = Vec::new();
            #[allow(unused_assignments)]
            let mut clip_cache: Option<String> = None;
            let (clip_tx, resp_tx, resp_dropped, clip_dropped, clip_wake) = {
                let mut guard = self.lock_state();
                let st = &mut *guard;
                let active = st.registry.session(name).and_then(|session| session.active);
                let Some(rt) = rt_of_mut(st, name, sess_gen) else { break };
                if rt.stopped.load(Ordering::Relaxed) {
                    break;
                }
                rt.ring.append(&buf[..n]);
                rt.scan.write(&buf[..n]);
                // 应答让位（任务 5.1 窄规则）：capsRawTerminal 腿在场 ⇒ 服务端不代答
                //（按腿上的 caps 位计数——surface+rawCapable 组合同样让位，Go
                // rawTermLegs 计数器同义；评审 M4）
                let suppress = response_owner(rt, active).is_some();
                if let Some(vt) = rt.vt.as_mut() {
                    let mut resp: Vec<Vec<u8>> = Vec::new();
                    vt.write_collecting(&buf[..n], &mut |r| {
                        if !suppress {
                            resp.push(r.to_vec());
                        }
                    });
                    responses = resp;
                    for ev in vt.take_clip_events() {
                        match ev {
                            ClipEvt::Store(t) => clip_store = Some(t),
                            ClipEvt::Load(f) if !suppress => clip_loads.push(f),
                            ClipEvt::Load(_) => {},
                        }
                    }
                }
                clip_cache = rt.clip_cache.clone();
                let any_surface = rt.any_surface();
                let clip_wake = (clip_store.is_some() && any_surface)
                    .then(|| Arc::clone(&rt.surf_wake));
                let txs = (
                    rt.clip_tx.clone(),
                    rt.resp_tx.clone(),
                    Arc::clone(&rt.resp_dropped),
                    Arc::clone(&rt.clip_dropped),
                    clip_wake,
                );
                rt.content_seq += 1;
                let now = now_ms();
                rt.count_out(n, now);
                rt.last_active_ms = now;
                if any_surface {
                    rt.wake_surface();
                }
                if rt.scan.take_changed() {
                    push_state_to_legs(rt);
                    // 裸 OSC 9 通知转发（只发 surface 腿；双语义判别已在扫描器做完）
                    let text = rt.scan.notify().to_string();
                    if !text.is_empty() && text != rt.last_notified && any_surface {
                        rt.last_notified = text.clone();
                        let cap = self.cfg.queue_bytes;
                        for l in &rt.legs {
                            if l.surface.is_some() {
                                l.out.enqueue(
                                    WriteItem::new(Op::NOTIFY, super::codec::enc_notify(text.as_bytes())),
                                    cap,
                                );
                            }
                        }
                    }
                }
                for l in &rt.legs {
                    if l.surface.is_none() {
                        l.out.wake_writer();
                    }
                }
                if rt.scan.take_metadata_changed() {
                    self.publish_metadata(st);
                }
                txs
            };
            // 锁外投递：查询应答（FIX-25）+ 剪贴板读应答 + 剪贴板写转发。
            // F6：队列满 ⇒ 计数 + 节流日志（原实现只写不读，观测面接上）
            let send = |bytes: Vec<u8>| {
                try_send_or_count(
                    &resp_tx,
                    PtyInject::Resp(bytes),
                    &resp_dropped,
                    &self.logf,
                    name,
                    "查询应答",
                    "（队列满）",
                );
            };
            for r in responses {
                send(r);
            }
            for f in clip_loads {
                if let Some(cache) = &clip_cache {
                    send(f(cache).into_bytes());
                }
            }
            if let Some(text) = clip_store {
                // 满/无消费者：宁可拒绝，也不阻塞 VT 流（F6：丢弃计数 + 节流日志）
                if clip_tx.try_send(text).is_ok() {
                    // 锁内 wake_surface 先于 try_send；入队后再唤醒一次避免 surface_loop
                    // 先空读 clip_rx 而回落 500ms 轮询等待。
                    if let Some(wake) = clip_wake {
                        wake_surf(&wake);
                    }
                } else {
                    count_drop(&clip_dropped, &self.logf, name, "剪贴板写", "");
                }
            }
        }
        // 子进程退出 / PTY 关闭：收尸 → 统一收尾（ENDED + 回收四步）
        let code = {
            let st = self.lock_state();
            match rt_of(&st, name, sess_gen) {
                Some(rt) => Arc::clone(&rt.pty),
                None => return, // 会话已被服务关停路径收走（或同名重建——身份不符）
            }
        };
        let code = code.reap_until_done(self.logf.as_ref(), name);
        self.finalize_exit(name, sess_gen, code);
    }

    /// 应答写者（FIX-25）：独占消费每会话 PTY 注入队列（查询应答 + 焦点 nudge，F3）。
    /// 退出 = 会话收工或 PTY 写失败。nudge 写失败的日志行文与旧实现同串（判据面不变）。
    fn response_writer_loop(
        rx: Receiver<PtyInject>,
        pty: Arc<PtyShared>,
        stopped: Arc<AtomicBool>,
        logf: Logf,
        name: String,
    ) {
        loop {
            match rx.recv_timeout(SAMPLE_PERIOD) {
                Ok(item) => {
                    let is_nudge = matches!(item, PtyInject::Nudge(_));
                    let ok = match &item {
                        PtyInject::Resp(b) => pty.write_input(b),
                        PtyInject::Nudge(b) => pty.write_input(b),
                    };
                    if !ok {
                        if is_nudge {
                            logf(&format!("term: 会话 {name} focus nudge 写入失败"));
                        }
                        return;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if stopped.load(Ordering::Relaxed) {
                        return;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// surface 投递循环（每会话一条）：合并窗 → flush；剪贴板写立即下发（不并窗）。
    ///
    /// 唤醒是**代数**（u32 单调递增，每会话独立、从 0 起）：等待方与自己上次见过的
    /// 代数比——首拍 `seen=0` 刻意落后：线程启动前发生的唤醒（attach 的首拍快照）
    /// 不丢（经典丢唤醒竞态：以「拿锁时刻的代数」为基准则吞掉先到的通知，静默会话
    /// 的首拍快照就永远不来；代价只是启动时一次多余的 flush 尝试——无 surface 腿时
    /// 早退，无害）。
    fn surface_loop(
        self: &Arc<Self>,
        name: &str,
        sess_gen: u64,
        clip_rx: Receiver<String>,
        surf_wake: Arc<(Mutex<u32>, Condvar)>,
        stopped: Arc<AtomicBool>,
    ) {
        let read_gen = |w: &Arc<(Mutex<u32>, Condvar)>| {
            let (m, _) = &**w;
            *m.lock().unwrap_or_else(|e| e.into_inner())
        };
        let mut seen = 0u32; // 见上：刻意从 0 起——启动前的唤醒不丢
        loop {
            // 等一个「要发东西」的事件：surface 唤醒 / 收工（500ms 轮询）；
            // 剪贴板写随时插队（转发后继续等——它不触发 flush，Go 的 clipChan 分支同义）。
            loop {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                let wait_budget = self.sync_wait_budget(name, sess_gen);
                let woke = {
                    let (m, cv) = &*surf_wake;
                    let g = m.lock().unwrap_or_else(|e| e.into_inner());
                    if *g != seen {
                        true
                    } else {
                        let (g2, _) = cv
                            .wait_timeout(g, wait_budget)
                            .unwrap_or_else(|e| e.into_inner());
                        *g2 != seen
                    }
                };
                while let Ok(text) = clip_rx.try_recv() {
                    self.forward_clipboard(name, sess_gen, &text);
                }
                let flushed = self.flush_sync_pending(name, sess_gen);
                if woke || flushed {
                    break;
                }
            }
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            seen = read_gen(&surf_wake);
            // 合并窗：窗内再来唤醒就顺延到上限，把高频小输出并成一帧（16–33ms）
            let start = Instant::now();
            let mut last = start;
            loop {
                let now = Instant::now();
                if now.duration_since(start) >= MERGE_WINDOW_MAX {
                    break;
                }
                let wait_until = last + MERGE_WINDOW_MIN;
                if wait_until >= start + MERGE_WINDOW_MAX {
                    break;
                }
                let timeout = wait_until.saturating_duration_since(Instant::now());
                let (m, cv) = &*surf_wake;
                let g = m.lock().unwrap_or_else(|e| e.into_inner());
                let g0 = *g;
                let (g2, _) = cv.wait_timeout(g, timeout).unwrap_or_else(|e| e.into_inner());
                let woke = *g2 != g0;
                drop(g2);
                while let Ok(text) = clip_rx.try_recv() {
                    self.forward_clipboard(name, sess_gen, &text);
                }
                if !woke {
                    break; // MIN 窗内无新唤醒 ⇒ flush
                }
                last = Instant::now();
            }
            while let Ok(text) = clip_rx.try_recv() {
                self.forward_clipboard(name, sess_gen, &text);
            }
            self.flush_surface(name, sess_gen);
        }
    }

    fn sync_wait_budget(&self, name: &str, sess_gen: u64) -> Duration {
        let state = self.lock_state();
        rt_of(&state, name, sess_gen).and_then(|rt| rt.vt.as_ref())
            .and_then(SessionVt::sync_deadline)
            .map(|deadline| deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1)))
            .unwrap_or(Duration::from_millis(500))
            .min(Duration::from_millis(500))
    }

    fn flush_sync_pending(&self, name: &str, sess_gen: u64) -> bool {
        let mut state = self.lock_state();
        let active = state.registry.session(name).and_then(|session| session.active);
        let Some(rt) = rt_of_mut(&mut state, name, sess_gen) else { return false };
        if rt.paste.as_ref().is_some_and(|paste| paste.updated.elapsed() >= Duration::from_secs(10)) {
            let owner = rt.paste.take().expect("paste transaction").owner;
            if let Some(leg) = rt.legs.iter().find(|leg| leg.key == owner) {
                leg.out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("bad_input", "粘贴分片超时，已取消")), self.cfg.queue_bytes);
            }
        }
        let suppress = response_owner(rt, active).is_some();
        let Some(vt) = rt.vt.as_mut() else { return false };
        let mut responses = Vec::new();
        if !vt.flush_sync_timeout(&mut |bytes| { if !suppress { responses.push(bytes.to_vec()); } }) {
            return false;
        }
        for event in vt.take_clip_events() {
            match event {
                ClipEvt::Store(text) => {
                    let _ = rt.clip_tx.try_send(text);
                }
                ClipEvt::Load(answer) => {
                    if !suppress {
                        if let Some(cache) = &rt.clip_cache { responses.push(answer(cache).into_bytes()); }
                    }
                }
            }
        }
        let sender = rt.resp_tx.clone();
        let dropped = Arc::clone(&rt.resp_dropped);
        drop(state);
        for bytes in responses {
            try_send_or_count(&sender, PtyInject::Resp(bytes), &dropped, &self.logf, name, "查询应答", "（队列满）");
        }
        true
    }

    /// 剪贴板写（OSC 52）：立即下发，只发 surface 腿（raw 腿字节流自带该序列）。
    fn forward_clipboard(&self, name: &str, sess_gen: u64, text: &str) {
        let mut st = self.lock_state();
        let Some(rt) = rt_of_mut(&mut st, name, sess_gen) else { return };
        let cap = self.cfg.queue_bytes;
        for l in &rt.legs {
            if l.surface.is_some() {
                l.out.enqueue(
                    WriteItem::new(Op::CLIPBOARD, super::codec::enc_clipboard(0, text.as_bytes())),
                    cap,
                );
            }
        }
    }

    /// surface 一拍：锁内取一致性材质，锁外建体/压缩/入队。
    fn flush_surface(self: &Arc<Self>, name: &str, sess_gen: u64) {
        let pendings: Vec<Pending> = {
            let mut guard = self.lock_state();
            let st = &mut *guard;
            if st.registry.session(name).is_none_or(|s| s.done) {
                return;
            }
            let Some(rt) = rt_of_mut(st, name, sess_gen) else { return };
            if !rt.any_surface() {
                return;
            }
            let Some(vt) = rt.vt.as_mut() else { return };
            let (cols, rows) = vt.size();
            let title = rt.scan.title().to_string();
            // 回滚回落检测（noteScrollbar 在 takeSnapshotFlag 之前——本拍消费）
            let cur_sb = ScrollbarWire::from(vt.scrollbar());
            for l in &mut rt.legs {
                if let Some(s) = l.surface.as_mut() {
                    if s.note_scrollbar(cur_sb) {
                        self.logf(&format!(
                            "term: 会话 {} 回滚条非平移回落 ⇒ 强制全量重建（行号语义已变）",
                            rt.name
                        ));
                    }
                }
            }
            // 每拍取一次脏行（所有 surface 腿共享；count 可为 0——光标/模式位走腿基线判定）
            let _ = vt.update();
            let dirty = Arc::new(vt.dirty_rows());
            let count = dirty.len();
            let sb = vt.scrollbar();
            let (modes, kitty, misc) = super::codec::surface_modes_of(&vt.modes());
            let st_tick = SurfState {
                cursor: super::codec::surface_cursor_of(&vt.cursor()),
                modes,
                total: sb.total,
                offset: sb.offset,
                len: sb.len as u16,
                alt: modes & super::codec::mode_bits::ALT_SCREEN != 0,
                history_epoch: vt.history_epoch(),
                history_base: vt.history_base(),
            };
            let mut snapshot_mat: Option<Arc<(Vec<u8>, Vec<u8>)>> = None;
            let mut out: Vec<Pending> = Vec::new();
            for l in rt.legs.iter_mut() {
                let Some(s) = l.surface.as_mut() else { continue };
                let mut force = s.take_snapshot_flag();
                if !force && (!s.has_base || st_tick.alt != s.base.alt || st_tick.history_epoch != s.base.history_epoch) {
                    s.stats.degrades += 1; // 首次基线缺失 / 备用屏进出 ⇒ 该腿全量
                    force = true;
                }
                if force {
                    let mat = snapshot_mat.get_or_insert_with(|| {
                        // F2：快照材质提交全屏指纹（下发成功后增量不再重复带已发过的行）
                        let grid = super::codec::encode_grid(cols, rows, &vt.rows_and_commit());
                        // F1c：镜像窗口 = min(rows × MIRROR_VIEWPORTS, 字节预算反推的行数)
                        let cell_rows = Size::MAX_VIEWPORT_CELLS.saturating_sub(cols as usize * rows as usize) / cols as usize;
                        let count = mirror_window_rows(cols, rows).min(cell_rows).min(sb.offset.saturating_sub(vt.history_base()) as usize);
                        let budget = self.cfg.pending_cap.saturating_sub(grid.len() + title.len() + 96);
                        let (mut mirror_rows, mirror_count) = bounded_mirror_rows(vt, count, budget);
                        let mirror = if mirror_rows.is_empty() {
                            Vec::new()
                        } else {
                            let mut block = Vec::with_capacity(mirror_rows.len() + 5);
                            block.push(super::codec::CELL_CODEC_VERSION);
                            block.extend_from_slice(&cols.to_le_bytes());
                            block.extend_from_slice(&mirror_count.to_le_bytes());
                            block.append(&mut mirror_rows);
                            block
                        };
                        Arc::new((grid, mirror))
                    });
                    let rev = s.next_revision();
                    // 回滚条基线不在这里记（基线 8167cb7 起）：noteSentScrollbar 在入队
                    // 成功后统一推进（本函数只建体；入队失败时基线不能前移，否则回落检测漏判）。
                    let body = SnapshotBody {
                        revision: rev,
                        cols,
                        rows,
                        seq: s.seq.saturating_add(1),
                        history_epoch: st_tick.history_epoch,
                        history_base: st_tick.history_base,
                        cursor: st_tick.cursor,
                        modes: st_tick.modes,
                        kitty,
                        misc,
                        title: title.clone(),
                        scroll: ScrollbarWire {
                            total: st_tick.total,
                            offset: st_tick.offset,
                            len: st_tick.len,
                        },
                        grid: Vec::new(),
                        mirror: Vec::new(),
                    };
                    out.push(Pending { key: l.key, op: Op::SNAPSHOT, body: PendingBody::Snapshot(body, Arc::clone(mat)), st: st_tick, seq: s.seq.saturating_add(1) });
                } else {
                    if count == 0 && s.state_unchanged(&st_tick) {
                        continue; // 无脏行且该腿基线无差异 ⇒ 整拍跳过
                    }
                    let body = DiffBody {
                        revision: s.revision,
                        cols,
                        rows,
                        seq: s.seq.saturating_add(1),
                        history_epoch: st_tick.history_epoch,
                        history_base: st_tick.history_base,
                        cursor: st_tick.cursor,
                        modes: st_tick.modes,
                        scroll: ScrollbarWire {
                            total: st_tick.total,
                            offset: st_tick.offset,
                            len: st_tick.len,
                        },
                        row_bytes: Vec::new(),
                        row_count: count as u16,
                    };
                    out.push(Pending { key: l.key, op: Op::SURFACE_DIFF, body: PendingBody::Diff(body, Arc::clone(&dirty)), st: st_tick, seq: s.seq.saturating_add(1) });
                }
            }
            if !out.is_empty() {
                vt.clean(); // 乐观消费：入队/写失败由 needSnapshot 全量兜底
            }
            out
        };
        // 锁外：gzip/分片/入队（两种失败模式分开：单帧超上限 vs 队列积压超上限）
        let mut encoded_dirty: Option<Vec<u8>> = None;
        for p in pendings {
            let body = match p.body {
                PendingBody::Snapshot(body, material) => {
                    super::codec::enc_snapshot_material(&body, &material.0, &material.1)
                }
                PendingBody::Diff(body, rows) => {
                    super::codec::enc_diff_material(&body, encoded_dirty.get_or_insert_with(|| super::codec::encode_rows(&rows)))
                }
            };
            if body.len() > self.cfg.pending_cap {
                if p.op == Op::SNAPSHOT {
                    self.with_leg_out(name, p.key, |out| {
                        out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("surface_unavailable", "终端视口超过内存预算，请缩小网格")), 0);
                        out.finish_ended(WriteItem::new(Op::ENDED, frames::enc_ended(-1, "")));
                        true
                    });
                } else {
                    self.mark_leg_surface(name, p.key, |s| s.mark_need_snapshot("backpressure"));
                }
                continue;
            }
            let gz = super::codec::gzip_bytes(&body);
            let mut items: Vec<WriteItem> = super::codec::fragment_payload(&gz)
                .into_iter()
                .map(|frag| WriteItem::new(p.op, frag))
                .collect();
            if p.op == Op::SNAPSHOT {
                // 完成标志与分片同组入队（快照语义上是一段连续字节）
                items.push(WriteItem::new(Op::SNAPSHOT_DONE, frames::enc_replay_done(body.len() as u32, 0)));
            }
            let bytes: usize = items.iter().map(|i| i.payload.len()).sum();
            let frag_count = items.len() as u64;
            if bytes > self.cfg.queue_bytes && self.cfg.queue_bytes != 0 && p.op == Op::SNAPSHOT {
                self.with_leg_out(name, p.key, |out| {
                    out.discard_surface_updates();
                    out.enqueue(WriteItem::new(Op::ERROR, frames::enc_error("surface_unavailable", "终端快照超过发送预算，请缩小网格")), 0);
                    out.finish_ended(WriteItem::new(Op::ENDED, frames::enc_ended(-1, "")));
                    true
                });
                continue;
            }
            let queue_ok = self.with_leg_out(name, p.key, |out| out.enqueue_group(items, self.cfg.queue_bytes));
            if !queue_ok {
                // 失败模式二（队列积压超上限）：丢弃待发 + 标记需全量
                self.mark_leg_surface(name, p.key, |s| s.mark_need_snapshot("queue_overflow"));
                self.with_leg_out(name, p.key, |out| { out.discard_surface_updates(); true });
                let st = self.lock_state();
                if let Some(rt) = rt_of(&st, name, sess_gen) { rt.wake_surface(); }
                continue;
            }
            // 观测计数 + 基线提交（入队成功后）
            let mut st = self.lock_state();
            if let Some(rt) = st.sessions.get_mut(name) {
                if let Some(l) = rt.legs.iter_mut().find(|l| l.key == p.key) {
                    if let Some(s) = l.surface.as_mut() {
                        if p.op == Op::SNAPSHOT {
                            s.stats.snapshots += 1;
                        } else {
                            s.stats.diffs += 1;
                        }
                        s.stats.fragments += frag_count;
                        s.stats.bytes_out += bytes as u64;
                        s.base = p.st;
                        s.seq = p.seq;
                        s.has_base = true;
                        // 回滚条基线随**成功入队的帧**推进（快照与差分都算）——noteScrollbar
                        // 的回落判据与客户端「上一帧已知的回滚条」对齐（基线 8167cb7）。
                        s.last_sent = ScrollbarWire {
                            total: p.st.total,
                            offset: p.st.offset,
                            len: p.st.len,
                        };
                        s.has_last_sent = true;
                    }
                }
            }
        }
    }

    /// 服务锁内对一条腿的 surface 状态做一次变更。
    fn mark_leg_surface(&self, name: &str, key: LegKey, f: impl FnOnce(&mut SurfaceLeg)) {
        let mut st = self.lock_state();
        if let Some(rt) = st.sessions.get_mut(name) {
            if let Some(l) = rt.legs.iter_mut().find(|l| l.key == key) {
                if let Some(s) = l.surface.as_mut() {
                    f(s);
                }
            }
        }
    }

    /// 服务锁内取腿队列引用执行一次操作。
    fn with_leg_out(&self, name: &str, key: LegKey, f: impl FnOnce(&LegOut) -> bool) -> bool {
        let st = self.lock_state();
        match st.sessions.get(name).and_then(|rt| rt.legs.iter().find(|l| l.key == key)) {
            Some(l) => f(&l.out),
            None => false,
        }
    }

    // ---- raw / surface 写者 ----

    /// raw 腿写者：握手（ATTACHED/清屏/回放/REPLAY-DONE）→ 实时（控制帧 + 字节环）。
    /// 停滞语义（任务 4.2 / D10-7）：写超时只标记落后并退避重试（恢复后从可用起点
    /// 续投），不得在超时分支 close 或发 ENDED；只有硬错误或连续停滞超上限才断腿
    /// （断腿不发 ENDED——客户端看到裸 EOF）。
    fn run_raw_writer(
        self: &Arc<Self>,
        name: &str,
        sess_gen: u64,
        key: LegKey,
        mut io: FrameIo,
        out: Arc<LegOut>,
        hs: RawHandshake,
    ) {
        maybe_inject_panic(ThreadRole::LegWriter, name);
        if !self.raw_write_frame(name, key, &mut io, &out, Op::ATTACHED, &hs.attached) {
            self.writer_exited(name, sess_gen);
            return;
        }
        // 屏幕选择是回放起点的状态；ATTACHED 的期末模式不能代替它。
        // 47 只选择屏幕，不像 1049 重入时可能覆盖本地主屏保存槽。
        // 先切屏再清屏，进入备用屏时不清掉本地主屏历史。前序不入环/不计 replayed。
        let prelude: &[u8] = if hs.starts_in_alt_screen {
            b"\x1b[?47h\x1b[3J\x1b[2J\x1b[H"
        } else {
            b"\x1b[?47l\x1b[3J\x1b[2J\x1b[H"
        };
        if !self.raw_write_frame(name, key, &mut io, &out, Op::DATA, prelude) {
            self.writer_exited(name, sess_gen);
            return; // raw 终端可能仍在上次连接的屏幕上，回放起点必须确定
        }
        // 回放：锁内读环、锁外写；时间预算用尽就跳到实时（丢头部保尾部）。
        // cut_by_done：回放途中会话收尾时，实时起点留在断点——不跳过未送出的窗口。
        let mut sent = hs.start;
        let mut replayed: u32 = 0;
        let mut cut_by_done = false;
        let deadline = Instant::now() + hs.budget;
        while sent < hs.end {
            match self.next_ring_chunk(name, sess_gen, key, &mut sent) {
                NextChunk::Gone => {
                    cut_by_done = true;
                    break;
                }
                NextChunk::CaughtUp => break,
                NextChunk::Data(chunk) => {
                    if chunk.is_empty() {
                        break;
                    }
                    if !self.raw_write_frame(name, key, &mut io, &out, Op::DATA, &chunk) {
                        self.writer_exited(name, sess_gen);
                        return;
                    }
                    replayed = replayed.saturating_add(chunk.len() as u32);
                    if Instant::now() > deadline && sent < hs.end {
                        break; // 预算用尽：剩余历史直接跳过，从「现在」接实时流
                    }
                }
            }
        }
        let truncated = hs.truncated || sent < hs.end;
        let mut flags = 0u8;
        if truncated {
            flags |= frames::replay_flags::TRUNCATED;
        }
        if hs.epochs.iter().any(|e| *e > hs.start && *e < sent) {
            flags |= frames::replay_flags::SIZE_CHANGE;
        }
        // 与hs.end同一锁内捕获；先回放历史，再恢复当时输入模式，live输出随后继续。
        // 不入输出环/不计replayed，且不触screen/cursor/history，兼容既有raw终端。
        if !hs.input_modes.is_empty() && !self.raw_write_frame(name, key, &mut io, &out, Op::DATA, &hs.input_modes) {
            self.writer_exited(name, sess_gen);
            return;
        }
        if !self.raw_write_frame(
            name,
            key,
            &mut io,
            &out,
            Op::REPLAY_DONE,
            &frames::enc_replay_done(replayed, flags),
        ) {
            self.writer_exited(name, sess_gen);
            return;
        }
        let mut off = hs.end;
        if cut_by_done {
            off = sent;
        }
        if hs.nudge_focus {
            // 首腿：回放完成后注入 focus-in，逼 TUI 立即全屏重绘。F3：锁内入队即回
            //（try_send 非阻塞），实际 PTY 写在 response_writer_loop 锁外做。
            let mut st = self.lock_state();
            if let Some(rt) = rt_of_mut(&mut st, name, sess_gen) {
                if let Some(bytes) = Self::focus_nudge_bytes(rt, true) {
                    enqueue_pty_inject(rt, bytes, &self.logf);
                }
            }
        }
        // 实时循环：控制帧（STATE/ERROR/ENDED）优先、字节环随后。
        loop {
            let (items, ended, quit) = out.take();
            for it in &items {
                if !self.raw_write_frame(name, key, &mut io, &out, it.op, &it.payload) {
                    self.writer_exited(name, sess_gen);
                    return;
                }
            }
            if let Some(ended_payload) = ended {
                // ENDED 前必须把 [off, written) 排干（r5 M1：env 截断竞态的根因修复）
                if !self.drain_ring_before_end(name, sess_gen, key, &mut io, &out, &mut off) {
                    self.writer_exited(name, sess_gen);
                    return;
                }
                self.send_ended_stalled(name, key, &mut io, &out, &ended_payload);
                drop_stream(io);
                self.writer_exited(name, sess_gen);
                return;
            }
            if quit {
                drop_stream(io);
                self.writer_exited(name, sess_gen);
                return;
            }
            if !items.is_empty() {
                continue;
            }
            if out.is_stalled() {
                std::thread::sleep(self.stall_retry_backoff()); // 退避放写前：停一拍再试
            }
            match self.peek_ring_chunk(name, sess_gen, key, &mut off) {
                Peek::Gone => {
                    // 腿已被会话侧收尾：控制队列里可能还压着 ENDED——排空再退出
                    let (items, ended, _) = out.take();
                    for it in &items {
                        if !self.raw_write_frame(name, key, &mut io, &out, it.op, &it.payload) {
                            self.writer_exited(name, sess_gen);
                            return;
                        }
                    }
                    if let Some(ended_payload) = ended {
                        if !self.drain_ring_before_end(name, sess_gen, key, &mut io, &out, &mut off) {
                            self.writer_exited(name, sess_gen);
                            return;
                        }
                        self.send_ended_stalled(name, key, &mut io, &out, &ended_payload);
                    }
                    drop_stream(io);
                    self.writer_exited(name, sess_gen);
                    return;
                }
                Peek::CaughtUp => {
                    if out.is_stalled() {
                        continue; // 停滞中且暂无数据：回环再退避（不睡死在 wake 上）
                    }
                    out.wait(Duration::from_millis(500));
                }
                Peek::Data(chunk) => {
                    if !chunk.is_empty()
                        && self.raw_write_frame(name, key, &mut io, &out, Op::DATA, &chunk)
                    {
                        off += chunk.len() as u64; // 写成功才推进（停滞重试重写同一片）
                    } else if !chunk.is_empty() {
                        self.writer_exited(name, sess_gen);
                        return;
                    }
                }
            }
        }
    }

    /// 停滞退避节拍：默认 1s；停滞上限较短时自适应缩短到上限的 1/4（exec-r1 高2）。
    fn stall_retry_backoff(&self) -> Duration {
        let r = self.cfg.raw_stall_limit / 4;
        if !r.is_zero() && r < RAW_STALL_RETRY {
            r
        } else {
            RAW_STALL_RETRY
        }
    }

    /// 写一帧到 raw 腿（停滞感知）；false = 写者收工。
    #[allow(clippy::too_many_arguments)] // 写者路径的固定参数组（Go rawWriteFrame 同构）
    fn raw_write_frame(
        &self,
        name: &str,
        key: LegKey,
        io: &mut FrameIo,
        out: &Arc<LegOut>,
        op: Op,
        payload: &[u8],
    ) -> bool {
        match io.write_frame(op, payload, self.cfg.write_timeout) {
            Ok(()) => {
                if out.is_stalled() {
                    out.note_stall(false, self.cfg.raw_stall_limit);
                }
                true
            }
            Err(WriteFail::Timeout) => {
                // 停滞：标记落后、退避重试（D10-7：绝不能在这里 close/发 ENDED）
                if out.note_stall(true, self.cfg.raw_stall_limit) {
                    self.break_leg(name, key, "stalled_over_limit");
                    return false;
                }
                let kind = self.leg_kind_of(name, key);
                self.logf(&format!(
                    "term: 会话 {name} raw 腿（{kind}）写停滞，退避重试（不断腿）"
                ));
                true // 外层循环负责退避与续投
            }
            Err(e) => {
                self.logf(&format!("term: 会话 {name} raw 腿写失败断腿（{e}）"));
                self.leg_write_failed(name, key, "write_failed");
                false
            }
        }
    }

    /// ENDED 帧的停滞感知续投（「ENDED 先于 close」是任务 4.1 的硬要求，不吞错）。
    fn send_ended_stalled(&self, name: &str, key: LegKey, io: &mut FrameIo, out: &Arc<LegOut>, ended: &[u8]) {
        loop {
            match io.write_frame(Op::ENDED, ended, self.cfg.write_timeout) {
                Ok(()) => return,
                Err(WriteFail::Timeout) => {
                    if out.note_stall(true, self.cfg.raw_stall_limit) {
                        self.break_leg(name, key, "stalled_over_limit");
                        return;
                    }
                    std::thread::sleep(self.stall_retry_backoff());
                }
                Err(_) => return, // 硬错误：对端已不可达
            }
        }
    }

    /// 把本腿的 [off, written) 窗口全部写出（r5 M1）；false = 放弃（硬错误/停滞超限）。
    fn drain_ring_before_end(
        &self,
        name: &str,
        sess_gen: u64,
        key: LegKey,
        io: &mut FrameIo,
        out: &Arc<LegOut>,
        off: &mut u64,
    ) -> bool {
        loop {
            match self.peek_ring_chunk_final(name, sess_gen, off) {
                PeekFinal::Drained => return true,
                PeekFinal::Data(chunk) => match io.write_frame(Op::DATA, &chunk, self.cfg.write_timeout) {
                    Ok(()) => {
                        *off += chunk.len() as u64;
                    }
                    Err(WriteFail::Timeout) => {
                        if out.note_stall(true, self.cfg.raw_stall_limit) {
                            self.break_leg(name, key, "stalled_over_limit");
                            return false;
                        }
                        std::thread::sleep(self.stall_retry_backoff());
                    }
                    Err(_) => return false,
                },
            }
        }
    }

    /// 回放读环（推进 off；Gone = 腿已摘/会话已收工）。
    fn next_ring_chunk(&self, name: &str, sess_gen: u64, key: LegKey, off: &mut u64) -> NextChunk {
        let st = self.lock_state();
        let Some(rt) = rt_of(&st, name, sess_gen) else { return NextChunk::Gone };
        if st.registry.session(name).is_none_or(|s| s.done)
            || !rt.legs.iter().any(|l| l.key == key)
        {
            return NextChunk::Gone;
        }
        if *off < rt.ring.start() {
            *off = rt.ring.start(); // 落后被环覆盖：跳到可用起点（宁可丢也不阻塞）
        }
        if *off >= rt.ring.written() {
            return NextChunk::CaughtUp;
        }
        let chunk = rt.ring.read(*off, frames::DATA_CHUNK);
        *off += chunk.len() as u64;
        NextChunk::Data(chunk)
    }

    /// 实时读环（**不推进 off**——写出成功才由调用方推进；停滞重试要重写同一片）。
    /// 有界追赶：落后超过一个回放窗口就跳到 written-replay（跳头部保尾部，D5）。
    /// 几何切换低水位：清屏腿的 skip_to 抬到清屏时刻的环尾——积压的旧几何画面
    /// 不再发出（清屏后被旧画面重画 = 残留复发）。
    fn peek_ring_chunk(&self, name: &str, sess_gen: u64, key: LegKey, off: &mut u64) -> Peek {
        let st = self.lock_state();
        let Some(rt) = rt_of(&st, name, sess_gen) else { return Peek::Gone };
        if st.registry.session(name).is_none_or(|s| s.done)
            || !rt.legs.iter().any(|l| l.key == key)
        {
            return Peek::Gone;
        }
        if let Some(l) = rt.legs.iter().find(|l| l.key == key) {
            *off = (*off).max(l.skip_to);
        }
        if self.cfg.replay > 0 && rt.ring.written().saturating_sub(*off) > self.cfg.replay as u64 {
            *off = rt.ring.written() - self.cfg.replay as u64;
        }
        if *off < rt.ring.start() {
            *off = rt.ring.start();
        }
        if *off >= rt.ring.written() {
            return Peek::CaughtUp;
        }
        Peek::Data(rt.ring.read(*off, frames::DATA_CHUNK))
    }

    /// 终局读环（r5 M1）：不因 removed/done 拒绝——排干 [off, written)。
    fn peek_ring_chunk_final(&self, name: &str, sess_gen: u64, off: &mut u64) -> PeekFinal {
        let st = self.lock_state();
        let Some(rt) = rt_of(&st, name, sess_gen) else { return PeekFinal::Drained };
        if self.cfg.replay > 0 && rt.ring.written().saturating_sub(*off) > self.cfg.replay as u64 {
            *off = rt.ring.written() - self.cfg.replay as u64;
        }
        if *off < rt.ring.start() {
            *off = rt.ring.start();
        }
        if *off >= rt.ring.written() {
            return PeekFinal::Drained;
        }
        PeekFinal::Data(rt.ring.read(*off, frames::DATA_CHUNK))
    }

    /// 写失败（硬错误）= 断腿：摘除（幂等）+ 关连接；**不发 ENDED**（裸 EOF）。surface/raw 共用。
    fn leg_write_failed(&self, name: &str, key: LegKey, why: &'static str) {
        let st = self.lock_state();
        if let Some(rt) = st.sessions.get(name) {
            if let Some(l) = rt.legs.iter().find(|l| l.key == key) {
                l.out.finish_quit();
            }
        }
        drop(st);
        self.end_leg(name, key, i32::MIN, "", why);
    }

    /// 服务端主动断腿（停滞超限等）：同 leg_write_failed 的收尾路径（conn 由写者 drop）。
    fn break_leg(&self, name: &str, key: LegKey, why: &'static str) {
        self.leg_write_failed(name, key, why);
    }

    /// surface 腿写者：出队 → 写 → 收尾（写失败/超时 = 断腿，任务 4.3 只对 raw 引入停滞语义）。
    fn run_surface_writer(self: &Arc<Self>, name: &str, sess_gen: u64, key: LegKey, mut io: FrameIo, out: Arc<LegOut>) {
        maybe_inject_panic(ThreadRole::LegWriter, name);
        loop {
            let (items, ended, quit) = out.take();
            for it in &items {
                let started = Instant::now();
                match io.write_frame(it.op, &it.payload, self.cfg.write_timeout) {
                    Ok(()) => {
                        // 写耗时仅作观测，不将慢写升级成更大的全量帧。
                        let cost = started.elapsed();
                        self.mark_leg_surface(name, key, |s| s.last_write_cost = cost);
                    }
                    Err(WriteFail::Timeout) => {
                        self.mark_leg_surface(name, key, |s| {
                            s.stats.write_timeout += 1;
                            s.last_write_cost = started.elapsed();
                        });
                        self.leg_write_failed(name, key, "write_timeout");
                        drop_stream(io);
                        self.writer_exited(name, sess_gen);
                        return;
                    }
                    Err(e) => {
                        self.logf(&format!("term: 会话 {name} surface 腿写失败断腿（{e}）"));
                        self.mark_leg_surface(name, key, |s| s.stats.write_timeout += 1);
                        self.leg_write_failed(name, key, "write_failed");
                        drop_stream(io);
                        self.writer_exited(name, sess_gen);
                        return;
                    }
                }
            }
            if let Some(ended_payload) = ended {
                let _ = io.write_frame(Op::ENDED, &ended_payload, self.cfg.write_timeout);
                drop_stream(io);
                self.writer_exited(name, sess_gen);
                return;
            }
            if quit {
                drop_stream(io);
                self.writer_exited(name, sess_gen);
                return;
            }
            if !items.is_empty() {
                continue;
            }
            out.wait(Duration::from_millis(250));
        }
    }

    // ---- LIST / EXPLAIN ----

    fn publish_metadata(&self, state: &mut State) {
        state.metadata_revision = state.metadata_revision.saturating_add(1);
        self.metadata_changed.notify_all();
    }

    fn serve_subscription(&self, first: Frame, mut io: FrameIo) {
        if !first.payload.is_empty() {
            let _ = io.write_frame(Op::ERROR, &frames::enc_error("bad_op", "SUBSCRIBE 载荷必须为空"), WRITE_TIMEOUT);
            return;
        }
        if self.subscriptions.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < session_watch::MAX_SUBSCRIPTIONS).then_some(n + 1)
        }).is_err() {
            let _ = io.write_frame(Op::ERROR, &frames::enc_error("too_many_clients", "会话元数据订阅已达上限"), WRITE_TIMEOUT);
            return;
        }
        let _guard = ConnGuard { n: Arc::clone(&self.subscriptions) };
        let Ok(peer) = io.try_clone_stream() else { return };
        let mut seen = 0;
        let mut next_heartbeat = Instant::now();
        loop {
            // This is a receive-only subscription. EOF or any unexpected input
            // cancels it; do not leave an unread, unbounded upstream queue.
            let mut pfd = libc::pollfd { fd: peer.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
            if ready > 0 || (ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted) {
                return;
            }
            let mut state = self.lock_state();
            if self.stop.load(Ordering::Relaxed) { return; }
            if state.metadata_revision == seen && Instant::now() < next_heartbeat {
                let wait = next_heartbeat.saturating_duration_since(Instant::now()).min(Duration::from_millis(200));
                let (guard, _) = self.metadata_changed.wait_timeout(state, wait).unwrap_or_else(|e| e.into_inner());
                state = guard;
                if self.stop.load(Ordering::Relaxed) { return; }
                if state.metadata_revision == seen && Instant::now() < next_heartbeat { continue; }
            }
            let revision = state.metadata_revision;
            let snapshot = subscription_entries(&state);
            drop(state);
            let result = snapshot.and_then(|sessions| {
                #[derive(serde::Serialize)]
                struct Reply {
                    sessions: Vec<SubscriptionEntry>,
                    #[serde(rename = "metadataRevision")]
                    revision: u64,
                }
                let json = session_watch::json_bytes(&Reply { sessions, revision })?;
                session_watch::encode(revision, &json)
            });
            let fragments = match result {
                Ok(fragments) => fragments,
                Err(error) => {
                    let _ = io.write_frame(Op::ERROR, &frames::enc_error("marshal", &error.to_string()), WRITE_TIMEOUT);
                    return;
                }
            };
            // One absolute budget for the complete group, including all pieces.
            let deadline = Instant::now() + WRITE_TIMEOUT;
            for payload in fragments {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || io.write_frame(Op::SESSION_LIST, &payload, remaining).is_err() { return; }
            }
            seen = revision;
            next_heartbeat = Instant::now() + session_watch::HEARTBEAT;
        }
    }

    /// LIST-REPLY 的 JSON（Go listJSON；derive 结构体的**声明序** = Go struct 序——
    /// `serde_json::Map` 默认 BTreeMap 会把键排成字典序，对象字面量手插也不行，
    /// 评审 M3）。
    fn list_json(&self) -> String {
        let st = self.lock_state();
        let mut out: Vec<SessionEntryJson> = Vec::new();
        for name in st.registry.session_names() {
            let Some(reg) = st.registry.session(name) else { continue };
            if reg.done {
                continue;
            }
            let Some(rt) = st.sessions.get(name) else { continue };
            let clients: Vec<ClientEntryJson> = reg
                .legs()
                .into_iter()
                .map(|l: LegView| ClientEntryJson {
                    kind: l.kind.as_str(),
                    cols: l.size.cols(),
                    rows: l.size.rows(),
                    since_ms: l.since_ms as i64,
                    active: reg.active == Some(l.key),
                })
                .collect();
            let cwd = session_cwd(rt);
            out.push(SessionEntryJson {
                name: rt.name.clone(),
                created_ms: rt.created_ms as i64,
                last_active_ms: rt.last_active_ms as i64,
                attached: !clients.is_empty(),
                agent: agent::agent_name(rt.agent),
                agent_label: (!rt.agent_label.is_empty()).then(|| rt.agent_label.clone()),
                state_v2: frames::state_v2::name(rt.state_v2),
                title: rt.scan.title().to_string(),
                cwd,
                cols: reg.size.cols(),
                rows: reg.size.rows(),
                pid: rt.pty.pid(),
                clients,
            });
        }
        #[derive(serde::Serialize)]
        struct Reply<'a> {
            sessions: &'a [SessionEntryJson],
            #[serde(rename = "metadataRevision")]
            revision: u64,
        }
        match serde_json::to_string(&Reply { sessions: &out, revision: st.metadata_revision }) {
            Ok(json) => json,
            Err(_) => "{\"sessions\":[]}".to_string(),
        }
    }

    fn explain_json(&self, name: &str) -> Result<String, TermError> {
        // 两段式：ps（10~50ms）在服务锁**外**取——锁内不做阻塞 I/O（评审 M1；
        // Go 持的是单会话锁，收敛成服务锁后爆炸半径是全服务）
        let pty = {
            let mut st = self.lock_state();
            let Some(l) = &st.manifests else {
                return Err(TermError::new(
                    super::session::TermErrorCode::DetectOff,
                    "本出口的检测被 HOMEWAY_TERM_DETECT=off 关闭",
                ));
            };
            let _ = l;
            let Some(rt) = st.sessions.get_mut(name) else {
                return Err(TermError::new(
                    super::session::TermErrorCode::NoSession,
                    format!("会话 {name} 不存在"),
                ));
            };
            if rt.vt.is_none() {
                return Err(TermError::new(
                    super::session::TermErrorCode::NoVt,
                    format!("会话 {name} 没有服务端 vt（raw-only），没有屏幕证据可判"),
                ));
            }
            Arc::clone(&rt.pty)
        };
        let procs = agent::read_procs();
        let fg = pty.foreground_pgid();
        let mut guard = self.lock_state();
        let st = &mut *guard;
        let agent_name = {
            let l = st.manifests.as_ref();
            let screen_probe = st.sessions.get(name).map(|rt| rt.vt.is_some());
            if screen_probe.is_none() {
                return Err(TermError::new(
                    super::session::TermErrorCode::NoSession,
                    format!("会话 {name} 不存在"),
                ));
            }
            let Some(l) = l else {
                return Err(TermError::new(
                    super::session::TermErrorCode::DetectOff,
                    "本出口的检测被 HOMEWAY_TERM_DETECT=off 关闭",
                ));
            };
            agent::foreground_agent_name(&procs, fg, |n| l.for_process(n).is_some())
        };
        if agent_name.is_empty() {
            return Err(TermError::new(
                super::session::TermErrorCode::NoAgent,
                format!("会话 {name} 前台不是已知 agent，没有规则可跑"),
            ));
        }
        // 整屏 + 回滚的纯文本（Go PlainText 口径——M2；定检路径仍用视口 ScreenText）
        let screen = st
            .sessions
            .get_mut(name)
            .and_then(|rt| rt.vt.as_mut())
            .expect("上则判过 vt")
            .plain_text();
        let Some(l) = st.manifests.as_ref() else { unreachable!("上则判过") };
        let out = run_explain(l, &agent_name, &screen, name);
        serde_json::to_string(&out).map_err(|e| {
            TermError::new(
                super::session::TermErrorCode::Marshal,
                format!("explain 输出编码失败：{e}"),
            )
        })
    }

    /// 腿的呈现分类（日志用）。
    fn leg_kind_of(&self, name: &str, key: LegKey) -> &'static str {
        let st = self.lock_state();
        st.sessions
            .get(name)
            .and_then(|rt| rt.legs.iter().find(|l| l.key == key))
            .map(|l| l.kind.as_str())
            .unwrap_or("detached")
    }

    /// 腿是否声明了 surface 能力（上行帧的门面）。
    fn leg_is_surface(&self, name: &str, key: LegKey) -> bool {
        let st = self.lock_state();
        st.sessions
            .get(name)
            .and_then(|rt| rt.legs.iter().find(|l| l.key == key))
            .is_some_and(|l| l.surface.is_some())
    }

    fn logf(&self, msg: &str) {
        (self.logf)(msg);
    }

    /// 服务锁获取（中毒恢复口径统一：任一持锁线程 panic 不该让整个 term 面殉葬——
    /// **锁安全 ≠ 状态一致**：恢复后可能读到半更新字段，处置保守优于级联崩溃。
    /// 后果口径（Q-D 代码门 H1）：最坏 = 一拍脏数据——采样写入的
    /// `state_v2/last_scan_seq/prev_cpu/prev_quiet` 每拍全量重算，`content_seq` 随
    /// 每批 PTY 输出自增 ⇒ 屏扫短路会随下次输出自愈；`Hygiene` 的 `pending_idle`
    /// 按墙钟过期。真正不可自愈的只有单字段漂移类（例 `LegOut.qbytes`），其处置
    /// 路径保守：该腿持续「超限入队失败 → needSnapshot」）。
    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- 采样：agent / 任务状态（Go sampleLoop/sampleOnce/sample）----

    /// tick 级注入键（测试唯一化；见 `svc_id`）。
    #[cfg(test)]
    fn tick_inject_key(&self) -> String {
        format!("tick:{}", self.svc_id)
    }

    fn sample_loop(&self) {
        loop {
            std::thread::sleep(SAMPLE_PERIOD);
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            // F7（代码门 A2）：一拍**整体**兜底——`read_procs`（/proc 或 ps）与会话名快照
            // 记账 panic 不得让**服务级**检测线程停摆（按会话的 catch 只保「单会话不停摆」，
            // 设计 §2 F7 给 sample 的理由正是「不能全线停摆」——整拍门在此补齐）
            let _ = guard_thread(ThreadRole::Sample, "", &self.logf, || self.sample_tick());
        }
    }

    /// 采样一拍（进程表 + 逐会话 [`TermService::sample_once`]）。
    fn sample_tick(&self) {
        #[cfg(test)]
        maybe_inject_panic(ThreadRole::Sample, &self.tick_inject_key());
        // 快照（名字, 代, PTY PID）：所有锁外采样回写前都必须重新核验会话身份。
        let named: Vec<(String, u64, i32)> = {
            let st = self.lock_state();
            st.registry
                .session_names()
                .into_iter()
                .filter_map(|n| st.sessions.get(n).filter(|rt| !rt.stopped.load(Ordering::Relaxed))
                    .map(|rt| (n.to_string(), rt.gen, rt.pty.pid())))
                .collect()
        };
        // Native metadata calls never run under the service lock or in LIST.
        // Keep cwd sampling independent from the optional agent detector.
        for (name, gen, pid) in &named {
            let ctx = format!("会话 {name} cwd ");
            let _ = guard_thread(ThreadRole::Sample, &ctx, &self.logf, || {
                if let Ok(cwd) = super::cwd::process_cwd(*pid) {
                    self.store_cwd(name, *gen, *pid, cwd);
                }
            });
        }
        if !self.cfg.detect || named.is_empty() { return; }
        let procs = agent::read_procs();
        for (name, gen, _) in named {
            // F7：采样是服务级线程——按会话 catch，单会话 panic 只跳本拍
            let ctx = format!("会话 {name} ");
            if let Some(action) =
                guard_thread(ThreadRole::Sample, &ctx, &self.logf, || self.sample_once(&name, gen, &procs))
            {
                debug_assert_eq!(action, PanicAction::SkipSession);
            }
        }
    }

    fn store_cwd(&self, name: &str, gen: u64, pid: i32, cwd: std::path::PathBuf) {
        let mut st = self.lock_state();
        if st.registry.session(name).is_none_or(|session| session.done) { return; }
        if let Some(rt) = rt_of_mut(&mut st, name, gen)
            .filter(|rt| rt.pty.pid() == pid && !rt.stopped.load(Ordering::Relaxed)) {
            let changed = rt.observed_cwd.as_ref() != Some(&cwd) && rt.scan.pwd_path().is_empty();
            rt.observed_cwd = Some(cwd);
            if changed { self.publish_metadata(&mut st); }
        }
    }

    fn sample_once(&self, name: &str, sess_gen: u64, procs: &[ProcInfo]) {
        maybe_inject_panic(ThreadRole::Sample, name);
        let now = now_ms();
        let mut guard = self.lock_state();
        let st = &mut *guard;
        if st.registry.session(name).is_none_or(|s| s.done) {
            return;
        }
        // 字段级拆分借用（rt_of_mut 收整个 &mut State 会锁死 manifests 的并读）
        let Some(rt) = st.sessions.get_mut(name).filter(|rt| rt.gen == sess_gen) else { return };
        if rt.stopped.load(Ordering::Relaxed) {
            return;
        }
        let fg = rt.pty.foreground_pgid();
        let prev_agent = rt.agent;

        // 身份腿先跑：屏幕证据的短路判据要「agent 已知/是否变化」（任务 4.7）。
        // manifests（不可变字段）与 rt（sessions 可变字段）是 State 的拆分借用。
        let ev = screen_evidence_locked(st.manifests.as_ref(), rt, procs, fg);
        let probe = agent::AgentProbe {
            procs,
            fg_pgid: fg,
            prev_cpu: rt.prev_cpu,
            out_bytes: rt.out_bytes(now),
            prev_state: rt.state_v2,
            prev_quiet: rt.prev_quiet,
            shell_pid: rt.pty.pid(),
            screen: ev.as_ref(),
            osc_status: rt.scan.osc_status(),
        };
        let v = agent::classify_agent(&probe);
        // 每拍从当前前台进程重取，不读last_scan_proc（它在无变化短路后可滞留旧身份）。
        let label = current_agent_label(st.manifests.as_ref(), procs, fg, v.agent);
        let label_changed = rt.agent_label != label;
        rt.agent_label = label;
        if v.cpu >= 0 {
            rt.prev_cpu = Some(v.cpu);
        }
        rt.prev_quiet = v.quiet;
        let mut agent_changed = false;
        if v.agent != prev_agent {
            rt.scan.clear_osc_evidence();
            agent_changed = true;
        }
        if ev.is_some() {
            rt.last_scan_seq = rt.content_seq;
        }
        // 状态机卫生（任务 4.7）：working→普通 idle 确认窗 / skip_state_update 冻结 /
        // blocked 定期重发
        let process_exited = v.agent == frames::agent::UNKNOWN && v.state_v2 == frames::state_v2::IDLE;
        let visible_idle = ev.as_ref().is_some_and(|e| e.visible_idle);
        let visible_blocker = ev.as_ref().is_some_and(|e| e.visible_blocker);
        let freeze = ev.as_ref().is_some_and(|e| e.skip_update);
        if freeze && v.agent == prev_agent {
            if label_changed { self.publish_metadata(st); }
            return; // 覆盖屏 + 身份未变：整拍不发布（状态冻结，列表停在上一状态）
        }
        let next_state = if freeze { rt.state_v2 } else { v.state_v2 };
        if next_state != rt.state_v2
            && rt.hygiene.should_hold_working_to_idle(
                rt.state_v2,
                next_state,
                visible_idle,
                visible_blocker,
                agent_changed,
                process_exited,
                Instant::now(),
            )
        {
            if label_changed { self.publish_metadata(st); }
            return; // 本拍按住不发（暂态空屏被确认窗吸收）
        }
        let metadata_changed = next_state != rt.state_v2 || v.agent != prev_agent || label_changed;
        let mut publish = next_state != rt.state_v2 || v.agent != prev_agent;
        if !publish && rt.hygiene.should_republish_blocked(rt.state_v2, Instant::now()) {
            publish = true; // blocked 持续期间定期重发，保持消费方新鲜
        }
        if !publish {
            if label_changed { self.publish_metadata(st); }
            return;
        }
        rt.agent = v.agent;
        rt.state_v2 = next_state;
        let suffix = if freeze { "（skip_state_update 冻结）" } else { "" };
        self.logf(&format!(
            "term: 会话 {} 状态 {}/{}（fg={} procs={} 依据={}）{}",
            rt.name,
            agent::agent_name(v.agent),
            frames::state_v2::name(next_state),
            fg,
            procs.len(),
            v.evidence,
            suffix
        ));
        push_state_to_legs(rt);
        if metadata_changed { self.publish_metadata(st); }
    }
}

// ---------------------------------------------------------------------------
// 锁内助手（自由函数——避开 &self 与 &mut State 的借用交叠）
// ---------------------------------------------------------------------------

fn session_cwd(rt: &SessRt) -> Option<String> {
    let reported = rt.scan.pwd_path();
    if !reported.is_empty() { return Some(reported); }
    rt.observed_cwd.as_ref().map(|path| path.to_string_lossy().into_owned())
}

#[derive(serde::Serialize)]
struct SubscriptionEntry {
    name: String,
    title: String,
    agent: &'static str,
    #[serde(rename = "agentLabel", skip_serializing_if = "Option::is_none")]
    agent_label: Option<String>,
    #[serde(rename = "stateV2")]
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(rename = "createdMs")]
    created_ms: u64,
    pid: i32,
}

fn subscription_entries(state: &State) -> Result<Vec<SubscriptionEntry>, session_watch::Error> {
    let mut out = Vec::new();
    let mut bytes = 0;
    for name in state.registry.session_names() {
        if state.registry.session(name).is_none_or(|session| session.done) { continue; }
        let Some(rt) = state.sessions.get(name) else { continue };
        let cwd = session_cwd(rt);
        // Bound cloned material as well as encoded JSON (escaping can expand it).
        bytes += 256 + rt.name.len() + rt.scan.title().len() + rt.agent_label.len()
            + cwd.as_ref().map_or(0, String::len);
        if bytes > session_watch::MAX_JSON_BYTES { return Err(session_watch::Error::Limit); }
        out.push(SubscriptionEntry {
            name: rt.name.clone(),
            title: rt.scan.title().to_owned(),
            agent: agent::agent_name(rt.agent),
            agent_label: (!rt.agent_label.is_empty()).then(|| rt.agent_label.clone()),
            state: frames::state_v2::name(rt.state_v2),
            cwd,
            created_ms: rt.created_ms,
            pid: rt.pty.pid(),
        });
    }
    Ok(out)
}

/// STATE 帧投递到所有腿（latest-wins；状态单轨化——surface 与 raw 腿同一枚举）。
fn push_state_to_legs(rt: &SessRt) {
    if rt.legs.is_empty() {
        return;
    }
    let payload = frames::enc_state(rt.agent, rt.state_v2, rt.scan.title());
    for l in &rt.legs {
        l.out.enqueue_state(WriteItem::new(Op::STATE, payload.clone()));
    }
}

/// 注册引发的腿断落运行态（ENDED 经各自写者送达；从 rt.legs 摘除 + 判据行日志——
/// Go endLegLocked 对每条断腿都打「腿断开」行，finish/takeover/self_reconnect 同面）。
fn apply_end_to_leg_rt(logf: &Logf, rt: &mut SessRt, e: &LegEnd) {
    if let Some(idx) = rt.legs.iter().position(|l| l.key == e.key) {
        let l = rt.legs.remove(idx);
        match l.surface.as_ref().map(|s| s.stats) {
            Some(st) => logf(&format!(
                "term: 会话 {} 腿断开（kind={} 原因={}）｜快照={} 差分={} 降级={} 背压={} 队列溢出={} 编码失败={} 分片={} 下行={}B FETCH 命中={} 落空={}",
                rt.name, l.kind.as_str(), e.why, st.snapshots, st.diffs, st.degrades, st.backpressure,
                st.queue_overflow, st.encode_failed, st.fragments, st.bytes_out, st.fetch_hits, st.fetch_miss
            )),
            None => logf(&format!(
                "term: 会话 {} 腿断开（kind={} 原因={}）",
                rt.name, l.kind.as_str(), e.why
            )),
        }
        if let Some((code, reason)) = &e.ended {
            l.out.finish_ended(WriteItem::new(Op::ENDED, frames::enc_ended(*code, reason)));
        } else {
            l.out.finish_quit();
        }
    }
}

/// 活动腿的主题/剪贴板回落（Go applyActiveThemeLocked，任务 3.3）：活动切换后
/// 新 active 腿的主题落到会话 vt（OSC 10/11 查询按它应答）、剪贴板读缓存发布。
fn apply_active_theme_locked(rt: &mut SessRt, active: Option<LegKey>) {
    let Some(active) = active else { return };
    let Some(l) = rt.legs.iter().find(|l| l.key == active) else { return };
    let (theme_known, theme, clip) = (l.theme_known, l.theme, l.clip_cache.clone());
    if theme_known {
        if let Some(vt) = rt.vt.as_mut() {
            vt.set_default_colors(theme.0, theme.1);
        }
    }
    rt.clip_cache = clip;
}

fn response_owner(rt: &SessRt, active: Option<LegKey>) -> Option<LegKey> {
    active.filter(|key| rt.legs.iter().any(|leg| leg.key == *key && leg.kind == LegKind::Host))
}

fn bounded_history_rows(vt: &SessionVt, from: u64, count: usize, budget: usize) -> (Vec<u8>, u16) {
    let mut encoded = Vec::new();
    let mut accepted = 0;
    let cell_rows = Size::MAX_VIEWPORT_CELLS / vt.size().0 as usize;
    for index in 0..count.min(FETCH_ROWS_MAX as usize).min(cell_rows) {
        let rows = vt.rows_at(from.saturating_add(index as u64), 1);
        if rows.is_empty() { break; }
        let bytes = super::codec::encode_rows(&rows);
        if encoded.len().saturating_add(bytes.len()) > budget { break; }
        encoded.extend(bytes);
        accepted += 1;
    }
    (encoded, accepted)
}

fn bounded_mirror_rows(vt: &SessionVt, count: usize, budget: usize) -> (Vec<u8>, u16) {
    let mut encoded = Vec::new();
    let mut length = 0usize;
    let top = vt.scrollbar().offset;
    let cell_rows = Size::MAX_VIEWPORT_CELLS / vt.size().0 as usize;
    for index in 0..count.min(cell_rows) {
        let Some(from) = top.checked_sub(index as u64 + 1) else { break };
        let rows = vt.rows_at(from, 1);
        if rows.is_empty() { break; }
        let bytes = super::codec::encode_rows(&rows);
        if length.saturating_add(bytes.len()) > budget { break; }
        length += bytes.len();
        encoded.push(bytes);
    }
    let count = encoded.len() as u16;
    let mut out = Vec::with_capacity(length);
    for row in encoded.into_iter().rev() { out.extend(row); }
    (out, count)
}

/// 调用方持服务锁：真实与哨兵尺寸都必须让 PTY、共享 VT 同步；pump 只会看到
/// 完整尺寸状态。哨兵不改变注册表/ring 的基准尺寸，恢复世代守卫仍按基准重验。
fn resize_pty_vt_locked(rt: &mut SessRt, size: Size) {
    rt.pty.resize(size.cols(), size.rows());
    if let Some(vt) = rt.vt.as_mut() {
        let _ = vt.resize(size.cols(), size.rows());
    }
    for leg in &mut rt.legs {
        if let Some(surface) = leg.surface.as_mut() {
            surface.mark_need_snapshot("resize");
        }
    }
    if rt.any_surface() { rt.wake_surface(); }
}

/// 尺寸应用（applySizeLocked）：PTY setsize + epoch + vt 重排 + 全 surface 腿标记全量
/// （被动腿会拒收几何不符的差分，任务 3.1 的连带义务）+ **异几何 raw 腿注入清屏序**。
///
/// raw 腿本地不渲染（字节透传），会话收窄后 PTY 内程序按新宽重画只覆盖新宽度，
/// 本地更宽的腿在旧宽度外残留上一帧画面（Go 基线同缺口）——上报几何 ≠ 新会话
/// 几何的 raw 腿先清屏再收重画；上报几何 == 新会话几何的腿（含触发腿）本地网格
/// 与会话一致，程序重画正好覆盖整行，不清（免闪屏）。
///
/// 入参是 [`Size`]——非 0 且在限内由类型保证（入径归一 + [`super::vt::SessionVt`] 硬拒
/// 之外的门移到编译期）；`RESIZE 0×0` 在入径已被拦下（F1b），这里不再需要 0 判断。
fn apply_size_locked(rt: &mut SessRt, size: Size) {
    if rt.stopped.load(Ordering::Relaxed) {
        return;
    }
    if rt.size() == size {
        return;
    }
    resize_pty_vt_locked(rt, size);
    rt.ring.note_size(size);
    for l in &mut rt.legs {
        if l.surface.is_none() && l.size != size {
            // 清屏 + 跳环尾（同一锁内，写者的 peek 线性化在后）：清屏帧只清屏幕，
            // 环里积压的旧几何画面会在清屏后涌出把残留重新画上——跳到环尾，
            // 清屏后直接接 resize 之后的新输出（TUI 的重画帧由哨兵保证到达）。
            l.skip_to = rt.ring.written().max(l.skip_to);
            l.out.enqueue(WriteItem::new(Op::DATA, RESIZE_CLEAR_SEQ.to_vec()), 0);
        }
    }
    if rt.any_surface() {
        rt.wake_surface();
    }
}

/// 焦点 nudge 字节的纯判据（F3 三态单测面）：会话已收工 / 程序未开 `?1004` ⇒ None。
fn nudge_bytes_for(stopped: bool, focus_mode: bool, focus_in: bool) -> Option<&'static [u8]> {
    if stopped || !focus_mode {
        return None;
    }
    Some(if focus_in { b"\x1b[I" } else { b"\x1b[O" })
}

/// 整帧是否只含 SGR 无键鼠标移动序列（`CSI < 35 ; col ; row M`——`?1003` any-event
/// 模式下鼠标划过窗口的 hover 流；35 = 32(motion) | 3(无键按下)）。
///
/// 用途：把「鼠标划过窗口、未点击」从输入活动中摘出——记活动会把会话几何搬到该腿
/// （最近活动者赢），两窗口异宽时纯浏览即反复搬几何 + 对面腿反复清屏重排。判定
/// **保守**：键盘、带键拖动（32|0/1/2）、滚轮（64/65）、其他鼠标编码（X10/UTF-8）、
/// 焦点序列、跨帧截断的半截序列、空帧 ⇒ 一律 `false`（按真输入记活动）——误判只会
/// 多记活动（= 现状行为），不会丢「一敲即回本机网格」。
fn pure_mouse_motion(payload: &[u8]) -> bool {
    const MOTION_HEAD: &[u8] = b"\x1b[<35;";
    if payload.is_empty() {
        return false;
    }
    let mut i = 0;
    loop {
        if i == payload.len() {
            return true;
        }
        if !payload[i..].starts_with(MOTION_HEAD) {
            return false;
        }
        i += MOTION_HEAD.len();
        for field in 0..2 {
            let digits = i;
            while i < payload.len() && payload[i].is_ascii_digit() {
                i += 1;
            }
            if i == digits {
                return false; // 坐标参数为空 = 畸形/截断
            }
            let want = if field == 0 { b';' } else { b'M' };
            if i >= payload.len() || payload[i] != want {
                return false;
            }
            i += 1;
        }
    }
}

/// 观察接入只在明确的用户操作时接管。焦点、放键与悬停不会改变共享几何。
fn observer_input_is_activity(event: &frames::InputEvent) -> bool {
    match event {
        frames::InputEvent::Key { action: 1 | 2, .. } => true,
        frames::InputEvent::Text { flags, text } => !text.is_empty()
            && (flags & frames::text_bits::PASTE != 0 || !pure_terminal_reply(text.as_bytes())),
        frames::InputEvent::Mouse { action: 0, button: 1..=11, .. } => true,
        _ => false,
    }
}


/// 整帧是否只含**终端应答**序列——本地终端对程序查询（DA/OSC/DCS/CPR/kitty 探测）
/// 的自动回投。与 hover 同理摘出输入活动：应答不是用户操作。
///
/// 双 raw 腿场景的反馈环（本判据的存在理由）：程序发查询 → 透传双腿 → 两个本地
/// 终端各自应答 → 应答作为 DATA 上行各自记活动 → 几何随应答到达顺序在两腿间
/// 反复搬（每搬一次 TUI 重画又可能发新查询）——用户看到 UI 宽↔窄跳多次。
///
/// 认的形态（整帧须全部由这些构成，可多条连发）：
/// - OSC 应答：`ESC ] … (BEL | ESC \)`（OSC 10/11 颜色、标题等）；
/// - DCS 应答：`ESC P … ESC \`（DA3、XTGETTCAP 等）；
/// - CSI 应答：`ESC [ 参数 final ∈ {c,n,q,R,u,y}`，参数形 = `?`/`>` 开头
///   （DA1/DA2/DECRPM/kitty 查询应答的标志），或纯数字（`;` 分隔）且 final ∈ {R,n}
///   （CPR / DSR-OK）。
///
/// 保守面（一律 `false` = 按真输入记活动）：键盘、焦点（`\x1b[I`/`\x1b[O`）、
/// kitty 键盘**输入**编码（`CSI <code>;<mods>u`——纯数字参数，非 `?` 开头）、
/// 方向/功能键、鼠标（final M/m 不在集）、跨帧截断的半截序列、空帧。误判只会
/// 多记活动（= 现状行为），不会丢「一敲即回本机网格」。
fn pure_terminal_reply(payload: &[u8]) -> bool {
    /// CSI 应答参数区字符白名单（键盘输入参数只有数字与 `;`——含这些符号的帧
    /// 不可能来自键编码）。
    fn reply_param_byte(b: u8) -> bool {
        b.is_ascii_digit() || matches!(b, b';' | b'?' | b'>' | b'$' | b'\'' | b'"' | b' ' | b'=' | b'!' | b'*')
    }
    if payload.is_empty() {
        return false;
    }
    let mut i = 0;
    loop {
        if i == payload.len() {
            return true;
        }
        // 每条应答都从 ESC 起；终结符（BEL/ST）必须是完整二字节形态才算完——
        // 截断的半截按真输入处理（保守）。
        if i + 1 >= payload.len() || payload[i] != b'\x1b' {
            return false;
        }
        match payload[i + 1] {
            b']' => {
                i += 2;
                loop {
                    match payload.get(i) {
                        Some(b'\x07') => {
                            i += 1;
                            break;
                        }
                        Some(b'\x1b') if payload.get(i + 1) == Some(&b'\\') => {
                            i += 2;
                            break;
                        }
                        Some(_) => i += 1,
                        None => return false, // OSC 未终结 = 截断
                    }
                }
            }
            b'P' => {
                i += 2;
                loop {
                    match payload.get(i) {
                        Some(b'\x1b') if payload.get(i + 1) == Some(&b'\\') => {
                            i += 2;
                            break;
                        }
                        Some(_) => i += 1,
                        None => return false, // DCS 未终结 = 截断
                    }
                }
            }
            b'[' => {
                i += 2;
                let param = i;
                while i < payload.len() && reply_param_byte(payload[i]) {
                    i += 1;
                }
                let Some(&final_b) = payload.get(i) else { return false };
                // `m`（modifyOtherKeys 类应答 `CSI ? … m`）只认 `?`/`>` 开头形——
                // 输入侧的鼠标释放是 `CSI < … m`（带 `<`，param 白名单外），无冲突。
                // `t`（XTWINOPS 窗口/像素尺寸应答 `CSI 4;<h>;<w>t` 等）全认——输入侧
                // 无 final t 的键编码；日志实证（2026-10-14）：TUI 重画发像素查询、
                // 双腿各自应答自己的像素尺寸，`t` 漏网时每敲一键几何就被两条应答
                // 各搬一次（UI 宽↔窄反复跳的最后一环）。
                // `S`（XTSMGRAPHICS 图形能力应答 `CSI ? … S`）只认 `?`/`>` 开头形
                // ——纯数字 `CSI <n>S` 是 SU（上滚）输出序列，保守不认。
                if !matches!(final_b, b'c' | b'n' | b'q' | b'R' | b'u' | b'y' | b'm' | b't' | b'S') {
                    return false;
                }
                let p = &payload[param..i];
                let known_shape = match p.first() {
                    Some(b'?') | Some(b'>') => true, // DA1/DA2/DECRPM/kitty 应答标志
                    _ => {
                        // 纯数字形：CPR（R）/ DSR-OK（n）/ XTWINOPS 尺寸·位置（t）
                        matches!(final_b, b'R' | b'n' | b't')
                            && p.iter().all(|b| b.is_ascii_digit() || *b == b';')
                    }
                };
                if !known_shape {
                    return false;
                }
                i += 1;
            }
            _ => return false,
        }
    }
}

/// 整帧是否只含焦点**失去**事件（`CSI O`，`?1004`）。
///
/// 离开窗口不是使用它；且 macOS 焦点切换时旧窗口的 focus-out 与新窗口的
/// focus-in 经**两条腿**分别上行、到达顺序不保证——focus-out 若记活动，乱序时
/// 会把几何翻回用户刚离开的窗口（表现为切到新窗口打字时 UI 又跳走一次）。
/// focus-in 仍算输入（点它 = 用它）。
///
/// 输入侧不可能拼出 `\x1b[O` 三字节形：Alt+O = `\x1bO`（无 `[`），SS3 功能键
/// `\x1bOP/Q/R/S` 同为无 `[` 形。
fn pure_focus_out(payload: &[u8]) -> bool {
    !payload.is_empty() && payload.chunks(3).all(|c| c == b"\x1b[O")
}

/// 快照镜像窗口的实际行数（F1c 调用点口径）：`min(rows × MIRROR_VIEWPORTS, 行数预算)`。
fn mirror_window_rows(cols: u16, rows: u16) -> usize {
    (rows as usize * super::codec::MIRROR_VIEWPORTS).min(mirror_rows_budget(cols as usize))
}

/// 非阻塞投递一条到每会话 PTY 注入队列；队列满 ⇒ 计数 + 节流日志（F6）。
/// 调用方可以在**锁内**调（`try_send` 不阻塞——F3 的顺序保证）。
fn try_send_or_count(
    tx: &SyncSender<PtyInject>,
    item: PtyInject,
    counter: &AtomicU64,
    logf: &Logf,
    name: &str,
    what: &str,
    tail: &str,
) {
    match tx.try_send(item) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => count_drop(counter, logf, name, what, tail),
        // 消费者已退出（resp 线程 spawn 失败/写失败退出/收工退出）：同样是丢弃，
        // 但归因不同（代码门 M3——原实现静默，F6 观测面对这一面是盲区）
        Err(TrySendError::Disconnected(_)) => count_drop(counter, logf, name, what, "（消费者已退出）"),
    }
}

/// 丢弃计数 + 节流日志（首 3 次 + 每 100 次；沿用 Q-C F6 形态——防刷屏又不丢首现）。
fn count_drop(counter: &AtomicU64, logf: &Logf, name: &str, what: &str, tail: &str) {
    let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 3 || n.is_multiple_of(100) {
        logf(&format!("term: 会话 {name} {what}丢弃 {n} 条{tail}"));
    }
}

/// PTY 注入入队（F3：调用方持锁，非阻塞——队列序 = 状态迁移序）。
fn enqueue_pty_inject(rt: &SessRt, bytes: &'static [u8], logf: &Logf) {
    try_send_or_count(
        &rt.resp_tx,
        PtyInject::Nudge(bytes),
        &rt.nudge_dropped,
        logf,
        &rt.name,
        "PTY 注入",
        "（队列满）",
    );
}

/// 屏幕证据（Go screenEvidenceLocked）：身份选表 → 空闲短路 → 求值。
fn screen_evidence_locked(
    manifests: Option<&manifest::Loader>,
    rt: &mut SessRt,
    procs: &[ProcInfo],
    fg_pgid: i32,
) -> Option<agent::ScreenEvidence> {
    let manifests = manifests?;
    let vt = rt.vt.as_mut()?;
    let proc_name =
        agent::foreground_agent_name(procs, fg_pgid, |n| manifests.for_process(n).is_some());
    if proc_name.is_empty() {
        return None;
    }
    // 空闲短路：判据用本拍进程名（agentKnown = 有名字；agentChanged = 与上次扫屏不同）
    let agent_changed = proc_name != rt.last_scan_proc;
    if rt.hygiene.should_skip_screen_scan(
        rt.state_v2,
        true,
        agent_changed,
        false,
        rt.content_seq,
        rt.last_scan_seq,
        Instant::now(),
    ) {
        return None;
    }
    let comp = manifests.for_process(&proc_name)?;
    // 只喂一屏（视口）纯文本：契约是「最近约一屏」，不是整条回滚
    let in_ = super::manifest::region::Input {
        screen: vt.screen_text(),
        osc_title: rt.scan.title_evidence().to_string(),
        osc_progress: super::scan::progress_payload(rt.scan.progress()),
    };
    let res = comp.evaluate(&in_);
    rt.last_scan_proc = proc_name;
    Some(agent::ScreenEvidence {
        state: state_v2_from_manifest(res.state),
        visible_idle: res.visible_idle,
        visible_blocker: res.visible_blocker,
        visible_working: res.visible_working,
        skip_update: res.skip_state_update,
        rule_id: res.matched_rule.as_ref().map(|r| r.id.clone()).unwrap_or_default(),
        version: comp.manifest.version.clone(),
        source: comp.manifest.source.as_str().to_string(),
        fallback: res.fallback_reason.clone(),
    })
}

/// state → stateV2 映射（Go stateV2FromManifest）。
fn state_v2_from_manifest(s: manifest::State) -> u8 {
    match s {
        manifest::State::Working => frames::state_v2::WORKING,
        manifest::State::Blocked => frames::state_v2::BLOCKED,
        manifest::State::Idle => frames::state_v2::IDLE,
        manifest::State::Unknown => frames::state_v2::UNKNOWN,
    }
}

fn current_agent_label(manifests: Option<&manifest::Loader>, procs: &[ProcInfo], fg_pgid: i32, fallback: u8) -> String {
    let label = manifests.map(|loader| agent::foreground_agent_name(procs, fg_pgid, |name| loader.for_process(name).is_some())).unwrap_or_default();
    if label.is_empty() { agent::agent_name(fallback).to_owned() } else { label }
}

fn dec_name_or(f: &Frame) -> Result<String, Vec<u8>> {
    frames::dec_name(&f.payload).map_err(|e| frames::enc_error("bad_name", &e.to_string()))
}

fn drop_stream(io: FrameIo) {
    // 写半是 dup 出来的 fd——drop 只关一个引用、**不打 FIN**（客户端看不到断）。
    // shutdown(Both) 作用于 socket 本体（两半共享）：裸断腿的客户端立即见 EOF、
    // 留在本线程的读半也随之退出（评审 H3，Go `c.conn.Close()` 同效）。
    let st = io.into_stream();
    let _ = st.shutdown(std::net::Shutdown::Both);
    drop(st);
}

struct Pending {
    key: LegKey,
    op: Op,
    body: PendingBody,
    st: SurfState,
    seq: u64,
}

enum PendingBody {
    Snapshot(SnapshotBody, Arc<(Vec<u8>, Vec<u8>)>),
    Diff(DiffBody, Arc<Vec<super::vt::Row>>),
}

enum NextChunk {
    Data(Vec<u8>),
    CaughtUp,
    Gone,
}

enum Peek {
    Data(Vec<u8>),
    CaughtUp,
    Gone,
}

enum PeekFinal {
    Data(Vec<u8>),
    Drained,
}

// ---------------------------------------------------------------------------
// LIST JSON（Go listJSON 的字段序/omitempty 同款——声明序即 wire 序）
// ---------------------------------------------------------------------------

mod list_json_shape {
    use serde::Serialize;

    /// 在场腿信息（term-host-cli 任务 2.5，design D8：字段只增不改）。
    #[derive(Serialize)]
    pub struct ClientEntryJson {
        pub kind: &'static str,
        pub cols: u16,
        pub rows: u16,
        #[serde(rename = "sinceMs")]
        pub since_ms: i64,
        pub active: bool,
    }

    #[derive(Serialize)]
    pub struct SessionEntryJson {
        pub name: String,
        #[serde(rename = "createdMs")]
        pub created_ms: i64,
        #[serde(rename = "lastActiveMs")]
        pub last_active_ms: i64,
        pub attached: bool,
        pub agent: &'static str,
        #[serde(rename = "agentLabel", skip_serializing_if = "Option::is_none")]
        pub agent_label: Option<String>,
        /// 状态唯一字段（旧 `state` 键已随状态单轨化退役，term-remote 3.3）。
        #[serde(rename = "stateV2")]
        pub state_v2: &'static str,
        pub title: String,
        /// OSC 7 优先，否则为本会话 shell PID 最近成功采样的真实工作目录。
        #[serde(skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String>,
        pub cols: u16,
        pub rows: u16,
        pub pid: i32,
        pub clients: Vec<ClientEntryJson>,
    }
}

use list_json_shape::ClientEntryJson;
use list_json_shape::SessionEntryJson;

// ---------------------------------------------------------------------------
// explain JSON（Go explainOutput 的字段序/omitempty 同款）
// ---------------------------------------------------------------------------

mod explain_json_shape {
    use serde::Serialize;

    #[derive(Serialize)]
    pub struct MatchedRule {
        pub id: String,
        pub priority: i32,
        pub region: String,
        pub state: String,
    }

    #[derive(Serialize)]
    pub struct EvaluatedRule {
        pub id: String,
        pub priority: i32,
        pub region: String,
        pub state: String,
        pub matched: bool,
        #[serde(rename = "regionBytes")]
        pub region_bytes: usize,
    }

    #[derive(Serialize)]
    pub struct ExplainOutput {
        pub agent: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        pub session: String,
        #[serde(skip_serializing_if = "String::is_empty", rename = "manifestSource")]
        pub manifest_source: String,
        #[serde(skip_serializing_if = "String::is_empty", rename = "manifestVersion")]
        pub manifest_version: String,
        pub state: String,
        #[serde(skip_serializing_if = "String::is_empty", rename = "fallbackReason")]
        pub fallback: String,
        #[serde(skip_serializing_if = "Option::is_none", rename = "matchedRule")]
        pub matched: Option<MatchedRule>,
        #[serde(rename = "visibleIdle")]
        pub visible_idle: bool,
        #[serde(rename = "visibleBlocker")]
        pub visible_blocker: bool,
        #[serde(rename = "visibleWorking")]
        pub visible_working: bool,
        #[serde(rename = "skipStateUpdate")]
        pub skip_update: bool,
        pub rules: Vec<EvaluatedRule>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        pub warnings: Vec<String>,
        #[serde(rename = "screenBytes")]
        pub screen_bytes: usize,
    }
}

/// Go `runExplain` 同义（在线/离线同一套依据链——结论与列表判定一致）。
fn run_explain(
    l: &manifest::Loader,
    agent_name: &str,
    screen: &str,
    session: &str,
) -> explain_json_shape::ExplainOutput {
    let comp = l.for_process(agent_name).or_else(|| l.for_id(agent_name));
    let Some(comp) = comp else {
        return explain_json_shape::ExplainOutput {
            agent: agent_name.to_string(),
            session: session.to_string(),
            manifest_source: String::new(),
            manifest_version: String::new(),
            state: "unknown".to_string(),
            fallback: String::new(),
            matched: None,
            visible_idle: false,
            visible_blocker: false,
            visible_working: false,
            skip_update: false,
            rules: Vec::new(),
            warnings: vec!["没有该 agent 的 manifest".to_string()],
            screen_bytes: screen.len(),
        };
    };
    let in_ = super::manifest::region::Input {
        screen: screen.to_string(),
        osc_title: String::new(),
        osc_progress: String::new(),
    };
    let res = comp.evaluate(&in_);
    explain_json_shape::ExplainOutput {
        agent: agent_name.to_string(),
        session: session.to_string(),
        manifest_source: comp.manifest.source.as_str().to_string(),
        manifest_version: comp.manifest.version.clone(),
        state: res.state.as_str().to_string(),
        fallback: res.fallback_reason.clone(),
        matched: res.matched_rule.as_ref().map(|r| explain_json_shape::MatchedRule {
            id: r.id.clone(),
            priority: r.priority,
            region: r.region.clone(),
            state: r.state.as_str().to_string(),
        }),
        visible_idle: res.visible_idle,
        visible_blocker: res.visible_blocker,
        visible_working: res.visible_working,
        skip_update: res.skip_state_update,
        rules: res
            .rules
            .iter()
            .map(|r| explain_json_shape::EvaluatedRule {
                id: r.id.clone(),
                priority: r.priority,
                region: r.region.clone(),
                state: r.state.as_str().to_string(),
                matched: r.matched,
                region_bytes: r.region_bytes,
            })
            .collect(),
        warnings: l.warnings().to_vec(),
        screen_bytes: screen.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::wire::ReadFail;

    fn subscription_client(service: &Arc<TermService>) -> Client {
        let (server, client) = UnixStream::pair().unwrap();
        service.serve_one(server);
        let mut client = Client::from_stream(client);
        client.send(Op::SUBSCRIBE, &[]);
        client
    }

    fn watch_until(client: &mut Client, predicate: impl Fn(&serde_json::Value) -> bool, seconds: u64) -> (u64, serde_json::Value) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut assembler = session_watch::Assembler::default();
        loop {
            let frame = client.io.read_frame_deadline(deadline.saturating_duration_since(Instant::now())).unwrap();
            assert_eq!(frame.op, Op::SESSION_LIST, "subscription must never emit surface or raw frames");
            if let Some((revision, json)) = assembler.push(&frame.payload).unwrap() {
                let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
                assert_eq!(value["metadataRevision"].as_u64(), Some(revision));
                if predicate(&value) { return (revision, value); }
            }
        }
    }

    #[test]
    fn subscription_pushes_unattached_create_title_cwd_state_label_and_exit() {
        let service = svc_with_manifests(TermConfig { detect: false,
            shell: Some("read line; printf '\\033]0;watched\\007\\033]7;file://localhost/watch-cwd\\007\\033]21337;status=blocked\\007'; cat".into()),
            ..Default::default() }, Arc::new(Mutex::new(Vec::new())), true);
        struct Close(Arc<TermService>);
        impl Drop for Close { fn drop(&mut self) { self.0.close(); } }
        let _close = Close(Arc::clone(&service));
        let mut client = subscription_client(&service);
        let (initial, _) = watch_until(&mut client, |_| true, 3);
        assert_eq!(initial, 1);
        service.create_only("watched-session", false).unwrap();
        let (created, value) = watch_until(&mut client, |v| v["sessions"].as_array().is_some_and(|s| s.len() == 1), 3);
        assert!(created > initial);
        assert!(value["sessions"][0].get("clients").is_none());
        assert!(value["sessions"][0].get("lastActiveMs").is_none());
        let (pty, generation, fg) = {
            let state = service.lock_state();
            let rt = &state.sessions["watched-session"];
            assert!(rt.legs.is_empty());
            (Arc::clone(&rt.pty), rt.gen, rt.pty.foreground_pgid())
        };
        assert!(pty.write_input(b"go\n"));
        let (titled, _) = watch_until(&mut client, |v| v["sessions"][0]["title"] == "watched" && v["sessions"][0]["cwd"] == "/watch-cwd", 3);
        assert!(titled > created);
        let pi = [ProcInfo { pid: pty.pid() + 1, ppid: pty.pid(), pgid: fg,
            cpu: 0, args: "node /usr/bin/pi.js".into() }];
        service.sample_once("watched-session", generation, &pi);
        let (sampled, _) = watch_until(&mut client, |v| v["sessions"][0]["agentLabel"] == "pi" && v["sessions"][0]["stateV2"] == "blocked", 3);
        assert!(sampled > titled);
        let listed: serde_json::Value = serde_json::from_str(&service.list_json()).unwrap();
        assert_eq!(listed["metadataRevision"].as_u64(), Some(sampled));
        assert_eq!(listed["sessions"][0]["clients"].as_array().unwrap().len(), 0);
        service.kill("watched-session").unwrap();
        let (ended, _) = watch_until(&mut client, |v| v["sessions"].as_array().is_some_and(Vec::is_empty), 5);
        assert!(ended > sampled);
    }

    #[test]
    fn subscription_heartbeat_and_peer_cancellation_release_capacity() {
        let service = svc_with(TermConfig { detect: false, ..Default::default() }, Arc::new(Mutex::new(Vec::new())));
        let mut client = subscription_client(&service);
        let (first, _) = watch_until(&mut client, |_| true, 3);
        let (heartbeat, _) = watch_until(&mut client, |_| true, 7);
        assert_eq!(heartbeat, first, "idle heartbeat is a complete same-revision snapshot");
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(2);
        while service.active_conns() != 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(service.subscriptions.load(Ordering::Relaxed), 0);
        service.close();
    }

    #[test]
    fn subscription_slow_large_group_keeps_state_and_fast_peer_live_then_coalesces() {
        let service = svc_with(TermConfig { detect: false, shell: Some("cat".into()),
            ..Default::default() }, Arc::new(Mutex::new(Vec::new())));
        struct Close(Arc<TermService>);
        impl Drop for Close { fn drop(&mut self) { self.0.close(); } }
        let _close = Close(Arc::clone(&service));
        service.create_only("large-watch", false).unwrap();
        let first_revision = {
            let mut state = service.lock_state();
            let rt = state.sessions.get_mut("large-watch").unwrap();
            rt.agent_label = "x".repeat(600 << 10);
            rt.scan.write(b"\x1b]0;before\x07\x1b]7;file://localhost/fixed\x07");
            rt.scan.take_metadata_changed();
            service.publish_metadata(&mut state);
            state.metadata_revision
        };
        let (server, socket) = UnixStream::pair().unwrap();
        let small: libc::c_int = 4096;
        assert_eq!(unsafe { libc::setsockopt(server.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF,
            (&small as *const libc::c_int).cast(), std::mem::size_of_val(&small) as libc::socklen_t) }, 0);
        service.serve_one(server);
        let mut slow = Client::from_stream(socket);
        slow.send(Op::SUBSCRIBE, &[]);
        let first = slow.io.read_frame_deadline(Duration::from_secs(3)).unwrap();
        assert_eq!(first.op, Op::SESSION_LIST);
        assert_eq!(first.payload[8], 1, "large JSON must be a fragmented group");
        let mut assembler = session_watch::Assembler::default();
        assert!(assembler.push(&first.payload).unwrap().is_none());
        // Keep the large first group blocked in its tiny send buffer. A producer
        // and a separate fast subscriber must not wait for this consumer.
        let started = Instant::now();
        let latest = {
            let mut state = service.lock_state();
            for title in [b"\x1b]0;middle-1\x07".as_slice(), b"\x1b]0;middle-2\x07", b"\x1b]0;latest\x07"] {
                state.sessions.get_mut("large-watch").unwrap().scan.write(title);
                service.publish_metadata(&mut state);
            }
            state.metadata_revision
        };
        assert!(started.elapsed() < Duration::from_secs(2), "slow socket write held the metadata lock");
        let mut fast = subscription_client(&service);
        let (revision, value) = watch_until(&mut fast, |_| true, 3);
        assert_eq!(revision, latest);
        assert_eq!(value["sessions"][0]["title"], "latest");
        assert_eq!(latest, first_revision + 3);
        let deadline = Instant::now() + Duration::from_secs(3);
        let original = loop {
            let frame = slow.io.read_frame_deadline(deadline.saturating_duration_since(Instant::now())).unwrap();
            assert_eq!(frame.op, Op::SESSION_LIST);
            if let Some(snapshot) = assembler.push(&frame.payload).unwrap() { break snapshot; }
        };
        assert_eq!(original.0, first_revision);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&original.1).unwrap()["sessions"][0]["title"], "before");
        let (resumed, snapshot) = watch_until(&mut slow, |_| true, 3);
        assert_eq!(resumed, latest, "intermediate changes must coalesce instead of queueing snapshots");
        assert_eq!(snapshot["sessions"][0]["title"], "latest");
    }

    #[test]
    fn subscription_caps_and_rejects_payload_or_unexpected_upstream() {
        let service = svc_with(TermConfig { detect: false, ..Default::default() }, Arc::new(Mutex::new(Vec::new())));
        let mut clients = Vec::new();
        for _ in 0..session_watch::MAX_SUBSCRIPTIONS {
            let mut client = subscription_client(&service);
            watch_until(&mut client, |_| true, 3);
            clients.push(client);
        }
        let mut excess = subscription_client(&service);
        let error = excess.expect(Op::ERROR, 3);
        assert_eq!(frames::dec_error(&error.payload).unwrap().0, "too_many_clients");
        clients.clear();
        let deadline = Instant::now() + Duration::from_secs(2);
        while service.subscriptions.load(Ordering::Relaxed) != 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let (server, client) = UnixStream::pair().unwrap();
        service.serve_one(server);
        let mut bad = Client::from_stream(client);
        bad.send(Op::SUBSCRIBE, &[1]);
        assert_eq!(frames::dec_error(&bad.expect(Op::ERROR, 3).payload).unwrap().0, "bad_op");
        let mut upstream = subscription_client(&service);
        watch_until(&mut upstream, |_| true, 3);
        upstream.send(Op::LIST, &[]);
        assert!(upstream.io.read_frame_deadline(Duration::from_secs(2)).is_err());
        service.close();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn cwd_sampling_works_without_detection_or_vt_and_preserves_osc7_priority() {
        let service = svc_with(TermConfig { detect: false,
            shell: Some("printf CWD_SAMPLE_READY; cat".into()), ..Default::default() }, Arc::new(Mutex::new(Vec::new())));
        struct CloseOnDrop(Arc<TermService>);
        impl Drop for CloseOnDrop { fn drop(&mut self) { self.0.close(); } }
        let _close = CloseOnDrop(Arc::clone(&service));
        let name = tmp_name("cwd-sample");
        service.create_only(&name, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = service.lock_state();
            let rt = &state.sessions[&name];
            if has_bytes(&rt.ring.read(rt.ring.start(), rt.ring.written() as usize), b"CWD_SAMPLE_READY") { break; }
            drop(state);
            assert!(Instant::now() < deadline, "private PTY shell did not become ready");
            std::thread::sleep(Duration::from_millis(10));
        }
        let (gen, pid) = {
            let mut state = service.lock_state();
            let rt = state.sessions.get_mut(&name).unwrap();
            rt.vt = None; // raw-only fixture, without changing process-global env.
            rt.scan = TermScan::new();
            rt.observed_cwd = None;
            (rt.gen, rt.pty.pid())
        };
        service.sample_tick();
        let expected = super::super::cwd::process_cwd(pid).unwrap();
        let expected_text = expected.to_string_lossy();
        let list: serde_json::Value = serde_json::from_str(&service.list_json()).unwrap();
        assert_eq!(list["sessions"][0]["cwd"].as_str(), Some(expected_text.as_ref()));
        assert_eq!(service.lock_state().sessions[&name].agent, frames::agent::UNKNOWN,
            "disabling agent detection must not disable native cwd metadata");
        service.store_cwd(&name, gen.wrapping_add(1), pid, "/wrong-generation".into());
        service.store_cwd(&name, gen, pid.wrapping_add(1), "/wrong-process".into());
        assert_eq!(service.lock_state().sessions[&name].observed_cwd.as_ref(), Some(&expected));
        {
            let mut state = service.lock_state();
            state.sessions.get_mut(&name).unwrap().scan.write(b"\x1b]7;file://localhost/reported%20project\x07");
        }
        let list: serde_json::Value = serde_json::from_str(&service.list_json()).unwrap();
        assert_eq!(list["sessions"][0]["cwd"], "/reported project", "valid OSC7 remains authoritative");
        service.lock_state().sessions.get_mut(&name).unwrap().scan.write(b"\x1b]7;not-a-file-url\x07");
        let list: serde_json::Value = serde_json::from_str(&service.list_json()).unwrap();
        assert_eq!(list["sessions"][0]["cwd"].as_str(), Some(expected_text.as_ref()));
    }

    #[test]
    fn observer_requires_surface_without_explicit_takeover_before_create() {
        let svc = svc_with(TermConfig { shell: Some("cat".into()), ..Default::default() }, Arc::new(Mutex::new(Vec::new())));
        let (listener, path) = start_listener();
        let serving = Arc::clone(&svc);
        std::thread::spawn(move || serving.serve(listener));
        for (capability, flags) in [(frames::caps::RAW_TERMINAL, hello_flags::OBSERVER | hello_flags::CREATE),
            (frames::caps::SURFACE, hello_flags::OBSERVER | hello_flags::TAKEOVER | hello_flags::CREATE)] {
            let name = tmp_name("bad-observer");
            let mut client = Client::connect(&path);
            client.send(Op::HELLO, &frames::enc_hello(80, 24, flags, &name,
                &frames::enc_hello_tail(capability | frames::caps::KEY_ALT_ESC_PREFIX, "observer")));
            assert_eq!(frames::dec_error(&client.expect(Op::ERROR, 5).payload).unwrap().0, "bad_hello");
            assert!(svc.lock_state().registry.session(&name).is_none(), "无效观察flag不得创建或接管会话");
        }
        svc.close();
    }

    #[test]
    fn observer_surface_keeps_authoritative_grid_and_takes_geometry_only_on_input() {
        use crate::term::codec;
        let cfg = TermConfig { shell: Some(format!(concat!(
            "stty raw -echo; printf '\\033[?1h{}\\r\\nREADY'; ",
            "dd bs=1 count=3 2>/dev/null | od -An -tx1; printf 'SIZE:%s' \"$(stty size)\"; cat"
        ), "W".repeat(110))), ..Default::default() };
        let svc = svc_with(cfg, Arc::new(Mutex::new(Vec::new())));
        struct CloseOnDrop(Arc<TermService>);
        impl Drop for CloseOnDrop { fn drop(&mut self) { self.0.close(); } }
        let _close = CloseOnDrop(Arc::clone(&svc));
        let (listener, path) = start_listener();
        let serving = Arc::clone(&svc);
        std::thread::spawn(move || serving.serve(listener));
        let name = tmp_name("observer");
        let mut active = Client::connect(&path);
        active.send(Op::HELLO, &frames::enc_hello(120, 30, hello_flags::CREATE, &name,
            &frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_ESC_PREFIX, "active")));
        active.expect(Op::ATTACHED, 5);
        active.expect(Op::SNAPSHOT_DONE, 5);
        active.send(Op::THEME, &codec::enc_theme([10, 11, 12], [16, 17, 18], true));
        active.send(Op::LIST, &[]);
        active.expect(Op::LIST, 5);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut state = svc.lock_state();
            if state.sessions.get_mut(&name).unwrap().vt.as_mut().unwrap().plain_text().contains("READY") { break; }
            drop(state);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let active_key = svc.lock_state().registry.session(&name).unwrap().active;
        let mut observer = Client::connect(&path);
        observer.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::OBSERVER, &name,
            &frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_ESC_PREFIX, "observer")));
        let attached = observer.expect(Op::ATTACHED, 5);
        let (cols, rows, ..) = frames::dec_attached(&attached.payload).unwrap();
        assert_eq!((cols, rows), (120, 30));
        let mut assembly = codec::FragAssembler::default();
        let compressed = loop {
            let frame = observer.expect(Op::SNAPSHOT, 5);
            if let Some(body) = assembly.push(&frame.payload).unwrap() { break body; }
        };
        let snapshot = codec::dec_snapshot_body(&codec::gunzip_bytes(&compressed).unwrap()).unwrap();
        let (cols, rows, grid) = codec::decode_grid(&snapshot.grid).unwrap();
        assert_eq!((snapshot.cols, snapshot.rows, cols, rows), (120, 30, 120, 30));
        assert!(grid.iter().any(|row| row.cells.iter().map(|cell| cell.symbol.as_str()).collect::<String>().contains(&"W".repeat(110))));
        observer.expect(Op::SNAPSHOT_DONE, 5);
        observer.send(Op::RESIZE, &frames::enc_resize(60, 20));
        for event in [frames::InputEvent::Focus { gained: true },
            frames::InputEvent::Focus { gained: false },
            frames::InputEvent::Key { key: 76, mods: 0, action: 0, text: String::new() },
            frames::InputEvent::Mouse { action: 2, button: 1, mods: 0, x: 2, y: 2 }] {
            observer.send(Op::INPUT, &frames::enc_input(&event));
        }
        observer.send(Op::THEME, &codec::enc_theme([1, 2, 3], [4, 5, 6], true));
        observer.send(Op::INPUT, &frames::enc_input(&frames::InputEvent::Text { flags: 0, text: "\x1b[0n".into() }));
        observer.send(Op::LIST, &[]); // 同读循环屏障，前序帧均已处理。
        observer.expect(Op::LIST, 5);
        {
            let mut state = svc.lock_state();
            assert_eq!(state.registry.session(&name).unwrap().active, active_key);
            let rt = state.sessions.get_mut(&name).unwrap();
            assert_eq!(rt.replies_dropped, 1, "非活动观察腿的INPUT纯应答必须在写PTY前丢弃");
            assert_eq!(rt.pty.tty_size(), (120, 30));
            assert_eq!(rt.vt.as_ref().unwrap().size(), (120, 30));
            let mut reply = Vec::new();
            rt.vt.as_mut().unwrap().write_collecting(b"\x1b]11;?\x1b\\", &mut |bytes| reply.extend_from_slice(bytes));
            assert!(has_bytes(&reply, b"1010/1111/1212"), "观察腿THEME仅缓存，不改活动程序的颜色");
        }
        observer.send(Op::INPUT, &frames::enc_input(&frames::InputEvent::Key { key: 76, mods: 0, action: 1, text: String::new() }));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut state = svc.lock_state();
            let rt = state.sessions.get_mut(&name).unwrap();
            let text = rt.vt.as_mut().unwrap().plain_text();
            if text.contains("SIZE:20 60") {
                assert!(text.split_whitespace().collect::<Vec<_>>().join(" ").contains("1b 4f 44"), "编码使用共享VT的DECCKM：{text:?}");
                assert_eq!(rt.pty.tty_size(), (60, 20));
                assert_eq!(rt.vt.as_ref().unwrap().size(), (60, 20));
                break;
            }
            drop(state);
            assert!(Instant::now() < deadline, "输入未按活动pane尺寸处理：{text:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_ne!(svc.lock_state().registry.session(&name).unwrap().active, active_key);
        let mut reply = Vec::new();
        svc.lock_state().sessions.get_mut(&name).unwrap().vt.as_mut().unwrap()
            .write_collecting(b"\x1b]11;?\x1b\\", &mut |bytes| reply.extend_from_slice(bytes));
        assert!(has_bytes(&reply, b"0404/0505/0606"), "真实输入接管后使用该观察腿缓存主题");
    }

    #[test]
    fn observer_activity_excludes_automatic_events_and_replies() {
        assert!(!observer_input_is_activity(&frames::InputEvent::Text { flags: 0, text: "\x1b[0n".into() }));
        assert!(observer_input_is_activity(&frames::InputEvent::Text { flags: frames::text_bits::PASTE, text: "\x1b[0n".into() }));
        assert!(observer_input_is_activity(&frames::InputEvent::Key { key: 20, mods: 0, action: 2, text: "a".into() }));
        assert!(!observer_input_is_activity(&frames::InputEvent::Mouse { action: 1, button: 1, mods: 0, x: 1, y: 1 }));
        assert!(observer_input_is_activity(&frames::InputEvent::Mouse { action: 0, button: 1, mods: 0, x: 1, y: 1 }));
        assert!(observer_input_is_activity(&frames::InputEvent::Mouse { action: 0, button: 4, mods: 0, x: 1, y: 1 }), "真实上行应用滚轮输入应接管；本地历史滚动不发INPUT");
    }

    #[test]
    fn raw_truncated_replay_restores_input_modes_for_existing_raw_consumers() {
        let cfg = TermConfig { shell: Some("stty raw -echo; printf '\\033[?1049h\\033[?1h\\033[?2004h\\033[?1004h\\033[?1003h\\033[?1006h\\033[>15u'; printf '%0200dKEEP-TUI' 0; cat".into()), history: 64, replay: 32, ..Default::default() };
        let service = svc_with(cfg, Arc::new(Mutex::new(Vec::new())));
        let (listener, path) = start_listener();
        let running = Arc::clone(&service);
        std::thread::spawn(move || running.serve(listener));
        let name = tmp_name("replay-input");
        service.create_only(&name, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = service.lock_state();
            let rt = state.sessions.get(&name).unwrap();
            if rt.ring.read(rt.ring.start(), 64).ends_with(b"KEEP-TUI") { break; }
            drop(state);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut client = Client::connect(&path);
        client.send(Op::HELLO, &hello(&name, &frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_ESC_PREFIX, "old-raw")));
        let attached = client.expect(Op::ATTACHED, 5);
        assert_ne!(frames::dec_attached(&attached.payload).unwrap().2 & super::super::codec::mode_bits::BRACKETED, 0);
        let mut vt = SessionVt::new(80, 24, 10).unwrap();
        let mut payloads = Vec::new();
        loop {
            let frame = client.io.read_frame_deadline(Duration::from_secs(5)).unwrap();
            match frame.op {
                Op::DATA => { vt.write(&frame.payload); payloads.push(frame.payload); }
                Op::REPLAY_DONE => break,
                Op::STATE => {},
                op => panic!("unexpected {op:?}"),
            }
        }
        let checkpoint = payloads.last().unwrap();
        let history = payloads[1..payloads.len()-1].concat();
        assert!(!history.windows(8).any(|bytes| bytes == b"\x1b[?2004h"), "启用序列确实已裁出历史");
        assert!(checkpoint.windows(8).any(|bytes| bytes == b"\x1b[?2004h"));
        assert!(vt.modes().bracketed_paste && vt.modes().focus_events);
        assert_eq!(vt.modes().kitty_flags, 15);
        assert!(vt.modes().cursor_keys_app && vt.modes().mouse_any && vt.modes().mouse_sgr);
        assert_eq!(vt.modes().screen, super::super::vt::Screen::Alternate);
        assert!(vt.screen_text().contains("KEEP-TUI"));
        service.close();
    }

    /// 测试面构造：注入配置与 manifest（env 面在进程级——并行测试会互踩）。
    fn svc_with(cfg: TermConfig, lines: Arc<Mutex<Vec<String>>>) -> Arc<TermService> {
        svc_with_manifests(cfg, lines, false)
    }

    fn svc_with_manifests(cfg: TermConfig, lines: Arc<Mutex<Vec<String>>>, with_manifests: bool) -> Arc<TermService> {
        let logf: Logf = Arc::new(move |m: &str| {
            lines.lock().unwrap().push(m.to_string());
        });
        let _dir = std::env::temp_dir().join(tmp_name("hwterm-state"));
        // svc_with 不落盘（manifests 由调用方给、无覆盖目录）——只需占位不建
        let mut cfg = cfg;
        if cfg.history == DEFAULT_HISTORY {
            cfg.history = 64 << 10; // 测试环小一点
        }
        // 不 from_env：直接装配（manifest 内嵌）
        let s = Arc::new(TermService {
            cfg,
            logf,
            state: Mutex::new(State {
                registry: SessionRegistry::new(16, 8),
                sessions: HashMap::new(),
                manifests: with_manifests.then(|| manifest::Loader::new(None)),
                next_sess_gen: 1,
                metadata_revision: 1,
            }),
            stop: Arc::new(AtomicBool::new(false)),
            leg_missing_input_drops: AtomicU64::new(0),
            active_conns: Arc::new(AtomicUsize::new(0)),
            conn_over_cap: AtomicU64::new(0),
            metadata_changed: Condvar::new(),
            subscriptions: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            svc_id: next_svc_id(),
        });
        let tick = Arc::clone(&s);
        std::thread::Builder::new()
            .name("term-sample-test".into())
            .spawn(move || tick.sample_loop())
            .ok();
        s
    }

    /// 唯一短名（UDS 路径受 SUN_LEN 限制——纳秒时间戳太长）。
    fn tmp_name(prefix: &str) -> String {
        use std::sync::atomic::AtomicU64 as C;
        static N: C = C::new(0);
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("{prefix}{}-{ms}", N.fetch_add(1, Ordering::Relaxed))
    }

    /// 起监听并返回路径（测试自管 accept：直接 serve）。
    fn start_listener() -> (UnixListener, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(tmp_name("hwterm"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("term.sock");
        let ln = UnixListener::bind(&path).unwrap();
        (ln, path)
    }

    struct Client {
        io: FrameIo,
    }

    impl Client {
        fn connect(path: &std::path::Path) -> Self {
            Self::from_stream(UnixStream::connect(path).unwrap())
        }

        /// 从**任意一条已连上的服务侧连接**起（M3 S2：QUIC 入口 = 出口泵交出的
        /// socketpair 服务端；握手帧断言与 UDS 路径共用同一份）。
        fn from_stream(stream: UnixStream) -> Self {
            let mut io = FrameIo::new(stream);
            let g = io.read_frame_deadline(Duration::from_secs(5)).unwrap();
            assert_eq!(g.op, Op::GREETING);
            let (ver, feats) = frames::dec_greeting(&g.payload).unwrap();
            assert_eq!((ver, feats), (1, frames::features::ALL));
            Client { io }
        }

        fn send(&mut self, op: Op, payload: &[u8]) {
            self.io.write_frame(op, payload, Duration::from_secs(5)).unwrap();
        }

        /// 等到指定 op（其它帧全跳过——回放期 ATTACHED→DATA…→REPLAY-DONE、ENDED 前的
        /// STATE 族都合法交错；ERROR 帧早退带细节）。
        fn expect(&mut self, op: Op, secs: u64) -> Frame {
            let deadline = Instant::now() + Duration::from_secs(secs);
            let mut recent = std::collections::VecDeque::with_capacity(16);
            let mut truncated = false;
            let mut saw_ended = false;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let f = self
                    .io
                    .read_frame_deadline(left.max(Duration::from_millis(10)))
                    .unwrap_or_else(|e| panic!("等 op 0x{:02x} 超时：{e}；最近opcode={recent:02x?}，截断={truncated}，曾见ENDED={saw_ended}", op.0));
                if recent.len() == 16 {
                    recent.pop_front();
                    truncated = true;
                }
                recent.push_back(f.op.0);
                saw_ended |= f.op == Op::ENDED;
                if f.op == op {
                    return f;
                }
                if f.op == Op::ERROR {
                    let (code, msg) = frames::dec_error(&f.payload).unwrap_or_default();
                    panic!("期望 op 0x{:02x}，收到 ERROR({code}: {msg})；最近opcode={recent:02x?}，截断={truncated}，曾见ENDED={saw_ended}", op.0);
                }
            }
        }

        /// 收集 DATA 帧载荷直到谓词命中或超时。
        fn drain_data_until(&mut self, pred: impl Fn(&[u8]) -> bool, secs: u64) -> Vec<u8> {
            let deadline = Instant::now() + Duration::from_secs(secs);
            let mut all = Vec::new();
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    panic!("data 谓词超时：已收 {:?}", String::from_utf8_lossy(&all));
                }
                let f = self
                    .io
                    .read_frame_deadline(left.max(Duration::from_millis(10)))
                    .expect("读帧");
                match f.op {
                    Op::DATA => {
                        all.extend_from_slice(&f.payload);
                        if pred(&all) {
                            return all;
                        }
                    }
                    Op::STATE | Op::NOTIFY | Op::REPLAY_DONE => continue,
                    other => panic!("意外帧 0x{:02x}", other.0),
                }
            }
        }
    }

    fn hello(name: &str, tail: &[u8]) -> Vec<u8> {
        frames::enc_hello(80, 24, 0, name, tail)
    }

    #[test]
    fn raw_replay_restores_screen_after_complete_and_truncated_history_without_vt() {
        use super::super::vt::Screen;
        for (history, replay, raw_only) in [(1024, 0, false), (64, 32, false), (64, 32, true)] {
            let cfg = TermConfig {
                shell: Some("stty raw -echo; printf '\\033[?1049hFIRST\\n'; printf '%080dTUI' 0; cat".into()),
                history,
                replay,
                ..Default::default()
            };
            let svc = svc_with(cfg, Arc::new(Mutex::new(Vec::new())));
            let (listener, path) = start_listener();
            let running = Arc::clone(&svc);
            std::thread::spawn(move || running.serve(listener));
            let name = tmp_name("replay-screen");
            svc.create_only(&name, false).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let expected_replayed = loop {
                let mut state = svc.lock_state();
                let rt = state.sessions.get_mut(&name).unwrap();
                if rt.ring.read(rt.ring.start(), history).ends_with(b"TUI") {
                    if raw_only { rt.vt = None; } // 与 HOMEWAY_TERM_VT=off 相同运行态，不污染并行 env
                    let (start, _) = rt.ring.replay_start(replay, ReplayEpoch::Whole);
                    break rt.ring.written() - start;
                }
                drop(state);
                assert!(Instant::now() < deadline, "PTY未输出TUI");
                std::thread::sleep(Duration::from_millis(10));
            };
            let mut client = Client::connect(&path);
            client.send(Op::HELLO, &hello(&name, &frames::enc_hello_tail(
                frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "raw-replay",
            )));
            client.expect(Op::ATTACHED, 5);
            let mut output = Vec::new();
            loop {
                let frame = client.io.read_frame_deadline(Duration::from_secs(5)).unwrap();
                match frame.op {
                    Op::DATA => output.extend_from_slice(&frame.payload),
                    Op::REPLAY_DONE => {
                        assert_eq!(frames::dec_replay_done(&frame.payload).unwrap().0 as u64, expected_replayed,
                            "前序不进入replayed字节数");
                        break;
                    }
                    Op::STATE => {}
                    op => panic!("意外帧 {op:?}"),
                }
            }
            svc.close();
            let mut local = SessionVt::new(80, 24, 100).unwrap();
            local.write(b"BEFORE_TUI");
            local.write(&output);
            assert_eq!(local.modes().screen, Screen::Alternate, "history={history}, raw_only={raw_only}");
            assert!(local.screen_text().contains("TUI"));
            assert!(!local.screen_text().contains("BEFORE_TUI"));
            local.write(b"\x1b[?1049l");
            if history == 64 {
                assert!(local.screen_text().contains("BEFORE_TUI"), "备用屏前序不清本地主屏");
                assert!(output.starts_with(b"\x1b[?47h\x1b[3J"), "初始化只选屏，不重复1049保存光标");
                local.write(b"\x1b[4;7H\x1b7\x1b[?1049h");
                local.write(&output); // 模拟自动重连：本地在断链前已进入备用屏
                local.write(b"\x1b[?1049l\x1b8");
                assert_eq!((local.cursor().x, local.cursor().y), (6, 3), "重连不覆盖主屏保存槽");
                assert!(local.screen_text().contains("BEFORE_TUI"));
            }
        }
    }

    #[test]
    fn raw_live_screen_switches_are_transmitted_unchanged() {
        use super::super::vt::Screen;
        let svc = svc_with(TermConfig {
            shell: Some("stty raw -echo; printf READY; cat".into()), ..Default::default()
        }, Arc::new(Mutex::new(Vec::new())));
        let (listener, path) = start_listener();
        let running = Arc::clone(&svc);
        std::thread::spawn(move || running.serve(listener));
        let name = tmp_name("live-screen");
        let mut client = Client::connect(&path);
        client.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, &name,
            &frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "raw-live")));
        client.expect(Op::ATTACHED, 5);
        client.expect(Op::REPLAY_DONE, 5);
        client.drain_data_until(|bytes| has_bytes(bytes, b"READY"), 5);
        let mut local = SessionVt::new(80, 24, 100).unwrap();
        local.write(b"SHELL");
        for (bytes, expected) in [
            (b"\x1b[?1049hTUI".as_slice(), Screen::Alternate),
            (b"\x1b[?1049l".as_slice(), Screen::Primary),
        ] {
            client.send(Op::DATA, bytes);
            let received = client.drain_data_until(|output| output.len() >= bytes.len(), 5);
            assert_eq!(received, bytes, "实时控制字节原样透传");
            local.write(&received);
            assert_eq!(local.modes().screen, expected);
        }
        assert!(local.screen_text().contains("SHELL"));
        svc.close();
    }

    #[test]
    fn history_and_mirror_material_respect_actual_byte_budget() {
        let mut vt = SessionVt::new(80, 3, 100).unwrap();
        for index in 0..30 { vt.write(format!("row-{index:02} {}\r\n", "中".repeat(20)).as_bytes()); }
        let from = vt.history_base();
        let first = super::super::codec::encode_rows(&vt.rows_at(from, 1));
        let (rows, count) = bounded_history_rows(&vt, from, 512, first.len());
        assert_eq!(count, 1);
        assert_eq!(rows, first);
        let (rows, count) = bounded_history_rows(&vt, from, 512, first.len() - 1);
        assert!(rows.is_empty());
        assert_eq!(count, 0);
        let top = vt.scrollbar().offset;
        let latest = super::super::codec::encode_rows(&vt.rows_at(top - 1, 1));
        let (rows, count) = bounded_mirror_rows(&vt, 100, latest.len());
        assert_eq!(rows, latest);
        assert_eq!(count, 1);
        assert_eq!(bounded_mirror_rows(&vt, 100, latest.len() - 1), (Vec::new(), 0));
        assert_eq!(bounded_mirror_rows(&vt, 100, 0), (Vec::new(), 0));
        let mut wide = SessionVt::new(1000, 1, 200).unwrap();
        wide.write(&[b'\n'; 200]);
        assert_eq!(bounded_history_rows(&wide, 0, 512, usize::MAX).1, 131);
        assert_eq!(bounded_mirror_rows(&wide, 1000, usize::MAX).1, 131);
    }

    #[test]
    fn oversized_viewport_reports_terminal_failure_instead_of_retrying_snapshot() {
        let cfg = TermConfig { shell: Some("cat".into()), pending_cap: 1, ..Default::default() };
        let svc = svc_with(cfg, Arc::new(Mutex::new(Vec::new())));
        let (listener, path) = start_listener();
        let running = Arc::clone(&svc);
        std::thread::spawn(move || running.serve(listener));
        let mut client = Client::connect(&path);
        client.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, &tmp_name("too-large"),
            &frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "app")));
        client.expect(Op::ATTACHED, 5);
        let error = client.expect(Op::ERROR, 5);
        assert_eq!(frames::dec_error(&error.payload).unwrap().0, "surface_unavailable");
        client.expect(Op::ENDED, 5);
        svc.close();
    }

    #[test]
    fn mixed_surface_active_answers_queries_and_passive_events_keep_owner() {
        let cfg = TermConfig { shell: Some("stty raw -echo; printf READY; cat".into()), ..Default::default() };
        let svc = svc_with(cfg, Arc::new(Mutex::new(Vec::new())));
        let (listener, path) = start_listener();
        let running = Arc::clone(&svc);
        std::thread::spawn(move || running.serve(listener));
        let name = tmp_name("mixed-owner");
        let mut observer = Client::connect(&path);
        observer.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, &name,
            &frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "raw")));
        observer.expect(Op::ATTACHED, 5);
        observer.expect(Op::REPLAY_DONE, 5);
        observer.drain_data_until(|bytes| has_bytes(bytes, b"READY"), 5);
        let mut first = Client::connect(&path);
        first.send(Op::HELLO, &hello(&name, &frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "surface-a")));
        first.expect(Op::ATTACHED, 5);
        let first_key = {
            let state = svc.lock_state();
            state.registry.session(&name).unwrap().active.unwrap()
        };
        let mut second = Client::connect(&path);
        second.send(Op::HELLO, &hello(&name, &frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "surface-b")));
        second.expect(Op::ATTACHED, 5);
        let (generation, active) = {
            let state = svc.lock_state();
            (state.sessions[&name].gen, state.registry.session(&name).unwrap().active)
        };
        svc.handle_input(&name, generation, first_key, &frames::enc_input(&frames::InputEvent::Focus { gained: false }), &Arc::new(LegOut::new()));
        assert_eq!(svc.lock_state().registry.session(&name).unwrap().active, active);
        second.send(Op::INPUT, &frames::enc_input(&frames::InputEvent::Text { flags: 0, text: "\x1b[5n".into() }));
        observer.drain_data_until(|bytes| has_bytes(bytes, b"\x1b[0n"), 5);
        second.send(Op::INPUT, &frames::enc_input(&frames::InputEvent::Text { flags: 0, text: "\x1b[?2026hTIMEOUT".into() }));
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let text = svc.lock_state().sessions.get_mut(&name).unwrap().vt.as_mut().unwrap().screen_text();
            if text.contains("TIMEOUT") { break; }
            assert!(Instant::now() < deadline, "空闲同步更新未按超时应用");
            std::thread::sleep(Duration::from_millis(20));
        }
        svc.close();
    }

    #[test]
    fn fragmented_paste_commits_once_and_disconnect_discards_uncommitted_bytes() {
        let cfg = TermConfig { shell: Some("stty raw -echo; printf READY; cat".into()), ..Default::default() };
        let svc = svc_with(cfg, Arc::new(Mutex::new(Vec::new())));
        let (listener, path) = start_listener();
        let running = Arc::clone(&svc);
        std::thread::spawn(move || running.serve(listener));
        let name = tmp_name("paste-atomic");
        let mut observer = Client::connect(&path);
        observer.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, &name,
            &frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "observer")));
        observer.expect(Op::ATTACHED, 5);
        observer.expect(Op::REPLAY_DONE, 5);
        observer.drain_data_until(|bytes| has_bytes(bytes, b"READY"), 5);
        let mut surface = Client::connect(&path);
        surface.send(Op::HELLO, &hello(&name, &frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "paster")));
        surface.expect(Op::ATTACHED, 5);
        let (generation, key) = {
            let mut state = svc.lock_state();
            let rt = state.sessions.get_mut(&name).unwrap();
            rt.vt.as_mut().unwrap().write(b"\x1b[?2004h");
            (rt.gen, state.registry.session(&name).unwrap().active.unwrap())
        };
        let out = Arc::new(LegOut::new());
        svc.handle_input(&name, generation, key, &frames::enc_input(&frames::InputEvent::Text {
            flags: frames::text_bits::PASTE | frames::text_bits::MORE, text: "AA".into(),
        }), &out);
        assert_eq!(svc.lock_state().sessions[&name].paste.as_ref().unwrap().bytes, b"AA");
        svc.handle_input(&name, generation, key, &frames::enc_input(&frames::InputEvent::Text {
            flags: frames::text_bits::PASTE | frames::text_bits::CONT, text: "BB".into(),
        }), &out);
        observer.drain_data_until(|bytes| has_bytes(bytes, b"\x1b[200~AABB\x1b[201~"), 5);
        svc.handle_input(&name, generation, key, &frames::enc_input(&frames::InputEvent::Text {
            flags: frames::text_bits::PASTE | frames::text_bits::MORE, text: "DISCARD".into(),
        }), &out);
        svc.end_leg(&name, key, i32::MIN, "", "test_disconnect");
        assert!(svc.lock_state().sessions[&name].paste.is_none());
        svc.close();
    }

    #[test]
    fn paste_timeout_is_not_starved_by_continuous_surface_wakes() {
        let svc = svc_with(TermConfig { shell: Some("cat".into()), ..Default::default() }, Arc::new(Mutex::new(Vec::new())));
        let (listener, path) = start_listener();
        let running = Arc::clone(&svc);
        std::thread::spawn(move || running.serve(listener));
        let name = tmp_name("paste-timeout");
        let mut client = Client::connect(&path);
        client.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, &name,
            &frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "app")));
        client.expect(Op::ATTACHED, 5);
        {
            let mut state = svc.lock_state();
            let rt = state.sessions.get_mut(&name).unwrap();
            rt.paste = Some(PasteTransaction { owner: rt.legs[0].key, bracketed: true,
                updated: Instant::now() - Duration::from_secs(11), bytes: b"uncommitted".to_vec() });
            rt.wake_surface();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let wake_stop = Arc::clone(&stop);
        let waking = Arc::clone(&svc);
        let wake_name = name.clone();
        let worker = std::thread::spawn(move || {
            while !wake_stop.load(Ordering::Relaxed) {
                if let Some(rt) = waking.lock_state().sessions.get(&wake_name) { rt.wake_surface(); }
                std::thread::sleep(Duration::from_millis(3));
            }
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        let expired = loop {
            if svc.lock_state().sessions[&name].paste.is_none() { break true; }
            if Instant::now() >= deadline { break false; }
            std::thread::sleep(Duration::from_millis(10));
        };
        stop.store(true, Ordering::Relaxed);
        worker.join().unwrap();
        svc.close();
        assert!(expired, "持续唤醒不能让已超时粘贴一直占用输入所有权");
    }

    /// 全流程：CREATE(-d) → LIST → attach（raw）回放/回显 → KILL → ENDED(-2)。
    #[test]
    fn raw_attach_replay_echo_kill_ended() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig {
            shell: Some("printf TERMTEST-READY; cat".into()),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }

        // CREATE 不接入
        let mut c = Client::connect(&path);
        c.send(Op::CREATE, &frames::enc_create(0, "t1"));
        let f = c.expect(Op::OK, 5);
        assert!(f.payload.is_empty());
        drop(c); // CREATE 是一锤子命令（应答即收线）——LIST 换新连接
        // LIST：在场、未接入、80x24
        let mut c = Client::connect(&path);
        c.send(Op::LIST, &[]);
        let f = c.expect(Op::LIST, 5);
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        let sess = &v["sessions"][0];
        assert_eq!(sess["name"], "t1");
        assert_eq!(sess["attached"], false);
        assert_eq!((sess["cols"].as_u64(), sess["rows"].as_u64()), (Some(80), Some(24)));
        assert_eq!(sess["agent"], "unknown");
        assert_eq!(sess["stateV2"], "unknown");
        assert_eq!(sess["clients"].as_array().map(Vec::len), Some(0));
        drop(c);

        // attach（caps rawTerminal）：ATTACHED → 回放含 TERMTEST-READY → REPLAY-DONE
        std::thread::sleep(Duration::from_millis(700)); // 等 shell 吐完 READY 进环
        let mut c2 = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "host-1");
        c2.send(Op::HELLO, &hello("t1", &tail));
        let f = c2.expect(Op::ATTACHED, 5);
        let (_cols, _rows, _modes, agent, state, name) = frames::dec_attached(&f.payload).unwrap();
        assert_eq!((agent, state, name.as_str()), (frames::agent::UNKNOWN, frames::state_v2::UNKNOWN, "t1"));
        let data = c2.drain_data_until(|d| has_bytes(&window_bytes(d), b"TERMTEST-READY"), 8);
        assert!(has_bytes(&window_bytes(&data), b"\x1b[3J\x1b[2J\x1b[H"), "回放前有换屏前序");
        let f = c2.expect(Op::REPLAY_DONE, 5);
        let (replayed, flags) = frames::dec_replay_done(&f.payload).unwrap();
        assert!(replayed > 0, "回放窗口非空");
        assert_eq!(flags & frames::replay_flags::TRUNCATED, 0, "小历史无截断");

        // 输入回显（cat 模式：写啥回啥）
        c2.send(Op::DATA, b"ECHO-OK");
        let got = c2.drain_data_until(|d| has_bytes(&window_bytes(d), b"ECHO-OK"), 8);
        assert!(has_bytes(&window_bytes(&got), b"ECHO-OK"), "cat 会话回显");

        // LIST：接入腿 kind=host、active
        let mut c3 = Client::connect(&path);
        c3.send(Op::LIST, &[]);
        let f = c3.expect(Op::LIST, 5);
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        let cl = &v["sessions"][0]["clients"][0];
        assert_eq!(cl["kind"], "host");
        assert_eq!(cl["active"], true);
        drop(c3);

        // KILL → ENDED(-2)
        c2.send(Op::KILL, &frames::enc_name("t1"));
        let f = c2.expect(Op::OK, 5);
        assert!(f.payload.is_empty());
        let f = c2.expect(Op::ENDED, 8);
        let (code, reason) = frames::dec_ended(&f.payload);
        assert_eq!((code, reason.as_str()), (ended_code_killed(), ""));

        // 收尾后 LIST 空
        std::thread::sleep(Duration::from_millis(400));
        let mut c4 = Client::connect(&path);
        c4.send(Op::LIST, &[]);
        let f = c4.expect(Op::LIST, 5);
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(v["sessions"].as_array().map(Vec::len), Some(0), "KILL 后会话出表");
        drop(c4);

        // 判据行形态抽查
        let logs = lines.lock().unwrap().join("\n");
        assert!(logs.contains("term: 新建会话 t1（pid="), "判据行（新建）：{logs}");
        assert!(logs.contains("term: 创建会话 t1（不接入，默认尺寸）"), "判据行（创建不接入）：{logs}");
        assert!(logs.contains("term: 会话 t1 腿接入（kind=host 80x24 id=host-1 首腿=true）n=1/8"), "判据行（腿接入）：{logs}");
        assert!(logs.contains("term: 关闭会话 t1（pid="), "判据行（关闭）：{logs}");
        assert!(
            logs.contains("term: 会话 t1 腿断开（kind=host 原因=finish）"),
            "判据行（腿断开，KILL 路径 why=finish——Go endLegLocked 同串面）：{logs}"
        );
        svc.close();
    }

    /// 自然退出：shell 自己退出 → ENDED 带退出码；同实例重连/接管的 ENDED(replaced)。
    #[test]
    fn exit_code_and_takeover_ended() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("sleep 30".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        // 腿 A（id=dev-1）
        let mut a = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "dev-1");
        a.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "tx", &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        // 腿 B（attach -d 接管）⇒ A 收 ENDED(-1, replaced)
        let mut b = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "dev-2");
        b.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::TAKEOVER, "tx", &tail));
        b.expect(Op::ATTACHED, 5);
        let f = a.expect(Op::ENDED, 5);
        let (code, reason) = frames::dec_ended(&f.payload);
        assert_eq!((code, reason.as_str()), (-1, "replaced"), "接管的 ENDED 归因文案");
        drop(a);
        // 同实例重连（id=dev-2）⇒ 旧 dev-2 腿 ENDED(-1, self_reconnect)
        let mut c = Client::connect(&path);
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "tx", &tail));
        c.expect(Op::ATTACHED, 5);
        let f = b.expect(Op::ENDED, 5);
        let (code, reason) = frames::dec_ended(&f.payload);
        assert_eq!((code, reason.as_str()), (-1, "self_reconnect"), "同实例替换的 ENDED 归因");
        drop(b);
        c.expect(Op::REPLAY_DONE, 5);
        // KILL → 信号死形态：ENDED(-2)（killed 词面——Go 对信号死 -1、killed 恒 -2；
        // D-19 处置后信号死退出码在「非 killed」路径才可见，见下一条测试）
        c.send(Op::KILL, &frames::enc_name("tx"));
        c.expect(Op::OK, 5);
        let f = c.expect(Op::ENDED, 8);
        let (code, _) = frames::dec_ended(&f.payload);
        assert_eq!(code, -2);
        svc.close();
    }

    /// 版本门 + surface 协商（快照族）+ exit 7 自然退出码直传。
    #[test]
    fn exit_code_passthrough_and_surface_leg() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("sleep 30".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        // 版本门：caps 带 protoVer 位 + 版本 9 → ERROR(term_version)
        let mut bad = frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_ESC_PREFIX, "bad-version");
        bad[2] = 9;
        c.send(Op::HELLO, &frames::enc_hello(80, 24, 0, "tv", &bad));
        let f = c.expect(Op::ERROR, 5);
        let (code, msg) = frames::dec_error(&f.payload).unwrap();
        assert_eq!(code, "term_version");
        assert!(msg.contains("升到同一版本"), "{msg}");
        drop(c);
        // surface 腿：ATTACHED → SNAPSHOT 分片 + SNAPSHOT-DONE
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "app-1");
        c.send(Op::HELLO, &frames::enc_hello(100, 30, hello_flags::CREATE, "ts", &tail));
        let f = c.expect(Op::ATTACHED, 5);
        let (cols, rows, _m, _a, _s, name) = frames::dec_attached(&f.payload).unwrap();
        assert_eq!((cols, rows, name.as_str()), (100, 30, "ts"));
        // 收 SNAPSHOT 分片 → SNAPSHOT-DONE
        let mut gz = Vec::new();
        loop {
            let f = c.io.read_frame_deadline(Duration::from_secs(8)).unwrap_or_else(|e| {
                panic!("surface 帧: {e}；服务日志：{}", lines.lock().unwrap().join("\n"))
            });
            match f.op {
                Op::SNAPSHOT => {
                    let (flags, chunk) = super::super::codec::dec_fragment(&f.payload).unwrap();
                    gz.extend_from_slice(chunk);
                    if flags & super::super::codec::FRAG_MORE_BIT == 0 {
                        break;
                    }
                }
                Op::STATE | Op::NOTIFY => continue,
                other => panic!("surface 期待 SNAPSHOT 族，收到 0x{:02x}", other.0),
            }
        }
        c.expect(Op::SNAPSHOT_DONE, 5);
        let body = super::super::codec::gunzip_bytes(&gz).unwrap();
        let snap = super::super::codec::dec_snapshot_body(&body).unwrap();
        assert_eq!((snap.cols, snap.rows), (100, 30));
        assert_eq!(snap.revision, 1, "首拍全量 revision=1");
        // KILL 收尾（-2 面）；exit 码直传面由 exit_code_and_takeover/pty 单测覆盖
        c.send(Op::KILL, &frames::enc_name("ts"));
        c.expect(Op::OK, 5);
        let f = c.expect(Op::ENDED, 8);
        let (code, _) = frames::dec_ended(&f.payload);
        assert_eq!(code, -2);
        svc.close();
    }

    /// D-19 处置判据：信号死（非 killed 路径）退出码 = -1（Go ProcessState 语义）。
    #[test]
    fn signal_death_exit_code_is_minus_one() {
        // cat 挂着；服务侧 KILL 走 killed 词面（-2）——本测试用「会话内 shell 被外力杀」
        // 不可注入 ⇒ 直接单测 PtySession::wait 的映射（portable-pty kill → SIGKILL 形态）。
        let mut ps = super::super::pty::spawn("d19", 80, 24, Some("sleep 60")).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        ps.core.kill_force();
        let code = ps.core.wait();
        assert_eq!(code, -1, "信号死 ⇒ -1（Go ProcessState.ExitCode 语义；D-19 处置）");
        // 正常退出码不受影响
        let mut ps2 = super::super::pty::spawn("d19b", 80, 24, Some("exit 3")).unwrap();
        assert_eq!(ps2.core.wait(), 3);
    }

    /// CREATE 不接入时没有 ENDED 接收者，但仍须收尸并释放运行态。
    #[test]
    fn finish_session_without_legs_reclaims_runtime() {
        let svc = svc_with(
            TermConfig { shell: Some("exec cat".into()), ..TermConfig::default() },
            Arc::new(Mutex::new(Vec::new())),
        );
        svc.create_only("no-legs", false).unwrap();
        let pty = Arc::clone(&svc.lock_state().sessions["no-legs"].pty);
        let sess_gen = svc.lock_state().sessions["no-legs"].gen;
        svc.finish_session("no-legs", sess_gen, FinishReason::ServiceStopped);
        let (registered, retained) = {
            let st = svc.lock_state();
            (st.registry.session("no-legs").is_some(), st.sessions.contains_key("no-legs"))
        };
        svc.close();
        pty.stop_and_wait(Duration::from_secs(1)).unwrap();
        assert!(!registered, "无腿收尾也必须回收注册表");
        assert!(!retained, "无腿收尾不得遗留持有 PTY 的运行态");
    }

    /// 最后一腿先离开、写者先退出：不能把空 ENDED 列表当成已收尾。
    #[test]
    fn finish_session_after_last_writer_exited_reclaims_runtime() {
        let svc = svc_with(
            TermConfig { shell: Some("exec cat".into()), ..TermConfig::default() },
            Arc::new(Mutex::new(Vec::new())),
        );
        svc.create_only("last-writer-first", false).unwrap();
        let (sess_gen, pty, key) = {
            let mut st = svc.lock_state();
            let reg = st.registry.register_leg(
                "last-writer-first",
                LegDescriptor {
                    client_id: "last-leg".into(),
                    kind: LegKind::Host,
                    size: Size::DEFAULT,
                    observer: false,
                },
                false,
                now_ms(),
                &[],
            ).unwrap();
            let rt = st.sessions.get_mut("last-writer-first").unwrap();
            rt.writers = 1;
            (rt.gen, Arc::clone(&rt.pty), reg.key)
        };
        svc.end_leg("last-writer-first", key, i32::MIN, "", "client_closed");
        svc.writer_exited("last-writer-first", sess_gen);
        assert_eq!(svc.lock_state().sessions["last-writer-first"].writers, 0);
        svc.finish_session("last-writer-first", sess_gen, FinishReason::Killed);
        let retained = svc.lock_state().sessions.contains_key("last-writer-first");
        svc.close();
        pty.stop_and_wait(Duration::from_secs(1)).unwrap();
        assert!(!retained, "最后写者先退时仍必须回收 PTY 运行态");
    }

    /// 用 core 锁确定性暂停收尸，不靠 sleep 构造最后写者与重复 finish 的次序。
    #[test]
    fn finish_session_last_writer_during_reap_and_duplicate_finish() {
        let svc = svc_with(
            TermConfig { shell: Some("exec cat".into()), ..TermConfig::default() },
            Arc::new(Mutex::new(Vec::new())),
        );
        svc.create_only("writer-during-finish", false).unwrap();
        let (sess_gen, pty, stopped) = {
            let mut st = svc.lock_state();
            let rt = st.sessions.get_mut("writer-during-finish").unwrap();
            rt.writers = 1;
            (rt.gen, Arc::clone(&rt.pty), Arc::clone(&rt.stopped))
        };
        let core = pty.core.lock().unwrap();
        let finishing = {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || {
                svc.finish_session("writer-during-finish", sess_gen, FinishReason::Killed);
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stopped.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline, "收尾应先领取所有权再等待 core 锁");
            std::thread::yield_now();
        }
        svc.writer_exited("writer-during-finish", sess_gen);
        let retained_during_reap = svc.lock_state().sessions.contains_key("writer-during-finish");
        let (tx, rx) = std::sync::mpsc::channel();
        let duplicate = {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || {
                svc.finish_session("writer-during-finish", sess_gen, FinishReason::ServiceStopped);
                tx.send(()).unwrap();
            })
        };
        let duplicate_returned = rx.recv_timeout(Duration::from_secs(2)).is_ok();
        drop(core);
        finishing.join().unwrap();
        duplicate.join().unwrap();
        let retained_after_reap = svc.lock_state().sessions.contains_key("writer-during-finish");
        svc.close();
        pty.wait_bounded(Duration::from_secs(1)).unwrap();
        assert!(duplicate_returned, "重复收尾不得再次等待被占用的 core 锁");
        assert!(retained_during_reap, "最后写者退出不得提前移除正在收尸的运行态");
        assert!(!retained_after_reap, "收尸结束须按当前写者数释放运行态");
    }

    /// ENDED 排干期间保留环；收尸已完成后由最后写者释放运行态。
    #[test]
    fn finish_session_last_writer_after_reap_and_stale_generation() {
        let svc = svc_with(
            TermConfig { shell: Some("exec cat".into()), ..TermConfig::default() },
            Arc::new(Mutex::new(Vec::new())),
        );
        svc.create_only("writer-after-finish", false).unwrap();
        let sess_gen = {
            let mut st = svc.lock_state();
            let rt = st.sessions.get_mut("writer-after-finish").unwrap();
            rt.writers = 1;
            rt.gen
        };
        svc.finish_session("writer-after-finish", sess_gen, FinishReason::Killed);
        {
            let st = svc.lock_state();
            assert!(st.registry.session("writer-after-finish").is_none());
            let rt = &st.sessions["writer-after-finish"];
            assert_eq!(rt.writers, 1, "尚有写者排干时必须保留历史");
            assert!(rt.stopped.load(Ordering::Relaxed));
        }
        // 同代幂等：不再次收尸，也不提前释放尚有写者的运行态。
        svc.finish_session("writer-after-finish", sess_gen, FinishReason::ServiceStopped);
        svc.writer_exited("writer-after-finish", sess_gen);
        assert!(!svc.lock_state().sessions.contains_key("writer-after-finish"));
        svc.create_only("writer-after-finish", false).unwrap();
        let new_gen = svc.lock_state().sessions["writer-after-finish"].gen;
        assert_ne!(new_gen, sess_gen);
        // 旧 pump、旧收尾、旧写者均不能触碰同名新代。
        svc.finalize_exit("writer-after-finish", sess_gen, 0);
        svc.finish_session("writer-after-finish", sess_gen, FinishReason::Killed);
        svc.writer_exited("writer-after-finish", sess_gen);
        {
            let st = svc.lock_state();
            assert!(!st.registry.session("writer-after-finish").unwrap().done);
            assert!(!st.sessions["writer-after-finish"].stopped.load(Ordering::Relaxed));
        }
        svc.finish_session("writer-after-finish", new_gen, FinishReason::ServiceStopped);
        assert!(!svc.lock_state().sessions.contains_key("writer-after-finish"));
        svc.close();
    }

    /// 评审 2026-10-20 P1-1 判据：输入写背压（子进程不读、大粘贴填满 PTY 输入缓冲）
    /// **不得拖住控制面**——`kill_start`（SIGHUP）与 `resize`/`foreground_pgid` 在写
    /// 阻塞期间仍须即时完成。修复前它们与 `write_input` 共享一把 `Mutex<PtySession>`：
    /// 阻塞写曾把 KILL 与采样/resize 全部拖住；现显式取消写，不借助子进程退出。
    #[test]
    fn pty_control_ops_survive_input_backpressure() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomOrd};

        // raw 模式 + 不读 stdin 的程序（评审 P1-1 的复现形态；cooked 模式下行规程
        // 对超限输入是丢弃不是阻塞，构造不出背压）
        let (shared, _reader) = PtyShared::new(
            super::super::pty::spawn("bp1", 80, 24, Some("stty raw -echo; exec /bin/sleep 30"))
                .unwrap(),
        );
        let pty = Arc::new(shared);
        let writer = Arc::clone(&pty);
        let started = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let s2 = Arc::clone(&started);
        let d2 = Arc::clone(&done);
        std::thread::spawn(move || {
            // 等 `stty raw; exec sleep` 生效后再写：cooked 窗口期行规程对超限输入是
            // 丢弃不是阻塞，构造不出背压（首次实现就因此写穿了 8MiB）。
            std::thread::sleep(Duration::from_millis(1000));
            s2.store(true, AtomOrd::SeqCst);
            // 持续写直到阻塞（4 MiB 足以填满 raw 模式的 PTY 输入队列；评审实测 ~1MiB 即阻塞）
            let chunk = vec![b'x'; 128 * 1024];
            for _ in 0..32 {
                if !writer.write_input(&chunk) {
                    break;
                }
            }
            d2.store(true, AtomOrd::SeqCst);
        });
        // 等写线程**真正起跑**（raw 已生效）再给 1.5s 写入期：仍未写完 = 在背压中
        //（固定墙钟窗在并行测试的重负载下会漂——用 started 对齐消除）
        let boot = Instant::now() + Duration::from_secs(5);
        while !started.load(AtomOrd::SeqCst) {
            assert!(Instant::now() < boot, "写线程 5s 内未起跑（stty/exec 异常）");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(1500));
        assert!(
            !done.load(AtomOrd::SeqCst),
            "4MiB 输入对不读 stdin 的 raw PTY 应仍在写背压中"
        );
        // 判据①：kill_start（SIGHUP）不等 writer 锁——写背压下仍能立即发出
        let t = Instant::now();
        pty.kill_start();
        assert!(t.elapsed() < Duration::from_millis(500), "kill_start 不得等 writer 锁");
        // 判据②：resize / foreground_pgid（core 锁 = 快操作）同样即时
        let t = Instant::now();
        pty.resize(100, 30);
        let _ = pty.foreground_pgid();
        assert!(t.elapsed() < Duration::from_millis(500), "控制面不得等 writer 锁");
        // 收尾：输入已被显式取消；不能依赖 Linux 上 SIGHUP 自动解除 master 写阻塞。
        let code = pty.wait_bounded(Duration::from_secs(5)).unwrap();
        assert_eq!(code, -1, "SIGHUP 信号死（D-19 映射）");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done.load(AtomOrd::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(done.load(AtomOrd::SeqCst), "子进程死后写线程必须解除阻塞退出");
    }

    /// 写取消必须在子进程仍存活且不消费输入时生效，不借助 SIGHUP/关闭 fd。
    #[test]
    fn pty_input_cancel_releases_backpressure_with_live_child() {
        let (shared, mut reader) = PtyShared::new(
            super::super::pty::spawn("bp-cancel", 80, 24,
                Some("stty raw -echo; printf ready; exec /bin/sleep 30")).unwrap(),
        );
        let mut ready = [0u8; 5];
        reader.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready");
        let pty = Arc::new(shared);
        let writer = Arc::clone(&pty);
        let (tx, rx) = std::sync::mpsc::channel();
        let writing = std::thread::spawn(move || {
            tx.send(writer.write_input(&vec![b'x'; 4 * 1024 * 1024])).unwrap();
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(rx.try_recv().is_err(), "写入应处于真实 PTY 背压");
        pty.cancel_input();
        let completed = rx.recv_timeout(Duration::from_secs(2));
        let alive = pty.core.lock().unwrap().try_wait().is_none();
        pty.kill_start();
        pty.wait_bounded(Duration::from_secs(1)).unwrap();
        assert!(!completed.expect("取消必须唤醒背压写者"));
        assert!(alive, "取消输入不应终止子进程");
        writing.join().unwrap();
        assert!(!pty.write_input(b"after cancel"), "后续输入也须立即失败");
    }

    /// 自然退出时，即使 pump 尚未读到 EOF，写者也通过 HUP/EIO 有界收工。
    #[test]
    fn pty_natural_exit_releases_backpressured_input() {
        let (shared, mut reader) = PtyShared::new(
            super::super::pty::spawn("bp-exit", 80, 24,
                Some("trap 'exit 7' USR1; stty raw -echo; printf ready; while :; do sleep 0.05; done")).unwrap(),
        );
        let mut ready = [0u8; 5];
        reader.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready");
        let pty = Arc::new(shared);
        let writer = Arc::clone(&pty);
        let (tx, rx) = std::sync::mpsc::channel();
        let writing = std::thread::spawn(move || {
            tx.send(writer.write_input(&vec![b'x'; 4 * 1024 * 1024])).unwrap();
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(rx.try_recv().is_err(), "写入应在子进程退出前进入背压");
        assert!(pty.core.lock().unwrap().try_wait().is_none());
        // ready 已证明 trap/raw 就绪；受控触发正常 exit 7，不依赖机器调度窗口。
        // SAFETY: pid 来自本测试仍存活的子进程；不访问任何裸 fd。
        assert_eq!(unsafe { libc::kill(pty.pid(), libc::SIGUSR1) }, 0);
        let completed = rx.recv_timeout(Duration::from_secs(3));
        let code = pty.wait_bounded(Duration::from_secs(1)).unwrap();
        assert!(!completed.expect("子进程自然退出必须解除写等待"));
        assert_eq!(code, 7);
        writing.join().unwrap();
    }

    /// RESIZE 帧路径 + EXPLAIN 的错误面（无检测/无 agent）。
    #[test]
    fn resize_and_explain_errors() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "h");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "tr", &tail));
        c.expect(Op::ATTACHED, 5);
        c.expect(Op::REPLAY_DONE, 5);
        // RESIZE
        c.send(Op::RESIZE, &frames::enc_resize(120, 40));
        // 轮询等 LIST 反映新尺寸（固定 sleep 在慢机上有竞态——门二 r2 §4）
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw = false;
        while Instant::now() < deadline {
            let mut c2 = Client::connect(&path); // LIST 一锤子——每轮换新连接
            c2.send(Op::LIST, &[]);
            let f = c2.expect(Op::LIST, 5);
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            if v["sessions"][0]["cols"].as_u64() == Some(120) {
                saw = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(saw, "RESIZE 应在窗内落进 LIST（120x40 经活动选举）");
        // EXPLAIN：坏 name 载荷 ⇒ bad_name（本测试服务未装 manifest，detect 面另测）
        let mut c5 = Client::connect(&path);
        c5.send(Op::EXPLAIN, &[]);
        let f = c5.expect(Op::ERROR, 5);
        let (code, _) = frames::dec_error(&f.payload).unwrap();
        assert_eq!(code, "bad_name");
        drop(c5);
        // 坏首帧 op
        let mut c3 = Client::connect(&path);
        c3.send(Op::DATA, b"x");
        let f = c3.expect(Op::ERROR, 5);
        let (code, msg) = frames::dec_error(&f.payload).unwrap();
        assert_eq!(code, "bad_op");
        assert!(msg.contains("首帧必须是"), "{msg}");
        drop(c3);
        // 未知会话 KILL ⇒ no_session
        let mut c4 = Client::connect(&path);
        c4.send(Op::KILL, &frames::enc_name("nope"));
        let f = c4.expect(Op::ERROR, 5);
        let (code, msg) = frames::dec_error(&f.payload).unwrap();
        assert_eq!(code, "no_session");
        assert!(msg.contains("会话 nope 不存在"), "{msg}");
        svc.close();
    }

    /// H2 回归：createOnly 80x24 → 异尺寸 attach（100x30）⇒ PTY/vt/注册表三方几何
    /// 一致（修前 registry 100x30 而 PTY/vt 停在 80x24——真实 shell 的 stty 实证）。
    ///
    /// R8-8c（F3 处置）：整测**硬期限 60s**——本测跑真登录 shell（环境偶发挂死
    /// n=1，本机 4 轮未复现）；各内层预算（expect 5s / drain 10s）覆盖不了
    /// 「connect/close/serve 线程」层面的卡死，硬期限超时**判失败**而不是挂死
    /// 整个测试进程（评审建议的加固形态）。
    #[test]
    fn attach_size_applies_to_pty() {
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let body = std::thread::spawn(move || {
            let lines = Arc::new(Mutex::new(Vec::new()));
            let cfg = TermConfig { shell: None, ..TermConfig::default() }; // 真登录 shell
            let svc = svc_with(cfg, Arc::clone(&lines));
            let (ln, path) = start_listener();
            {
                let svc = Arc::clone(&svc);
                std::thread::spawn(move || svc.serve(ln));
            }
            let mut c0 = Client::connect(&path);
            c0.send(Op::CREATE, &frames::enc_create(0, "t-h2"));
            c0.expect(Op::OK, 5);
            drop(c0);
            std::thread::sleep(Duration::from_millis(800)); // 等 shell 就绪
            let mut c = Client::connect(&path);
            let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "h2");
            c.send(Op::HELLO, &frames::enc_hello(100, 30, 0, "t-h2", &tail));
            c.expect(Op::ATTACHED, 5);
            c.expect(Op::REPLAY_DONE, 5);
            // shell 里跑 stty size：PTY 几何真变 100x30 ⇒ "30 100"
            c.send(Op::DATA, b"stty size\r");
            let got = c.drain_data_until(|d| has_bytes(d, b"30 100"), 10);
            assert!(has_bytes(&got, b"30 100"), "PTY 尺寸未随 attach 跟进：{:?}", String::from_utf8_lossy(&got));
            svc.close();
            let _ = done_tx.send(());
        });
        match done_rx.recv_timeout(Duration::from_secs(60)) {
            Ok(()) => { let _ = body.join(); }
            Err(_) => panic!("attach_size_applies_to_pty 硬期限 60s 超时（环境性挂死复现——按 F3 加固判失败）"),
        }
    }

    /// 会话几何真变 ⇒ 上报几何 ≠ 新几何的 raw 腿收清屏序（attach 入径 + RESIZE 入径
    /// 各一次）；触发腿自己不清（本地网格与会话一致）。修前异宽多 attach 收窄后，
    /// 宽腿窄宽外残留上一帧画面（程序重画只覆盖新宽度）。
    #[test]
    fn shrink_clears_wider_raw_leg() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        // 宽腿 A（120x30）attach：回放前序（3J+2J+H）与 ATTACHED/REPLAY_DONE 走完
        let mut a = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "clr-a");
        a.send(Op::HELLO, &frames::enc_hello(120, 30, hello_flags::CREATE, "t-clr", &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        // 窄腿 B（80x24）attach ⇒ 会话 120x30 → 80x24，A（≠80x24）收清屏序
        let mut b = Client::connect(&path);
        let tail_b = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "clr-b");
        b.send(Op::HELLO, &frames::enc_hello(80, 24, 0, "t-clr", &tail_b));
        b.expect(Op::ATTACHED, 5);
        let got = a.drain_data_until(|d| has_bytes(d, RESIZE_CLEAR_SEQ), 10);
        assert!(has_bytes(&got, RESIZE_CLEAR_SEQ), "异宽 attach 后宽腿未收清屏序");
        // RESIZE 入径：B 上报 60x20 ⇒ 会话再变，A（仍 120x30）再收一条
        b.send(Op::RESIZE, &frames::enc_resize(60, 20));
        let got2 = a.drain_data_until(|d| has_bytes(d, RESIZE_CLEAR_SEQ), 10);
        assert!(
            got2.windows(RESIZE_CLEAR_SEQ.len()).filter(|w| *w == RESIZE_CLEAR_SEQ).count() >= 1,
            "他腿 RESIZE 引发的几何变化未清屏"
        );
        svc.close();
    }

    /// 负例：触发腿自己上报的尺寸变化（本地网格 == 新会话几何）不注入清屏——
    /// 单腿拖窗口是高频操作，每次闪屏不可接受。
    #[test]
    fn own_resize_does_not_clear() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut a = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "clr-solo");
        a.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-clr-solo", &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        a.send(Op::RESIZE, &frames::enc_resize(100, 30));
        // cat 不响应 SIGWINCH ⇒ RESIZE 后只可能到 STATE/NOTIFY；500ms 窗口内出现
        // 任何含清屏序的 DATA 都判失败（回放前序在 REPLAY_DONE 前已消费完）。
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut leak = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match a.io.read_frame_deadline(left.max(Duration::from_millis(10))) {
                Ok(f) if f.op == Op::DATA => leak.extend_from_slice(&f.payload),
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(
            !has_bytes(&leak, b"\x1b[2J"),
            "触发腿自身的 RESIZE 不应清屏，却收到：{:?}",
            String::from_utf8_lossy(&leak)
        );
        svc.close();
    }

    /// H3 回归：上限腾位（裸断无 ENDED）的旧腿必须**立即见 EOF**——修前 dup fd 的
    /// drop 不打 FIN，客户端双挂、输入还能继续注进 PTY。
    #[test]
    fn evicted_leg_gets_eof() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut first: Option<Client> = None;
        for i in 0..8 {
            let mut c = Client::connect(&path);
            let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, &format!("ev-{i}"));
            c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-h3", &tail));
            c.expect(Op::ATTACHED, 5);
            c.expect(Op::REPLAY_DONE, 5);
            if i == 0 {
                first = Some(c);
            } else {
                std::mem::forget(c); // 保持连接在场（腿满 8 条）
            }
        }
        let mut first = first.expect("首腿在");
        // 第 9 条 ⇒ 腾位（最久空闲 = 首腿，裸断无 ENDED）
        let mut c9 = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "ev-9");
        c9.send(Op::HELLO, &frames::enc_hello(80, 24, 0, "t-h3", &tail));
        c9.expect(Op::ATTACHED, 5);
        // 被腾位的首腿必须见 **FIN**（Err::Hard(UnexpectedEof)）——读超时不算数
        //（修前形态恰是 5s 超时冒充 EOF，评审 P1：断言要判别修复本体）
        let t0 = Instant::now();
        match first.io.read_frame_deadline(Duration::from_secs(5)) {
            Err(ReadFail::Hard(_)) => {} // EOF（UnexpectedEof）= shutdown(Both) 的 FIN
            Err(ReadFail::Timeout) => {
                panic!("被腾位腿应见 FIN（shutdown(Both)），5s 读超时 = 修复未生效")
            }
            Err(other) => panic!("被腾位腿应见 EOF，却收到 {other}"),
            Ok(f) => panic!("被腾位的腿应见 EOF，却收到 op 0x{:02x}", f.op.0),
        }
        assert!(t0.elapsed() < Duration::from_secs(1), "FIN 应即时到达（实测 ≤100ms 量级）");
        svc.close();
    }

    /// 自然退出端到端（评审 D7 补钉）：shell 自己退出 → pump EOF → ENDED 带退出码。
    #[test]
    fn natural_exit_ended_end_to_end() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("printf BYE; exit 7".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "nx");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-nx", &tail));
        c.expect(Op::ATTACHED, 5);
        let got = c.drain_data_until(|d| has_bytes(d, b"BYE"), 8);
        assert!(has_bytes(&got, b"BYE"), "回放含 BYE");
        let f = c.expect(Op::ENDED, 10);
        let (code, reason) = frames::dec_ended(&f.payload);
        assert_eq!((code, reason.as_str()), (7, ""), "自然退出码 7 直传、reason 空");
        svc.close();
    }

    /// M3 回归：LIST JSON 的 wire 键序 = Go struct 序（serde 声明序）。
    #[test]
    fn list_json_key_order_matches_go_struct() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("sleep 30".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, lines);
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "ord");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-ord", &tail));
        c.expect(Op::ATTACHED, 5);
        drop(c);
        let mut c2 = Client::connect(&path);
        c2.send(Op::LIST, &[]);
        let f = c2.expect(Op::LIST, 5);
        let json = String::from_utf8_lossy(&f.payload).into_owned();
        let want_prefix = "{\"sessions\":[{\"name\":\"t-ord\",\"createdMs\":";
        assert!(json.starts_with(want_prefix), "LIST JSON 首键序（name→createdMs→…）：{json}");
        let idx = |k: &str| json.find(&format!("\"{k}\":")).expect(k);
        let i_name = idx("name");
        let i_created = idx("createdMs");
        let i_active = idx("lastActiveMs");
        let i_attached = idx("attached");
        let i_agent = idx("agent");
        let i_state = idx("stateV2");
        let i_title = idx("title");
        let i_cols = idx("cols");
        let i_pid = idx("pid");
        let i_clients = idx("clients");
        assert!(i_name < i_created && i_created < i_active && i_active < i_attached);
        assert!(i_attached < i_agent && i_agent < i_state && i_state < i_title);
        assert!(i_title < i_cols && i_cols < i_pid && i_pid < i_clients, "Go struct 序：{json}");
        svc.close();
    }

    /// P6 补钉：服务层 EXPLAIN **成功路径**（exec -a codex 钉前台进程名——真实
    /// agent 进程不可注入，argv0 伪造是 6g 实测用过的同款手法）。
    #[test]
    fn explain_success_path_service_level() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig {
            shell: Some("printf EXPL-READY; exec -a codex /bin/sleep 30".into()),
            ..TermConfig::default()
        };
        let svc = svc_with_manifests(cfg, Arc::clone(&lines), true);
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "ex");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-ex", &tail));
        c.expect(Op::ATTACHED, 5);
        c.drain_data_until(|d| has_bytes(d, b"EXPL-READY"), 8);
        std::thread::sleep(Duration::from_millis(1500)); // 等采样识别 codex
        let mut c2 = Client::connect(&path);
        c2.send(Op::EXPLAIN, &frames::enc_name("t-ex"));
        let f = c2.expect(Op::EXPLAIN, 5);
        let v: serde_json::Value = serde_json::from_slice(&f.payload).expect("explain JSON 可解析");
        assert_eq!(v["agent"], "codex", "服务层识别到前台 agent");
        assert!(v["screenBytes"].as_u64().unwrap_or(0) > 0);
        drop(c2);
        c.send(Op::KILL, &frames::enc_name("t-ex"));
        c.expect(Op::OK, 5);
        c.expect(Op::ENDED, 8);
        svc.close();
    }

    /// **M3 S2 判据（服务入口承载面）**：经 **QUIC 源（socketpair）** 的客户端与经
    /// **UDS 源** 的客户端拿到**逐字节相同**的握手帧与 LIST 应答载荷（「应用层零改动」的
    /// 构造性钉法——HSP 帧层一行未改）；且两源在同一入口上**并发可用**（QUIC 不断开流时
    /// UDS 照常受理）。
    #[test]
    fn intake_two_sources_serve_term_protocol_byte_exact() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let svc = svc_with(TermConfig::default(), Arc::clone(&lines));
        let (ln, path) = start_listener();
        let capacity = homeway_quic::tuning::service_defaults::intake_capacity(16);
        assert_eq!(capacity, 20, "term 入口容量 = 会话上限 16 + 4（§8.2-16）");
        let (intake, tx) = homeway_quic::ServiceIntake::with_quic(ln, capacity).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        {
            let svc2 = Arc::clone(&svc);
            let st2 = Arc::clone(&stop);
            std::thread::spawn(move || svc2.serve_stoppable(intake, st2));
        }
        // 源①：UDS
        let mut c1 = Client::connect(&path);
        c1.send(Op::LIST, &[]);
        let l1 = c1.expect(Op::LIST, 5);
        // 源②：QUIC（socketpair 服务端）
        let (svc_end, cli_end) = UnixStream::pair().unwrap();
        tx.try_enqueue(svc_end).expect("入队");
        let mut c2 = Client::from_stream(cli_end);
        c2.send(Op::LIST, &[]);
        let l2 = c2.expect(Op::LIST, 5);
        assert_eq!(l2.op, l1.op, "LIST 帧类型");
        assert_eq!(l2.payload, l1.payload, "LIST 应答载荷逐字节相同（两源同协议面）");
        assert!(
            String::from_utf8_lossy(&l2.payload).contains("\"sessions\""),
            "内容面（防两源都回了空壳）：{}",
            String::from_utf8_lossy(&l2.payload)
        );
        // 两源并发：QUIC 腿保持连接（c2 不收线）时 UDS 仍能受理
        let mut c3 = Client::connect(&path);
        c3.send(Op::LIST, &[]);
        let _ = c3.expect(Op::LIST, 5);
        drop((c1, c2, c3));
        svc.close();
        stop.store(true, Ordering::Relaxed);
    }

    /// **M3 代码门 r18（C2-1）判据：term 的连接级在册闸**（§1.7 设计门 2-4）。
    ///
    /// 在册满（= 会话上限 + `INTAKE_K`，此处 2+4=6）⇒ 第 7 条连接**被收线**（对端见 EOF，
    /// 无 GREETING）+ 计数 + 一行；全部释放后名额归还（新连接照常受理）。
    /// 旧实装（accept 处从不计数）下这一支不存在：注册里「20 = 新引入的连接级上限」是空头承诺。
    #[test]
    fn conn_level_cap_closes_over_capacity_and_releases_slots() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let svc = svc_with(
            TermConfig { max_sessions: 2, ..TermConfig::default() },
            Arc::clone(&lines),
        );
        assert_eq!(svc.conn_capacity(), 6, "2 + K(4)（与出口 intake 名额同源常量）");
        let (ln, path) = start_listener();
        {
            let svc2 = Arc::clone(&svc);
            std::thread::spawn(move || svc2.serve(ln));
        }
        // 占满：只连不发（不发 HELLO ⇒ 服务线程停在读帧上，名额被占）
        let held: Vec<UnixStream> = (0..6).map(|_| UnixStream::connect(&path).unwrap()).collect();
        let t0 = Instant::now();
        while svc.active_conns() < 6 && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(svc.active_conns(), 6, "6 条全部在册（cap=6）");
        // 第 7 条 ⇒ 收线（EOF；不写 GREETING）
        let mut over = UnixStream::connect(&path).unwrap();
        over.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut b = [0u8; 1];
        assert_eq!(
            over.read(&mut b).unwrap_or(0),
            0,
            "超限连接被收线（对端见 EOF，不是 GREETING）"
        );
        assert_eq!(svc.conn_over_cap(), 1, "超限计数");
        assert!(
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("连接超限（在册 6/6）")),
            "须有一行归因：{:?}",
            lines.lock().unwrap()
        );
        // 全部释放 ⇒ 名额归还 0（对端 close ⇒ 服务线程即刻退出，不占 HELLO 预算 15s）
        drop(held);
        let t0 = Instant::now();
        while svc.active_conns() > 0 && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(svc.active_conns(), 0, "释放后名额归还");
        // 归还后照常受理（拿到 GREETING + LIST 应答）
        let mut c = Client::connect(&path);
        c.send(Op::LIST, &[]);
        let _ = c.expect(Op::LIST, 5);
        drop(c);
        svc.close();
    }

    /// P7：serve_stoppable 置停止位后监听线程在窗内退出（engine 实际用的路径）。
    #[test]
    fn serve_stoppable_exits_on_stop() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let svc = svc_with(TermConfig::default(), lines);
        let (ln, path) = start_listener();
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = Arc::clone(&svc);
        let st2 = Arc::clone(&stop);
        // M3 S2：形参换成两源入口；`from_listener` = 改前的单 UDS 形态（语义零改）
        let intake = ServiceIntake::from_listener(ln).expect("入口");
        let h = std::thread::spawn(move || s2.serve_stoppable(intake, st2));
        // 连接可用（poll 到达即 accept——无 200ms 空闲延迟）
        let mut c = Client::connect(&path);
        c.send(Op::LIST, &[]);
        c.expect(Op::LIST, 2);
        drop(c);
        stop.store(true, Ordering::Relaxed);
        let t0 = Instant::now();
        h.join().expect("监听线程干净退出");
        assert!(t0.elapsed() < Duration::from_secs(1), "停止位后 ≤1s 退出");
    }

    /// surface 已有权威 VT，不得为接入临时改变 PTY 列宽污染主屏历史。
    #[test]
    fn surface_attach_preserves_shell_history_without_temporary_resize() {
        let cfg = TermConfig {
            shell: Some(concat!(
                "trap 'printf \"\\r\\nWINCH:%s\\r\\n\" \"$(stty size)\"' WINCH; ",
                "printf 'BEFORE\\r\\n$ codex\\r\\n\\033[?1049h\\033[HOLD-TUI\\033[?1049l$ READY'; ",
                "while :; do sleep 0.02; done"
            ).into()),
            sentinel_gap: Duration::from_millis(150),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, Arc::new(Mutex::new(Vec::new())));
        struct CloseOnDrop(Arc<TermService>);
        impl Drop for CloseOnDrop { fn drop(&mut self) { self.0.close(); } }
        let _close = CloseOnDrop(Arc::clone(&svc));
        let (listener, path) = start_listener();
        let serving = Arc::clone(&svc);
        std::thread::spawn(move || serving.serve(listener));
        let name = tmp_name("surface-history");
        svc.create_only(&name, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let before = loop {
            let mut state = svc.lock_state();
            let vt = state.sessions.get_mut(&name).unwrap().vt.as_mut().unwrap();
            let text = vt.plain_text();
            if text.contains("$ READY") { break text; }
            drop(state);
            assert!(Instant::now() < deadline, "shell 未就绪");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!before.contains("OLD-TUI"), "退出备用屏后的历史不含 TUI");
        let mut client = Client::connect(&path);
        client.send(Op::HELLO, &hello(&name, &frames::enc_hello_tail(
            frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "surface-history",
        )));
        client.expect(Op::ATTACHED, 5);
        client.expect(Op::SNAPSHOT_DONE, 5);
        // 跨过完整哨兵窗口，捕获第一次和恢复第二次 WINCH 对主屏的实际写入。
        std::thread::sleep(Duration::from_millis(350));
        {
            let mut state = svc.lock_state();
            let rt = state.sessions.get_mut(&name).unwrap();
            assert_eq!(rt.vt.as_mut().unwrap().plain_text(), before,
                "仅接入 surface 不应触发 shell 重画或追加主屏历史");
            assert_eq!(rt.pty.tty_size(), (80, 24));
        }
        let mut narrow = Client::connect(&path);
        narrow.send(Op::HELLO, &frames::enc_hello(38, 24, 0, &name, &frames::enc_hello_tail(
            frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "narrow-surface",
        )));
        narrow.expect(Op::ATTACHED, 5);
        narrow.expect(Op::SNAPSHOT_DONE, 5);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut state = svc.lock_state();
            let rt = state.sessions.get_mut(&name).unwrap();
            let text = rt.vt.as_mut().unwrap().plain_text();
            if text.contains("WINCH:24 38") {
                assert!(!text.contains("WINCH:24 37"), "shell 不应观察人工中间列宽");
                assert!(!text.contains("OLD-TUI"));
                assert!(text.contains("BEFORE\n$ codex\n$ READY"));
                assert_eq!(rt.pty.tty_size(), (38, 24));
                break;
            }
            drop(state);
            assert!(Instant::now() < deadline, "shell 未收到真实尺寸变化：{text:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn raw_sentinel_keeps_shared_vt_geometry_and_yields_to_surface_resize() {
        let cfg = TermConfig {
            shell: Some("stty raw -echo; printf READY; cat".into()),
            sentinel_gap: Duration::from_millis(500),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, Arc::new(Mutex::new(Vec::new())));
        struct CloseOnDrop(Arc<TermService>);
        impl Drop for CloseOnDrop { fn drop(&mut self) { self.0.close(); } }
        let _close = CloseOnDrop(Arc::clone(&svc));
        let (listener, path) = start_listener();
        let serving = Arc::clone(&svc);
        std::thread::spawn(move || serving.serve(listener));
        let name = tmp_name("mixed-geometry");
        svc.create_only(&name, false).unwrap();
        let mut surface = Client::connect(&path);
        surface.send(Op::HELLO, &hello(&name, &frames::enc_hello_tail(
            frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "mixed-app",
        )));
        surface.expect(Op::ATTACHED, 5);
        surface.expect(Op::SNAPSHOT_DONE, 5);
        let mut raw = Client::connect(&path);
        raw.send(Op::HELLO, &hello(&name, &frames::enc_hello_tail(
            frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "mixed-host",
        )));
        raw.expect(Op::ATTACHED, 5);
        raw.expect(Op::REPLAY_DONE, 5);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let state = svc.lock_state();
            let rt = &state.sessions[&name];
            if rt.pty.tty_size() == (79, 24) {
                assert_eq!(rt.vt.as_ref().unwrap().size(), (79, 24), "pump 必须按 PTY 实际列宽解析");
                break;
            }
            drop(state);
            assert!(Instant::now() < deadline, "raw 哨兵未起跑");
            std::thread::sleep(Duration::from_millis(5));
        }
        // 混合腿的临时快照也必须按 VT 实际79列编码，不能把79格行标成80列。
        loop {
            let mut encoded = Vec::new();
            loop {
                let frame = surface.expect(Op::SNAPSHOT, 5);
                let (flags, chunk) = super::super::codec::dec_fragment(&frame.payload).unwrap();
                encoded.extend_from_slice(chunk);
                if flags & super::super::codec::FRAG_MORE_BIT == 0 { break; }
            }
            surface.expect(Op::SNAPSHOT_DONE, 5);
            let body = super::super::codec::gunzip_bytes(&encoded).unwrap();
            let snapshot = super::super::codec::dec_snapshot_body(&body).unwrap();
            if snapshot.cols == 79 {
                assert_eq!(snapshot.rows, 24);
                break;
            }
            assert_eq!(snapshot.cols, 80);
        }
        let long = "X".repeat(80);
        raw.send(Op::DATA, format!("\r\n{long}\r\n").as_bytes());
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let mut state = svc.lock_state();
            let vt = state.sessions.get_mut(&name).unwrap().vt.as_mut().unwrap();
            let text = vt.plain_text();
            if text.contains(&long) {
                let rows = vt.rows_at(vt.history_base(), vt.scrollbar().total as usize);
                assert!(rows.iter().any(|row| row.wraps && row.cells.len() == 79), "实际输出必须按临时79列折行");
                break;
            }
            drop(state);
            assert!(Instant::now() < deadline, "未收到 PTY 回显");
            std::thread::sleep(Duration::from_millis(5));
        }
        // 等第二跳恢复，再让真实 raw RESIZE 与 surface 夺回几何逐路经过共享 VT。
        std::thread::sleep(Duration::from_millis(550));
        {
            let mut state = svc.lock_state();
            let rt = state.sessions.get_mut(&name).unwrap();
            assert_eq!((rt.pty.tty_size(), rt.vt.as_ref().unwrap().size()), ((80, 24), (80, 24)));
            assert!(rt.vt.as_mut().unwrap().plain_text().contains(&long));
        }
        raw.send(Op::RESIZE, &frames::enc_resize(38, 24));
        std::thread::sleep(Duration::from_millis(50));
        let generation = {
            let state = svc.lock_state();
            let rt = &state.sessions[&name];
            assert_eq!((rt.pty.tty_size(), rt.vt.as_ref().unwrap().size()), ((38, 24), (38, 24)));
            rt.gen
        };
        // 手动起一个未完成的间隔哨兵，再由 surface 真尺寸覆盖；延迟恢复不得踩回旧值。
        svc.sentinel_repaint(&name, generation, true);
        surface.send(Op::RESIZE, &frames::enc_resize(50, 24));
        std::thread::sleep(Duration::from_millis(600));
        let mut state = svc.lock_state();
        let rt = state.sessions.get_mut(&name).unwrap();
        assert_eq!((rt.pty.tty_size(), rt.vt.as_ref().unwrap().size()), ((50, 24), (50, 24)));
        assert!(rt.vt.as_mut().unwrap().plain_text().contains(&long));
    }

    /// 一次 attach 恰一次尺寸哨兵（低 7 判据计数器——P10：计数器有了断言；
    /// 同尺寸活动不注哨兵、异尺寸 RESIZE 真变再 +1）。
    #[test]
    fn sentinel_once_per_attach() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, lines);
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "sc");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-sc", &tail));
        c.expect(Op::ATTACHED, 5);
        c.send(Op::DATA, b"x"); // 同尺寸腿活动——不注入哨兵
        std::thread::sleep(Duration::from_millis(400));
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-sc").expect("会话在");
            assert_eq!(rt.sentinel_count, 1, "一次 attach 恰 +1");
        }
        c.send(Op::RESIZE, &frames::enc_resize(120, 40));
        std::thread::sleep(Duration::from_millis(400));
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-sc").expect("会话在");
            assert_eq!(rt.sentinel_count, 2, "RESIZE 真变再 +1");
        }
        svc.close();
    }

    /// 间隔哨兵主形态（term-attach-resilience 1.2/1.3）：几何未变 attach——第一跳后
    /// PTY 在 sentinel 列、会话记账不变（不变量反证：不写 rt.size()/epoch），第二跳
    /// 延迟恢复；真变路径（RESIZE）立即落终值，不引入中间值停留。
    #[test]
    fn sentinel_spaced_form_on_unchanged_geometry() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig {
            shell: Some("cat".into()),
            sentinel_gap: Duration::from_millis(250),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, lines);
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "sp");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-sp", &tail));
        c.expect(Op::ATTACHED, 5);
        // 第一跳：间隔窗内 PTY = 79；记账/epoch 不动（重验④的前提）
        std::thread::sleep(Duration::from_millis(80));
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-sp").expect("会话在");
            assert_eq!(rt.pty.tty_size(), (79, 24), "间隔窗内 PTY 在 sentinel 列");
            assert_eq!((rt.size().cols(), rt.size().rows()), (80, 24), "会话记账保持 base");
            // 创建记 1 个 epoch——第一跳不得再添（不变量）
            assert_eq!(rt.ring.epochs.len(), 1, "第一跳不写 epoch（不变量）");
        }
        // 第二跳：gap 后恢复真实尺寸
        std::thread::sleep(Duration::from_millis(300));
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-sp").expect("会话在");
            assert_eq!(rt.pty.tty_size(), (80, 24), "第二跳恢复真实尺寸");
        }
        // 真变路径：RESIZE 背靠背落终值（不按中间列宽停留）
        c.send(Op::RESIZE, &frames::enc_resize(120, 40));
        std::thread::sleep(Duration::from_millis(60));
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-sp").expect("会话在");
            assert_eq!(rt.pty.tty_size(), (120, 40), "真变立即落终值");
        }
        svc.close();
    }

    /// 间隔期间真实 resize 让位：恢复跳不覆盖新尺寸（重验④）。
    #[test]
    fn sentinel_spaced_yields_to_real_resize() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig {
            shell: Some("cat".into()),
            sentinel_gap: Duration::from_millis(350),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, lines);
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "yd");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-yd", &tail));
        c.expect(Op::ATTACHED, 5);
        std::thread::sleep(Duration::from_millis(60)); // 仍在间隔窗内
        c.send(Op::RESIZE, &frames::enc_resize(100, 30));
        std::thread::sleep(Duration::from_millis(100));
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-yd").expect("会话在");
            assert_eq!(rt.pty.tty_size(), (100, 30), "真实 resize 已应用");
        }
        std::thread::sleep(Duration::from_millis(450)); // 过 gap：旧 base 恢复必须让位
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-yd").expect("会话在");
            assert_eq!(rt.pty.tty_size(), (100, 30), "恢复跳让位——不覆盖新尺寸");
        }
        svc.close();
    }

    /// 间隔期间会话终结/同名重建：恢复跳不跨代误伤（重验①②）。
    #[test]
    fn sentinel_spaced_not_cross_generation() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig {
            shell: Some("cat".into()),
            sentinel_gap: Duration::from_millis(250),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, lines);
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "gn");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-gn", &tail));
        c.expect(Op::ATTACHED, 5);
        std::thread::sleep(Duration::from_millis(50)); // 仍在间隔窗内
        // KILL → OK → ENDED(-2)（读腿收线前把握手读完——同 kill 判据测试的模式）
        c.send(Op::KILL, &frames::enc_name("t-gn"));
        let _ = c.expect(Op::OK, 5);
        let _ = c.expect(Op::ENDED, 8);
        drop(c);
        // 等收尾摘表（SIGHUP→宽限→收尸→删注册表；直接看注册表，不猜时序）
        let deadline = Instant::now() + Duration::from_secs(5);
        while svc.lock_state().registry.session("t-gn").is_some() {
            assert!(Instant::now() < deadline, "KILL 收尾 5s 内未摘表");
            std::thread::sleep(Duration::from_millis(50));
        }
        // 同名重建（新世代、新几何）——自己的间隔哨兵照常工作
        let mut c = Client::connect(&path);
        c.send(Op::HELLO, &frames::enc_hello(96, 26, hello_flags::CREATE, "t-gn", &tail));
        c.expect(Op::ATTACHED, 5);
        std::thread::sleep(Duration::from_millis(80));
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-gn").expect("新会话在");
            assert_eq!(rt.pty.tty_size(), (95, 26), "新会话自己的间隔窗（未被旧 base 80 覆盖）");
        }
        std::thread::sleep(Duration::from_millis(300));
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-gn").expect("新会话在");
            assert_eq!(rt.pty.tty_size(), (96, 26), "新会话恢复到自己的真实尺寸");
        }
        svc.close();
    }

    /// 恢复跳幂等：PTY 已在 base 时再触发恢复无副作用（同值 TIOCSWINSZ 不产生信号）。
    #[test]
    fn sentinel_restore_idempotent() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig {
            shell: Some("cat".into()),
            sentinel_gap: Duration::from_millis(80),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, lines);
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "id");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "t-id", &tail));
        c.expect(Op::ATTACHED, 5);
        std::thread::sleep(Duration::from_millis(250)); // 第二跳已恢复
        let gen = {
            let st = svc.lock_state();
            st.sessions.get("t-id").expect("会话在").gen
        };
        svc.sentinel_restore("t-id", gen, Size::normalized(80, 24)); // 再触发一次
        svc.sentinel_restore("t-id", gen, Size::normalized(80, 24));
        {
            let st = svc.lock_state();
            let rt = st.sessions.get("t-id").expect("会话在");
            assert_eq!(rt.pty.tty_size(), (80, 24), "幂等——恢复不产生副作用");
        }
        svc.close();
    }

    /// `HOMEWAY_TERM_SENTINEL_GAP` 解析三态：未设=默认 / 设值生效 / 非法回退
    /// （唯一变量名 + 用后即清，无并行读者）。
    #[test]
    fn sentinel_gap_env_parse() {
        const NAME: &str = "HOMEWAY_TERM_SENTINEL_GAP";
        let def = SENTINEL_GAP.as_millis() as usize;
        std::env::remove_var(NAME);
        assert_eq!(env_int(NAME, def), def, "未设 = 默认");
        std::env::set_var(NAME, "150");
        assert_eq!(env_int(NAME, def), 150, "设值生效");
        std::env::set_var(NAME, "abc");
        assert_eq!(env_int(NAME, def), def, "非法回退默认");
        std::env::set_var(NAME, "0");
        assert_eq!(env_int(NAME, def), def, "0 视为非法回退");
        std::env::remove_var(NAME);
    }

    /// run_explain 的 wire 字段序（explainOutput 声明序 = Go struct 序）。
    #[test]
    fn explain_json_wire_order() {
        let l = manifest::Loader::new(None);
        let out = run_explain(&l, "codex", "some screen", "s1");
        let json = serde_json::to_string(&out).unwrap();
        assert!(
            json.starts_with("{\"agent\":\"codex\",\"session\":\"s1\",\"manifestSource\":"),
            "explain 首键序（agent→session→manifestSource→…）：{json}"
        );
        assert!(json.contains("\"screenBytes\":11"), "screenBytes= 屏幕字节数");
    }

    #[test]
    fn manifest_label_tracks_pi_exit_without_changing_wire_agent() {
        let loader = manifest::Loader::new(None);
        let pi = [ProcInfo { pid: 12, ppid: 1, pgid: 12, cpu: 0, args: "node /usr/bin/pi.js".into() }];
        assert_eq!(current_agent_label(Some(&loader), &pi, 12, frames::agent::OTHER), "pi");
        // 无论上拍是否真正扫屏，这一拍回shell就必须清除pi身份。
        let shell = [ProcInfo { pid: 10, ppid: 1, pgid: 10, cpu: 0, args: "/bin/zsh".into() }];
        assert_eq!(current_agent_label(Some(&loader), &shell, 10, frames::agent::SHELL), "shell");
        assert_eq!(frames::dec_state(&frames::enc_state(frames::agent::OTHER, frames::state_v2::IDLE, "")).0, frames::agent::OTHER);
    }

    fn ended_code_killed() -> i32 {
        frames::ended_code::KILLED
    }

    /// note_scrollbar 平移/非平移分流（基线 8167cb7 重锚对齐；Go
    /// TestSurfaceLegNoteScrollbarTrimRule 的平移/非平移两路 + 首帧/增长边界）。
    #[test]
    fn surface_leg_note_scrollbar_translation_split() {
        let sb = |total: u64, offset: u64, len: u16| ScrollbarWire { total, offset, len };
        let mut leg = SurfaceLeg::new();
        // 首帧（从未告知过客户端）：恒 false——首次 attach 本来就走全量
        assert!(!leg.note_scrollbar(sb(100, 90, 10)));
        // 消费掉 new() 置位的首帧全量标志，后续断言才只受 note_scrollbar 影响
        assert!(leg.take_snapshot_flag());
        // 建基线：len=10、距底 = 100-90 = 10
        leg.last_sent = sb(100, 90, 10);
        leg.has_last_sent = true;
        // 增长/持平：不触发
        assert!(!leg.note_scrollbar(sb(110, 100, 10)));
        assert!(!leg.note_scrollbar(sb(100, 90, 10)));
        assert_eq!(leg.stats.trims, 0);
        // 平移型回落（len 不变 + 距底不变：erase 前缀/真裁剪）：差分继续、计 shifts
        assert!(!leg.note_scrollbar(sb(90, 80, 10)));
        assert_eq!(leg.stats.shifts, 1);
        assert!(!leg.need_snapshot);
        assert_eq!(leg.stats.trims, 0);
        // 非平移回落（len 变化）：强制全量
        assert!(leg.note_scrollbar(sb(80, 70, 9)));
        assert_eq!(leg.stats.trims, 1);
        assert!(leg.need_snapshot);
        leg.need_snapshot = false;
        // 非平移回落（距底变化）：强制全量
        assert!(leg.note_scrollbar(sb(70, 55, 10))); // 距底 15 ≠ 10
        assert_eq!(leg.stats.trims, 2);
        assert!(leg.need_snapshot);
    }

    /// F1c：镜像窗口预算（宽屏行数 ≤ 预算；窄屏与既有 golden 尺寸不变）。
    #[test]
    fn mirror_window_rows_budget() {
        // 预算 = 32MiB / (cols × 48B/格)
        assert_eq!(mirror_rows_budget(1000), 699, "1000 列 ⇒ 699 行（32MiB/(1000×48)）");
        assert_eq!(mirror_rows_budget(80), 8738, "80 列 ⇒ 预算行数远大于 rows×10");
        assert_eq!(mirror_rows_budget(u16::MAX as usize), 64, "下限 64 行（极窄/极大列都不退化）");
        // 调用点口径 = min(rows × MIRROR_VIEWPORTS, 预算)
        assert_eq!(mirror_window_rows(80, 24), 240, "窄屏不变（既有行为）");
        assert_eq!(mirror_window_rows(100, 32), 320, "golden 尺寸不变");
        assert_eq!(mirror_window_rows(1000, 500), 699, "宽屏上限处被预算夹住");
        assert_eq!(mirror_window_rows(1000, 50), 500, "宽屏但行数少 ⇒ 不夹（500 < 699）");
        assert_eq!(mirror_window_rows(1, 500), 5000, "极窄屏不受预算影响");
    }

    /// F3：nudge 判据三态（stopped / 未开 ?1004 / 正常）。
    #[test]
    fn nudge_bytes_for_three_states() {
        assert_eq!(nudge_bytes_for(true, true, true), None, "会话收工 ⇒ 不注入");
        assert_eq!(nudge_bytes_for(false, false, false), None, "未开 ?1004 ⇒ 不注入");
        assert_eq!(nudge_bytes_for(false, true, true), Some(&b"\x1b[I"[..]), "focus-in");
        assert_eq!(nudge_bytes_for(false, true, false), Some(&b"\x1b[O"[..]), "focus-out");
    }

    /// 无键鼠标移动判据边界表：只认 SGR `CSI < 35 ; col ; row M` 的整帧；
    /// 键盘/带键拖动/滚轮/焦点/其他编码/截断半截/空帧一律按真输入（保守方向）。
    #[test]
    fn pure_mouse_motion_boundaries() {
        assert!(pure_mouse_motion(b"\x1b[<35;10;20M"), "单条 hover");
        assert!(pure_mouse_motion(b"\x1b[<35;1;1M\x1b[<35;640;480M"), "连发（多坐标位）");
        assert!(!pure_mouse_motion(b""), "空帧保守");
        assert!(!pure_mouse_motion(b"x"), "键盘");
        assert!(!pure_mouse_motion(b"\x1b[<32;5;5M"), "按住左键拖动（32=motion|左键）");
        assert!(!pure_mouse_motion(b"\x1b[<34;5;5M"), "按住右键拖动");
        assert!(!pure_mouse_motion(b"\x1b[<64;1;1M"), "滚轮上");
        assert!(!pure_mouse_motion(b"\x1b[<35;1;1Mx"), "motion 与键盘混合帧");
        assert!(!pure_mouse_motion(b"\x1b[<35;12"), "跨帧截断（前半，无坐标尾）");
        assert!(!pure_mouse_motion(b";20M"), "跨帧截断（后半，无头）");
        assert!(!pure_mouse_motion(b"\x1b[I"), "焦点事件仍算输入");
        assert!(!pure_mouse_motion(b"\x1b[M !#"), "X10 legacy 编码不认（保守）");
        assert!(!pure_mouse_motion(b"\x1b[<35;;20M"), "空坐标参数 = 畸形");
        assert!(!pure_mouse_motion(b"\x1b[<35m"), "无坐标的畸形头");
    }

    /// 终端应答判据边界表：OSC/DCS/CSI 应答整帧 ⇒ true；键盘/焦点/kitty 输入
    /// 编码/鼠标/截断 ⇒ false（保守方向 = 记活动）。
    #[test]
    fn pure_terminal_reply_boundaries() {
        // OSC 应答（颜色/标题；BEL 与 ST 两种终结）
        assert!(pure_terminal_reply(b"\x1b]11;rgb:0000/0000/0000\x1b\\"));
        assert!(pure_terminal_reply(b"\x1b]0;title\x07"));
        assert!(pure_terminal_reply(b"\x1b]11;rgb:ffff/ffff/ffff\x07\x1b[?62c"), "多条应答连发");
        // DCS 应答（DA3 / XTGETTCAP）
        assert!(pure_terminal_reply(b"\x1bP!|00000000\x1b\\"));
        assert!(pure_terminal_reply(b"\x1bP1+r6d6f6465\x1b\\"));
        // CSI 应答：? / > 开头（DA1/DA2/DECRPM/kitty）
        assert!(pure_terminal_reply(b"\x1b[?62c"), "DA1 短形态");
        assert!(pure_terminal_reply(b"\x1b[?6;1;15;22c"), "DA1 全形态");
        assert!(pure_terminal_reply(b"\x1b[>0;10;1c"), "DA2");
        assert!(pure_terminal_reply(b"\x1b[?1;2u"), "kitty 查询应答");
        assert!(pure_terminal_reply(b"\x1b[?1;1;0;1q"), "modifyOtherKeys 应答");
        assert!(pure_terminal_reply(b"\x1b[?1049;2$y"), "DECRPM 应答");
        // CSI 应答：纯数字 + R/n（CPR / DSR-OK）
        assert!(pure_terminal_reply(b"\x1b[24;80R"), "CPR");
        assert!(pure_terminal_reply(b"\x1b[0n"), "DSR-OK");
        // 保守面：不是应答的一律记活动
        assert!(!pure_terminal_reply(b""), "空帧");
        assert!(!pure_terminal_reply(b"x"), "键盘");
        assert!(!pure_terminal_reply(b"\x1b[I"), "焦点 focus-in 仍算输入");
        assert!(!pure_terminal_reply(b"\x1b[O"), "焦点 focus-out 仍算输入");
        assert!(!pure_terminal_reply(b"\x1b[A"), "方向键上");
        assert!(!pure_terminal_reply(b"\x1b[1;5C"), "Ctrl+右");
        assert!(!pure_terminal_reply(b"\x1b[97u"), "kitty 输入编码（无修饰 a）");
        assert!(!pure_terminal_reply(b"\x1b[97;5u"), "kitty 输入编码（Ctrl+a）");
        assert!(!pure_terminal_reply(b"\x1b[<0;10;20M"), "SGR 鼠标按下");
        assert!(!pure_terminal_reply(b"\x1b[<35;10;20M"), "hover 流（另一判据的地盘）");
        assert!(!pure_terminal_reply(b"\x1b]11;rgb:0000/0000/0000x"), "应答后跟键盘");
        assert!(!pure_terminal_reply(b"\x1b]11;rgb:0000/0000"), "OSC 截断（无终结符）");
        assert!(!pure_terminal_reply(b"\x1b[?62"), "CSI 截断（无 final）");
        assert!(!pure_terminal_reply(b"\x1bO"), "SS3 截断");
        // modifyOtherKeys 类应答（`?` 开头 + final m）——修后补的形态
        assert!(pure_terminal_reply(b"\x1b[?2;1;0m"), "modifyOtherKeys 应答");
        assert!(pure_terminal_reply(b"\x1b[?1m"), "XTQMODKEYS 短应答");
        // XTWINOPS 像素/字符尺寸·位置应答（final t，纯数字参数）——日志实证形
        //（2026-10-14：双窗口各自本地终端的像素应答 `\x1b[4;353;580t`/`\x1b[4;353;797t`
        //  被记活动，每敲一键几何被两条应答各搬一次）
        assert!(pure_terminal_reply(b"\x1b[4;353;580t"), "像素尺寸应答（窄窗）");
        assert!(pure_terminal_reply(b"\x1b[4;353;797t"), "像素尺寸应答（宽窗）");
        assert!(pure_terminal_reply(b"\x1b[8;24;80t"), "字符尺寸应答（18t 的回）");
        assert!(pure_terminal_reply(b"\x1b[3;5;10t"), "窗口位置应答");
        // XTSMGRAPHICS 图形能力应答（`?` 开头 + final S）；纯数字 S 是 SU 输出序不认
        assert!(pure_terminal_reply(b"\x1b[?87;0S"), "图形能力查询失败应答");
        assert!(pure_terminal_reply(b"\x1b[?1;2;3S"), "graphics caps 应答");
        assert!(!pure_terminal_reply(b"\x1b[2S"), "SU 上滚（纯数字 S）不认");
        // 焦点失去判据：整帧只含 `CSI O`
        assert!(pure_focus_out(b"\x1b[O"), "单条 focus-out");
        assert!(pure_focus_out(b"\x1b[O\x1b[O"), "两条连发");
        assert!(!pure_focus_out(b""), "空帧");
        assert!(!pure_focus_out(b"\x1b[I"), "focus-in 仍算输入");
        assert!(!pure_focus_out(b"\x1bO"), "Alt+O（两字节，无 `[`）");
        assert!(!pure_focus_out(b"\x1bOP"), "SS3 F1 前缀");
        assert!(!pure_focus_out(b"\x1b[Ox"), "focus-out 后跟键盘（混合帧）");
        assert!(!pure_focus_out(b"\x1b[\x1b[O"), "截断混合");
    }

    /// 清屏后不涌积压（几何切换跳环尾回归）：程序先全速输出 30k 字节（制造
    /// 大于 socket 发送缓冲的积压——写者落后、环中留有未送出的旧画面）再转
    /// 50ms 限速（在途清零）；TRAPWINCH 在 PTY resize 后向流里打 `(W)` 标记。
    /// B(80x24) 接入触发清屏 + 跳环尾：修前积压的旧画面在清屏帧**之后**涌出
    /// （残留被重新画上）——表现为清屏与首个 `(W)` 之间隔着 ~22k 个旧字节；
    /// 修后清屏后直接接新纪元（≤100 个限速相旧点）。
    #[test]
    fn clear_screen_skips_backlog() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig {
            shell: Some(
                // POSIX `trap … WINCH`（bash/zsh 通用）——不能用 zsh 专属 `TRAPWINCH()`：
                // CI runner 的登录 shell 是 bash，那只是定义普通函数、永不触发 ⇒ `(W)`
                // 永不出现 ⇒ 测试挂到墙钟上界（首跑曾在 CI 挂 30+ 分钟）。
                "trap 'printf \"(W)\"' WINCH; for i in $(seq 1 30000); do printf '.'; done; \
                 while :; do printf '.'; sleep 0.05; done"
                    .into(),
            ),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        // 收尾守卫：程序是无限循环——断言 panic 时也必须 close 杀会话，
        // 否则孤儿 shell 全速烧 CPU、测试进程挂着不退。
        struct KillOnDrop(Arc<TermService>);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                self.0.close();
            }
        }
        let _kill = KillOnDrop(Arc::clone(&svc));
        // 窗口化读 DATA（超时返回已收字节；其它帧跳过）
        fn read_window(c: &mut Client, ms: u64) -> Vec<u8> {
            let deadline = Instant::now() + Duration::from_millis(ms);
            let mut all = Vec::new();
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return all;
                }
                match c.io.read_frame_deadline(left.max(Duration::from_millis(5))) {
                    Ok(f) if f.op == Op::DATA => all.extend_from_slice(&f.payload),
                    Ok(_) => continue,
                    Err(_) => return all,
                }
            }
        }
        let mut a = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "skp-a");
        a.send(Op::HELLO, &frames::enc_hello(120, 30, hello_flags::CREATE, "t-skip", &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        // 不读 3s：全速相（30k 字节）结束、写者在 socket 发送缓冲外落后，
        // 环里留有积压；限速相稳态（在途清零、每 50ms 一个点）
        std::thread::sleep(Duration::from_millis(3000));
        // B 接入 ⇒ 几何切换（SIGWINCH×2 ⇒ `(W)` 标记）⇒ A 清屏 + 跳环尾
        let mut b = Client::connect(&path);
        let tail_b = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "skp-b");
        b.send(Op::HELLO, &frames::enc_hello(80, 24, 0, "t-skip", &tail_b));
        b.expect(Op::ATTACHED, 5);
        // A 恢复读：清屏帧（REPLAY_DONE 前的换屏前序已被 expect 消费，此后出现的
        // \x1b[2J\x1b[H 只能是几何清屏帧）→ 首个 `(W)` 标记 → 统计其间旧字节量。
        // 墙钟上界 10s：标记不出现（trap 未生效等）直接判失败，不许挂死 CI。
        let mut all = Vec::new();
        let wall = Instant::now() + Duration::from_secs(10);
        let stale = loop {
            assert!(
                Instant::now() < wall,
                "10s 内未等到 `(W)` 标记（trap WINCH 未生效?）——已收 {}B，尾段 {:?}",
                all.len(),
                String::from_utf8_lossy(&all[all.len().saturating_sub(80)..])
            );
            let chunk = read_window(&mut a, 500);
            assert!(
                chunk.len() < 4 << 20,
                "A 读不到尽头（程序未转限速相?）——测试前置失效"
            );
            all.extend_from_slice(&chunk);
            let Some(c) = find_last(&all, RESIZE_CLEAR_SEQ) else { continue };
            let after = &all[c + RESIZE_CLEAR_SEQ.len()..];
            if let Some(w) = find_last(after, b"(W)") {
                break after[..w].iter().filter(|b| **b == b'.').count();
            }
        };
        assert!(
            stale <= 100,
            "清屏后涌出积压旧画面（{stale} 个旧点 > 100）——残留复发"
        );
        drop(b);
    }

    fn find_last(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).rposition(|w| w == needle)
    }

    /// 应答让位收窄到 active 腿：多 raw 腿在场时，程序的每次查询只应收到
    /// **active 腿**的应答（双腿应答 = 矛盾答案，程序取哪个取决于到达顺序）。
    /// 程序 = 后台子 shell 周期发 DA 查询（模拟 TUI 重画查询）+ 前台 perl 逐字节
    /// hexdump 上行（观测「什么进了 PTY」——应答 `\x1b[?62c` 进 PTY 会在下行流
    /// 里出现它的 hex 文本 `1b5b3f363263`）。修前：双腿应答都进（每轮 2 份）；
    /// 修后：只 active 的进（每轮 1 份）。hover/focus-out 不在丢弃面。
    #[test]
    fn reply_only_from_active_leg_reaches_pty() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig {
            shell: Some(
                // stty raw -echo：真 TUI 的形态（无行规程缓冲/无回显）——canonical 下
                // perl 的 sysread 等不到换行（应答无 \n）永远阻塞。
                "stty raw -echo; (while :; do printf '\\033[c'; sleep 0.3; done) & \
                 exec perl -e '$|=1; while (sysread(STDIN,$x,1)) { printf \"%02x\", ord($x) }'"
                    .into(),
            ),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        struct KillOnDrop(Arc<TermService>);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                self.0.close();
            }
        }
        let _kill = KillOnDrop(Arc::clone(&svc));
        // 读下行到「见到 DA 查询即回投应答」（模拟本地终端）；其它帧累积返回。
        fn answer_da_collect(c: &mut Client, ms: u64, acc: &mut Vec<u8>) {
            let deadline = Instant::now() + Duration::from_millis(ms);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return;
                }
                match c.io.read_frame_deadline(left.max(Duration::from_millis(10))) {
                    Ok(f) => {
                        if f.op == Op::DATA {
                            acc.extend_from_slice(&f.payload);
                            if has_bytes(&f.payload, b"\x1b[c") {
                                c.send(Op::DATA, b"\x1b[?62c");
                                return;
                            }
                        }
                    }
                    Err(_) => return,
                }
            }
        }
        let mut a = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "ra-a");
        a.send(Op::HELLO, &frames::enc_hello(120, 30, hello_flags::CREATE, "t-ractive", &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        let mut b = Client::connect(&path);
        let tail_b = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "ra-b");
        b.send(Op::HELLO, &frames::enc_hello(80, 24, 0, "t-ractive", &tail_b));
        b.expect(Op::ATTACHED, 5);
        // B 接入即活动 ⇒ active=B；两轮查询-应答，A、B 都应答。
        // b 的收流用独立 buf（PTY 输出双腿各一份——混进 a_flow 会把同一份应答数两次）
        let mut a_flow = Vec::new();
        let mut b_flow = Vec::new();
        for _ in 0..2 {
            answer_da_collect(&mut a, 2000, &mut a_flow);
            answer_da_collect(&mut b, 2000, &mut b_flow);
        }
        // 收尾窗口：perl 的 hex 输出（应答进了 PTY 的证据）到达双腿
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match a.io.read_frame_deadline(Duration::from_millis(200)) {
                Ok(f) if f.op == Op::DATA => a_flow.extend_from_slice(&f.payload),
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        // hex 文本 `1b5b3f363263` = 一条应答进了 PTY；两轮应恰 2 份（修前 4 份）
        let needle = b"1b5b3f363263";
        let count = a_flow.windows(needle.len()).filter(|w| *w == needle).count();
        let srv_logs = lines.lock().unwrap_or_else(|e| e.into_inner()).join(" | ");
        let queries = a_flow.windows(3).filter(|w| *w == b"\x1b[c").count();
        assert_eq!(
            count, 2,
            "进 PTY 的应答份数应为轮数（只 active 腿），实测 {count} 份（查询 {queries} 次）；服务日志：{srv_logs}；流：{:?}",
            String::from_utf8_lossy(&a_flow)
        );
        drop(b);
    }

    /// 焦点乱序不翻几何（macOS 焦点切换 = 旧窗口 focus-out + 新窗口 focus-in，
    /// 两条腿分别上行、到达顺序不保证）：A focus-in 切宽后，B 迟到的 focus-out
    /// 不得把几何翻回窄——修前这正是「切窗口打字时 UI 又跳走一次」的机制。
    /// focus-in 本身仍算输入（反向正例）。
    #[test]
    fn late_focus_out_does_not_flip_geometry() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let session_size = |c: &mut Client| -> (u16, u16) {
            c.send(Op::LIST, &[]);
            let f = c.expect(Op::LIST, 5);
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let s = &v["sessions"]
                .as_array()
                .expect("sessions 数组")
                .iter()
                .find(|s| s["name"] == "t-foc")
                .expect("会话在列");
            (s["cols"].as_u64().unwrap() as u16, s["rows"].as_u64().unwrap() as u16)
        };
        let mut a = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "foc-a");
        a.send(Op::HELLO, &frames::enc_hello(120, 30, hello_flags::CREATE, "t-foc", &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        let mut b = Client::connect(&path);
        let tail_b = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "foc-b");
        b.send(Op::HELLO, &frames::enc_hello(80, 24, 0, "t-foc", &tail_b));
        b.expect(Op::ATTACHED, 5);
        assert_eq!(session_size(&mut a), (80, 24), "B 接入后会话几何=B");
        // 用户切到 A：A 的 focus-in 先到 ⇒ 几何切宽
        a.send(Op::DATA, b"\x1b[I");
        assert_eq!(session_size(&mut a), (120, 30), "focus-in 照常切到本腿几何");
        // B 迟到的 focus-out：不得把几何翻回窄
        b.send(Op::DATA, b"\x1b[O");
        assert_eq!(session_size(&mut a), (120, 30), "迟到的 focus-out 不得翻动几何");
        // 反向正例：B 的 focus-in（用户点回 B）照常切回窄——经 b 自己的连接查
        // LIST（同连接帧序保证 focus-in 先于 LIST 处理；跨连接查与服务端两个读
        // 循环线程竞态，workspace 并行负载下偶发假红）
        b.send(Op::DATA, b"\x1b[I");
        assert_eq!(session_size(&mut b), (80, 24), "focus-in 仍算输入（点它 = 用它）");
        svc.close();
    }

    /// 无键鼠标移动不搬会话几何：A(120x30) 与 B(80x24) 双腿在场（会话=80x24）时
    /// A 发纯 hover 流会话保持 80x24；A 发真键盘后才切 120x30。同连接帧序保证
    /// LIST 应答反映先行 DATA 帧处理后的状态（无需 sleep）。
    #[test]
    fn mouse_motion_does_not_steal_geometry() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let session_size = |c: &mut Client| -> (u16, u16) {
            c.send(Op::LIST, &[]);
            let f = c.expect(Op::LIST, 5);
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let s = &v["sessions"]
                .as_array()
                .expect("sessions 数组")
                .iter()
                .find(|s| s["name"] == "t-hover")
                .expect("会话在列");
            (s["cols"].as_u64().unwrap() as u16, s["rows"].as_u64().unwrap() as u16)
        };
        let mut a = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "hov-a");
        a.send(Op::HELLO, &frames::enc_hello(120, 30, hello_flags::CREATE, "t-hover", &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        let mut b = Client::connect(&path);
        let tail_b = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "hov-b");
        b.send(Op::HELLO, &frames::enc_hello(80, 24, 0, "t-hover", &tail_b));
        b.expect(Op::ATTACHED, 5);
        assert_eq!(session_size(&mut a), (80, 24), "B 接入后会话几何=B");
        // 纯 hover 流（划过窗口不点击）：不记活动、不搬几何
        a.send(Op::DATA, b"\x1b[<35;10;20M\x1b[<35;11;21M\x1b[<35;12;22M");
        assert_eq!(session_size(&mut a), (80, 24), "hover 流不得搬走几何");
        // 真键盘：照常记活动、切回 A 的几何
        a.send(Op::DATA, b"x");
        assert_eq!(session_size(&mut a), (120, 30), "键盘输入照常切回本腿几何");
        svc.close();
    }

    /// 终端应答不记活动（反馈环回归）：会话程序发 DA 查询（TUI 启动/重画的常态），
    /// 查询透传两条 raw 腿、两个本地终端各自应答——**应答回投是 DATA**，若记活动
    /// 则每轮查询都把几何在两腿间搬一次（用户看到 UI 宽↔窄反复跳）。程序 = 收到
    /// 一行输入就发一次 `\033[c` 的循环脚本，双腿读到查询即应答 `\033[?62c`。
    /// 修前：几何随应答振荡；修后：几何停在 B 输入腿（80x24）不动。
    #[test]
    fn reply_feedback_does_not_flip_geometry() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig {
            shell: Some("while read -r _l; do printf '\\033[c'; done".into()),
            ..TermConfig::default()
        };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let session_size = |c: &mut Client| -> (u16, u16) {
            c.send(Op::LIST, &[]);
            let f = c.expect(Op::LIST, 5);
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let s = &v["sessions"]
                .as_array()
                .expect("sessions 数组")
                .iter()
                .find(|s| s["name"] == "t-reply")
                .expect("会话在列");
            (s["cols"].as_u64().unwrap() as u16, s["rows"].as_u64().unwrap() as u16)
        };
        // 读下行到「见到 DA 查询即回投应答」（模拟本地终端的自动应答）；其它帧跳过。
        // 返回是否应答过（0 次 = 程序没发查询，测试空转——尾部有断言防假绿）。
        fn answer_da(c: &mut Client) -> bool {
            let deadline = Instant::now() + Duration::from_millis(1500);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                match c.io.read_frame_deadline(left.max(Duration::from_millis(10))) {
                    Ok(f) if f.op == Op::DATA && has_bytes(&f.payload, b"\x1b[c") => {
                        c.send(Op::DATA, b"\x1b[?62c");
                        return true;
                    }
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        }
        let mut a = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "rep-a");
        a.send(Op::HELLO, &frames::enc_hello(120, 30, hello_flags::CREATE, "t-reply", &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        let mut b = Client::connect(&path);
        let tail_b = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "rep-b");
        b.send(Op::HELLO, &frames::enc_hello(80, 24, 0, "t-reply", &tail_b));
        b.expect(Op::ATTACHED, 5);
        // 三轮「输入触发查询 → 双腿应答」：几何必须停在 B（80x24）不动。
        // 中间态断言点在 A 应答后、B 应答前——修前 A 的应答即把几何翻到 120
        // （振荡的一翼），只看轮末态会被 B 的应答拉回 80 掩盖。
        let mut answered = 0;
        for round in 0..3 {
            b.send(Op::DATA, b"q\n");
            answered += answer_da(&mut a) as u8;
            let mid = session_size(&mut a);
            assert_eq!(mid, (80, 24), "第 {round} 轮：A 的应答不得翻动几何（反馈环一翼）");
            answered += answer_da(&mut b) as u8;
            let sz = session_size(&mut a);
            assert_eq!(sz, (80, 24), "第 {round} 轮应答后几何被应答翻动（反馈环）");
        }
        assert!(answered >= 3, "应答未发生（程序没发查询?answered={answered}）——测试空转");
        svc.close();
    }

    /// F6：丢弃计数 + 节流日志（首 3 次 + 每 100 次）。
    #[test]
    fn drop_counters_and_throttled_log() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let logf: Logf = {
            let lines = Arc::clone(&lines);
            Arc::new(move |m: &str| lines.lock().unwrap().push(m.to_string()))
        };
        let (tx, _rx) = std::sync::mpsc::sync_channel::<PtyInject>(1);
        let dropped = AtomicU64::new(0);
        try_send_or_count(&tx, PtyInject::Resp(vec![1]), &dropped, &logf, "t1", "查询应答", "（队列满）");
        assert_eq!(dropped.load(Ordering::Relaxed), 0, "首条入队成功");
        for _ in 0..4 {
            try_send_or_count(&tx, PtyInject::Resp(vec![2]), &dropped, &logf, "t1", "查询应答", "（队列满）");
        }
        assert_eq!(dropped.load(Ordering::Relaxed), 4, "队列满 ⇒ 计数增长");
        {
            let logs = lines.lock().unwrap();
            let n = logs.iter().filter(|l| l.contains("查询应答丢弃")).count();
            assert_eq!(n, 3, "首 3 次各一条（第 4 次被节流）：{logs:?}");
            assert!(logs.iter().any(|l| l.contains("term: 会话 t1 查询应答丢弃 1 条（队列满）")));
        }
        // M3（代码门）：消费者退出 ⇒ Disconnected 分支独立归因（原实现静默）
        let (tx2, rx2) = std::sync::mpsc::sync_channel::<PtyInject>(1);
        drop(rx2);
        let d2 = AtomicU64::new(0);
        try_send_or_count(&tx2, PtyInject::Resp(vec![1]), &d2, &logf, "t1", "查询应答", "（队列满）");
        assert_eq!(d2.load(Ordering::Relaxed), 1, "消费者退出也计入丢弃");
        assert!(
            lines.lock().unwrap().iter().any(|l| l.contains("查询应答丢弃 1 条（消费者已退出）")),
            "Disconnected 归因文案：{:?}",
            lines.lock().unwrap()
        );
        // 剪贴板写 / PTY 注入：独立计数，同一节流形态
        let cd = AtomicU64::new(0);
        count_drop(&cd, &logf, "t1", "剪贴板写", "");
        let nd = AtomicU64::new(0);
        count_drop(&nd, &logf, "t1", "PTY 注入", "（队列满）");
        let logs = lines.lock().unwrap();
        assert!(logs.iter().any(|l| l.contains("term: 会话 t1 剪贴板写丢弃 1 条")));
        assert!(logs.iter().any(|l| l.contains("term: 会话 t1 PTY 注入丢弃 1 条（队列满）")));
    }

    /// F7：处置表（panic → 动作）纯函数。
    #[test]
    fn panic_action_table() {
        assert_eq!(panic_action(ThreadRole::Pump), PanicAction::FinalizePump);
        assert_eq!(panic_action(ThreadRole::LegWriter), PanicAction::BreakLeg);
        assert_eq!(panic_action(ThreadRole::Surface), PanicAction::DropSurface);
        assert_eq!(panic_action(ThreadRole::Resp), PanicAction::DropResp);
        assert_eq!(panic_action(ThreadRole::Conn), PanicAction::DropConn);
        assert_eq!(panic_action(ThreadRole::Sample), PanicAction::SkipSession);
    }

    /// F7③：服务锁中毒恢复（持锁线程 panic 后其余调用不殉葬）。
    #[test]
    fn poisoned_service_lock_recovers() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let svc = svc_with(TermConfig::default(), lines);
        let svc2 = Arc::clone(&svc);
        let h = std::thread::spawn(move || {
            let _g = svc2.state.lock().unwrap();
            panic!("poison");
        });
        assert!(h.join().is_err(), "持锁线程 panic");
        let json = svc.list_json();
        assert!(json.contains("sessions"), "毒锁恢复后 list_json 可用：{json}");
        svc.close();
    }

    /// F7：guard_thread 捕获 panic 并落日志（载荷取 &str）。
    #[test]
    fn guard_thread_logs_and_reports_action() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let logf: Logf = {
            let lines = Arc::clone(&lines);
            Arc::new(move |m: &str| lines.lock().unwrap().push(m.to_string()))
        };
        assert_eq!(guard_thread(ThreadRole::Resp, "", &logf, || {}), None, "正常退出 ⇒ None");
        let a = guard_thread(ThreadRole::Pump, "会话 t9 ", &logf, || panic!("boom"));
        assert_eq!(a, Some(PanicAction::FinalizePump));
        let logs = lines.lock().unwrap();
        assert!(
            logs.iter().any(|l| l == "term: 会话 t9 term-pump 线程 panic（已兜住）：boom"),
            "兜住日志行文：{logs:?}"
        );
    }

    /// F1a/F1b 集成：RESIZE 0×0 忽略（几何保持）、极端尺寸夹取（LIST/ATTACHED/vt/环四方
    /// 一致，进程存活可继续输入输出）。**绝不让 96 GiB 分配发生**——夹取在入径完成。
    #[test]
    fn resize_clamp_and_zero_ignore() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let name = tmp_name("t-clamp");
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "cl");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, &name, &tail));
        c.expect(Op::ATTACHED, 5);
        c.expect(Op::REPLAY_DONE, 5);
        // 合法 RESIZE 生效（基线）
        c.send(Op::RESIZE, &frames::enc_resize(120, 40));
        let v = poll_list_until(&path, |v| v["sessions"][0]["cols"].as_u64() == Some(120), 5);
        assert_eq!(
            (v["sessions"][0]["cols"].as_u64(), v["sessions"][0]["rows"].as_u64()),
            (Some(120), Some(40))
        );
        // F1b：RESIZE 0×0 ⇒ 忽略本次上报（等忽略计数落地后断言几何保持；修复前 = 0×0）
        c.send(Op::RESIZE, &frames::enc_resize(0, 0));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let n = svc.lock_state().sessions.get(&name).map(|rt| rt.zero_resize_ignored).unwrap_or(0);
            if n > 0 {
                break;
            }
            assert!(Instant::now() < deadline, "0×0 上报未被处理（忽略计数未增）");
            std::thread::sleep(Duration::from_millis(20));
        }
        let v = poll_list_until(&path, |_| true, 5);
        assert_eq!(
            (v["sessions"][0]["cols"].as_u64(), v["sessions"][0]["rows"].as_u64()),
            (Some(120), Some(40)),
            "0×0 不得改会话几何（F1b）"
        );
        // 面积超限明确拒绝；单轴超限仍夹取，兼容原有有界形态。
        c.send(Op::RESIZE, &frames::enc_resize(u16::MAX, u16::MAX));
        assert_eq!(frames::dec_error(&c.expect(Op::ERROR, 5).payload).unwrap().0, "bad_resize");
        c.send(Op::RESIZE, &frames::enc_resize(u16::MAX, 100));
        let v = poll_list_until(&path, |v| v["sessions"][0]["cols"].as_u64() == Some(1000), 5);
        assert_eq!(
            (v["sessions"][0]["cols"].as_u64(), v["sessions"][0]["rows"].as_u64()),
            (Some(1000), Some(100))
        );
        {
            let st = svc.lock_state();
            let rt = st.sessions.get(&name).expect("会话在");
            assert_eq!(rt.vt.as_ref().unwrap().size(), (1000, 100), "vt 几何跟随夹取");
            assert_eq!((rt.size().cols(), rt.size().rows()), (1000, 100), "环 epoch 跟随");
        }
        c.send(Op::DATA, b"CLAMP-OK");
        let got = c.drain_data_until(|d| has_bytes(&window_bytes(d), b"CLAMP-OK"), 8);
        assert!(has_bytes(&window_bytes(&got), b"CLAMP-OK"), "夹取后会话仍可用");
        // 夹取日志（只在真夹取时打——重复上报不刷屏）
        let logs = lines.lock().unwrap().join("\n");
        assert!(logs.contains("尺寸夹取 65535x100 → 1000x100"), "夹取日志：{logs}");
        // F1a：HELLO 极端尺寸同样夹取（ATTACHED 即报夹取后的几何）
        let name2 = tmp_name("t-clamp2");
        let mut c2 = Client::connect(&path);
        let tail2 = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "cl2");
        c2.send(Op::HELLO, &frames::enc_hello(u16::MAX, u16::MAX, hello_flags::CREATE, &name2, &tail2));
        assert_eq!(frames::dec_error(&c2.expect(Op::ERROR, 5).payload).unwrap().0, "bad_hello");
        let mut c2 = Client::connect(&path);
        c2.send(Op::HELLO, &frames::enc_hello(u16::MAX, 100, hello_flags::CREATE, &name2, &tail2));
        let f = c2.expect(Op::ATTACHED, 5);
        let (cols, rows, _m, _a, _s, _n) = frames::dec_attached(&f.payload).unwrap();
        assert_eq!((cols, rows), (1000, 100), "HELLO 单轴尺寸夹取（F1a）");
        drop(c2);
        svc.close();
    }

    /// F3 集成：焦点 nudge 走每会话 PTY 注入队列——首腿 focus-in 先于末腿 focus-out
    /// （顺序 = 状态迁移序），锁内不写 PTY（写由 response_writer_loop 在锁外做）。
    #[test]
    fn focus_nudge_queue_order() {
        let marker = std::env::temp_dir().join(tmp_name("hwterm-nudge"));
        let _ = std::fs::remove_file(&marker);
        // 子进程：先开 ?1004（扫描器从输出解析 FOCUS 位），再关 canonical/echo 把收到的
        // PTY 注入原样落盘（\x1b[I / \x1b[O 都无换行，canonical 下不会落盘）
        let cmd = format!("printf '\\033[?1004h'; stty -icanon -echo; cat > {}", marker.display());
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some(cmd), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let name = tmp_name("t-nudge");
        let read_marker = |p: &std::path::Path| std::fs::read(p).unwrap_or_default();
        // 先建会话（不接入）：等子进程吐出 ?1004 被扫描器吃进 modes——首腿 attach 的
        // focus-in 判据必须在写者到达 nudge 点**之前**就位（否则竞态漏注入）
        let mut c0 = Client::connect(&path);
        c0.send(Op::CREATE, &frames::enc_create(0, &name));
        c0.expect(Op::OK, 5);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let focus_on = {
                let st = svc.lock_state();
                st.sessions
                    .get(&name)
                    .is_some_and(|rt| rt.scan.modes() & super::super::codec::mode_bits::FOCUS != 0)
            };
            if focus_on {
                break;
            }
            assert!(Instant::now() < deadline, "?1004 未被扫描器识别");
            std::thread::sleep(Duration::from_millis(20));
        }
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "n1");
        let mut a = Client::connect(&path);
        a.send(Op::HELLO, &frames::enc_hello(80, 24, 0, &name, &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        // 首腿 focus-in（回放后注入）→ 落盘
        let deadline = Instant::now() + Duration::from_secs(8);
        while !read_marker(&marker).windows(3).any(|w| w == b"\x1b[I") {
            assert!(
                Instant::now() < deadline,
                "focus-in 未到 PTY（落盘：{:?}）",
                String::from_utf8_lossy(&read_marker(&marker))
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        // 第二条腿（非首腿 ⇒ 无 focus-in）→ 摘 A（非末腿 ⇒ 无 focus-out）→ 摘 B（末腿 ⇒ focus-out）
        let mut b = Client::connect(&path);
        let tail_b = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "n2");
        b.send(Op::HELLO, &frames::enc_hello(80, 24, 0, &name, &tail_b));
        b.expect(Op::ATTACHED, 5);
        b.expect(Op::REPLAY_DONE, 5);
        drop(a);
        std::thread::sleep(Duration::from_millis(200));
        drop(b);
        let deadline = Instant::now() + Duration::from_secs(8);
        while !read_marker(&marker).windows(3).any(|w| w == b"\x1b[O") {
            assert!(
                Instant::now() < deadline,
                "focus-out 未到 PTY（落盘：{:?}）",
                String::from_utf8_lossy(&read_marker(&marker))
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let data = read_marker(&marker);
        let i = data.windows(3).position(|w| w == b"\x1b[I").expect("I 在");
        let o = data.windows(3).position(|w| w == b"\x1b[O").expect("O 在");
        assert!(i < o, "注入顺序 = 状态迁移序（focus-in 先于 focus-out）");
        assert_eq!(data.windows(3).filter(|w| *w == b"\x1b[I").count(), 1, "首腿恰一次 focus-in");
        svc.close();
        let _ = std::fs::remove_file(&marker);
    }

    /// F7 注入：pump panic ⇒ 进程存活 + 会话收尾（ENDED 达）+ 日志含「线程 panic（已兜住）」。
    #[test]
    fn pump_panic_finalizes_session() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let name = tmp_name("t-ppanic");
        panic_inject::arm(ThreadRole::Pump, &name);
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "pp");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, &name, &tail));
        c.expect(Op::ATTACHED, 5);
        c.expect(Op::REPLAY_DONE, 5);
        c.send(Op::DATA, b"x"); // 触发 pump 首次读 ⇒ 注入 panic
        let f = c.expect(Op::ENDED, 10);
        let (code, _) = frames::dec_ended(&f.payload);
        assert_eq!(code, -1, "pump 主动收尾：wait_bounded 超时 SIGKILL ⇒ 信号死 -1");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lines.lock().unwrap().iter().any(|l| l.contains("term-pump 线程 panic（已兜住）")) {
            assert!(Instant::now() < deadline, "兜住日志缺失：{:?}", lines.lock().unwrap());
            std::thread::sleep(Duration::from_millis(20));
        }
        // 会话出表（不留僵尸）；服务仍可用
        poll_list_until(&path, |v| v["sessions"].as_array().is_some_and(|a| a.is_empty()), 8);
        svc.close();
    }

    /// F7 注入：leg writer panic ⇒ 只断该腿（裸断），会话存活可再接入。
    #[test]
    fn leg_writer_panic_breaks_leg_only() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let name = tmp_name("t-lw");
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "lw1");
        let mut a = Client::connect(&path);
        a.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, &name, &tail));
        a.expect(Op::ATTACHED, 5);
        a.expect(Op::REPLAY_DONE, 5);
        // 给 B 的写者线程入口埋雷（A 的写者已过入口）
        panic_inject::arm(ThreadRole::LegWriter, &name);
        let mut b = Client::connect(&path);
        let tail_b = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "lw2");
        b.send(Op::HELLO, &frames::enc_hello(80, 24, 0, &name, &tail_b));
        // B 不会收到 ATTACHED（写者入口即 panic ⇒ 裸断）；等兜住日志 + 腿数回落
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lines.lock().unwrap().iter().any(|l| l.contains("term-leg-writer 线程 panic（已兜住）")) {
            assert!(Instant::now() < deadline, "兜住日志缺失：{:?}", lines.lock().unwrap());
            std::thread::sleep(Duration::from_millis(20));
        }
        let v = poll_list_until(
            &path,
            |v| v["sessions"][0]["clients"].as_array().is_some_and(|a| a.len() == 1),
            5,
        );
        assert_eq!(v["sessions"].as_array().map(Vec::len), Some(1), "会话存活");
        assert!(
            lines.lock().unwrap().iter().any(|l| l.contains("原因=panicked")),
            "腿断开归因 panicked：{:?}",
            lines.lock().unwrap()
        );
        // 会话仍可接入新腿（写者计数回收正确——否则收尾时运行态永驻）
        let mut c = Client::connect(&path);
        let tail_c = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "lw3");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, 0, &name, &tail_c));
        c.expect(Op::ATTACHED, 5);
        c.expect(Op::REPLAY_DONE, 5);
        drop(c);
        drop(b);
        drop(a);
        svc.close();
    }

    /// F7（代码门 A2）：采样**整拍**（锁外 `read_procs`/记账）panic 也不得停摆服务级线程
    /// ——tick 级注入（键 = 空会话名）命中两次即证明循环存活。
    #[test]
    fn sample_tick_panic_keeps_loop_alive() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let svc = svc_with(TermConfig::default(), Arc::clone(&lines));
        let count_line = |lines: &Arc<Mutex<Vec<String>>>| -> usize {
            lines.lock().unwrap().iter().filter(|l| l.contains("term-sample 线程 panic（已兜住）")).count()
        };
        let key = svc.tick_inject_key();
        panic_inject::arm(ThreadRole::Sample, &key);
        let deadline = Instant::now() + Duration::from_secs(10);
        while count_line(&lines) < 1 {
            assert!(Instant::now() < deadline, "tick 级兜住日志缺失：{:?}", lines.lock().unwrap());
            std::thread::sleep(Duration::from_millis(50));
        }
        panic_inject::arm(ThreadRole::Sample, &key);
        let deadline = Instant::now() + Duration::from_secs(10);
        while count_line(&lines) < 2 {
            assert!(Instant::now() < deadline, "tick 级 panic 后循环停摆（第二轮未命中）");
            std::thread::sleep(Duration::from_millis(50));
        }
        svc.close();
    }

    /// F7 注入：sample panic ⇒ 只跳该会话本拍（采样线程继续，其余会话不受影响）。
    #[test]
    fn sample_panic_skips_only_that_session() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let svc = svc_with(TermConfig::default(), Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let n1 = tmp_name("t-sp1");
        let n2 = tmp_name("t-sp2");
        for n in [&n1, &n2] {
            let mut c = Client::connect(&path);
            c.send(Op::CREATE, &frames::enc_create(0, n));
            c.expect(Op::OK, 5);
        }
        panic_inject::arm(ThreadRole::Sample, &n1);
        let count_line = |lines: &Arc<Mutex<Vec<String>>>| -> usize {
            lines.lock().unwrap().iter().filter(|l| l.contains("term-sample 线程 panic（已兜住）")).count()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while count_line(&lines) < 1 {
            assert!(Instant::now() < deadline, "采样兜住日志缺失：{:?}", lines.lock().unwrap());
            std::thread::sleep(Duration::from_millis(50));
        }
        // 再埋一次 ⇒ 第二轮仍被命中（采样循环没有停摆）
        panic_inject::arm(ThreadRole::Sample, &n1);
        let deadline = Instant::now() + Duration::from_secs(10);
        while count_line(&lines) < 2 {
            assert!(Instant::now() < deadline, "第二轮采样未继续（循环停摆）");
            std::thread::sleep(Duration::from_millis(50));
        }
        // 两个会话都还在
        poll_list_until(&path, |v| v["sessions"].as_array().is_some_and(|a| a.len() == 2), 5);
        svc.close();
    }

    /// 轮询 LIST 直到谓词命中（LIST 一锤子——每轮新连接；超时 panic 带现场）。
    fn poll_list_until(path: &std::path::Path, pred: impl Fn(&serde_json::Value) -> bool, secs: u64) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let mut c = Client::connect(path);
            c.send(Op::LIST, &[]);
            let f = c.expect(Op::LIST, 5);
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            if pred(&v) {
                return v;
            }
            assert!(Instant::now() < deadline, "LIST 谓词超时：{v}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // ---------- Q-J F1：HELLO caps 键编码平台口径 ----------

    /// F1 集成：两条腿（两种声明）各发 `alt+Z` ⇒ 各按本腿口径编码写 PTY。
    /// 观测面 = 同会话的 **raw 腿**（PTY 输出走 DATA 帧；surface 腿收的是快照族）。
    /// `stty raw -echo; printf READY; cat` 让 PTY 回显**精确字节**（否则 `\x1b` 被
    /// ECHOCTL 渲染成 `^[`）；READY 标记保证 raw 已生效再发输入。
    #[test]
    fn alt_flavor_declared_per_leg() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("stty raw -echo; printf READY; cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let alt_z = frames::enc_input(&frames::InputEvent::Key {
            key: 45, // key_z
            mods: 4, // alt
            action: 1,
            text: "Z".into(),
        });
        // 单会话两轮：raw 腿（观察面）+ surface 腿（输入面，带待测声明）
        let run = |name: &str, surf_caps: u8| -> Vec<u8> {
            let mut observer = Client::connect(&path);
            let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "obs");
            observer.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, name, &tail));
            observer.expect(Op::ATTACHED, 5);
            observer.expect(Op::REPLAY_DONE, 5);
            observer.drain_data_until(|d| has_bytes(d, b"READY"), 8); // raw 已生效
            let mut inputter = Client::connect(&path);
            let tail = frames::enc_hello_tail(surf_caps, "app");
            inputter.send(Op::HELLO, &frames::enc_hello(80, 24, 0, name, &tail));
            inputter.expect(Op::ATTACHED, 5);
            inputter.send(Op::INPUT, &alt_z);
            observer.drain_data_until(|d| has_bytes(d, b"Z"), 8)
        };
        // ① 声明 KEY_ALT_ESC_PREFIX（= 非 darwin 口径）：alt 产 ESC 前缀
        let got1 = run("f1-esc", frames::caps::SURFACE | frames::caps::KEY_ALT_ESC_PREFIX);
        assert!(
            has_bytes(&got1, b"\x1bZ"),
            "声明 KEY_ALT_ESC_PREFIX ⇒ PTY 应收到 ESC+文本：{:?}",
            String::from_utf8_lossy(&got1)
        );
        // ② 声明 KEY_ALT_NO_ESC_PREFIX（= darwin 口径）：alt 不产前缀
        let got2 = run("f1-noesc", frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX);
        assert!(
            !has_bytes(&got2, b"\x1bZ"),
            "声明 KEY_ALT_NO_ESC_PREFIX ⇒ PTY 不得出现 ESC 前缀：{:?}",
            String::from_utf8_lossy(&got2)
        );
        assert!(has_bytes(&got2, b"Z"), "文本本体仍应到达：{:?}", String::from_utf8_lossy(&got2));
        svc.close();
    }

    /// 当前完整HELLO可接入；缺字段与歧义平台在建立会话前拒绝。
    #[test]
    fn hello_requires_current_capabilities_and_explicit_key_flavor() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let attach = |path: &std::path::Path, name: &str, tail: &[u8]| {
            let mut c = Client::connect(path);
            c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, name, tail));
            c.expect(Op::ATTACHED, 5);
            c
        };
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_NO_ESC_PREFIX, "b");
        let c2 = attach(&path, "f1-noesc", &tail);
        let tail = frames::enc_hello_tail(frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_ESC_PREFIX, "c");
        let c3 = attach(&path, "f1-esc", &tail);
        let bits = frames::caps::RAW_TERMINAL | frames::caps::KEY_ALT_ESC_PREFIX | frames::caps::PROTO_VER;
        for tail in [vec![], vec![0], vec![4, b'h', b'o', b's', b't'],
            vec![1, bits & !frames::caps::PROTO_VER, 1, b'x'], vec![1, bits], vec![1, bits, frames::PROTO_VER],
            vec![1, bits, frames::PROTO_VER, 0],
            vec![1, frames::caps::RAW_TERMINAL | frames::caps::PROTO_VER, frames::PROTO_VER, 1, b'x'],
            vec![1, bits | frames::caps::SURFACE, frames::PROTO_VER, 1, b'x'],
            vec![1, bits & !frames::caps::RAW_TERMINAL, frames::PROTO_VER, 1, b'x'],
            vec![1, bits | frames::caps::KEY_ALT_NO_ESC_PREFIX, frames::PROTO_VER, 1, b'x']] {
            let mut client = Client::connect(&path);
            client.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "rejected", &tail));
            let error = client.expect(Op::ERROR, 5);
            assert_eq!(frames::dec_error(&error.payload).unwrap().0, "bad_capability");
            assert!(svc.lock_state().registry.session("rejected").is_none());
        }
        drop((c2, c3));
        svc.close();
    }

    /// F1：`handle_input` 查不到腿（`end_leg` 竞态）⇒ 丢弃 + 计数，**不回落宿主口径**
    /// （注入缝：先让腿断开，再用旧 LegKey 直调 handle_input）。
    #[test]
    fn input_for_missing_leg_dropped_with_count() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let cfg = TermConfig { shell: Some("cat".into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(frames::caps::SURFACE | frames::caps::KEY_ALT_NO_ESC_PREFIX, "x");
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "f1-drop", &tail));
        c.expect(Op::ATTACHED, 5); // surface 腿无 REPLAY_DONE（快照族另路）
        let (name, gen, key) = {
            let st = svc.lock_state();
            let rt = st.sessions.get("f1-drop").expect("会话在位");
            (rt.name.clone(), rt.gen, rt.legs.first().expect("腿在位").key)
        };
        drop(c); // 断开 ⇒ 写者线程 end_leg
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if svc.lock_state().sessions.get("f1-drop").is_some_and(|rt| rt.legs.is_empty()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            svc.lock_state().sessions.get("f1-drop").is_some_and(|rt| rt.legs.is_empty()),
            "腿应在断开后出表"
        );
        let payload = frames::enc_input(&frames::InputEvent::Key {
            key: 20,
            mods: 4,
            action: 1,
            text: "a".into(),
        });
        let out = Arc::new(LegOut::new());
        svc.handle_input(&name, gen, key, &payload, &out);
        assert_eq!(svc.leg_missing_input_drops.load(Ordering::Relaxed), 1, "查不到腿应计一次");
        let logs = lines.lock().unwrap().join("\n");
        assert_eq!(logs.matches("收到无主腿输入").count(), 1, "首次丢弃应记一行（L5）：{logs}");
        // 第二、三次丢弃不刷屏（首 1 次 + 每 100 次）
        svc.handle_input(&name, gen, key, &payload, &out);
        svc.handle_input(&name, gen, key, &payload, &out);
        assert_eq!(svc.leg_missing_input_drops.load(Ordering::Relaxed), 3);
        let logs = lines.lock().unwrap().join("\n");
        assert_eq!(logs.matches("收到无主腿输入").count(), 1, "节流：前三跳只首跳出声");
        svc.close();
    }

    #[test]
    fn osc52_only_write_after_idle_delivers_clipboard_promptly_and_pty_sets_herdr_env() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        // 核验真实 PTY 环境带 HERDR_ENV=1，待唤醒后只写一条 OSC 52 到 /dev/tty（同 Codex）。
        let cmd = concat!(
            "stty -echo; ",
            "printf 'HERDR=%s\\r\\n' \"$HERDR_ENV\"; ",
            "IFS= read -r _line; ",
            "printf '\\033]52;c;Y29kZXgt5aSN5Yi2\\007' >/dev/tty; ",
            "sleep 5"
        );
        let cfg = TermConfig { shell: Some(cmd.into()), ..TermConfig::default() };
        let svc = svc_with(cfg, Arc::clone(&lines));
        let (ln, path) = start_listener();
        {
            let svc = Arc::clone(&svc);
            std::thread::spawn(move || svc.serve(ln));
        }
        let mut c = Client::connect(&path);
        let tail = frames::enc_hello_tail(
            frames::caps::SURFACE | frames::caps::KEY_ALT_ESC_PREFIX,
            "clip-wake",
        );
        c.send(Op::HELLO, &frames::enc_hello(80, 24, hello_flags::CREATE, "osc52-wake", &tail));
        c.expect(Op::ATTACHED, 5);
        c.expect(Op::SNAPSHOT_DONE, 5);
        // 等待 shell 打印 HERDR=1 并让 surface_loop 回到空闲等待态。
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_env = false;
        while Instant::now() < deadline {
            if svc
                .lock_state()
                .sessions
                .get_mut("osc52-wake")
                .and_then(|rt| rt.vt.as_mut())
                .is_some_and(|vt| vt.plain_text().contains("HERDR=1"))
            {
                saw_env = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_env, "真实 PTY 会话应注入 HERDR_ENV=1");
        std::thread::sleep(Duration::from_millis(120));

        let started = Instant::now();
        c.send(Op::DATA, b"\n");
        let clip = c.expect(Op::CLIPBOARD, 5);
        let elapsed = started.elapsed();
        let (kind, text) = crate::term::codec::dec_clipboard(&clip.payload).expect("有效 CLIPBOARD 载荷");
        assert_eq!(kind, crate::term::codec::clip_kind::WRITE);
        assert_eq!(text, "codex-复制".as_bytes());
        assert!(
            elapsed < Duration::from_millis(350),
            "纯 OSC 52 应即时唤醒 surface_loop（实际 {:?}，避免回落 500ms 轮询）",
            elapsed
        );
        drop(c);
        svc.close();
    }

    /// 找子串的窗口（回放流里 PTY 字节可能跨 DATA 帧分片——拼接后再找）。
    fn window_bytes(d: &[u8]) -> Vec<u8> {
        d.to_vec()
    }

    fn has_bytes(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len().max(1)).any(|w| w == needle)
    }
}
