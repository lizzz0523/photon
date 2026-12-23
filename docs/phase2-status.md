# Phase 2 完成报告：Rust CLI 编排器闭环（M2.1 – M2.3）

- **状态**：**已完成并通过全部单元、Clippy 与实机 E2E 验收**
- **工程基线**：Rust 2024 Edition，零 `tokio`，零多余依赖，全程 `--offline` 可构建与测试
- **关键约束执行**：
  - 全链路使用 `/bin/cp -c -P -R`（严禁 `-r` 跟随 `dosdevices/z: -> /`）
  - `make_writable_no_follow` 使用 `symlink_metadata`，绝不穿透符号链接
  - 共享 `engines/wine/<id>/` 保持只读不可变，DXMT 注入仅落在 `runtimes/` APFS CoW 组合目录与游戏 `pfx/`
  - `WINEMSYNC` / `WINEESYNC` 与 `supports_dxmt_metal_view`（4 个 `macdrv_*` 符号）均基于真实二进制字节探测

---

## 1. 模块树与职责

```text
src/
├── main.rs                    # tracing_subscriber (stderr) + 退出码映射
├── lib.rs                     # 导出 backend, cli, doctor, engine, error, paths, prefix, recipe, runner
├── error.rs                   # PhotonError 领域错误枚举（thiserror）
├── cli.rs                     # clap CLI 入口与子命令分发
├── paths.rs                   # PHOTON_HOME / XDG 路径解析、ensure_dirs、Time Machine 排除 xattr
├── doctor.rs                  # 宿主信息、Rosetta 2、APFS CoW cp -c -P -R + 符号链接保护探测、引擎计数
├── recipe.rs                  # game.toml v1 解析/校验、validate_game_id、WINEDLLOVERRIDES 合并
├── engine/
│   ├── mod.rs                 # Wine/DXMT 注册、自动根目录发现、二进制能力探测、CoW/quarantine/权限工具
│   └── overlay.rs             # APFS CoW 组合运行时原子构建与 .photon-overlay-ready 缓存
├── backend/
│   ├── mod.rs                 # GraphicsBackend trait 与 resolve_backend
│   ├── builtin.rs             # Wine 原生 wined3d 后端
│   └── dxmt.rs                # DXMT 兼容性校验、64/32 位 DLL/.so 注入与单次 .bak 备份
├── prefix/
│   ├── mod.rs                 # base_prefix、幂等 init_recipe_prefix、超时执行与 wineserver 回收、rm/reset
│   └── registry.rs            # user.reg 字节安全检测与幂等 ShowCrashDialog=0 写入
└── runner.rs                  # RunOptions、LaunchPlan、--dry-run、RAW 字节日志 tee、超时与退出回收
```

---

## 2. 已落地 CLI 命令

| 命令 | 里程碑 | 状态 |
| :--- | :--- | :--- |
| `photon paths [--json]` | M2.1 | 已完成 |
| `photon doctor` | M2.1 | 已完成 |
| `photon recipe validate <path>` | M2.1 | 已完成 |
| `photon engine register wine\|dxmt --id <id> --path <dir>` | M2.2 | 已完成 |
| `photon engine list` | M2.2 | 已完成 |
| `photon init <recipe.toml>` | M2.2 | 已完成（幂等保留已有 `pfx/`） |
| `photon prefix rm <game_id>` | M2.2 | 已完成 |
| `photon prefix reset <game_id>` | M2.2 | 已完成 |
| `photon run <recipe.toml> [--hud\|--no-hud] [--debug <preset\|raw>] [--dry-run] [--timeout <sec>] [-- <extra_args>...]` | M2.3 | 已完成 |

---

## 3. 自动化验证结果（沙箱内 `--offline`）

