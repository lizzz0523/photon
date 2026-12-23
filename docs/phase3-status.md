# Phase 3 完成报告：快照回滚、进程级隔离、引擎安装与自动依赖（M3.1 – M3.4）

- **状态**：**已完成并通过全部单元、集成、独立审查与 8/8 实机 Wine/DXMT E2E 验收**
- **工程基线**：Rust 2024 Edition，零 `tokio`，零 `unsafe` 代码，零生产路径 `unwrap()`/`expect()`，已移除未使用的 `anyhow`
- **新增轻量依赖**：
  - `ctrlc = { version = "3", features = ["termination"] }`（无 `unsafe` 优雅信号回收）
  - `ureq = { version = "3", features = ["socks-proxy"] }`（纯 Rust 同步 HTTP/1.1 + HTTP/SOCKS5 代理）
  - `sha2 = "0.10"`（流式 SHA256 校验）

---

## 1. 模块树与职责

```text
src/
├── main.rs                    # tracing_subscriber (stderr) + 退出码直通映射（124/130/子进程退出码）
├── lib.rs                     # 导出 backend, cache, cli, doctor, engine, error, paths, prefix, recipe, runner
├── error.rs                   # PhotonError 领域错误枚举与 ExitStatus::exit_code()
├── cli.rs                     # clap CLI 入口与全部子命令分发（含 ArgGroup 校验与早期信号安装）
├── paths.rs                   # PHOTON_HOME/XDG 绝对化解析、snapshots/tools 派生路径、TM 排除 xattr
├── doctor.rs                  # Rosetta 2、APFS CoW + 符号链接探测、引擎完整性与 winetricks/cabextract 状态
├── cache.rs                   # 符号链接安全 cache clean（downloads/dxmt/logs/overlays，支持只读 overlay）
├── recipe.rs                  # game.toml v1 校验（含 protected env、process_overrides、prefix.deps、大小写重复键拒绝）
├── engine/
│   ├── mod.rs                 # Wine/DXMT 注册、只读锁、nm 探测、inspect、引用保护卸载
│   ├── catalog.rs             # 已验证引擎目录（sikarugir-10.0_8、wine-staging-11.23、v0.81）
│   ├── download.rs            # ureq HTTP/1.1 8 MiB 分片断点续传、Content-Range/size 校验、tar 遍历检查
│   └── overlay.rs             # APFS CoW 组合运行时原子构建与结构化 stamp 失效重建
├── backend/
│   ├── mod.rs                 # GraphicsBackend trait（含 stamp()）与 resolve_backend
│   ├── builtin.rs             # Wine 原生 wined3d 后端
│   └── dxmt.rs                # DXMT 兼容性校验、64/32 位注入、单次 .bak 备份、写权限恢复
├── prefix/
│   ├── mod.rs                 # base_prefix、幂等 init_recipe_prefix_with_deps、原子 reset、wait_wineserver_with_timeout
│   ├── registry.rs            # UTF-16LE/UTF-8 节感知 read_reg_value（支持 ']' 与 last-writer-wins）
│   ├── appdefaults.rs         # AppDefaults 与 HKCU\Software\Wine\DllOverrides 默认值同步及过期键清理
│   ├── snapshot.rs            # APFS CoW 快照 create/list/restore/rm 与事务性 prefix.toml 回滚
│   └── deps.rs                # 零全局污染 winetricks 拉取、隔离环境变量、按依赖日志落盘与安装前自动快照和失败回滚指引
└── runner.rs                  # AppDefaults/WINEDLLOVERRIDES 优先级分离、--override-exe、ctrlc、无死锁回收
```

---

## 2. CLI 命令矩阵（Phase 2 + Phase 3）

| 命令 | 里程碑 | 状态 |
| :--- | :--- | :--- |
| `photon paths [--json]` | M2.1 | 已完成（含 `tools_dir`） |
| `photon doctor` | M2.1 / M3.4 | 已完成（含 `winetricks` 与 `cabextract` 状态） |
| `photon recipe validate <path>` | M2.1 / M3.2 / M3.4 | 已完成 |
| `photon engine available [wine\|dxmt]` | M3.3 | 已完成 |
| `photon engine install wine\|dxmt <id> [--url] [--sha256] [--workers] [--no-proxy]` | M3.3 | 已完成 |
| `photon engine register wine\|dxmt --id <id> --path <dir>` | M2.2 | 已完成 |
| `photon engine list` | M2.2 | 已完成 |
| `photon engine inspect wine\|dxmt <id>` | M3.3 | 已完成 |
| `photon engine rm wine\|dxmt <id> [--force]` | M3.3 | 已完成 |
| `photon cache clean [--downloads] [--dxmt] [--logs] [--overlays] [--all]` | M3.3 | 已完成 |
| `photon init <recipe.toml> [--skip-deps]` | M2.2 / M3.4 | 已完成 |
| `photon run <recipe.toml> [--hud\|--no-hud] [--debug] [--dry-run] [--timeout] [--override-exe] [-- <args>...]` | M2.3 / M3.2 | 已完成 |
| `photon prefix rm <game_id>` | M2.2 | 已完成 |
| `photon prefix reset <game_id>` | M2.2 | 已完成（保留 `snapshots/` 并清空 `installed_deps`/托管覆写） |
| `photon prefix snapshot create\|list\|restore\|rm` | M3.1 | 已完成 |
| `photon prefix deps install\|list` | M3.4 | 已完成 |

