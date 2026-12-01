# TUI 深/浅色模式内置 ANSI 16 色调色板（2026-12-01）

## 根因与方案

在 `homeway` TUI 深色模式下，`agy` 等使用默认 `Terminal`（ANSI 16 色）方案的终端应用会输出标准 ANSI 索引色（如 ANSI 4 号蓝 `\x1b[34m`）。此前 `crates/homeway-cli/src/tui/view.rs`：

- 将默认背景（`vt::Color::None`）绘成 `homeway` TUI 自己的深色 RGB `rgb(18, 22, 29)`（`#12161d`）；
- 但 `terminal_color` 将全部 `vt::Color::Palette(0..=255)` 原样透传为 `Color::Indexed(index)`，把 ANSI `0..=15` 的实际显色交给外层桌面终端。当外层终端使用较暗的默认 ANSI 蓝（如 Apple Terminal.app）或浅色主题色板时，暗蓝文字/链接叠在 `#12161d` 黑底上难以辨认。

按用户确认的兜底方案实施 CLI 显示层最小修改（不改 `homeway-core`、wire 协议、`fixtures/` 或 `docs/INTEROP-CRITERIA.md`）：

1. 在 `crates/homeway-cli/src/tui/view.rs` 的 `Palette` 增加固定数组 `ansi: [Color; 16]`，分别为 `Theme::Dark`（底色 `#12161d`）和 `Theme::Light`（底色 `#f8fafd`）配置与 TUI 自身色板协调且通过 WCAG AA 对比度（≥ 4.5:1）的 16 色 RGB 表（深色 4 号蓝 = `rgb(109, 185, 255)`，`8.66:1`；12 号亮蓝 = `rgb(145, 206, 255)`，`10.77:1`）。
2. `terminal_color` 仅将 `vt::Color::Palette(index @ 0..=15)` 映射到 `p.ansi[usize::from(index)]`；标准 xterm-256 色（`16..=255`）继续保留 `Color::Indexed(index)`，显式 24-bit RGB（含 `vt.rs` 已解开的 OSC 4 覆盖色）继续原样透传 `Color::Rgb(r, g, b)`。
3. 同步更新 `view.rs` 中 3 处断言 `Color::Indexed(1|2|4)` 的既有单测，并新增 `ansi16_maps_to_readable_theme_rgb_while_preserving_256_rgb_and_modifiers` 校验深/浅色 WCAG AA 对比度、0..=15 映射、16..=255 保留、显式 RGB 透传、`BOLD`/`DIM`/`INVERSE` 与选区高亮。

## 评审两道门

### 门一：技术评审（实现前，非实现者独立只读审查）
- 结论：**PASS WITH CONDITIONS**。
- 发现与整改：
  1. 指出初稿中 `Light` 的 `10:BrightGreen`（`4.38:1`）和 `11:BrightYellow`（`4.49:1`）略低于 WCAG AA `4.5:1` → 已调整为 `rgb(15, 126, 80)`（`4.87:1`）和 `rgb(148, 95, 4)`（`5.15:1`），全部深色 `1..=15` ≥ `6.13:1`、浅色 `0..=6, 8..=14` ≥ `4.67:1`。
  2. 要求在单测内以代码断言全部前景槽位满足 WCAG AA ≥ `4.5:1`，并覆盖 256 色、RGB、修饰位及选区高亮 → 已全部落实。
  3. 核验 `docs/INTEROP-CRITERIA.md` 无 TUI ANSI 16 色 RGB 判据行，无需改动判据文档；OSC 4/104 与 WebServe（`COLORTERM=truecolor`）均兼容受益。

### 门二：代码评审（实现后，非实现者独立只读审查）
- 结论：**PASS**（无阻断或条件项）。
- 核对要点：Light `ansi[10]`/`ansi[11]` 及全部 16 色 WCAG AA 对比度数学验证通过；`Palette` 维持 `Copy` 无堆分配；`index @ 0..=15` 与 `usize::from(index)` 地道安全；无多余 `Arc`/`Mutex`、无字符串错误、无 Go 直译痕迹；仅改 `crates/homeway-cli/src/tui/view.rs`。

## 验证记录

1. `cargo test -p homeway-cli --offline tui::view::` → **exit 0，31 passed / 0 failed / 1 ignored**
2. `cargo test -p homeway-cli --offline tui::` → **exit 0，156 passed / 0 failed / 1 ignored**
3. `cargo clippy --workspace --all-targets --offline -- -D warnings` → **exit 0**
4. `git diff --check`、`zsh tools/check-wg-removed.sh`、`zsh tools/check-vocab.sh` → 全部通过

> 边界说明：本轮仅修改源码与单测验证，尚未提交、发布或换装现役 `homeway` 二进制。
