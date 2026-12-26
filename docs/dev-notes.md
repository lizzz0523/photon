# Photon 开发与实机排障常青笔记

本文档记录 Phase 4 之后沉淀的本地环境约定、核心工程约束与真实游戏排障结论，方便后续开发直接上手。历史里程碑文档（`phase1`–`phase4`）保持归档原状。

## 1. 本地隔离运行环境约定（`.photon/`，已加入 `.gitignore`）

开发与实机验证建议将全部运行期资产集中隔离在仓库根目录 `.photon/`（不会污染系统 `$HOME`、`brew`、`python`、`npm`）：

```text
.photon/
├── home/                   # 统一的 PHOTON_HOME（config/、data/、cache/）
│   ├── config/recipes/     # 本地游戏/启动器配置（如 steam.toml、celeste64.toml）
│   ├── data/engines/       # 已注册的 wine / dxmt / d3dmetal 引擎
│   └── data/prefixes/      # 游戏 Prefix 与 APFS 快照
├── external/
│   ├── gptk-3.0/           # 可选：本地 Apple GPTK 3.0 redist/（零拷贝软链接挂载）
│   └── wine-support-lib/   # 可选：顶层 *.dylib（提供 libfreetype.6.dylib、libgnutls.30.dylib）
└── games/
    └── <game_id>/          # 可选：独立游戏目录
```

> **重要保护约束**：对已登录或已下载游戏的 `steam` 基础前缀（含其 `logged-in` 快照），严禁随意执行 `photon init <id> --recreate` 或 `photon prefix rm <id>`，以免清除登录态、游戏文件、存档与快照。

日常使用入口：

```bash
export PHOTON_HOME="$PWD/.photon/home"
./target/release/photon doctor
./target/release/photon run steam
./target/release/photon run celeste64
./target/release/photon tui
```

## 2. Phase 4 之后的关键架构与排障沉淀

