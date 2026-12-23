# Phase 1 验证状态记录

## 当前阶段进度

- Phase 1a 环境搭建与冒烟测试：**已通过验收**
- Phase 1a 实机 64 位 D3D11 → DXMT → Metal + Metal HUD 验证：**已通过验收**（`WS12WineSikarugir10.0_8` + DXMT `v0.81` + `WINEMSYNC=1` + `libMTLHud`）
- Phase 1b 32 位 WoW64 验证：**已通过验收**（`Heaven.exe` 32 位 PE32 + WoW64 + DXMT `v0.81` + `WINEMSYNC=1` + `libMTLHud` 实机 3D 曲面细分场景连续运行 90s 无崩溃）

## 验证环境信息

| 项目 | 配置 |
|---|---|
| 芯片 | Apple M2 Pro (`arm64`) |
| 内存 | 32 GB RAM |
| 系统 | macOS 26.7.1 (`25G241`) |
| 文件系统 | APFS |
| 转译层 | Rosetta 2 已就绪 |
| 隔离根目录 | `.phase1/`（已加入 `.gitignore`） |

## 已验证组件清单

| 组件 | Tag | 下载 URL | SHA256 校验和 | 本地解压路径 |
|---|---|---|---|---|
| **Wine** (`wine-staging-11.23-macos-x64`) | `11.23` | `https://github.com/Gcenx/macOS_Wine_builds/releases/download/11.23/wine-staging-11.23-macos-x64.tar.xz` | `a0ed1eb91bdb90e255c62c4ad60521ac4b7b88bbb8759775c61d8921ef5eed63` | `.phase1/engines/wine/Wine Staging.app/Contents/Resources/wine` |
| **DXMT** (`dxmt-v0.81`) | `v0.81` | `https://github.com/3Shain/dxmt/releases/download/v0.81/dxmt-v0.81.tar.gz` | `476e59eccd974c3dc74510ea8a9d8d923684414ff1a67c3c76d919cc05eccbe3` | `.phase1/engines/dxmt/v0.81` |

- 两个组件解压后均已执行 `xattr -dr com.apple.quarantine` 移除隔离属性。
- 校验和均与 GitHub Release 官方 digest 完全一致。

## 64 位 DXMT 实测文件放置映射

### Unix 端后端模块
- `dxmt/v0.81/x86_64-unix/winemetal.so`（31 MB，`Mach-O 64-bit dynamically linked shared library x86_64`）
  → `$WINE_ROOT/lib/wine/x86_64-unix/winemetal.so`（原 Wine 无同名内建模块）

### Windows PE32+ x86-64 DLL
同时复制到 `$WINE_ROOT/lib/wine/x86_64-windows/` 与 `$WINEPREFIX/drive_c/windows/system32/`：

| 文件名 | 大小 | 类型 | 目标目录 |
|---|---|---|---|
| `d3d10core.dll` | 1.5 MB | PE32+ x86-64 | `$WINE_ROOT/lib/wine/x86_64-windows/` & `$WINEPREFIX/drive_c/windows/system32/` |
| `d3d11.dll` | 5.3 MB | PE32+ x86-64 | `$WINE_ROOT/lib/wine/x86_64-windows/` & `$WINEPREFIX/drive_c/windows/system32/` |
| `dxgi.dll` | 1.8 MB | PE32+ x86-64 | `$WINE_ROOT/lib/wine/x86_64-windows/` & `$WINEPREFIX/drive_c/windows/system32/` |
| `nvapi64.dll` | 1.9 MB | PE32+ x86-64 | `$WINE_ROOT/lib/wine/x86_64-windows/` & `$WINEPREFIX/drive_c/windows/system32/` |
| `nvngx.dll` | 1.5 MB | PE32+ x86-64 | `$WINE_ROOT/lib/wine/x86_64-windows/` & `$WINEPREFIX/drive_c/windows/system32/` |
| `winemetal.dll` | 73 KB | PE32+ x86-64 | `$WINE_ROOT/lib/wine/x86_64-windows/` & `$WINEPREFIX/drive_c/windows/system32/` |

