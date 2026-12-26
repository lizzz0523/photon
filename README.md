# Photon

> **面向 macOS（Apple Silicon + Rosetta 2）的声明式、Git 友好、零黑盒 Windows 游戏兼容编排器。**

用一份可读、可版本化的 `game.toml` 管理每个 Windows 游戏的 Wine 引擎、图形后端（`dxmt` / `d3dmetal` / `builtin`）、运行环境与 APFS 写时复制（CoW）容器快照——告别散落的 Bottles、黑盒脚本与全局环境污染。

---

## 核心特性

- **声明式配方（`game.toml` v1）**：每个游戏的路径、参数、引擎、图形后端、同步模式、环境变量、依赖与进程级 DLL 覆写全部显式记录，天然支持 Git 管理与分享。
- **APFS CoW 零拷贝加速**：只读引擎池、组合运行时 Overlay、基础 `base_prefix` 与游戏快照均基于 APFS Copy-on-Write 克隆，秒级创建、几乎零额外磁盘开销，并自动排除 macOS Time Machine 备份。
- **多图形后端支持**：
  - `dxmt`：Direct3D 10/11 → Metal（支持 64 位与 32 位 WoW64，可开启 Apple Metal Performance HUD）。
  - `d3dmetal`：合规挂载外部 Apple GPTK / D3DMetal 目录（**零二进制拷贝**，符号链接只读引用）。
  - `builtin`：Wine 原生 OpenGL-on-Metal / WineD3D 渲染管线。
- **零全局环境污染**：默认遵循 XDG 目录规范（`~/.config/photon`、`~/.local/share/photon`、`~/.cache/photon`），也可通过 `PHOTON_HOME` 将全部数据完全隔离在指定目录；不改动系统 `brew`、`python` 或全局 `winetricks`。
- **内置纯 Rust 下载器与固定版本依赖**：自带 HTTP/1.1 多分片断点续传与 SHA256 校验（支持 HTTP / SOCKS5 代理及 `--no-proxy`），并锁定 `winetricks` 版本 `20260125`（SHA256 校验）。
- **进程级隔离与安全实现**：支持 Wine `AppDefaults` 单进程 DLL 覆写与优雅的 `wineserver` 进程回收（超时 / 中断可控）；纯 Rust 编写，全程 **0 `unsafe`**、**0 `tokio`**、**0 生产路径 `unwrap()`**。
- **轻量交互式 TUI**：内置基于 `ratatui` 的终端界面（`photon tui`），一站式浏览配方、引擎、快照与环境体检。

---

## 环境要求

| 项目 | 要求 |
| :--- | :--- |
| **硬件** | Apple Silicon Mac（M1 / M2 / M3 / M4） |
| **系统与文件系统** | macOS（建议使用 **APFS** 分区以启用 CoW 克隆与快照） |
| **转译层** | Rosetta 2：`softwareupdate --install-rosetta --agree-to-license` |
| **构建工具** | Rust 工具链（Edition 2024，`cargo`） |

构建完成后可直接运行 `photon doctor` 一键检查主机环境（Rosetta 2、APFS CoW、已注册引擎、`winetricks` 与 `cabextract` 状态）。

---

## 5 分钟快速上手

### 1. 构建并检查环境

```bash
cargo build --release
./target/release/photon doctor
./target/release/photon paths
```

> **提示**：如需将 Photon 全部数据、缓存与配置完全隔离在指定目录，只需在命令前加上 `PHOTON_HOME=/path/to/photon-home`（或导出到当前 Shell）。

### 2. 安装引擎

查看内置引擎目录并下载安装（自动校验大小与 SHA256）：

```bash
photon engine available

# 推荐 Wine 引擎（支持 msync、esync、WoW64 及 DXMT Metal View）
photon engine install wine sikarugir-10.0_8

# 推荐 D3D10/11 后端（支持 64 位与 32 位 WoW64）
photon engine install dxmt v0.81
```

> 代理环境下可直接使用标准代理环境变量（支持 HTTP / SOCKS5），如需直连可追加 `--no-proxy`；如需加速大文件下载可调整 `--workers <1..16>`（默认 `4`）。

### 3. 准备游戏配方（二选一）

#### 方式 A：使用内置/社区配方仓库

完整配方清单与实机测试记录见 [recipes/README.md](recipes/README.md)：