- **`headless_safe` 默认为 `false`**：`PrefixConfig.headless_safe` 仅作为显式 opt-in；全局开启会禁用崩溃弹窗与 `mshtml`/Mono 提示，导致部分 `.NET Framework` 或内嵌浏览器游戏运行异常。
- **原子重建与统一 `<RECIPE>` 参数**：`photon init <recipe> --recreate` 在原子重建前缀时保留 `snapshots/`；`validate`、`init`、`run` 均统一支持直接传入裸 `game_id` 或配置文件路径。
- **APFS CoW 前缀/快照克隆（`--from-prefix <game_id>[:<snapshot>]`）**：`photon init <recipe> --from-prefix steam[:installed] --skip-deps` 会从已有游戏前缀或快照 CoW 克隆出独立的 `<recipe>` 前缀（源前缀/快照永不被修改），便于多个 Steam 游戏复用同一份已安装的前缀而无需重复下载。克隆时会校验 `wine_id`、`arch`、`headless_safe` 一致，继承源 `managed_app_defaults` / `managed_global_dll_overrides` / `installed_deps` 以便清理旧覆写并跳过已装依赖；切换到不同图形后端前会先恢复所有 `.bak` 原始 Wine DLL，再移除无备份的 D3DMetal 符号链接，并且仅当未从 `.bak` 恢复原始文件时才移除 DXMT 专属的常规文件（`winemetal.dll` / `nvngx.dll`）。目标前缀已存在时必须配合 `--recreate`（保留目标自身的 `snapshots/`）。
- **`shared` 模式等待策略与无损 detach（`src/recipe.rs`、`src/prefix/mod.rs` & `src/runner.rs`）**：`prefix.mode = "shared"` 仅表示在**单个游戏自身的隔离前缀目录内**允许多个进程共享同一 `wineserver` 会话（并非多个游戏共用同一个 Steam 前缀目录）。通过 `[prefix].wait = "session" | "process"`（默认 `"session"`，向后兼容 v1；在 `exclusive` 模式下设置 `"process"` 会被 `Recipe::validate()` 拒绝）或 CLI `photon run --detach`（仅限 `shared` 模式，在 `run_recipe` 入口 fail-fast 校验且运行时覆盖为 `process`）控制主进程退出后的等待行为。
  - `session` 模式：未指定 `--timeout` 时，主进程退出后（无论退出码是否为 0，只要未被中断/超时/IO 报错）`wait_wineserver` 会无上限执行 `wineserver -w` 直至整个共享前缀会话结束（若 500ms 后仍在等待则向 stderr 输出一次提示）；期间按 `Ctrl+C` 仅终止 waiter 并返回 `detached = true, user_detached = true`（绝不调用 `wineserver -k`，并在返回 TUI/shell 前停止 `stdout`/`stderr` 终端镜像），CLI 会打印 `photon run detached: ... (primary exit=...)` 并以退出码 `0` 结束（即使 `primary_exit != 0`，同时 `RunResult.exit_code` 仍保留 `primary_exit`）。指定 `--timeout` 时，Phase 1 与 Phase 2 共享同一总预算，Phase 2 超时同样仅终止 waiter 并返回退出码 `124` 与 `detached = true`。
  - `process` 模式（或 `--detach`）：主进程退出后仅执行 200ms 短探测（不打印 500ms 等待提示；若 `wineserver -w` 在探测期内退出则报告 `detached = false`，否则报告 `detached = true, user_detached = false` 且绝不调用 `wineserver -k`）。CLI 仍会打印 `photon run detached: ... (primary exit=...)`，并保留非零 `primary_exit` 作为 CLI 退出码（仅当 `primary_exit == 0` 或用户按 `Ctrl+C` 触发 `user_detached = true` 时退出 `0`）。在非 `--debug`（`!stream_stderr`）下会通过单次 `OpenOptions`（`O_CREAT | O_APPEND`，并在同一 fd 上 `set_len(0)`）直接打开 `plan.log_file` 作为子进程 `stdout`/`stderr`（不进行实时 `stdout` 终端镜像），确保 Photon 退出后存活的后台进程继续写入完整日志而不会触发 `SIGPIPE` 或丢日志；`--debug` 下仍走 piped tee 路径并在 detach 时共享单个 250ms 截止时间安全断开读取线程以避免管道死锁。
- **macOS CJK 字体替换（`src/prefix/registry.rs`）**：Wine 的 `win32u.so` 已通过 CoreText 自动索引 macOS 中文字体（如 `STHeiti`）。基础前缀初始化仅写入纯注册表 `HKCU\Software\Wine\Fonts\Replacements`（映射常见 Windows 中文字体名到 `STHeiti`），`init_recipe_prefix_with_options` 也会按前缀 `arch` 幂等自愈历史/克隆前缀（`--from-prefix` 仅写目标克隆不修改源），**严禁向 `drive_c/windows/Fonts/` 软链接系统 `.ttc`/`.ttf`**；写入前需 fail-closed 校验 `user.reg`/`system.reg` 不是符号链接。
- **D3DMetal 3（`src/backend/d3dmetal.rs` & `src/runner.rs`）**：
  - GPTK 3.0 的 `d3d12.dll` / `d3d11.dll` / `dxgi.dll` 是调用 `__wine_unix_call` 的 Wine builtin PE DLL，`install_to_overlay()` 必须同步挂载 `lib/wine/x86_64-unix/*.so`（校验非悬空链接，目录缺失时回退链接 `libd3dshared.dylib`），并在 `stamp()` 中纳入 `x86_64_unix_present` 与 `.so` 清单以自动使旧 overlay 失效。
  - `DYLD_FALLBACK_LIBRARY_PATH` 采用合并策略：后端 `external_dir` 在前，用户 `[env]` 条目居中，`/usr/lib` 兜底，去重且不互相覆盖。