### `.bak` 备份策略
- `install_dxmt_64.sh` 在首次覆盖目标文件前自动创建 `<file>.bak` 备份，保证替换可逆。
- Wine 原生 `d3d10core.dll.bak`（32 KB）、`d3d11.dll.bak`（408 KB）、`dxgi.dll.bak`（204 KB）已完整保留。

## 隔离脚本清单

| 脚本路径 | 用途 |
|---|---|
| `.phase1/scripts/env.sh` | 统一导出隔离环境变量（需用 `bash` source），包含路径定位、HUD 与 DLL 覆盖配置 |
| `.phase1/scripts/install_dxmt_64.sh` | 按需初始化 `pfx64`，备份原文件并安装 64 位 DXMT `.so` / `.dll` |
| `.phase1/scripts/smoke_phase1a.sh` | 执行 6 项自动化冒烟测试，输出日志至 `.phase1/logs/smoke_phase1a.log` 与 `smoke_loaddll.log` |
| `.phase1/scripts/run_64.sh` | 通用 64 位启动器：开启 `MTL_HUD_ENABLED=1`、记录 `WINEDEBUG=+loaddll` 到 `.phase1/logs/run_64.log` 并负责退出等待 |

### 关键隔离环境变量
- `WINEPREFIX="$PHASE1_ROOT/prefixes/pfx64"`
- `TMPDIR="$PHASE1_ROOT/tmp"`
- `XDG_CACHE_HOME="$PHASE1_ROOT/tmp/cache"`
- `XDG_DATA_HOME="$PHASE1_ROOT/tmp/data"`
- `XDG_CONFIG_HOME="$PHASE1_ROOT/tmp/config"`
- `DXMT_METAL_SHADER_CACHE_PATH="$PHASE1_ROOT/tmp/dxmt-cache"`
- `MTL_HUD_ENABLED=1`
- `WINEDLLOVERRIDES="winemenubuilder.exe=d;d3d11,d3d10core,dxgi,winemetal=n,b"`
- `WINEMSYNC` 未设置（当前 Wine 构建不支持）

## 冒烟测试 6 项验收结果

| # | 检查项 | 结果 | 关键信息 |
|---|---|---|---|
| 1 | 隔离性检查（`WINEPREFIX` / `TMPDIR` / `XDG_*`） | **PASS** | 全部路径均位于 `.phase1/` 下 |
| 2 | Rosetta 2 + Wine 启动 | **PASS** | `wine-11.23 (Staging)`（注：macOS 沙箱会拦截 `server_mach_port`，需在非沙箱环境运行 `wineserver`） |
| 3 | Prefix + 二进制格式验证 | **PASS** | `d3d11.dll`、`dxgi.dll`、`winemetal.dll`、`d3d10core.dll` 为 `PE32+ x86-64`；`winemetal.so` 为 `Mach-O 64-bit x86_64` |
| 4 | 基础 Wine 执行 | **PASS** | `cmd /c echo WINE_PHASE1A_OK` 输出匹配 |
| 5 | DLL / DXMT 加载探测 | **PASS** | `regsvr32.exe /s d3d11.dll` 成功加载并卸载 `winemetal.dll`、`DXGI.DLL`、`d3d11.dll`，无 `dlopen` / 符号缺失 / `err:module` 错误 |
| 6 | 干净退出 | **PASS** | 无残留 `wineserver` 进程 |

### 关键 `+loaddll` 日志摘要（`.phase1/logs/smoke_loaddll.log`）
```text
020c:trace:loaddll:build_module Loaded L"C:\\windows\\system32\\winemetal.dll" at 00006F914EA80000: builtin
020c:trace:loaddll:build_module Loaded L"C:\\windows\\system32\\DXGI.DLL" at 00006F914EA90000: builtin
020c:trace:loaddll:build_module Loaded L"C:\\windows\\system32\\d3d11.dll" at 00006F914EBF0000: builtin
020c:trace:loaddll:free_modref Unloaded module L"C:\\windows\\system32\\d3d11.dll" : builtin
020c:trace:loaddll:free_modref Unloaded module L"C:\\windows\\system32\\DXGI.DLL" : builtin
020c:trace:loaddll:free_modref Unloaded module L"C:\\windows\\system32\\winemetal.dll" : builtin
```

