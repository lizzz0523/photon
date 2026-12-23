# Phase 2 MVP 设计文档：Rust CLI 编排器闭环

## 1. 目标与范围界定（Scope & Non-Goals）

### Phase 2 目标
使用 **Rust（Edition 2024）** 实现最小可用 CLI 编排器闭环，完整跑通以下核心链路：

> 本地引擎注册 → 声明式 `game.toml` 解析与校验 → APFS CoW Prefix 与组合运行时构建 → DXMT 注入 → 隔离启动与干净回收

### 本阶段明确不做（留给 Phase 3 / 4）
- 在线自动下载 Wine / DXMT 与 GitHub Releases API 同步
- `winetricks` 自动化依赖安装
- `AppDefaults` 细粒度按进程注册表覆写
- Prefix 快照创建 / 回滚管理
- TUI 界面（`ratatui`）
- 闭源 D3DMetal（GPTK）挂载与导入

---

## 2. 来自 Phase 1a 的关键架构输入（已验证的事实约束）

1. **引擎池必须保持只读不可变**
   - Phase 1a 实测 DXMT `v0.81` 需向 `$WINE_ROOT/lib/wine/x86_64-unix/` 写入 `winemetal.so` 并替换 `x86_64-windows/*.dll`（`d3d10core.dll`、`d3d11.dll`、`dxgi.dll`、`nvapi64.dll`、`nvngx.dll`、`winemetal.dll`）。
   - 若直接修改共享的 `engines/wine/<id>/`，会导致多个游戏及不同后端版本之间互相污染。
2. **核心方案：APFS CoW 组合运行时（Runtime Overlay）**
   - 保持 `engines/wine/<wine_id>/` 本体完全只读。
   - 按 `(wine_id, backend, backend_ver)` 组合键，通过 macOS 原生 `cp -c -P -R`（**严禁使用 `cp -c -r`**：macOS 上 `cp -c -r` 会跟随符号链接如 `dosdevices/z: -> /` 并尝试克隆整个根文件系统）秒级克隆出缓存目录：
     `runtimes/<wine_id>__<backend>-<backend_ver>/`（例如 `runtimes/sikarugir-10.0_8__dxmt-v0.81/`，APFS 写时复制，几乎零额外物理块占用）。
   - 在组合目录内注入对应后端的 `.so` / `.dll`，同时向游戏 `pfx/drive_c/windows/system32/` 同步 64 位 DLL；对于 32 位 WoW64 兼容，同时将 `i386-windows/*.dll` 同步至 `$WINE_ROOT/lib/wine/i386-windows/` 与 `pfx/drive_c/windows/syswow64/`。
3. **显式声明同步原语能力**
   - 上游 `wine-staging-11.23-macos-x64` 的 `ntdll.so` 与 `wineserver` **不含** `msync` / `WINEMSYNC` 符号。
   - 引擎元数据 `engine.toml` 必须显式记录 `supports_msync` 与 `supports_esync`；当配方设置 `sync = "auto"` 时，按能力决定是否导出对应环境变量，而非盲目设置 `WINEMSYNC=1`。
4. **彻底隔离与无交互默认开启**
   - 每次启动统一收敛 `TMPDIR`、`XDG_CACHE_HOME`、`XDG_DATA_HOME`、`XDG_CONFIG_HOME` 与 `DXMT_METAL_SHADER_CACHE_PATH`。
   - 初始化 `base_prefix` 时默认设置 `WINEDLLOVERRIDES` 禁用 `mscoree,mshtml,winemenubuilder.exe`（阻止 Mono/Gecko 弹窗与宿主菜单写入），幂等写入 `HKCU\Software\Wine\WineDbg\ShowCrashDialog = 0`，并对所有子进程与 `wineserver -w` 加超时保护。
   - APFS CoW 克隆 `base_prefix` 生成游戏 `pfx` 后，**显式恢复可写权限**（避免继承只读基准目录的权限位导致注册表或 C 盘写入失败）。
5. **日志与二进制安全**
   - Wine 输出日志可能包含 NUL 或 UTF-16 字节，Rust 日志扫描与过滤必须基于字节流 / `String::from_utf8_lossy` 处理，避免按严格 UTF-8 解码崩溃或误判。

---

## 3. 目录与路径解析设计（`paths`）

