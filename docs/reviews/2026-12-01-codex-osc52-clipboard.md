# Codex TUI 复制走 OSC 52 回传与剪贴板即时唤醒（2026-12-01）

## 根因与方案（方案 B）

在桌面端 `homeway` TUI 里查看本机或远端运行中的 Codex CLI 时：

1. Codex 开启终端鼠标上报（`?1000h/?1002h/?1006h`），因此普通左键拖选（不按 `Shift`）按既有规则透传给 Codex，触发 Codex 自己的划选复制并显示“复制成功”。
2. 实核本机 `codex-cli 0.172.0` 的 `codex_tui::clipboard_copy`：在 macOS 上 Codex 先调用原生 `NSPasteboard::generalPasteboard().setString(...)`，随后仅在 `in_tmux (TMUX || TMUX_PANE) || env("HERDR_ENV") == Some("1") || is_ssh_session (SSH_TTY || SSH_CONNECTION) || native_copy.is_err()` 时追加输出标准 OSC 52（`\x1b]52;c;<base64>\x07` 写 `/dev/tty`，回退 `stdout`）。
3. `homeway` 的 PTY 登录环境（`crates/homeway-core/src/term/pty.rs::term_login_env`）此前未设置上述任一标记。当 `homeway` 后台守护进程（如 launchd 会话或远端 Mac）内的 `NSPasteboard` 返回成功时，写入不触达用户前台桌面剪贴板，且 Codex 直接跳过 OSC 52；因此 `homeway` TUI 从未收到 `Op::CLIPBOARD`（底栏无应用复制提示），用户前台剪贴板未更新。
4. 同时排查 `crates/homeway-core/src/term/service.rs::pump_loop` 发现一处时序竞态：`rt.wake_surface()` 在锁内调用、早于锁外的 `clip_tx.try_send(text)`，若 `surface_loop` 先以空队列读完 `clip_rx` 并结束当前轮，纯 OSC 52 写入可能等待最多 500ms 轮询才转发。

按用户确认的方案 B 实施最小修复：

1. `crates/homeway-core/src/term/pty.rs`：`term_login_env` 追加强制标记 `HERDR_ENV=1`（不注入 `SSH_*` 与 `TMUX`：避免 `TMUX` 的 DCS 包装导致 `alacritty_terminal` 不解包，避免 `SSH_*` 禁用 Codex 本地粘贴、污染 shell 提示符及影响 OAuth/pinentry），同步更新文档注记与白名单单测。
2. `crates/homeway-core/src/term/service.rs`：抽取私有辅助函数 `wake_surf(& (Mutex<u32>, Condvar))`，在 `pump_loop` 的 `clip_tx.try_send(text)` 成功后（且存在 surface 腿）再次唤醒 `surf_wake`，并在 `surface_loop` 调 `flush_surface` 前补一次 `clip_rx.try_recv()` 排空，消除极端抢占窗口下的 500ms 延迟。
3. `docs/INTEROP-CRITERIA.md`：在「判据变更记录」登记本批 PTY 强制环境标记与剪贴板即时唤醒变更及已知取舍（不改既有判据编号、wire 帧或 `fixtures/`）。

已知取舍：若用户仅用 `homeway term attach`（raw 腿）在不支持 OSC 52 的 Apple Terminal.app 中直连本机，Codex 仍会先尝试原生剪贴板并追加 OSC 52（Terminal.app 忽略后者）；`homeway` TUI（含跑在 Apple Terminal.app 中）、WebServe 及支持 OSC 52 的终端均正常通过 `Op::CLIPBOARD` 链路回写剪贴板。已运行中的旧会话需新建/重启会话（或手动 `export HERDR_ENV=1`）生效。

## 评审两道门