## 本阶段踩坑与架构收获（对 Phase 2 开发的直接输入）

1. 上游 `wine-staging-11.23-macos-x64` 不含 `msync` / `WINEMSYNC` 符号（Phase 2 引擎池元数据需显式标记 `supports_msync`）。
2. DXMT 除了替换 `d3d11.dll` / `d3d10core.dll` / `dxgi.dll` 外，还包含 `winemetal.dll`、`winemetal.so`、`nvapi64.dll`、`nvngx.dll`，且需要配置 `DXMT_METAL_SHADER_CACHE_PATH` 避免回退到全局缓存。
3. 无头冒烟探测不能用 `rundll32.exe` 调用非 `rundll32` 签名的导出函数，否则触发 Wine 崩溃弹窗阻塞 `wineserver -w`；改用 `regsvr32.exe /s d3d11.dll` 可无弹窗完成加载/卸载验证。
4. `grep` 解析 Wine 日志需加 `-a`（日志可能含 NUL 字节）。

## 无交互自动化规范（适用于 Phase 1b / Phase 2）

1. **禁用崩溃弹窗**：prefix 初始化与无头测试必须幂等写入 `ShowCrashDialog=0`（`HKCU\Software\Wine\WineDbg`）。
2. **禁用 Mono / Gecko 安装器弹窗**：`wineboot` 与冒烟阶段在 `WINEDLLOVERRIDES` 中禁用 `mscoree,mshtml,winemenubuilder.exe`，避免阻塞等待交互式下载/安装。
3. **超时保护**：所有自动化 Wine 调用与 `wineserver -w` 必须带超时保护（纯 bash `run_with_timeout`，超时自动执行 `wineserver -k` 并快速失败）。
4. **静默安装测试程序**：安装测试程序（如 Superposition / Heaven）优先采用静默参数（如 `/S` / `/VERYSILENT`）或解包方式，避免人工点击安装向导。

## Phase 1a 实机 64 位验证记录（Unigine Superposition 1.1）

### 1. 安装与解包
- **安装包**：`.phase1/downloads/Unigine_Superposition-1.1.exe`（`1.2G`，Inno Setup 5.5.7）
- **SHA256**：`de5dbf4f7ad284b709c5db318dbedc1b025a41e50326595a444ee9cbd4a17182`
- **32 位静默安装失败（重要发现）**：在 `wine-staging-11.23` WoW64 下，无论 `/DIR=Z:\...` 还是 `/DIR=C:\superposition`，32 位 Inno Setup 5.5.7 都在开始解包前触发崩溃：
  ```text
  0144:err:virtual:virtual_setup_exception stack overflow 384 bytes addr 0x0 stack 0x170e80 (0x170000-0x171000-0x270000)
  ```
- **无痛解包方案（已验证）**：使用便携版 64 位 `innoextract.exe`（`UserUnknownFactor/innoextract_win` tag `670`，`PE32+ x86-64`，SHA256 `79b69b9b1fcd98f42ccd4b245efdf6a03bcfb674ba6af482f5a46891c9ed4d14`）在 Wine 下解包，耗时 64s、`exit=0`，完整提取至 `.phase1/apps/superposition/app/`。
- **二进制架构校验**：`Superposition.exe`、`bin/superposition.exe`、`bin/superposition_cli.exe`、`bin/launcher.exe` 均为 `PE32+ x86-64`。

### 2. 64 位 D3D11 -> DXMT -> Metal 实机探测结果
- **启动脚本**：`.phase1/scripts/run_superposition_64.sh`
- **实测命令**：
  ```bash
  superposition.exe -data_path ../data/ -video_app direct3d11 -video_fullscreen 0 -video_width 1280 -video_height 720 -sound_app null -log_file 'Z:\<repo>\.phase1\logs\superposition_engine.log'
  ```
