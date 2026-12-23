# macOS 游戏兼容层编排工具：需求清单与技术方案

## 1. 项目定位与差异化优势

* **核心定位**：极简、声明式、可版本控制的 macOS 版 **Protonfixes + 容器化运行时编排器**（CLI/TUI）。
* **技术边界**：不从零手写 DirectX → Metal 转译器，也不一开始就重度魔改 Wine 内核；聚焦于**运行时编排、Prefix 生命周期管理、配置规范化与进程级调优**。
* **差异化优势**：
  * 相比 **CrossOver**：开源透明、无闭源数据库黑盒、配置可自由分享与 Git 版本控制。
  * 相比 **Whisky**：无笨重 GUI 负担、摆脱单 Bottle 依赖污染、支持多版本引擎锁定与原生可观测性调试。
  * 相比 **Kegworks**：不把引擎死死打包进单个 `.app`，通过共享引擎池 + APFS 写时复制大幅节省磁盘空间并支持快速切换。

---

## 2. 功能清单与对应技术方案

### 模块 A：多版本引擎池（Engine Pool）
*目标：像 `rustup` / `nvm` 一样管理不同版本的 Wine 与图形后端，互不干扰。*

| 要完成的事情 | 技术方案 |
| :--- | :--- |
| 下载与缓存多个预编译 Wine (WoW64) 版本 | 从社区活跃源（如 Gcenx / CrossOver 开源构建）拉取预编译包，解压至 `~/.local/share/photon/engines/wine/<version>/`（遵循 `XDG_DATA_HOME` / `PHOTON_HOME`），使用 SHA256 校验。 |
| 管理开源图形转译层（DXMT / DXVK） | 按版本独立存放于 `.../engines/dxmt/<version>/` 和 `.../engines/dxvk/<version>/`，区分 `x86_64`（`system32`）与 `x86`（`syswow64`）DLL 目录。 |
| 支持可选挂载闭源 D3DMetal (GPTK) | **合规规避**：不打包分发苹果闭源二进制文件；提供 `engine import d3dmetal <path>` 命令，在运行时通过软链接/环境变量挂载用户本地已安装的 GPTK。 |
| 按游戏锁定引擎版本 | 在游戏配置文件中显式指定 `wine_version` 与 `backend_version`，防止上游更新引入回归 Bug。 |

### 模块 B：Prefix 生命周期管理（APFS CoW）
*目标：实现每个游戏独立隔离、毫秒级创建、几乎零额外磁盘占用。*

| 要完成的事情 | 技术方案 |
| :--- | :--- |
| 维护纯净的基础镜像（`base_prefix`） | 使用选定 Wine 执行 `wineboot -u` 初始化一个仅含基础系统目录与注册表的干净 Prefix，设为只读基准目录。 |
| 秒级克隆独立游戏 Prefix | 调用 macOS 原生 **APFS 写时复制**：执行 `cp -c -r base_prefix games/<game_id>/pfx`，毫秒级完成且不重复占用物理块。 |
| 快照与回滚 | 在安装新依赖或测试新 DLL 前，使用 `cp -c -r` 生成临时快照目录；验证失败时一键删除当前 `pfx` 并克隆快照恢复。 |
| 彻底清理与删除 | 提供 `rm <game_id>` 命令，直接移除对应的独立 Prefix 目录（不影响其他游戏和引擎池）。 |

### 模块 C：声明式配置规范（Recipe / Profile）
*目标：把“社区攻略参数”变成可执行、可 Git 管理、可提 PR 共享的纯文本配置。*