---

## 3. 自动化测试与审查结果

- **单元测试**（沙箱内 `cargo test --offline --lib`）：**73 passed; 0 failed**
- **二进制与 Loopback HTTP 集成测试**（`cargo test --offline --test cli_integration`）：**4 passed; 0 failed**
  - 覆盖完整 CLI 生命周期、多核 `206 Partial Content` 分片并行下载、断流字节级续传、`302` 重定向、SHA256 失配清理、无 `Range` `200 OK` 回退、缓存命中 0 请求、`--no-proxy`、Mock `winetricks` 依赖安装幂等与失败回滚。
- **Clippy**（`cargo clippy --offline --all-targets -- -D warnings`）：**0 warnings, 0 errors**
- **`unsafe` 审计**（`grep -rn "unsafe " src/ tests/`）：**0 处 `unsafe` 代码**
- **独立审查**：二轮独立审查通过，全部 `HIGH` / `MEDIUM` / `LOW` 问题已修复并补充单测。

---

## 4. 8/8 实机 Wine/DXMT E2E 验收表

> 在宿主环境执行（规避 macOS 沙箱对 `wineserver` Mach port 的拦截），临时 `PHOTON_HOME` 验证完成后已彻底清理且零残留进程。

| 场景 | 验证内容 | 关键客观证据 | 结果 |
| :--- | :--- | :--- | :--- |
| S1 | 引擎注册、目录检查与 `doctor` | `wine-staging-11.23`（`dxmt_metal_view=false`）、`sikarugir-10.0_8`（`msync=true`, `dxmt_metal_view=true`, `wow64=true`）、`v0.81`（64/32 位） | **PASS** |
| S2 | APFS CoW 快照创建、篡改、原子回滚与删除 | `save.dat` 精确恢复、`dosdevices/z:` 保持符号链接、快照可重复使用 | **PASS** |
| S3 | 按进程 `AppDefaults` 隔离（主进程 DXMT vs 子进程 builtin） | 子进程日志 `S3_DIS_WINEMETAL=0`（成功绕开 `WINEDLLOVERRIDES` 覆盖，走 `AppDefaults\*\DllOverrides`） | **PASS** |
| S4 | `--override-exe` 与 `process_overrides.args` 注入 | 成功替换目标可执行文件并抑制配方默认参数，去重追加进程参数 | **PASS** |
| S5 | 真实 `SIGINT` 信号中断与干净回收 | `S5_SIGINT_RC=130`，无管道死锁，无残留 `wineserver` | **PASS** |
| S6 | 64 位 Superposition DXMT + `libMTLHud` | `S6_RC=124`（预期超时退出码），`Apple M2 Pro` + `libMTLHud`，`wined3d` 零命中 | **PASS** |
| S7 | 32 位 WoW64 Heaven 4.0 DXMT + `libMTLHud` | `S7_RC=124`（预期超时退出码），`wow64.dll` + 32 位 DXMT 曲面细分运行，`wined3d` 零命中 | **PASS** |
| S8 | 引用保护卸载与缓存清理 | 卸载被引用引擎被拒 `S8_RM_RC=1`；`--force` 与 `cache clean` 正常回收 | **PASS** |

---

## 5. Phase 4 交接建议

1. **TUI / GUI 交互壳**：基于 `ratatui` 直接调用 `photon` 库 API（零异步运行时耦合）。
2. **D3DMetal（GPTK）外部只读挂载后端**：实现 `GraphicsBackend` 新分支，仅支持用户本地导入的 GPTK，不做闭源分发。
3. **社区 `recipes/` 仓库**：整理经过实机验证的常用游戏 `game.toml` v1 配方模板与导入命令。
4. **`winetricks` 版本固定**：默认锁定已验证的 release tag + SHA256（取代可变 `master` 分支 URL）。
