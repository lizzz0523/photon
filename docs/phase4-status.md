# Phase 4 完成报告：社区配方生态、D3DMetal 外部挂载与轻量 TUI（M4.1 – M4.3）

- **状态**：**全部 4 个阶段里程碑（Phase 1–4）圆满完成**
- **工程基线**：Rust 2024 Edition，零 `tokio`，零 `unsafe` 代码，零生产路径 `unwrap()`/`expect()`，全程 `--offline` 可构建与测试
- **新增 TUI 依赖**：`ratatui = "0.29"` + `crossterm = "0.28"`（纯同步薄壳，直接复用 `photon` 库 API）

---

## 1. Phase 4 交付总览

### M4.1：`winetricks` 版本锁定 + 纯静态社区 `recipes/` 生态
- 将 `winetricks` 默认来源从可变 `master` 锁定至正式 Release tag `20260125` 与硬编码 SHA256：
  `431f82fc74000e6c864409f1d8fb495d696c03928808e3e8acffc45179312a7b`
- 缓存命中前强校验 SHA256，检测到篡改自动告警并重下。
- 新增 [src/community.rs](../src/community.rs) 与静态模板库 [recipes/](../recipes/index.toml)：
  - 官方已验证模板：`unigine-superposition`（64 位 `win64`）与 `unigine-heaven`（32 位 `wow64`）。
  - 支持 `photon recipe list|sync|search|apply|validate-all`，以及 `photon init <id>` / `photon run <id>` 按 ID 直接解析。

### M4.2：闭源 D3DMetal（GPTK）合规外部只读挂载
- **零苹果二进制拷贝与分发**：`photon engine import d3dmetal --id <id> --path <gptk_dir>` 仅在 `engines/d3dmetal/<id>/engine.toml` 记录外部路径与 DLL 清单。
- 新增 [src/backend/d3dmetal.rs](../src/backend/d3dmetal.rs)：运行期以符号链接挂载 `D3DMetal.framework` / `libd3dshared.dylib` / `x86_64-windows/*.dll`，并导出 `DYLD_FALLBACK_LIBRARY_PATH`。
- `doctor` 与 `engine inspect` 自动检测外部路径挂载状态（`mounted` / `UNMOUNTED`），卸载支持引用保护与 `--force`。

### M4.3：轻量 `ratatui` TUI 薄壳（`photon tui`）
- 新增 [src/tui.rs](../src/tui.rs)：
  - 4 个标签页：`1: Recipes`、`2: Engines`、`3: Snapshots`、`4: Doctor`。
  - RAII `TerminalGuard` 在任何退出或错误路径下自动恢复 raw mode 与主屏幕。
  - 启动游戏前自动 `suspend_and_run`（释放终端给 Wine），退出后安全恢复 TUI 并刷新状态。
  - 快照恢复/删除强制二次确认（按 `y` 确认，任意键取消）。
  - 纯函数 `draw_ui` 支持 `ratatui::backend::TestBackend` 零 PTY 确定性单测。
  - **延后项（Phase 5+）**：TUI 交互式配方表单编辑器、实时日志流面板，以及 `dxvk`（Vulkan/MoltenVK）图形后端。

---

## 2. 自动化验证指标

- **`cargo test --offline --lib`**：**91 passed; 0 failed**
- **`cargo test --offline --test cli_integration`**：**10 passed; 0 failed**（含 Loopback HTTP 分片续传、社区配方篡改拒绝、`winetricks` 幂等与回滚、`d3dmetal` 外部导入与 `photon tui --help`）
- **`cargo clippy --offline --all-targets -- -D warnings`**：**0 warnings, 0 errors**
- **`unsafe` 审计**（`grep -rn "unsafe " src/ tests/`）：**0 处 `unsafe` 代码**

---

## 3. 快速上手命令速查

```bash
# 环境自检与路径查看
photon doctor
photon paths --json

# 社区配方同步、检索与应用
photon recipe sync
photon recipe search heaven
photon recipe apply unigine-heaven --game-dir /path/to/heaven

# 开源引擎安装 / 外部 GPTK 挂载
photon engine available
photon engine install wine sikarugir-10.0_8
photon engine install dxmt v0.81
photon engine import d3dmetal --id gptk2 --path /path/to/gptk

# 初始化、运行与快照回滚
photon init unigine-heaven
photon run unigine-heaven --hud
photon prefix snapshot create unigine-heaven --name clean --note "baseline"
photon prefix snapshot restore unigine-heaven clean

# 启动交互式 TUI
photon tui
```
