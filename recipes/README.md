# Photon Recipes

这里存放可直接同步与套用的静态游戏/基准配方模板。

## 目录结构

```text
recipes/
├── index.toml            # 索引与模板 SHA256 校验清单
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
photon recipe search celeste

# 校验 SHA256 并绑定到本地游戏目录
photon recipe apply celeste64 --game-dir /path/to/Celeste64
```

## 实机测试清单（游戏与基准）

以下配方均已在 **Apple M2 Pro（32 GB RAM，macOS 26.7.1，APFS + Rosetta 2）** 上实际跑通：

| 名称 | 分类 | 架构 | 图形链路 | Wine / 后端 | 备注 | 模板 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Moncage** (Steam AppID `1195290`) | game | 64 位 DX11（WoW64 Steam 共享前缀） | Direct3D 11 → Metal (DXMT) | `sikarugir-10.0_8` + `dxmt v0.81` | Unity 引擎；从已登录的 `steam:logged-in` 前缀 CoW 克隆初始化（`photon init moncage --from-prefix steam:logged-in --skip-deps`），进程级覆写保留 `steamwebhelper.exe` builtin `d3d11,dxgi` | [moncage.toml](games/moncage.toml) |
| **Order of the Sinking Star** (Steam AppID `499170`) | game | 64 位 DX12（WoW64 Steam 共享前缀） | Direct3D 12 → Metal (D3DMetal 3) + Wwise/CoreAudio | `sikarugir-10.0_8` + `d3dmetal gptk-3.0` | `D3DM_VENDOR_ID = "0x8086"` 使游戏禁用 `USE_LOOP_SCALARIZATION`（`11264 -> 9216`），解决第 1 帧 Metal GPU Hang；进程级覆写保留 `steamwebhelper.exe` builtin `d3d11,dxgi` 并禁用 `sinking_star.exe` 的 `gameoverlayrenderer64` | [order-of-the-sinking-star.toml](games/order-of-the-sinking-star.toml) |
| **Celeste 64: Fragments of the Mountain** (`v1.1.1`) | game | 64 位（.NET 8） | OpenGL 4.1 → Metal + CoreAudio | `sikarugir-10.0_8` + `builtin` | `[env]` 设置 `DOTNET_EnableWriteXorExecute = "0"` 解决 W^X 卡住问题；FMOD 音频与资源加载正常 | [celeste64.toml](games/celeste64.toml) |
| **Unigine Superposition 1.1** | benchmark | 64 位 | Direct3D 11 → Metal | `sikarugir-10.0_8` + `dxmt v0.81` | 默认 `1280x720` 窗口化、无音频（`-sound_app null`）、`-quality low -textures low`；`Apple M2 Pro` + `D3D_FEATURE_LEVEL_11_1` + `[libMTLHud]` 正常挂载 | [unigine-superposition.toml](benchmarks/unigine-superposition.toml) |
| **Unigine Heaven 4.0** | benchmark | 32 位 WoW64 | Direct3D 11 → Metal | `sikarugir-10.0_8` + `dxmt v0.81` | 默认 `1280x720` 窗口化、无音频（`-sound_app null`）；`Apple M2 Pro` + `D3D_FEATURE_LEVEL_11_1` + `[libMTLHud]` 曲面细分场景稳定运行 | [unigine-heaven.toml](benchmarks/unigine-heaven.toml) |

## 新增或修改配方

1. 在 `games/` 或 `benchmarks/` 下新建或编辑 `.toml` 模板（使用 `exe_rel`，不要写入本机绝对路径）。
2. 计算 SHA256 并更新 [index.toml](index.toml)：
   ```bash
   shasum -a 256 recipes/games/<id>.toml
   ```
3. 提交前执行全量校验（会检查索引、SHA256、字段合法性以及是否存在未索引的孤儿文件）：
   ```bash
   photon recipe validate-all recipes/
   ```
