# Phase 3 设计文档：快照回滚、进程级隔离、引擎安装与自动依赖

## 1. 目标与总体原则

在 Phase 2 Rust CLI 编排器闭环（`paths` / `doctor` / `engine` / `init` / `run` / `prefix`）基础上，Phase 3 围绕日常高频运维与复杂启动器（Steam / Battle.net / Ubisoft 等）场景补齐四大能力：

- **M3.1**：Prefix APFS CoW 快照与原子回滚
- **M3.2**：进程级 `AppDefaults` 隔离、按进程启动参数注入与 `SIGINT`/`SIGTERM` 优雅回收
- **M3.3**：多版本引擎下载、SHA256 校验、卸载与缓存清理（纯 Rust `ureq` + `sha2`）
- **M3.4**：自动化依赖安装（`winetricks`）与 `[prefix].deps` 幂等管理

### 核心工程约束
- **最小依赖 & 零 `unsafe`**：不引入 `tokio` 或 `reqwest`；信号处理仅在 M3.2 按需引入轻量的 `ctrlc` crate，避免手写 `unsafe` 信号处理器。
- **APFS CoW 与符号链接安全**：所有克隆操作统一走 `/bin/cp -c -P -R`（严禁 `-r`）；所有权限修正与删除均通过 `symlink_metadata` 跳过符号链接。
- **原子性与回滚保障**：关键目录替换（快照恢复、组合运行时、基准镜像）统一采用 `unique_staging_path` + backup-swap 模式，任何中途失败均保留原状态。

---

## 2. M3.1：Prefix 快照与回滚（`src/prefix/snapshot.rs`）

### 目录布局
```text
$DATA_DIR/prefixes/<game_id>/
├── prefix.toml                 # 当前 Prefix 元数据（与 game.toml 一致性校验）
├── pfx/                        # 游戏运行期可写 Prefix
└── snapshots/                  # 写入 Time Machine 排除 xattr
    └── <snap_id>/
        ├── snapshot.toml       # 快照元数据（id, game_id, created_at_unix, note, prefix）
        └── pfx/                # APFS CoW 克隆快照（零额外物理块占用，可重复恢复）
```

### 核心行为
- `photon prefix snapshot create <game_id> [--name <snap_id>] [--note <text>]`
  - 校验 `game_id` 与可选 `snap_id`（`validate_id`）；未指定 `--name` 时自动生成 `snap-<unix_secs>`（冲突时回退 `snap-<unix_ms>`）。
  - 暂存至 `unique_staging_path`，通过 `cow_clone_dir` 克隆 `pfx/` 并写入 `snapshot.toml`，原子 rename 就位。
- `photon prefix snapshot list <game_id>`
  - 读取全部 `snapshot.toml` 并按 `(created_at_unix, id)` 排序输出。
- `photon prefix snapshot restore <game_id> <snap_id>`
  - 将 `snapshots/<snap_id>/pfx` CoW 克隆至暂存目录并恢复可写权限（`make_writable_no_follow`），以 backup-swap 方式原子替换 `prefixes/<game_id>/pfx/`。
  - 同步恢复 `prefix.toml`（先备份旧文件，写入失败则回滚 `pfx/` 与旧 `prefix.toml`）。
  - 恢复后快照本身保持完好，支持多次回滚。
- `photon prefix snapshot rm <game_id> <snap_id>`
  - 使用 `remove_dir_force` 删除指定快照目录。
- `photon prefix reset <game_id>` 仅重建 `pfx/`，**完整保留** `snapshots/` 目录。

---

## 3. M3.2：进程级 `AppDefaults` 隔离 + 启动参数注入 + 信号回收

### 注册表 `AppDefaults`
- 将 `game.toml` 中的 `[process_overrides.dll_overrides]` 幂等写入：
  `HKCU\Software\Wine\AppDefaults\<exe_name>\DllOverrides`
- 典型场景：主游戏走 DXMT（`d3d11=n,b`），而启动器子进程（如 `launcher.exe`）回退 `d3d11=b`。
- 通过 `reg add` + `wineserver -w` 写入，并在 `user.reg` 中以大小写不敏感节解析进行幂等验证。

### 按进程启动参数注入与 Steam 包装
- 将 `[process_overrides.args]` 匹配当前目标可执行文件名（如 `steamwebhelper.exe`），自动追加 `-no-cef-sandbox`、`-cef-disable-gpu` 等参数。
- 新增 `photon run <recipe.toml> --override-exe <exe>`，用于无缝包装 Steam `%command%` 或自定义子启动器。

### `SIGINT` / `SIGTERM` 优雅回收
- 引入轻量无 `unsafe` 的 `ctrlc` crate，通过 `AtomicBool` 标记在 `runner` 轮询循环中感知中断信号。
- 中断时按 `prefix_mode` 执行 `kill_wineserver`（`Exclusive`）或 `wineserver -w`（`Shared`），并在退出前安全 join 日志 tee 线程，避免残留僵尸 `wineserver`。

---

## 4. M3.3：多版本引擎下载、校验、卸载与缓存清理

### 下载器设计（零 `tokio` / `reqwest`）
- 基于 **`ureq`（纯 Rust 同步 HTTP/1.1 + HTTP/SOCKS5 代理）+ `sha2`** 实现多线程 **8 MiB 分片断点续传下载器**：
  - 原生 HTTP/1.1 彻底规避上游 HTTP/2 `PROTOCOL_ERROR`；
  - 使用 `std::thread::scope` 并行拉取 8 MiB 分片，零 `tokio` 异步运行时膨胀；
  - 流式 `Read` 接口天然支持 CLI/TUI 实时进度条反馈；
  - 可直接结合 `std::net::TcpListener` 编写 100% 确定性的离线单元测试。
- 全量校验 SHA256（支持内置已验证目录 + 自定义 URL/SHA256）。

### 内置已验证引擎目录
- `sikarugir-10.0_8`（`msync=true`, `esync=true`, `dxmt_metal_view=true`, `wow64=true`）
- `wine-staging-11.23`（`msync=false`, `esync=false`, `dxmt_metal_view=false`, `wow64=true`）
- `v0.81`（DXMT 64 位 + 32 位 WoW64）

### 新增 CLI 命令
- `photon engine install <id> [--url <url> --sha256 <hex>]`
- `photon engine inspect <id>`
- `photon engine rm <id>`（引用检查：存在关联 `prefix.toml` 时提示或拒绝）
- `photon cache clean [--downloads] [--overlays] [--logs] [--all]`

---

## 5. M3.4：自动化依赖安装（`winetricks`）与 `[prefix].deps`

### Schema 向后兼容扩展
- `game.toml` v1 的 `[prefix]` 可选增加 `deps = ["vcrun2019", "d3dcompiler_47"]`（默认空数组，完全兼容既有配方）。
- `prefix.toml` 新增 `installed_deps = []` 记录已成功安装的依赖，重复执行时自动幂等跳过。

### 零全局污染执行策略
- 按需下载独立 `winetricks` 脚本至 `$CACHE_DIR/tools/winetricks`（不依赖 Homebrew 全局安装）。
- 安装前自动调用 M3.1 `create_snapshot` 创建回滚快照（如 `pre-deps-<unix>`），任一依赖安装失败时提示一键回滚。
- 新增 `photon prefix deps install <recipe.toml>`（或按游戏 ID 执行），全程沿用 `isolated_wine_env` 与 `WINEDEBUG` 日志落盘。