```bash
# 从本地仓库（或远端 HTTPS 仓库）同步索引
photon recipe sync --source ./recipes

# 搜索配方
photon recipe search

# 1) 本地免安装 / 已解压目录游戏（指定游戏所在目录）
photon recipe apply celeste64 --game-dir /path/to/Celeste64

# 2) 容器内启动器与 Steam 游戏（无需 --game-dir）
photon recipe apply steam
photon init steam
# 安装 Steam、完成自更新并登录后退出，再创建可复用快照（完整步骤见 recipes/README.md）
photon prefix snapshot create steam --name logged-in

photon recipe apply moncage
photon init moncage --from-prefix steam:logged-in --skip-deps
photon run moncage
```

#### 方式 B：手写一份最小 `game.toml`

例如为 **Celeste 64**（64 位 `.NET 8` + OpenGL 4.1 on Metal + CoreAudio）创建 `~/.config/photon/recipes/celeste64.toml`（若设置了 `PHOTON_HOME`，则保存到 `$PHOTON_HOME/config/recipes/celeste64.toml`）：

```toml
schema_version = 1

[game]
id = "celeste64"
name = "Celeste 64: Fragments of the Mountain"
exe = "/path/to/Celeste64/Celeste64.exe"

[engine]
wine = "sikarugir-10.0_8"
sync = "auto"

[graphics]
backend = "builtin"
hud = true

[prefix]
arch = "win64"
mode = "exclusive"

[env]
DOTNET_EnableWriteXorExecute = "0"
```

### 4. 初始化容器、创建快照并启动游戏

```bash
# 校验配方语法与字段
photon recipe validate celeste64

# 初始化 APFS CoW Overlay 与游戏 Prefix（加 --skip-deps 可跳过 winetricks 依赖）
photon init celeste64

# 给干净容器打一个快照，随时可一键回滚
photon prefix snapshot create celeste64 --name clean --note "fresh install"

# 预览完整启动计划（不真正拉起游戏）
photon run celeste64 --dry-run

# 启动游戏（可用 --hud / --no-hud 覆盖配方设置）
photon run celeste64 --hud
```

> **提示**：如果你的 `.toml` 配方保存在 `config/recipes/` 之外，也可以直接将文件路径（如 `./celeste64.toml`）传给 `validate`、`init` 或 `run`。

每个游戏默认拥有各自完全隔离的容器目录。如果想让多个 Steam 游戏复用同一份已登录的 Steam 基础环境（无需重复安装和登录），可以通过 `--from-prefix` 进行秒级 APFS CoW 克隆：

```bash
# 从已有前缀克隆（GAME）
photon init mygame --from-prefix steam --skip-deps

# 从指定快照克隆（GAME:SNAPSHOT）
photon init mygame --from-prefix steam:logged-in --skip-deps

# 替换已存在的目标前缀（保留目标自身的 snapshots/）
photon init mygame --from-prefix steam:logged-in --skip-deps --recreate
```

### 5. 快照回滚

```bash
photon prefix snapshot list celeste64
photon prefix snapshot restore celeste64 clean
```

---

## 工作原理与目录结构

Photon 遵循严格的分层只读模型：源引擎永不被直接修改，所有可变状态都隔离在各自的游戏容器内。

```text
game.toml (声明式配方)
   │
   ▼
Read-Only Engine Pool (data/engines/{wine,dxmt,d3dmetal}/)
   │  APFS CoW 克隆 + 后端注入（D3DMetal 为只读符号链接）
   ▼
Runtime Overlay (data/runtimes/<wine>__<backend>/)
   │
   ▼
Read-Only Base Prefix (data/base_prefixes/<wine>/)
   │  APFS CoW 克隆（-P 保留符号链接，绝不跟随 dosdevices/z: -> /）
   ▼
Game Prefix (data/prefixes/<game_id>/pfx)  ◄──►  Snapshots (data/prefixes/<game_id>/snapshots/)
   │
   ▼
Runner (AppDefaults 进程隔离 / 环境变量保护 / 日志落盘 / 超时与信号回收)
```

### 默认目录布局

| 类型 | 默认 XDG 路径 | 设 `PHOTON_HOME` 后 | 说明 |
| :--- | :--- | :--- | :--- |
| **Config** | `~/.config/photon` | `$PHOTON_HOME/config` | 配方（`recipes/`）与配置文件 |
| **Data** | `~/.local/share/photon` | `$PHOTON_HOME/data` | `engines/`、`runtimes/`、`base_prefixes/`、`prefixes/`（含 `snapshots/`） |
| **Cache** | `~/.cache/photon` | `$PHOTON_HOME/cache` | `downloads/`、`dxmt-cache/`、`logs/`、`tools/`、`community/`、`tmp/` |