- **关键结果（`.phase1/logs/superposition_d3d11.log`）**：
  - `winemetal.dll`、`dxgi.dll`、`d3d11.dll` 全部成功加载，DXMT 成功初始化并上报特性等级：
    ```text
    info:  Maximum supported feature level: D3D_FEATURE_LEVEL_11_1
    info:  Using feature level D3D_FEATURE_LEVEL_11_0
    ```
  - 随后在创建窗口 Metal Swapchain View 时失败退出（耗时 20s，零弹窗）：
    ```text
    err:   Failed to create metal view, it seems like your Wine has no exported symbols needed by DXMT.
    ```
  - **符号比对根因**：DXMT `v0.81` 的 `winemetal.so` 动态查找 `winemac.so` 中的 4 个符号：
    - `macdrv_functions`
    - `macdrv_view_create_metal_view`
    - `macdrv_view_get_metal_layer`
    - `macdrv_view_release_metal_view`
    上游原生 `Gcenx/macOS_Wine_builds` `wine-staging-11.23-macos-x64` 的 `winemac.so` **不包含**上述符号，因此无法渲染 DXMT Metal 画面；`.phase1/tmp/dxmt-cache/` 亦未生成 Shader 缓存。
- **对 Phase 2 的直接输入**：
  - `engine.toml` 与 `photon engine register wine` 必须新增能力字段 **`supports_dxmt_metal_view: bool`**（扫描 `winemac.so` 是否含上述 4 个 `macdrv_*` 符号），在选用 `backend = "dxmt"` 时提前校验阻断，而不是运行时才报黑盒错误。
  - 下一步需在 `.phase1/engines/` 中引入带 CrossOver/DXMT Metal View 补丁的 Wine 引擎（如 `Sikarugir-App/Engines` 或 `Gcenx/wine-crossover`）重新验证实机 3D 渲染与 Metal HUD。

### 3. `WS12WineSikarugir11.0_2` 实测结果（符号与 MSync 全部达标，命中已知 `wineboot 1` 兼容问题）
- **归档**：`.phase1/downloads/WS12WineSikarugir11.0_2.tar.xz`（`167,321,064` bytes，SHA256 `647492514ed09f5e925f4a1c735ea2349586a3302ccf22ccda6ee86ff9f7d486`）
- **APFS CoW Overlay**：已克隆至 `.phase1/engines/runtimes/WS12WineSikarugir11.0_2__dxmt-v0.81/` 并叠入 `dxmt/v0.81`（源引擎保持只读未改）。
- **符号与能力校验**：
  | 能力 / 符号 | 状态 | 说明 |
  |---|---|---|
  | `macdrv_functions` | **PRESENT** | `D _macdrv_functions` |
  | `macdrv_view_create_metal_view` | **PRESENT** | `winemac.so` 已导出/实现 |
  | `macdrv_view_get_metal_layer` | **PRESENT** | `winemac.so` 已导出/实现 |
  | `macdrv_view_release_metal_view` | **PRESENT** | `winemac.so` 已导出/实现 |
  | `WINEMSYNC` / `msync` | **PRESENT** | `msync: bootstrapped mach port on wine-6cde4d-msync.` / `msync: up and running.` |
