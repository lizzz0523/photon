# Photon Recipes

这里存放可直接同步与套用的静态启动器/游戏/基准配方模板。

## 目录结构

```text
recipes/
├── index.toml            # 索引与模板 SHA256 校验清单
├── launchers/            # 可复用启动器基础前缀模板（容器内 exe）
│   └── steam.toml
├── games/                # 游戏配方模板
│   ├── celeste64.toml
│   ├── moncage.toml
│   └── order-of-the-sinking-star.toml
└── benchmarks/           # 基准测试配方模板
    ├── unigine-heaven.toml
    └── unigine-superposition.toml
```

## 快速使用

```bash
# 同步本地配方仓库索引（也可指向远端 HTTPS 地址）
photon recipe sync --source ./recipes

# 查看或搜索索引
photon recipe search
photon recipe search steam

# 1) 宿主机目录游戏（使用 exe_rel，需要 --game-dir）
photon recipe apply celeste64 --game-dir /path/to/Celeste64

# 2) 容器内启动器与 Steam 游戏（使用 C:\... 的 exe，不需要 --game-dir）
photon recipe apply steam
photon init steam
photon run steam --override-exe /path/to/SteamSetup.exe -- /S
photon run steam   # 完成自更新与登录后彻底退出
photon prefix snapshot create steam --name logged-in

photon recipe apply moncage
photon init moncage --from-prefix steam:logged-in --skip-deps
photon run moncage
```

> **关于 `mode = "shared"`**：`mode = "shared"` 表示在**单个游戏自身隔离的 Prefix 目录内**允许多个进程共享同一 `wineserver` 会话（如 Steam 与游戏本体），并非多个游戏共用同一目录。跨游戏复用登录态请通过 `photon init <game_id> --from-prefix steam:logged-in --skip-deps` 进行 APFS CoW 克隆。
>
> **提示**：若 `Sikarugir 10.0_8` 启动时提示缺少 `libfreetype.6.dylib` 或 `libgnutls.30.dylib`，可在对应配方的 `[env]` 中设置 `DYLD_FALLBACK_LIBRARY_PATH` 指向包含上述 `.dylib` 的支持库目录。

## 实机测试清单（启动器、游戏与基准）

以下配方均已在 **Apple M2 Pro（32 GB RAM，macOS 26.7.1，APFS + Rosetta 2）** 上实际跑通：

| 名称 | 分类 | 架构 | 图形链路 | Wine / 后端 | 备注 | 模板 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Steam (Windows Base Prefix)** | launcher | WoW64（独立基础前缀） | Direct3D 11 → Metal (DXMT) | `sikarugir-10.0_8` + `dxmt v0.81` | 可复用 Windows Steam 基础前缀模板；登录后创建 `logged-in` 快照供各 Steam 游戏 CoW 克隆 | [steam.toml](launchers/steam.toml) |
| **Moncage** (Steam AppID `1195290`) | game | 64 位 DX11（WoW64 独立前缀，`mode = "shared"`） | Direct3D 11 → Metal (DXMT) | `sikarugir-10.0_8` + `dxmt v0.81` | Unity 引擎；从已登录的 `steam:logged-in` 快照 CoW 克隆到独立前缀（`photon init moncage --from-prefix steam:logged-in --skip-deps`），进程级覆写保留 `steamwebhelper.exe` builtin `d3d11,dxgi` | [moncage.toml](games/moncage.toml) |
| **Order of the Sinking Star** (Steam AppID `499170`) | game | 64 位 DX12（WoW64 独立前缀，`mode = "shared"`） | Direct3D 12 → Metal (D3DMetal 3) + Wwise/CoreAudio | `sikarugir-10.0_8` + `d3dmetal gptk-3.0` | `D3DM_VENDOR_ID = "0x8086"` 使游戏禁用 `USE_LOOP_SCALARIZATION`（`11264 -> 9216`），解决第 1 帧 Metal GPU Hang；从 `steam:logged-in` CoW 克隆，进程级覆写保留 `steamwebhelper.exe` builtin `d3d11,dxgi` 并禁用 `sinking_star.exe` 的 `gameoverlayrenderer64` | [order-of-the-sinking-star.toml](games/order-of-the-sinking-star.toml) |
| **Celeste 64: Fragments of the Mountain** (`v1.1.1`) | game | 64 位（.NET 8） | OpenGL 4.1 → Metal + CoreAudio | `sikarugir-10.0_8` + `builtin` | `[env]` 设置 `DOTNET_EnableWriteXorExecute = "0"` 解决 W^X 卡住问题；FMOD 音频与资源加载正常 | [celeste64.toml](games/celeste64.toml) |
| **Unigine Superposition 1.1** | benchmark | 64 位 | Direct3D 11 → Metal | `sikarugir-10.0_8` + `dxmt v0.81` | 默认 `1280x720` 窗口化、无音频（`-sound_app null`）、`-quality low -textures low`；`Apple M2 Pro` + `D3D_FEATURE_LEVEL_11_1` + `[libMTLHud]` 正常挂载 | [unigine-superposition.toml](benchmarks/unigine-superposition.toml) |
| **Unigine Heaven 4.0** | benchmark | 32 位 WoW64 | Direct3D 11 → Metal | `sikarugir-10.0_8` + `dxmt v0.81` | 默认 `1280x720` 窗口化、无音频（`-sound_app null`）；`Apple M2 Pro` + `D3D_FEATURE_LEVEL_11_1` + `[libMTLHud]` 曲面细分场景稳定运行 | [unigine-heaven.toml](benchmarks/unigine-heaven.toml) |

## 新增或修改配方

1. 在 `launchers/`、`games/` 或 `benchmarks/` 下新建或编辑 `.toml` 模板：
   - 宿主机目录游戏使用 `exe_rel`（可选 `workdir_rel`），不要写入本机绝对路径；
   - 容器内启动器与依赖启动器的游戏使用 `exe = "C:\\..."`（可选 `workdir = "C:\\..."`），并可声明 `recommended_from_prefix = "steam:logged-in"`（引用目标必须在 `index.toml` 中存在）。
2. 计算 SHA256 并更新 [index.toml](index.toml)：
   ```bash
   shasum -a 256 recipes/launchers/<id>.toml recipes/games/<id>.toml
   ```
3. 提交前执行全量校验（会检查索引、SHA256、字段合法性、`recommended_from_prefix` 引用完整性以及是否存在未索引的孤儿文件）：
   ```bash
   photon recipe validate-all recipes/
   ```