### 门一：技术评审（实现前，非实现者独立只读审查）
- 结论：**PASS WITH CONDITIONS**。
- 核对要点与落实：
  1. 更新 `pty.rs` 顶部与 `term_login_env` 注释（不再宣称与 Go 逐字节同序）并在 `docs/INTEROP-CRITERIA.md` 登记非编号行为变更条目，不影响 `check-wg-removed.sh` 第 ⑩ 条 → **已落实**。
  2. `HERDR_ENV=1` 边界核对：不干扰 `homeway` TUI / WebServe / `tmux` / `ssh`，`cmd.env_clear()` 保证无重复注入；容积 `ENV_KEEP.len() + 9` 同步调整 → **已落实**。
  3. `surf_wake` 为叶子锁，锁外 `try_send` 后唤醒无锁序反转或死锁风险；抽取 `wake_surf` 避免重复 → **已落实**。
  4. 补充 VT（BEL/ST/空写/primary 忽略/跨块分片/`?2026h` 同步输出）与 Service（真实 PTY `HERDR_ENV=1` + 空闲后纯 OSC 52 写 `/dev/tty` `< 350ms` 到达）单测 → **已落实**。

### 门二：代码评审（实现后，非实现者独立只读审查）
- 结论：**PASS WITH CONDITIONS**。
- 审查发现与处置：
  1. **必清条件 1**：补建本评审报告 `docs/reviews/2026-12-01-codex-osc52-clipboard.md`，消除 `docs/INTEROP-CRITERIA.md` 的悬空引用 → **已落实**。
  2. **必清条件 2**：完成全仓 `cargo clippy --workspace --all-targets --offline -- -D warnings`、全量 `term::` 与 `tui::` 单测及本地门校验；首跑 clippy 命中 `service.rs:2465` 5 元组显式类型注解触发 `clippy::type_complexity`，已去掉冗余类型注解由编译器推导，复跑 clippy 零告警 → **已落实**。
  3. **可选改进（已全部采纳）**：在 `surface_loop` 调 `flush_surface` 前补排 `clip_rx`，并在 `service.rs` 新单测 shell 中加 `stty -echo;` 避免 `\n` 回显提前唤醒，使测试严格验证纯 OSC 52 即时唤醒。
  4. 地道 Rust 检查：无多余 `Arc`/`Mutex`、无字符串错误、无 Go 逐行移植痕迹，新增辅助函数保持私有与借用签名。

## 验证记录

所有最终验证均基于同一份整改后源码树：

1. **全仓 Clippy**：`cargo clippy --workspace --all-targets --offline -- -D warnings` → **exit 0**（3.19s，零告警；仅第三方 `vendor/crossterm` 既有 1 条 `unused_parens` 告警）。
2. **`homeway-core` 终端全量单测**：`cargo test -p homeway-core --lib --offline term::` → **exit 0，232 passed / 0 failed**（含新增 `term::pty::tests::env_whitelist_and_terminal_markers`、`term::vt::tests::osc52_clipboard_store_handles_bel_st_empty_split_and_sync`、`term::service::tests::osc52_only_write_after_idle_delivers_clipboard_promptly_and_pty_sets_herdr_env`）。
3. **`homeway-cli` TUI 全量单测**：`cargo test -p homeway-cli --offline tui::` → **exit 0，155 passed / 0 failed / 1 ignored**。
4. **私有应用剪贴板端到端冒烟**：
   - 调试构建：`cargo build -p homeway-cli --offline` → **exit 0**，工件 SHA256：`c02715f355fff367ef44430bbb72cb5ac6f12774e8292e778edf63019a77c546`。
   - 运行：`python3 tools/tui-application-clipboard-smoke.py --bin target/debug/homeway` → **exit 0，4/4 PASS**（真实私有 PTY OSC 52 → `Op::CLIPBOARD` → TUI mock helper / 终端路由 OSC 52、空写清空、重连不回放、资源与 TTY 恢复；不触碰真实桌面剪贴板或生产守护）。
5. **本地静态门**：`git diff --check`、`zsh tools/check-wg-removed.sh`、`zsh tools/check-vocab.sh` → 全部 **exit 0**。

> 边界说明：本轮仅完成源码修复与私有实例/单测验证，未安装/部署/重启生产 `homeway` 守护进程，未在生产现役实例上操作真实 Codex 会话。