- **依赖补齐**：`wswine.bundle` 为 `wineskinlauncher` 打包模式，本身不含 `lib/libinotify.0.dylib` 且 `wineserver` 无 `LC_RPATH`；在 CoW Overlay 内补入 `libinotify.0.dylib`（取自本地 `Wine Staging.app`）并执行 `install_name_tool -add_rpath @executable_path/../lib` + ad-hoc `codesign` 后，`wineserver --version` 输出 `Wine 11.0` 且 `msync` 正常启动。
- **阻塞点（macOS 26.7.1 实测）**：无论 `WINEMSYNC=1` 还是 `0`、无论空 prefix 还是 `cp -c -P -R` 克隆 `pfx64`、无论 `LC_ALL=C`，`wineboot.exe` 均在 `load_apiset_dll` 后立即以退出码 `1` 结束：
  ```text
  002c:trace:module:load_apiset_dll loaded L"\\??\\C:\\windows\\system32\\apisetschema.dll" apiset at 0x121000
  002c: *killed* exit_code=1
  0024:err:environ:run_wineboot failed to start wineboot 1
  ```
  此为 `WS12WineSikarugir11.0.x` 在新版 macOS 上的已知回归问题（社区反馈回退至 `WS12WineSikarugir10.0_x` 或其他已验证引擎可解决）。
- **额外收获（APFS CoW 克隆避坑）**：macOS 下 `cp -c -r` 会跟随 `dosdevices/z: -> /` 符号链接，导致递归复制整个根目录！**Phase 2 Prefix 克隆必须使用 `cp -c -P -R`（不解引用符号链接）或 Rust 递归克隆并显式保留 symlink。**

### 4. `WS12WineSikarugir10.0_8` + DXMT `v0.81` 实机验收（**PASS**）
- **归档**：`.phase1/downloads/WS12WineSikarugir10.0_8.tar.xz`（SHA256 `2a6bcf2a3bf13cddf825599b6bc1e3659cbf71e1282c6d77141a92f6ac8d4c68`）
- **APFS CoW Overlay**：`.phase1/engines/runtimes/WS12WineSikarugir10.0_8__dxmt-v0.81/`（使用 `cp -c -P -R` 构建，叠入 `dxmt/v0.81` 与 `libinotify.0.dylib` + `LC_RPATH` + ad-hoc `codesign`，源引擎保持只读未改）
- **隔离环境脚本**：`.phase1/scripts/env_cx10.sh`（指向 `pfx64_cx10`，启用 `WINEMSYNC=1`、`MTL_HUD_ENABLED=1`、`DXMT_METAL_SHADER_CACHE_PATH`）
- **符号与能力校验**：
  | 能力 / 符号 | 状态 | 说明 |
  |---|---|---|
  | `macdrv_functions` | **PASS** | `0000000000061010 D _macdrv_functions` |
  | `macdrv_view_create_metal_view` | **PASS** | 存在于 `winemac.so` |
  | `macdrv_view_get_metal_layer` | **PASS** | 存在于 `winemac.so` |
  | `macdrv_view_release_metal_view` | **PASS** | 存在于 `winemac.so` |
  | `WINEMSYNC` / `msync` | **PASS** | `msync: bootstrapped mach port on wine-6d12b0-msync.` / `msync: up and running.` |
- **90s 实机验证证据表**（`.phase1/logs/superposition_d3d11.log`）：
  | 检查项 | 结果 | 客观证据 |
  |---|---|---|
  | 64 位 Prefix 初始化 & 无交互控制 | **PASS** | `WINE_CX10_OK`、`"ShowCrashDialog"=dword:00000000`、零弹窗 |
  | DXMT D3D11/DXGI/winemetal 加载（无 WineD3D 回退） | **PASS** | `winemetal.dll`、`dxgi.dll`、`d3d11.dll`、`d3dcompiler_47.dll` 全部加载；`grep wined3d` 零命中；零 `Failed to create metal view` 错误 |
  | Direct3D 11 → Metal GPU 识别 | **PASS** | `D3D_FEATURE_LEVEL_11_1`（使用 `11_0`）、`GPU: Apple M2 Pro 31.0.14051.5006 x1`、`Renderer: Apple 12779MB`、`Direct3D11 desc: Apple M2 Pro` |
  | Apple Metal Performance HUD (`libMTLHud`) | **PASS** | `[libMTLHud] Metric com.apple.hud-stat.fps already exist`、`frame-interval`、`present-delay`、`logical-fps` 均成功挂载 |
  | 稳定性与回收 | **PASS** | 稳定运行满 90s（`RUN_TIMEOUT=90`），无崩溃，退出自动 `wineserver -k` |