- **`cargo test --offline`**：**45 passed; 0 failed**（独立代码审查二轮 `APPROVE` 加固提交 `5fac218`，零 `unsafe`，零生产路径 `unwrap()`/`expect()`）
  - 覆盖路径优先级/XDG/Time Machine xattr、Recipe v1 与 `WINEDLLOVERRIDES` 合并、APFS CoW + 符号链接保护探测、Wine 二进制符号探测（`msync`/`esync`/4 个 `macdrv_*`/`wow64`）、多布局根目录发现、DXMT 兼容性拒绝与 64/32 位 `.bak` 注入、`user.reg` 含 NUL/非 UTF-8 字节解析、`prefix reset/rm`、`init_recipe_prefix` 幂等保留存档标记、`runner` 同步原语/HUD/debug 预设/`workdir` 自动推导与 `--dry-run`。
- **`cargo clippy --offline --all-targets -- -D warnings`**：**0 warnings, 0 errors**。

---

## 4. 实机端到端验证（`PHOTON_HOME=/tmp/photon-m23-e2e`，复用 `.phase1/` 只读）

> 说明：macOS 沙箱会拦截 `wineserver` 的 `server_mach_port`，实机 Wine E2E 命令在宿主环境执行；验证完成后已清理 `/tmp/photon-m23-e2e`。

| 用例 | 命令 / 配置 | 关键客观证据 | 结果 |
| :--- | :--- | :--- | :--- |
| 1. `dry-run` | `photon run cmd.toml --dry-run` | 输出完整隔离环境（`TMPDIR`、`XDG_*`、`DXMT_METAL_SHADER_CACHE_PATH`、`WINEMSYNC=1`、`WINEDLLOVERRIDES`、`WINEARCH=win64`、`env_remove: WINEESYNC, MTL_HUD_ENABLED`），且未创建 `pfx` | **PASS** |
| 2. `cmd /c echo` | `photon run cmd.toml --timeout 30` | stdout 输出 `PHOTON_M23_RUN_OK`，`exit=0`，日志落盘 `cache/logs/cmd-echo-*.log` | **PASS** |
| 3. 64 位 Superposition | `photon run superposition.toml --hud --debug dll --timeout 45` | 加载 `winemetal.dll`/`dxgi.dll`/`d3d11.dll`；`GPU: Apple M2 Pro`；`[libMTLHud]` 指标挂载；`wined3d` **0** 命中；`Failed to create metal view` **0** 命中 | **PASS** |
| 4. 32 位 WoW64 Heaven 4.0 | `photon run heaven.toml --hud --debug dll --timeout 45` | 加载 `wow64.dll` 与 32 位 `winemetal.dll`/`dxgi.dll`/`d3d11.dll`；`[libMTLHud]` 挂载；出现 `maxtessfactor(15) ... Clamping to 8`（证明真实 3D 曲面细分管线执行）；`wined3d` **0** 命中；`Failed to create metal view` **0** 命中 | **PASS** |
| 5. 进程回收与清理 | `ps aux` 检查 + `rm -rf /tmp/photon-m23-e2e` | **0** 残留 `wineserver` / `wine` 进程，临时目录完全清除 | **PASS** |

*注：M2.2 中亦已验证 `wine-staging-11.23` + `dxmt v0.81` 被 `IncompatibleEngine` 干净拒绝（列出缺失的 4 个 `macdrv_*` 符号），以及共享 `engines/wine/sikarugir-10.0_8/` 的 `d3d11.dll` SHA256 在 `init` 前后完全不变。*

---

## 5. Phase 3 交接建议

1. **在线引擎同步与校验**：引入可选的 GitHub Releases 索引缓存与 SHA256 校验，将下载产物无缝对接现有 `register_wine` / `register_dxmt`。
2. **依赖自动化与 `AppDefaults`**：落地 `process_overrides.args` 与 `process_overrides.dll_overrides`（写入 `HKCU\Software\Wine\AppDefaults\<exe>\DllOverrides`），并接入按需 `winetricks` 动作。
3. **Prefix 快照与回滚**：基于已有 `cow_clone_dir`（`cp -c -P -R`）零成本实现 `photon prefix snapshot/restore`。
4. **TUI / GUI 薄壳**：直接复用 `photon` 库 API（`paths`、`doctor`、`engine`、`prefix`、`runner`），保持 CLI 与交互界面共享同一编排核心。