Data 与 Cache 目录在创建时会自动尝试标记 `com.apple.metadata:com_apple_backup_excludeItem`，避免占用 Time Machine 备份空间（`config/` 中的配方继续正常备份）。随时运行 `photon paths --json` 可查看完整解析结果。

---

## 配方参考（`game.toml` v1）

```toml
schema_version = 1

[game]
id = "my-game"                          # 1..=64 位 [a-z0-9._-]，不能以 '.' 或 '-' 开头，不含 '..'
name = "My Windows Game"                # 可选，展示名称
exe = "/path/to/MyGame/Launcher.exe"    # 必填，macOS 绝对路径（推荐）或 Windows C:\... 路径
args = ["-windowed"]                    # 可选，默认启动参数
workdir = "/path/to/MyGame"             # 可选，工作目录

[engine]
wine = "sikarugir-10.0_8"               # 已注册的 Wine 引擎 ID
sync = "auto"                           # auto | msync | esync | none

[graphics]
backend = "dxmt"                        # dxmt | d3dmetal | builtin
version = "v0.81"                       # builtin 省略；dxmt / d3dmetal 填对应已注册引擎 ID
hud = true                              # 是否开启 Apple Metal Performance HUD

[prefix]
arch = "win64"                          # win64 | wow64（32 位游戏推荐使用 wow64）
mode = "exclusive"                      # exclusive（默认，退出后回收 wineserver）| shared（单前缀内多进程共享 wineserver，不强杀后台）
wait = "session"                        # 仅 shared 模式有效：session（等待整个会话结束）| process（主进程退出后即返回）
headless_safe = false                   # 默认 false；仅在自动化/CI 无头场景按需设为 true，开启后禁用崩溃弹窗与 mscoree/mshtml
deps = []                               # 可选，init 时自动安装的 winetricks verb 列表

[env]
# 自定义环境变量（禁止覆盖 WINEPREFIX、TMPDIR、XDG_*、WINEARCH、WINEMSYNC、WINEESYNC、
# MTL_HUD_ENABLED、WINELOADER、WINESERVER、WINE、DXMT_METAL_SHADER_CACHE_PATH）
DXMT_CONFIG = "d3d11.preferredMaxFrameRate=60"

[process_overrides.args]
# 按可执行文件 basename（不区分大小写）匹配 game.exe 及 `--override-exe`
"Launcher.exe" = ["-no-cef-sandbox"]

[process_overrides.dll_overrides]
# 写入 Wine HKCU\Software\Wine\AppDefaults\<exe>\DllOverrides，实现单进程级 DLL 隔离
# 例如让启动器绕开 DXMT，仅游戏本体使用 DXMT：
"Launcher.exe" = "d3d11=d"
```

> **关于 `[prefix].mode` 与 `[prefix].wait`**：`mode = "shared"` 仅表示在**单个游戏自身隔离的前缀内**允许多个进程共享同一 `wineserver` 会话（适合 Steam 或游戏启动器与游戏本体共存的场景，按 `Ctrl+C` 可安全分离而不杀后台进程），**并非**多个游戏共用同一个前缀目录；跨游戏复用登录态请使用 `--from-prefix` 进行 CoW 克隆。将 `wait = "process"`（或运行时传 `--detach`）开启后，主进程退出即返回终端，未传 `--debug` 时日志会直接写入 `cache/logs/`。

---

## 图形后端与 D3DMetal（GPTK）挂载

| 后端 | 适用 API | 架构 | 集成方式 |
| :--- | :--- | :--- | :--- |
| **`dxmt`** | Direct3D 10 / 11 → Metal | 64 位 & 32 位 WoW64 | 内置目录一键安装（`photon engine install dxmt v0.81`），注入至独立 CoW Overlay |
| **`d3dmetal`** | Direct3D 12 / 11 → Metal | 64 位 | **合规零拷贝挂载**：用户自行获取 Apple Game Porting Toolkit 后通过 `import` 引用 |
| **`builtin`** | OpenGL（Metal 4.1）/ WineD3D | 64 位 & 32 位 WoW64 | 直接使用 Wine 内置图形模块，零额外注入 |

挂载外部 D3DMetal（不会复制任何 Apple 闭源二进制，挂载目录移除后 `--dry-run` 也会提前报错提醒）：

```bash
photon engine import d3dmetal --id gptk --path /path/to/game-porting-toolkit
```