- **备注（最终参数调优）**：
  - 追加 `-api directx -quality low -textures low -fullscreen 0 -resolution 1280x720 -sound 0 -mode default` 后，`Benchmark failed (incorrect settings)` 已消除，程序稳定运行满 120s，`Apple M2 Pro`（`Direct3D11` / `D3D_FEATURE_LEVEL_11_1`）与 `[libMTLHud]` 正常挂载（`.phase1/logs/superposition_3d_low.log`）。
  - `MTL_HUD_ENABLED=1` 的 FPS 浮窗由 `libMTLHud` 直接在 Metal 画面上绘制，不会写入 stdout；完整 Benchmark 成绩需跑完约 3 分钟场景（或由用户在屏幕上点击确认/观看实时 3D + Metal HUD）。
  - 实机存在少量无害日志：`Wine cannot find the FreeType font library` 与 `Failed to load libvulkan.1.dylib` / `libgnutls`（因 Sikarugir `wswine.bundle` 不自带这些可选支撑库，不影响 D3D11 → DXMT → Metal 链路）。
- **人工可视化验证命令（随时运行）**：
  ```bash
  bash .phase1/scripts/run_superposition_64.sh
  ```

## Phase 1b 32 位 WoW64 验证记录（`pfx32_cx10` + DXMT `v0.81`）

### 隔离脚本与文件部署
- **环境脚本**：`.phase1/scripts/env_32.sh`（复用 APFS CoW Runtime Overlay `WS12WineSikarugir10.0_8__dxmt-v0.81`，不设 `WINEARCH=win32`，由 Wine 10 新 WoW64 模式在 64 位 Prefix `pfx32_cx10` 内通过 `syswow64` 运行 32 位 PE32 程序）。
- **安装脚本**：`.phase1/scripts/install_dxmt_32.sh`：
  - 将 `dxmt/v0.81/i386-windows/{d3d10core,d3d11,dxgi,winemetal}.dll` 部署至 `$WINE_ROOT/lib/wine/i386-windows/` 与 `$WINEPREFIX/drive_c/windows/syswow64/`（首次覆盖前保留 `.bak`）。
  - 同步确保 `dxmt/v0.81/x86_64-windows/*.dll` 位于 `$WINEPREFIX/drive_c/windows/system32/`，支持 64 位启动器 + 32 位游戏混合目录树。
  - 无交互初始化已写入 `mscoree,mshtml,winemenubuilder.exe=d` 与 `ShowCrashDialog=0`。

### 冒烟测试 6 项验收结果（`.phase1/scripts/smoke_phase1b.sh`）
| # | 检查项 | 结果 | 关键信息 |
|---|---|---|---|
| 1 | 隔离性检查（`WINEPREFIX` / `TMPDIR` / `XDG_*` / `DXMT_METAL_SHADER_CACHE_PATH`） | **PASS** | 全部路径位于 `.phase1/` 下 |
| 2 | Rosetta 2 + Wine + MSync | **PASS** | `wine-10.0 (Sikarugir)`（`WINEMSYNC=1`） |
| 3 | 32 位 PE32 + 64 位 Unixlib 二进制验证 | **PASS** | `syswow64/{d3d11,dxgi,winemetal,d3d10core}.dll` 均为 `PE32 Intel 80386`；`x86_64-unix/winemetal.so` 为 `Mach-O 64-bit x86_64` |
| 4 | 32 位 WoW64 基础执行 | **PASS** | `syswow64\cmd.exe /c echo WINE_PHASE1B_32_OK` 输出匹配 |
| 5 | 32 位 DXMT WoW64 加载探测 | **PASS** | `syswow64\regsvr32.exe /s d3d11.dll` 成功加载并卸载 `winemetal.dll`、`DXGI.DLL`、`d3d11.dll`，零 `dlopen` / 符号 / `err:module` 错误 |
| 6 | 干净退出 | **PASS** | 零弹窗，`wineserver -k` 干净回收 |