默认遵循 **XDG Base Directory** 规范：
- `~/.config/photon/`（`XDG_CONFIG_HOME`）：`config.toml`、`recipes/<game_id>.toml`
- `~/.local/share/photon/`（`XDG_DATA_HOME`）：引擎池、组合运行时、基准与游戏 Prefix（同卷保障 APFS CoW）
- `~/.cache/photon/`（`XDG_CACHE_HOME`）：`downloads/`、`dxmt-cache/`、`logs/`

当设置环境变量 `PHOTON_HOME` 时，上述三类目录统一收敛至：
- `$PHOTON_HOME/config/`
- `$PHOTON_HOME/data/`
- `$PHOTON_HOME/cache/`

> 开发与集成测试期可直接设置 `PHOTON_HOME=./.phase1`（或临时目录），复用已下载的 Wine / DXMT 且零全局污染。

### `data/` 目录树
```text
$DATA_DIR/
├── engines/
│   ├── wine/
│   │   └── <wine_id>/                  # 本体只读，同级含 engine.toml 元数据
│   └── dxmt/
│       └── <dxmt_id>/                  # 解压后的 DXMT 文件与元数据
├── runtimes/
│   └── <wine_id>__<backend>_<ver>/     # APFS CoW 组合运行时缓存
├── base_prefixes/
│   └── <wine_id>/                      # 只读纯净基准 Prefix（已完成 headless 初始化）
└── prefixes/
    └── <game_id>/
        └── pfx/                        # 从 base_prefix CoW 克隆并恢复可写权限
```

### Time Machine 排除策略
创建 `engines/`、`runtimes/`、`base_prefixes/`、`prefixes/` 与 `cache/` 目录时，自动写入 macOS 备份排除扩展属性：
`com.apple.metadata:com_apple_backup_excludeItem`（plist `<true/>`）。

---

## 4. 修正后的配置 Schema（`game.toml` v1 与 `engine.toml`）

### 相对原 `requirements.md` 的两处冲突修正
1. **消除 `WINEDLLOVERRIDES` 重复定义**：移除 `[env]` 中手写重复的后端覆写，由 `[graphics]` 自动生成基础 `WINEDLLOVERRIDES`；用户在 `[env].WINEDLLOVERRIDES` 中配置的值仅作为显式追加或按 DLL 维度覆盖。
2. **拆分混杂的 `[graphics.overrides]`**：拆为预留结构 `[process_overrides.args]`（启动参数，如 `-cef-disable-gpu`）与 `[process_overrides.dll_overrides]`（注册表 `AppDefaults`，Phase 3 落地）。

### `game.toml` v1 完整示例
```toml
schema_version = 1

[game]
id = "superposition"
name = "Unigine Superposition"
exe = "C:\\Program Files\\Unigine\\Superposition\\bin\\superposition.exe"
args = []
workdir = ""

[engine]
wine = "wine-staging-11.23"
sync = "auto"                  # "auto" | "msync" | "esync" | "none"

[graphics]
backend = "dxmt"               # "dxmt" | "builtin"
version = "v0.81"
hud = true

[prefix]
arch = "win64"                 # "win64" | "wow64"
mode = "exclusive"             # "exclusive" | "shared"
headless_safe = true

[env]
# 仅放附加环境变量；WINEDLLOVERRIDES 为可选追加/覆写
# WINEDLLOVERRIDES = "d3dcompiler_47=n,b"

# 预留字段（Phase 3 落地）
[process_overrides.args]
# "steamwebhelper.exe" = ["-no-cef-sandbox", "-cef-disable-gpu"]

[process_overrides.dll_overrides]
# "launcher.exe" = "d3d11=b"
```

