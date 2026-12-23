# Phase 4 设计文档：社区配方生态、D3DMetal 外部挂载与轻量 TUI

## 1. 目标与里程碑规划

在 Phase 2（核心编排闭环）和 Phase 3（快照回滚、进程级 `AppDefaults` 隔离、多线程下载与自动依赖）完成之后，Phase 4 聚焦可用性、生态可扩展性与交互体验，拆分为 3 个里程碑：

- **M4.1**：`winetricks` 正式 Release tag + SHA256 锁定 + 纯静态社区 `recipes/` 生态
- **M4.2**：闭源 D3DMetal（GPTK）合规外部只读挂载后端
- **M4.3**：基于 `ratatui` + `crossterm` 的轻量 TUI 薄壳

---

## 2. M4.1：`winetricks` 版本锁定与社区 `recipes/` 生态

### `winetricks` Release 锁定
- 将默认下载地址由可变的 `master` 分支切换至经过验证的正式 Release tag + 硬编码 64 位 SHA256（见 `src/prefix/deps.rs` 中的 `WINETRICKS_VERSION`、`WINETRICKS_URL` 与 `WINETRICKS_SHA256`）。
- 缓存复用前强校验 SHA256；若本地缓存被篡改或损坏，告警并重新下载校验，杜绝执行被篡改脚本。
- 仅当用户显式传入自定义 `--winetricks-url` 且未指定 `--winetricks-sha256` 时输出未校验提示。

### 纯静态社区 `recipes/` 仓库架构
- 模板（`RecipeTemplate`）与本机路径完全解耦，使用相对路径 `exe_rel` 与可选 `workdir_rel`，拒绝绝对路径、Windows 盘符前缀、`..` 及控制字符。
- 仓库结构：
  ```text
  recipes/
  ├── index.toml                         # 索引清单（schema_version = 1，含每项 SHA256）
  └── benchmarks/
      ├── unigine-superposition.toml
      └── unigine-heaven.toml
  ```
- 本地缓存位于 `$CACHE_DIR/community/{index.toml,source.toml}`，支持 `http://` / `https://`（基于现有 `ureq` HTTP/1.1 + `timeout_per_read(30s)`）与本地目录双来源。
- **CLI 命令**：
  - `photon recipe list`：列出 `$CONFIG_DIR/recipes/` 中已应用的游戏配方
  - `photon recipe sync [--source <url_or_dir>] [--no-proxy]`：拉取并校验远端/本地 `index.toml`
  - `photon recipe search [query]`：按 ID、名称、标签、类别检索缓存索引
  - `photon recipe apply <id> --game-dir <dir> [--source <url_or_dir>] [--force] [--no-proxy]`：校验模板 SHA256 后绑定本机游戏目录并原子写入 `$CONFIG_DIR/recipes/<id>.toml`
  - `photon recipe validate-all <dir>`：校验整个配方仓库（索引一致性、防符号链接越界、SHA256、模板合法性与孤立 `.toml` 检测）
- `photon init` 与 `photon run` 支持直接传入配方 ID（自动解析至 `$CONFIG_DIR/recipes/<id>.toml`）。

---

## 3. M4.2：闭源 D3DMetal（GPTK）合规外部只读挂载

- **合规红线**：Photon **绝不**下载、缓存或分发任何苹果闭源 D3DMetal / GPTK 二进制。
- 用户自行取得 GPTK 后执行：
  `photon engine import d3dmetal <path>`
- 仅记录外部只读路径元数据与版本探测结果，运行期通过 `GraphicsBackend` 新分支以软链 / 环境变量（`WINEDLLPATH` / `DYLD_FALLBACK_LIBRARY_PATH`）动态挂载至游戏运行时。

---

## 4. M4.3：轻量 TUI 薄壳（`ratatui` + `crossterm`）

- 严格保持“薄壳”定位：直接复用 `photon` 库 API（`paths`、`doctor`、`engine`、`community`、`prefix`、`runner`），零 `tokio` 异步运行时耦合。
- 核心视图：
  - 游戏库列表与一键启动 / 终止（实时 HUD 开关、日志尾部查看）
  - 引擎池与社区配方搜索 / 应用
  - 下载进度条与 Prefix 快照创建 / 回滚面板
- **后续延后项（Phase 5+）**：交互式配方表单编辑器、实时日志流面板，以及 `dxvk`（Vulkan/MoltenVK）后端。