| 要完成的事情 | 技术方案 |
| :--- | :--- |
| 定义统一的游戏配置 Schema | 采用 **TOML** 格式（如 `game.toml`），包含：基础信息、引擎版本锁定、图形后端选择、同步原语（MSync/ESync/None）、环境变量、DLL 覆写、预装依赖与启动参数。 |
| 自动化依赖安装（Runtime Deps） | 解析配置中的 `deps = ["vcrun2022", "d3dcompiler_47"]`，在首次创建 Prefix 时静默调用 `winetricks`（或内置下载器）补全缺失的 Windows 运行库。 |
| 兼容配置回退机制 | 支持“配置层 → 单 DLL 替换 → 切换引擎版本”三层降级策略；遇到上游硬 Bug 时再临时引入 GitHub Actions 自动构建的单点 `.patch` Wine 包。 |

### 模块 D：图形后端注入与进程级分流
*目标：解决“启动器（Steam/Electron）与游戏本体对图形后端需求冲突”的常见痛点。*

| 要完成的事情 | 技术方案 |
| :--- | :--- |
| 动态注入 DXMT / DXVK / D3DMetal DLL | 启动前根据 Recipe 配置，将对应后端的 DLL 通过软链接（或 APFS 克隆复制）写入目标 Prefix 的 `system32` / `syswow64`，并设置 `WINEDLLOVERRIDES="d3d11,d3d10core,dxgi=n,b"`。 |
| 启动器 GPU 硬件加速禁用 | 针对 `steamwebhelper.exe` 或 Electron/Chromium 启动器，自动在启动参数中追加 `-no-cef-sandbox -cef-disable-gpu` 或 `--disable-gpu`，避免窗口黑屏。 |
| 注册表 `AppDefaults` 进程级隔离 | 解析配置中的 `[graphics.overrides]`，在启动前自动修改目标 Prefix 的 `user.reg`，针对特定 `.exe` 文件名写入独立的 `DllOverrides`；若需不同物理 DLL（如 DXVK vs DXMT），将次要后端的 DLL 放置于对应 `.exe` 的同级目录。 |
| Steam 启动项无缝接管 | 支持以包装器模式运行：`your-tool run --profile <id> -- %command%`，使环境变量仅作用于游戏子进程树。 |

### 模块 E：可观测性与调试体验（CLI / TUI）
*目标：摒弃黑盒，让崩溃、黑屏、无声音问题一眼可查。*

| 要完成的事情 | 技术方案 |
| :--- | :--- |
| 性能与后端验证浮窗 | 提供 `--hud` 开关，自动注入 `MTL_HUD_ENABLED=1` 启用苹果原生 Metal Performance HUD。 |
| 智能日志过滤 | 提供 `--debug dll|err|audio` 等快捷参数，映射为对应的 `WINEDEBUG` 环境变量（如 `+loaddll`），并将日志分流输出或高亮关键加载路径。 |
| 残留进程自动回收 | 在游戏主进程退出或异常中断时，自动调用 `wineserver -k` 或按 `WINEPREFIX` 维度清理僵尸后台进程，防止占满 CPU。 |
| 极简交互入口 | CLI 采用 Rust（推荐 `clap`）或 Go（`cobra`）实现，后续可选叠加轻量 TUI（`ratatui` / `bubbletea`）展示游戏列表、引擎版本与一键启动/快照管理。 |

---

## 3. 推荐的本地目录结构

默认遵循 **XDG Base Directory** 规范，将轻量配置、大体积状态数据与可重建缓存分离：

```text
~/.config/photon/               # XDG_CONFIG_HOME（轻量纯文本，便于 Git 版本控制）
├── config.toml                 # 全局配置
└── recipes/
    └── <game_id>.toml          # 声明式游戏配置文件

~/.local/share/photon/          # XDG_DATA_HOME（大体积状态数据，同卷保障 APFS CoW）
├── engines/
│   ├── wine/
│   │   ├── wine-staging-11.23/
│   │   └── wine-cx-24.x/
│   ├── dxmt/
│   │   └── v0.81/
│   └── dxvk/
│       └── macos-v2.x/
├── base_prefixes/
│   └── default-wow64/          # 只读纯净基准镜像
└── prefixes/
    └── <game_id>/
        ├── pfx/                # 由 APFS cp -c -r 克隆出的独立虚拟 C 盘
        └── snapshots/          # 临时回滚快照

~/.cache/photon/                # XDG_CACHE_HOME（可安全清理重建）
├── downloads/                  # 引擎与运行库安装包缓存
├── dxmt-cache/                 # Metal Shader 编译缓存（DXMT_METAL_SHADER_CACHE_PATH）
└── logs/                       # 运行与调试日志
```