> **引擎兼容性提醒**：`dxmt` 与 `d3dmetal` 均要求 Wine 的 `winemac.so` 包含 CrossOver/Metal View 导出符号。上游 `wine-staging-11.23` 仅支持 `builtin`，推荐统一使用 `sikarugir-10.0_8`。Photon 在 `init` / `run` 前会自动探测并拦截不兼容组合。

---

## 交互式终端界面（TUI）

运行 `photon tui` 进入轻量终端管理界面，包含 4 个标签页：**Recipes**（配方）、**Engines**（引擎）、**Snapshots**（快照）、**Doctor**（体检）。

| 范围 | 按键 | 功能 |
| :--- | :--- | :--- |
| **全局** | `1`-`4` / `Tab` / `Shift+Tab` | 切换标签页 |
| **全局** | `R`（大写） | 刷新全部数据 |
| **全局** | `?` | 展开 / 收起按键帮助 |
| **全局** | `q` / `Esc` / `Ctrl+C` | 退出（有二次确认时先取消确认） |
| **Recipes** | `j` / `k`（或 `↑` / `↓`） | 选择配方 |
| **Recipes** | `Enter` / `r` | 启动选中配方（退出或中断后自动回到 TUI） |
| **Recipes** | `h` | 循环切换 HUD 覆盖（Recipe / Force On / Force Off） |
| **Recipes** | `i` | 初始化选中配方 Prefix（跳过 deps） |
| **Recipes** | `s` | 为选中配方创建快照 |
| **Recipes** | `d` | 跳转到该配方的 Snapshots 标签页 |
| **Snapshots** | `j` / `k`（或 `↑` / `↓`） | 选择快照 |
| **Snapshots** | `c` | 创建新快照 |
| **Snapshots** | `Enter` / `r` | 恢复选中快照（需按 `y` 确认） |
| **Snapshots** | `x` | 删除选中快照（需按 `y` 确认） |

---

## CLI 命令速查

> 约定：`<recipe>` 支持传入 `<game_id>`（从 `config/recipes/<id>.toml` 查找）或 `.toml` 文件路径；`<game_id>` 指配方中的 `[game].id`。

| 分类 | 命令 | 说明 |
| :--- | :--- | :--- |
| **诊断与路径** | `photon paths [--json]` | 查看解析后的 Config / Data / Cache 目录 |
| | `photon doctor` | 检查 Rosetta 2、APFS CoW、引擎完整性、`winetricks` 与 `cabextract` |
| **引擎管理** | `photon engine available [wine\|dxmt]` | 列出内置引擎目录 |
| | `photon engine install <wine\|dxmt> <id> [--url] [--sha256] [--workers <1..16>] [--no-proxy]` | 下载、校验并注册引擎 |
| | `photon engine register <wine\|dxmt> --id <id> --path <dir>` | 注册本地已解压的引擎 |
| | `photon engine import d3dmetal --id <id> --path <gptk_dir>` | 只读引用挂载外部 D3DMetal（GPTK） |
| | `photon engine list` | 列出所有已注册/已挂载引擎及其能力标志 |
| | `photon engine inspect <wine\|dxmt\|d3dmetal> <id>` | 查看引擎详情及正在引用它的 Overlay / Prefix |
| | `photon engine rm <wine\|dxmt\|d3dmetal> <id> [--force]` | 卸载引擎（默认受活跃引用保护） |
| **配方管理** | `photon recipe validate <recipe>` | 校验单个 `game.toml` v1 配方 |
| | `photon recipe validate-all <dir>` | 校验整个静态配方仓库及 `index.toml` SHA256 |
| | `photon recipe list` | 列出 `config/recipes/` 中的本地配方 |
| | `photon recipe sync [--source <url\|dir>] [--no-proxy]` | 同步社区/本地配方索引到缓存 |
| | `photon recipe search [query]` | 搜索已缓存的社区配方索引 |
| | `photon recipe apply <id> [--game-dir <dir>] [--source] [--force] [--no-proxy]` | 下载、校验 SHA256 并安装社区配方（本地目录游戏需传 `--game-dir`，容器内启动器/Steam 游戏无需传入） |
| **容器与运行** | `photon init <recipe> [--skip-deps] [--recreate] [--from-prefix <game_id>[:<snapshot>]]` | 构建 CoW Overlay、初始化 Prefix；`--recreate` 按新配方重建并保留 `snapshots/`；`--from-prefix` 从已有前缀或快照 CoW 克隆独立前缀（可跨图形后端切换并自动清理旧后端 DLL；目标已存在时需配合 `--recreate`） |
| | `photon run <recipe> [--hud\|--no-hud] [--debug <preset\|spec>] [--dry-run] [--timeout <s>] [--override-exe <exe>] [--detach] [-- <args>...]` | 启动游戏并记录日志（`--debug` 预设：`dll`/`err`/`audio`/`all`；`--detach` 仅限 `shared` 模式，主进程退出后不等待后台进程并直写日志，非零主进程退出码仍会保留；超时退出码 `124`，中断 `130`） |
| | `photon prefix rm <game_id>` | 删除游戏 Prefix 目录 |
| | `photon prefix reset <game_id>` | 从 `base_prefix` 重置 Prefix（保留 `snapshots/`） |
| **快照与依赖** | `photon prefix snapshot create <game_id> [--name] [--note]` | 创建 APFS CoW 快照 |
| | `photon prefix snapshot list <game_id>` | 列出快照 |
| | `photon prefix snapshot restore <game_id> <snapshot_id>` | 回滚快照 |
| | `photon prefix snapshot rm <game_id> <snapshot_id>` | 删除快照 |
| | `photon prefix deps install <game_id> <deps>... [--no-snapshot] [--winetricks-url] [--winetricks-sha256] [--timeout <s>] [--no-proxy]` | 自动下载校验 `winetricks` 并安装运行库（安装前自动创建快照） |
| | `photon prefix deps list <game_id>` | 查看已记录的依赖 |
| **缓存与界面** | `photon cache clean [--downloads] [--dxmt] [--logs] [--overlays] [--all]` | 可组合清理缓存（`--overlays` 仅清 `data/runtimes/`；`--all` 保留 `community/`、`tools/`、`tmp/`） |
| | `photon tui` | 启动交互式终端界面 |