### 字段说明表
| 字段 | 类型 | 说明 |
| :--- | :--- | :--- |
| `schema_version` | `u32` | 固定为 `1`，用于后续迁移校验 |
| `game.id` | `String` | 游戏唯一标识（限制为安全目录名 `[a-z0-9._-]`） |
| `game.exe` | `String` | 目标可执行文件路径（支持 Windows 路径或相对/宿主路径） |
| `game.args` | `Vec<String>` | 默认启动参数 |
| `engine.wine` | `String` | 已注册 Wine 引擎 ID |
| `engine.sync` | `enum` | `auto`（按能力启用）/ `msync` / `esync` / `none` |
| `graphics.backend` | `enum` | `dxmt` 或 `builtin`（Wine 原生 wined3d） |
| `graphics.version` | `Option<String>` | 图形后端版本 ID（`dxmt` 时必填） |
| `graphics.hud` | `bool` | 是否默认开启 `MTL_HUD_ENABLED=1` |
| `prefix.arch` | `enum` | `win64` 或 `wow64` |
| `prefix.mode` | `enum` | `exclusive`（退出时 `wineserver -k`）/ `shared`（仅 `wineserver -w`） |
| `prefix.headless_safe` | `bool` | 初始化时禁用 Mono/Gecko/菜单弹窗并写入 `ShowCrashDialog=0` |
| `env` | `BTreeMap<String, String>` | 附加环境变量；`WINEDLLOVERRIDES` 按 DLL 项合并覆写 |
| `process_overrides.*` | 预留 | Phase 3 接入进程级启动参数与 `AppDefaults` 注册表 |

### `engine.toml` 元数据示例
```toml
id = "wine-staging-11.23"
kind = "wine"                  # "wine" | "dxmt"
version = "11.23"
root = "Wine Staging.app/Contents/Resources/wine"
wine_bin = "bin/wine"
wineserver_bin = "bin/wineserver"
supports_msync = false
supports_esync = false
supports_dxmt_metal_view = false
sha256 = "a0ed1eb91bdb90e255c62c4ad60521ac4b7b88bbb8759775c61d8921ef5eed63"
```

---

## 5. CLI 命令接口设计（MVP）

| 命令 | 说明 |
| :--- | :--- |
| `photon paths` | 打印当前生效的 `config` / `data` / `cache` 路径及是否处于 `PHOTON_HOME` 模式 |
| `photon doctor` | 检查 Rosetta 2（`arch -x86_64 /usr/bin/true`）、目标卷 APFS 与 CoW 支持探测、本地已注册引擎完整性 |
| `photon engine register wine\|dxmt --id <id> --path <dir>` | 注册并自动探测本地引擎（定位 `bin/wine`、`wineserver`，扫描 `msync`/`esync` 符号及 `winemac.so` 中 DXMT/CrossOver 所需的 4 个符号：`macdrv_functions`、`macdrv_view_create_metal_view`、`macdrv_view_get_metal_layer`、`macdrv_view_release_metal_view` 以写入 `supports_dxmt_metal_view`，移除 quarantine，生成 `engine.toml`） |
| `photon engine list` | 列出已注册的 Wine / DXMT 引擎及其能力标记 |
| `photon init <recipe.toml>` | 校验 Recipe、准备 `base_prefix`、APFS CoW 克隆游戏 `pfx` 并恢复可写、构建组合运行时并注入图形后端（不启动程序） |
| `photon run <recipe.toml> [--hud] [--no-hud] [--debug dll\|err\|audio\|all] [--dry-run] [-- <extra_args>...]` | 执行完整编排、隔离启动与退出回收；`--dry-run` 仅打印最终生效路径、环境变量与命令 |
| `photon prefix rm <game_id>` | 移除指定游戏的独立 Prefix 目录（不影响引擎池与基准镜像） |
| `photon prefix reset <game_id>` | 删除当前 Prefix 并从 `base_prefix` 重新 CoW 克隆初始化 |

---

## 6. Rust 工程结构与依赖选型

- **Edition**：Rust 2024
- **核心依赖**：
  - `clap`（`derive`）：CLI 子命令与参数解析
  - `serde` + `toml`：配置与引擎元数据序列化/校验
  - `thiserror` + `anyhow`：领域错误定义与上下文传递
  - `tracing` + `tracing-subscriber`：结构化日志输出
  - **不引入 `tokio`**：Phase 2 为纯同步子进程编排，同步模型更简单、可控且易于超时与信号回收。