- **真实游戏排障结论**：
  - **Celeste 64（`.NET 8` + OpenGL 4.1 on Metal）**：在 Wine 10 + Rosetta 2 下设置 `DOTNET_EnableWriteXorExecute = "0"` 即可消除加载 `FosterPlatform.dll` 后的 W^X 卡住问题。配方见 [`recipes/games/celeste64.toml`](../recipes/games/celeste64.toml)。
  - **Order of the Sinking Star（纯 DX12 `12_0`，WoW64 独立前缀 + `mode = "shared"` + D3DMetal 3）**：
    - 推荐先通过 `photon recipe apply steam` 建立并快照 `steam:logged-in`，再 `photon recipe apply order-of-the-sinking-star` 并 `photon init order-of-the-sinking-star --from-prefix steam:logged-in --skip-deps` CoW 克隆出独立前缀。
    - D3DMetal 的 GPU 错误输出在 macOS Unified Log 而非 stderr，排查黑屏/挂起优先用 `/usr/bin/log show` 检索 `D3DMetal` / `kIOGPUCommandBufferCallbackError`。
    - 设置 `D3DM_VENDOR_ID = "0x8086"` 可让游戏关闭 `USE_LOOP_SCALARIZATION`（shader flags `11264 -> 9216`），彻底消除第 1 帧 Metal `kIOGPUCommandBufferCallbackErrorHang`。
    - `[process_overrides.dll_overrides]` 保持 `steamwebhelper.exe = "d3d11,dxgi=b"`，并为 `sinking_star.exe` 禁用 `gameoverlayrenderer64=d`。配方见 [`recipes/games/order-of-the-sinking-star.toml`](../recipes/games/order-of-the-sinking-star.toml)。
  - **Steam CEF 代理**：Windows `steamwebhelper.exe` 不读取 Unix `http_proxy` 环境变量，如遇商店打不开需使用系统级 TUN 代理并重启 Steam。
  - **Sikarugir 10.0 依赖库警告**：`WS12WineSikarugir10.0_8` 缺少 `libfreetype.6.dylib` 与 `libgnutls.30.dylib`，已通过 `.photon/external/wine-support-lib` 配合 `DYLD_FALLBACK_LIBRARY_PATH` 消除。

## 3. 代码质量与测试红线

- **分支与提交**：默认分支为 `main`；除非用户明确要求，否则不要执行 `git push`。
- **工程基线**：Rust 2024 Edition；`0 unsafe`；生产代码 `0 unwrap()`/`expect()`；`0 tokio`；`cargo clippy --offline --all-targets -- -D warnings` 必须零告警。
- **常用校验命令**：
  ```bash
  cargo test --offline --lib
  cargo test --offline --test cli_integration      # 需允许绑定本地 loopback 端口
  cargo clippy --offline --all-targets -- -D warnings
  ./target/release/photon recipe validate-all recipes/
  ```
  注：`src/runner.rs` 中的 `shared_mode_wait_timeout_returns_promptly_without_pipe_deadlock` 在高并发下偶发时序波动，失败时先重跑一次确认。
- **禁止假阳性测试**：每条测试必须真正校验生产逻辑——若对应实现回退或损坏，测试必须失败。优先使用真实临时目录、注册表读写与本地 loopback server。
- **严格工作区隔离**：不要污染全局 `$HOME`、`brew`、`python`、`npm`；所有本地运行资产与下载均放在 `.photon/` 或 `TempDir` 内。
- **根因优先**：遇到兼容性问题时定位并修复根因（或通过声明式配置解决），不要用脏 hack 或换游戏绕过。

## 4. 文档索引

- 用户入口与命令速查：[`README.md`](../README.md)
- 配方仓库说明与实机测试清单：[`recipes/README.md`](../recipes/README.md)
- 需求与技术方案：[`docs/requirements.md`](requirements.md)
- 历史阶段设计与完成记录：[`phase1-status.md`](phase1-status.md)、[`phase2-design.md`](phase2-design.md)、[`phase2-status.md`](phase2-status.md)、[`phase3-design.md`](phase3-design.md)、[`phase3-status.md`](phase3-status.md)、[`phase4-design.md`](phase4-design.md)、[`phase4-status.md`](phase4-status.md)