### 关键 WoW64 `+loaddll` 日志摘要（`.phase1/logs/smoke_phase1b_loaddll.log`）
```text
0024:trace:loaddll:build_module Loaded L"C:\\windows\\system32\\wow64.dll" at 00006FFFFF350000: builtin
0024:trace:loaddll:build_module Loaded L"C:\\windows\\syswow64\\winemetal.dll" at 7AEA0000: builtin
0024:trace:loaddll:build_module Loaded L"C:\\windows\\syswow64\\DXGI.DLL" at 7AEC0000: builtin
0024:trace:loaddll:build_module Loaded L"C:\\windows\\syswow64\\d3d11.dll" at 7B040000: builtin
0024:trace:loaddll:free_modref Unloaded module L"C:\\windows\\syswow64\\d3d11.dll" : builtin
0024:trace:loaddll:free_modref Unloaded module L"C:\\windows\\syswow64\\DXGI.DLL" : builtin
0024:trace:loaddll:free_modref Unloaded module L"C:\\windows\\syswow64\\winemetal.dll" : builtin
```

### 实机 32 位 WoW64 3D 验证（Unigine Heaven 4.0 — **PASS**）
- **安装包**：`.phase1/downloads/Unigine_Heaven-4.0.exe`（`248M`，SHA256 `497865a09af205a7d2e8812bfc2dd54870216cc1e95541b63cef89a4433b0e5f`）
- **解包方式**：使用便携版 64 位 `innoextract.exe` 在 10s 内无痛解包（`exit=0`）至 `.phase1/apps/heaven/app/`。
- **二进制架构**：`bin/Heaven.exe`、`bin/browser_x86.exe` 均为 `PE32 executable (GUI) Intel 80386`。
- **启动脚本**：`.phase1/scripts/run_heaven_32.sh`
- **实测参数**：`-data_path ../ -engine_config ../data/heaven_4.0.cfg -system_script heaven/unigine.cpp -sound_app null -video_app direct3d11 -video_mode -1 -video_width 1280 -video_height 720 -video_fullscreen 0 -extern_define RELEASE,LANGUAGE_EN,QUALITY_MEDIUM,TESSELLATION_NORMAL`
- **90s 实机验证证据表**（`.phase1/logs/heaven_d3d11.log` + `.phase1/apps/heaven/app/bin/log.html`）：
  | 检查项 | 结果 | 客观证据 |
  |---|---|---|
  | 32 位 PE32 在 Wine 10 新 WoW64 启动 | **PASS** | `Heaven.exe`（`PE32 Intel 80386`）加载 `wow64.dll`、`MSVCR100.dll`、`Unigine_x86.dll` |
  | DXMT 加载（无 WineD3D 回退） | **PASS** | 加载 `winemetal.dll`、`dxgi.dll`、`d3d11.dll`、`d3dcompiler_42.dll`；`wined3d` 与 `Failed to create metal view` **零命中** |
  | Direct3D 11 → Metal GPU 识别 | **PASS** | `D3D_FEATURE_LEVEL_11_1`（使用 `11_0`）、`GPU: Apple M2 Pro 31.0.14051.5006 x1`、`Direct3D11 desc: Apple M2 Pro` |
  | 3D 曲面细分管线实机编译执行 | **PASS** | 17 条 DXMT 日志 `warn: maxtessfactor(15) is too large for a mesh pipeline. Clamping to 8`（证明 Metal Mesh Pipeline 实际运行 Heaven 3D 曲面细分场景） |
  | Apple Metal Performance HUD (`libMTLHud`) | **PASS** | `[libMTLHud]` 挂载 `fps`、`frame-interval`、`present-delay`、`logical-fps` 及 `Command-F9/F12` 菜单项 |
  | 稳定性与回收 | **PASS** | 稳定运行满 90s（`RUN_TIMEOUT=90`），零弹窗、零崩溃，`wineserver -k` 干净回收 |
- **人工可视化验证命令（随时运行）**：
  ```bash
  bash .phase1/scripts/run_heaven_32.sh
  ```