### 模块树
```text
src/
├── main.rs                    # 入口、tracing 初始化、错误退出码映射
├── cli.rs                     # clap 命令与参数定义
├── error.rs                   # PhotonError 领域错误枚举
├── paths.rs                   # XDG / PHOTON_HOME 解析与 Time Machine 排除写入
├── doctor.rs                  # Rosetta 2、APFS CoW 探测与环境自检
├── recipe.rs                  # game.toml v1 解析、校验与 WINEDLLOVERRIDES 合并
├── engine/
│   ├── mod.rs                 # engine.toml 元数据读写、本地引擎探测与注册
│   └── overlay.rs             # APFS CoW 组合运行时构建与缓存键管理
├── prefix/
│   ├── mod.rs                 # base_prefix 初始化、CoW 克隆、权限恢复、rm/reset
│   └── registry.rs            # user.reg 检查与幂等写入（ShowCrashDialog=0）
├── backend/
│   ├── mod.rs                 # GraphicsBackend trait 与后端分发
│   ├── builtin.rs             # Wine 原生后端（无额外注入）
│   └── dxmt.rs                # DXMT .so / .dll 注入与环境变量生成
└── runner.rs                  # 隔离环境组装、dry-run、带超时子进程执行与 wineserver 回收
```

### 核心 Trait
```rust
pub trait GraphicsBackend {
    fn id(&self) -> &str;
    fn cache_key(&self) -> String;
    fn install_to_overlay(&self, overlay_wine_root: &Path) -> Result<()>;
    fn install_to_prefix(&self, prefix_dir: &Path) -> Result<()>;
    fn dll_overrides(&self) -> Vec<(&'static str, &'static str)>;
    fn env_vars(&self, paths: &PhotonPaths, hud: bool) -> Vec<(String, String)>;
}
```

---

## 7. 分里程碑实施计划与验收标准（Milestones & Verification）

### M2.1：基础骨架 + 路径 + 自检 + Schema
- **交付**：`paths`、`doctor`、`recipe` 模块及 CLI 框架。
- **验收**：
  - `cargo test` 全绿（覆盖 XDG 与 `PHOTON_HOME` 解析、`WINEDLLOVERRIDES` 合并规则、非法 `game.id` 校验、Time Machine xattr 写入）。
  - `photon paths` 与 `photon doctor` 在本机正确识别 Rosetta 2 与 APFS CoW 能力。

### M2.2：引擎注册 + APFS CoW Overlay + Prefix 生命周期 + DXMT 注入
- **交付**：`engine/{mod,overlay}`、`prefix/{mod,registry}`、`backend/{mod,builtin,dxmt}` 及 `engine register/list`、`init`、`prefix rm/reset`。
- **验收**（直接复用 `.phase1/engines/` 本地引擎，不重新下载）：
  - 注册 `wine-staging-11.23` 后自动识别 `supports_msync = false`。
  - `base_prefix` 无交互初始化完成且 `user.reg` 含 `"ShowCrashDialog"=dword:00000000`。
  - `pfx` 经 APFS CoW 克隆后具备可写权限，共享 `engines/wine/<id>/` 内容与哈希未被篡改。
  - `regsvr32.exe /s d3d11.dll` 成功加载 `winemetal.dll`、`DXGI.DLL`、`d3d11.dll`。

### M2.3：Runner 编排 + CLI 闭环 + 信号与回收
- **交付**：`runner.rs`、`photon run`（含 `--hud` / `--no-hud` / `--debug` / `--dry-run`）。
- **验收**：
  - `photon run --dry-run` 输出完整且隔离的环境变量（`TMPDIR`、`XDG_*`、`DXMT_METAL_SHADER_CACHE_PATH`、`WINEDLLOVERRIDES`）。
  - 真实运行 `cmd /c echo` 与 64 位 DX11 测试程序：日志正确落盘至 `cache/logs/`，`MTL_HUD_ENABLED=1` 生效，`exclusive` 模式退出后无残留 `wineserver`。

### 风险与测试策略
- **全程无交互**：所有自动化测试均带超时保护与 `ShowCrashDialog=0` + `mscoree,mshtml,winemenubuilder.exe=d`。
- **沙箱测试隔离**：集成测试统一使用临时 `PHOTON_HOME`，不触碰用户全局 `~/.config`、`~/.local/share`、`~/.cache`。
- **APFS 降级提示**：若 `PHOTON_HOME` 指向非 APFS 卷，`doctor` 显式告警并回退提示，避免 CoW 克隆静默失败。
- **macOS 沙箱运行限制**：如在受限执行环境中运行 `wineserver`，会因 Mach port 限制失败，集成测试需注明在非沙箱宿主环境执行。
- **信号清理说明**：Phase 2 严格保持零 `unsafe` 与最小依赖，未安装 `SIGINT`/`SIGTERM` 全局信号处理器（将在 Phase 3 引入 `ctrlc` crate 以在不引入 `unsafe` 的前提下实现优雅中断回收）。