---

## 常见问题排查

- **启动前想先看究竟会执行什么？**
  使用 `photon run <recipe> --dry-run` 查看完整的 `wine` 路径、参数、工作目录、环境变量和被清除的宿主变量。
- **需要诊断 DLL 加载或缺库问题？**
  使用 `photon run <recipe> --debug dll`（等价于 `WINEDEBUG=+loaddll,err+module`），也支持 `err`、`audio`、`all` 预设或自定义 `WINEDEBUG` 表达式，日志文件位于 `cache/logs/`。
- **.NET 8 游戏在启动后卡住不动？**
  在配方的 `[env]` 中加入 `DOTNET_EnableWriteXorExecute = "0"`（已在 Celeste 64 上通过单变量 A/B 对照实证定位）。
- **安装 `winetricks` 依赖失败怎么办？**
  `photon prefix deps install` 默认会在安装前自动创建 `pre-deps-*` APFS 快照；若某个 verb 失败，错误信息会直接给出对应的 `photon prefix snapshot restore` 回滚命令与分依赖日志路径。
- **Sikarugir 10.0_8 缺少动态库警告？**
  若启动时提示缺少 `libfreetype.6.dylib` 或 `libgnutls.30.dylib`，可在配方的 `[env]` 中设置 `DYLD_FALLBACK_LIBRARY_PATH` 指向包含对应 `.dylib` 的支持库目录。
- **下载缓慢或网络超时？**
  检查代理环境变量，或尝试 `--no-proxy` 直连；已下载分片会保留，再次执行会自动续传。

---

## 延伸文档与开发验证

### 项目文档
- 需求与背景：[docs/requirements.md](docs/requirements.md)
- Phase 1（64 位与 32 位 WoW64 验证记录）：[docs/phase1-status.md](docs/phase1-status.md)
- Phase 2（MVP 架构设计与完成记录）：[docs/phase2-design.md](docs/phase2-design.md) · [docs/phase2-status.md](docs/phase2-status.md)
- Phase 3（快照、进程隔离、下载器与依赖）：[docs/phase3-design.md](docs/phase3-design.md) · [docs/phase3-status.md](docs/phase3-status.md)
- Phase 4（社区配方、D3DMetal 挂载与 TUI）：[docs/phase4-design.md](docs/phase4-design.md) · [docs/phase4-status.md](docs/phase4-status.md)
- 配方仓库与实机测试清单：[recipes/README.md](recipes/README.md) · [recipes/index.toml](recipes/index.toml)

### 本地开发与测试

```bash
# 单元测试
cargo test --offline --lib

# 集成测试（含本地 127.0.0.1 HTTP 断流续传、winetricks 篡改恢复与完整 CLI 流程）
cargo test --offline --test cli_integration

# 静态检查（0 warnings）
cargo clippy --offline --all-targets -- -D warnings

# 校验内置配方仓库
cargo run --offline -- recipe validate-all recipes/
```