### 便携模式 / 外置 SSD 覆盖（`PHOTON_HOME`）
当设置环境变量 `PHOTON_HOME`（例如 `~/.photon`、`/Volumes/SSD/photon` 或开发调试时的 `./.phase1`）时，配置、数据与缓存统一收敛至该目录下，避免污染全局目录：

```text
$PHOTON_HOME/
├── config/                     # 对应 XDG_CONFIG_HOME
├── data/                       # 对应 XDG_DATA_HOME
└── cache/                      # 对应 XDG_CACHE_HOME
```

### macOS Time Machine 排除策略
在创建 `engines/`、`prefixes/` 以及缓存目录时，自动写入扩展属性：

```bash
xattr -w com.apple.metadata:com_apple_backup_excludeItem \
  '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><true/></plist>' \
  <dir>
```

（或调用 `tmutil addexclusion <dir>`）以避免 Time Machine 反复备份几十 GB 的 Wine 引擎、Prefix 与 Shader 缓存。

---

## 4. 最小 `game.toml` 配置示例

```toml
[game]
id = "example-dx11-game"
name = "Example Game"
executable = "/path/to/game/Game.exe"
args = []

[engine]
wine = "wine-wow64-10.x"
sync = "msync"                  # 可选: "msync" | "esync" | "none"

[graphics]
default = "dxmt"
version = "v0.6x"
hud = true                      # 映射为 MTL_HUD_ENABLED=1

[graphics.overrides]
"steamwebhelper.exe" = "disable_gpu"
"Launcher.exe" = "builtin"

[prefix]
deps = ["vcrun2022", "d3dcompiler_47"]

[env]
WINEDLLOVERRIDES = "d3d11,d3d10core,dxgi=n,b"
```

---

## 5. 分阶段落地路线（Roadmap）

### Phase 1：命令行硬编码验证（不写业务代码）
* [ ] 准备预编译的 Wine (WoW64) + DXMT 包。
* [ ] 手动创建固定 Prefix（`wineboot -u`）并放入 DXMT DLL。
* [ ] 使用 Shell 命令设定 `WINEPREFIX`、`WINEDLLOVERRIDES`、`MTL_HUD_ENABLED=1`、`WINEMSYNC=1`，成功启动第一款 DX11 游戏并看到 Metal HUD。

### Phase 2：MVP CLI 编排器（跑通闭环）
* [ ] 用 Rust 或 Go 搭建基础 CLI 框架，实现 `run <recipe.toml>`。
* [ ] 实现 `base_prefix` 初始化与基于 `cp -c -r` 的 APFS 秒级克隆。
* [ ] 实现配置解析：自动注入 DXMT DLL、设置环境变量、拼接启动参数并拉起游戏。
* [ ] 加入退出时自动清理 `wineserver` 的逻辑。

### Phase 3：进阶特性与可观测性
* [ ] 支持多版本引擎池管理（下载、校验、切换）。
* [ ] 实现 `user.reg` 的 `AppDefaults` 自动写入，解决启动器与游戏本体的图形后端冲突。
* [ ] 集成 `winetricks` 静默依赖安装与 `--hud` / `--debug` 快捷调试开关。
* [ ] 增加 Prefix 快照创建与回滚命令。

### Phase 4：TUI 交互与社区 Recipe 库
* [ ] 添加轻量 TUI 界面（列表选择、引擎切换、状态查看）。
* [ ] 完善 D3DMetal (GPTK) 运行时外部挂载支持。
* [ ] 抽离并开源 `recipes/` 仓库，支持社区通过 PR 贡献常见游戏的最佳配置档案。