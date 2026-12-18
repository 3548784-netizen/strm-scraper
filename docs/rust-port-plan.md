# strm-scraper Rust 移植清单与模块级工作量评估

> 基线：v1.3.0（commit `f6d0641`）
> 后端 Python **11,228 行 / 21 个模块**；`static/` 前端 6,712 行；`tools/` 回归脚本 12,953 行。
> 评估口径：1 名熟悉 Rust 的工程师，含模块内单元测试与断言代码，不含产品需求变更。

## 一、移植原则（不变的契约）

只换实现语言，下面这些**一律不动**，这是整个移植的安全网：

| 契约 | 内容 | 为什么不能动 |
|---|---|---|
| HTTP API | `web.py` 里的 55 条路由、请求/响应 JSON 结构、错误文案与状态码 | 前端和 44 个回归脚本全部按它断言 |
| 配置文件 | `config.yaml` 结构、`WS_*` 环境变量映射规则 | 飞牛容器里已有映射和持久化配置 |
| 状态库 | SQLite 4 张表 `items` / `meta` / `strm_links` / `folder_art`，列名与索引一致 | 直接沿用老库，升级不丢台账 |
| 产物 | 海报 / 背景图 / NFO 文件名与目录规则 | 已有媒体库产物不重生成 |
| 前端 | `static/index.html`、`login.html` 原样保留 | 刚重做完，不重复投入 |
| 外部依赖 | ffmpeg / ffprobe 仍是外部二进制 | 不引入 Rust 解码器，行为一致 |

**新增 Rust 侧**：`Cargo.toml` 工作区、`src/`、多架构 Dockerfile、双镜像并行发布。

## 二、模块级清单与工作量

难度：★ 简单 / ★★ 常规 / ★★★ 需要仔细对齐行为 / ★★★★ 高风险。

| # | Python 模块 | 行数 | 职责 | Rust 方案 | 难度 | 人日 |
|---|---|---|---:|---|---|---|---:|
| 1 | `specs.py` | 90 | 图片尺寸规格常量 | `const` 表 | ★ | 0.2 |
| 2 | `__init__.py` | 4 | 版本号 | 常量 / `build.rs` | ★ | 0.1 |
| 3 | `nfo.py` | 175 | 生成 Kodi 风格 NFO XML | `quick-xml` | ★ | 1.0 |
| 4 | `media.py` | 318 | 媒体扫描、产物命名规则 | `walkdir` + 纯函数 | ★★ | 2.0 |
| 5 | `logs.py` | 196 | 控制台 + 滚动文件 + 内存环缓冲、过滤查询 | `tracing` + 自定义 Layer | ★★ | 2.0 |
| 6 | `throttle.py` | 170 | 源站限流退避（5s→300s） | `tokio` 定时 + 原子状态 | ★★ | 1.5 |
| 7 | `config.py` | 950 | YAML 加载、env 覆盖、校验、写回、重载 | `serde_yaml` + 手写覆盖逻辑 | ★★★ | 4.5 |
| 8 | `state.py` | 822 | SQLite 四表、43 个方法、迁移 | `rusqlite`（bundled）+ 单连接串行 | ★★★ | 4.0 |
| 9 | `auth.py` | 301 | PBKDF2 密码、HMAC cookie、登录限速 | `pbkdf2` `hmac` `sha2` + axum middleware | ★★ | 2.0 |
| 10 | `links.py` | 891 | 直链台账、解析、连接闸门、`host_map` 改道 | `reqwest` + registry + gate | ★★★★ | 5.0 |
| 11 | `probe.py` | 383 | ffprobe 调用、可中断、错误归因 23 条文案 | `tokio::process` + 字符串分类 | ★★★ | 3.0 |
| 12 | `frames.py` | 430 | ffmpeg 抓帧、JPEG 校验、海报/背景图合成 | `tokio::process` + `image` | ★★★ | 4.0 |
| 13 | `picker.py` | 492 | 手动选帧：候选规划、缩略图缓存、客户端断开即杀 ffmpeg | `tokio` 取消令牌 + 并发上限 | ★★★★ | 4.0 |
| 14 | `thumbs.py` | 156 | 缩略图磁盘缓存、per-file 锁、TTL 清扫 | `image` + 文件锁/缓存 | ★★ | 1.5 |
| 15 | `folderart.py` | 220 | 文件夹封面压字、16:9 裁切 | `image` + `ab_glyph`/文本排版 | ★★★ | 3.0 |
| 16 | `mediaserver.py` | 609 | Emby/Jellyfin 探活、扫库、刷新图片 | `reqwest` | ★★★ | 4.0 |
| 17 | `watcher.py` | 349 | 实时监听、静默聚合、事件过滤 | `notify` + debounce | ★★★ | 2.5 |
| 18 | `scheduler.py` | 546 | 自动化规则、定时/实时触发、持久化 | `tokio::time` | ★★★ | 3.5 |
| 19 | `worker.py` | 813 | 单条刮削管线、队列、暂停/取消、失败汇总 | `tokio` 任务编排 | ★★★★ | 6.0 |
| 20 | `web.py` | 2966 | 55 条路由、鉴权、静态文件、聚合 DTO | `axum` + `serde` | ★★★★ | 11.0 |
| | **模块小计** | **11,228** | | | | **64.8** |

### 工程配套（不在上表内）

| 项 | 人日 | 说明 |
|---|---:|---|
| 工程骨架与共享类型 | 2.0 | Cargo 工作区、错误类型、DTO、时间/字节格式化 |
| 契约基线 | 3.0 | 录制 Python 全量响应快照；同一份前端 + 回归脚本对两套服务跑 |
| 镜像与 CI | 2.0 | 多架构静态链接、`Dockerfile`、Docker Hub/GHCR 双发 |
| 实网联调 | 5.0 | 飞牛上 115 真实直链、Emby 刷新、暂停/取消、选帧断连 |
| 缓冲 | 4.0 | 约 6% |
| **合计** | **约 81 人日** | 单人约 16–17 周；两人并行约 9–11 周（web/worker 与媒体管线可拆分） |

### 建议节奏

1. **阶段一（约 17 人日）** 地基：`specs` `nfo` `media` `logs` `throttle` `state` `auth` `config` + 契约基线。产出可启动、可登录、能读老库的骨架。
2. **阶段二（约 30 人日）** 媒体管线：`links` `probe` `frames` `picker` `thumbs` `folderart` `mediaserver` + `worker`。沙盒直链跑通单文件刮削与选帧。
3. **阶段三（约 15 人日）** 自动化与接口：`watcher` `scheduler` `web`。前端零改动接上全部 55 条路由。
4. **阶段四（约 19 人日）** 工程化与实测：镜像、双跑比对、飞牛实网验证、发布 `v2.0.0`。

## 三、高风险点与对策

1. **`web.py` 的响应细节**：55 条路由里大量聚合字段和中文状态文案，回归脚本逐字断言。
   对策：先录制每路由的真实响应作为 golden fixture，Rust 侧做序列化对比，再跑现成 44 个脚本。
2. **暂停 / 取消 / 断连的“立刻杀掉子进程”**：`probe` `frames` 用轮询杀 ffprobe/ffmpeg，`picker` 在客户端断连时也要杀。
   对策：`tokio::process::Command::kill_on_drop(true)` + 显式 abort，单独写 4 个并发取消用例实测（不能只看单测）。
3. **异步下的共享状态**：Python 是全局锁 + 单 SQLite 连接；Rust 里跨 `.await` 持锁会死锁。
   对策：`rusqlite` 全部放 `spawn_blocking`，内存态用 `tokio::sync::Mutex`/原子量，连接闸门用信号量。
4. **图片产出观感差异**：Pillow 的 LANCZOS 缩放、JPEG 质量、字体排版与 `image`/`ab_glyph` 不会逐像素一致。
   对策：固定测试源，两版产物并排比对；只要求肉眼一致，不追像素相等。
5. **`notify` 与 `watchdog` 行为差异**：飞牛挂载上的事件语义不同，实时监听本就有降级路径。
   对策：保留“定时兜底”为默认，实网验证事件触发；不通过就退回轮询，不算阻塞。
6. **`config.py` 的 env 覆盖与写回**：大小写、`host_map` 这种含点号/冒号的键、保存时字段顺序。
   对策：20 条左右的配置用例照搬现有行为，写回后的 yaml 与原文件 diff 对比。
7. **115 实网验证不可模拟**：限流与直链解析只能真环境跑。
   对策：老库副本 + 新服务另起端口（6670）在飞牛并行，产出写到临时目录比对，确认无误再切正式端口。

## 四、上线与回退

- 新二进制单独镜像 tag（`v2.0.0-rs`），**不覆盖** `v1.3.0` 旧镜像。
- 飞牛上先用 `/config` 的副本、备用端口跑一轮扫描 + 刮削 + 刷新 + 选帧；通过后停旧容器、按原挂载重建。
- 数据库结构完全兼容，回退只需换回旧镜像，不丢数据。
- 若中途放弃：已完成的模块（config / state / auth / probe 分类 / links 台账）可独立保留为工具库，沉没成本可控。

## 五、是否值得做（一句话）

若目标是**省 NAS 内存、去掉 Python 运行时、长期维护省心**，值得做，约 80 人日；
若只是想解决刮削慢或限流，瓶颈在 115 和外网带宽，换语言不改善，应先做针对性优化。

## 六、阶段一落地记录（已完成）

代码在 `rust/`，包名 `strm-scraper-rs`（版本 `2.0.0-dev`，工具链 `x86_64-pc-windows-gnu` + MinGW，可跨平台编译）。

已实现模块：`specs` `throttle` `logs` `media` `probe`（数据模型）`nfo` `auth` `config` `state` `web`（最小路由集）及 `main` 入口。
已跑通接口：`/api/health`、`/api/auth-info`、`/api/login`、`/api/logout`、`/api/account`（GET/POST）、`/api/status`（骨架快照）、`/api/items`、`/`、`/login`。
登录态、`config.yaml` + `WS_*` 环境变量覆盖、SQLite 四表（含老库自动补列与索引）、PBKDF2/HMAC 令牌均与 Python 版互通。

验证方式：

- `cd rust && cargo test --lib`：53 项单元测试（含 Python 生成的密码记录与令牌夹具）。
- `python tools/check_rust_phase1.py`：启动 Rust 进程，用 Python 纯模块与老库夹具做标准答案；50 项检查覆盖登录/账号、跨语言令牌、`/api/items` 逐字段对比、`/api/status` 字段集、限流与老库迁移。

阶段一有意留空：扫描/刮削/媒体服务器/自动化（`/api/status` 当前返回空闲骨架值），以及其余约 43 条路由，按计划在阶段二、三接入。

## 七、阶段二落地记录（扫描与刮削）

已实现模块：`links` `probe` `frames` `worker`，并在 `web` / `main` 接入任务控制。

- `links.rs`：直链台账（`strm_links`）、`host_map` 改道、FIFO+令牌桶+并发上限请求闸门（撞限流降 1 路冷却、连续成功回升）、失败分类（throttle / permanent / transient）与指数退避抖动、刷新钩子预算。
- `probe.rs`：ffprobe 调用（可中断轮询、超时杀进程、闸门领票）、ffprobe JSON 解析、错误归因文案（含原始报错片段）。
- `frames.rs`：ffmpeg 抓帧（`-ss` 前后快慢定位、`width` 缩放、JPEG 头尾校验）、采样点均匀挑选、多帧清晰度评分（亮度 + FIND_EDGES 方差）与兜底秒点、海报 crop/blur/gradient、背景图/缩略图、2:3 与 16:9 尺寸校正。
- `worker.rs`：单条刮削管线 `process`、扫描登记（全量/增量/勾选、产物齐全跳过/复用、失败到期重排、缺失产物补刮）、并发队列、暂停/继续/取消（立即杀 ffmpeg、进行中条目退回 pending）。
- `web.rs` 新增：`/api/task/start|pause|resume|cancel`、`/api/scan`、`/api/stop`、`/api/retry-failed`、`/api/redo`、`/api/links`；`/api/status` 改为读取真实 Runner 快照。

验证方式：

- `cd rust && cargo test --lib`：70 项单元测试全部通过（含 `links` 闸门/改道/退避、`probe` 解析与错误文案、`frames` 清晰度与出图尺寸、`worker` 扫描/跳过/失败路径）。
- `python tools/check_rust_phase2.py`：70 项端到端检查全部通过。脚本用 MinGW 编两个伪 ffprobe/ffmpeg，跑真实 Rust 进程：扫描登记 → 队列 → 探测 → 采样抓帧 → 出图 → NFO → 状态/台账回写；NFO 与 Python `nfo.build_nfo` 逐字比对，产物尺寸 1000×1500 / 1920×1080 / 1000×562 核对；覆盖产物齐全跳过、已删记录不复活、永久失败不重试、手动重试累计 attempts、暂停中断后退回 pending 并可继续完成、取消作废结果并次日续跑。
- `python tools/check_rust_phase1.py`：50 项既有检查回归通过。

阶段二尚未接入（后续批次）：`picker`（手动选帧）、`thumbs`（缩略图缓存）、`folderart`（文件夹封面）、`mediaserver`（Emby/Jellyfin 刷新）、`watcher` / `scheduler`（自动化与实时监听），以及网页剩余文件管理 / 设置 / 日志等路由。

## 八、阶段二续：手动选帧（picker）落地记录

已实现模块：`picker`，并在 `web` / `main` 接入选帧路由与状态。

- `picker.rs`：候选帧规划（片长 3%–92% 均匀铺点、短片落点压缩去重、无时长退固定点）、ffprobe 结果缓存（10 分钟，key 含文件修改时间）、抓帧磁盘缓存（sha1 命名与 Python 同算法、缓存命中刷新时间戳、每写 25 张清理过期/超量）、同秒原图直接缩放复用、取景框裁切缓存（`c_<sha1>.jpg`）、来源并发闸（3 路起，12 秒内连续 2 次失败降为单路冷却 60 秒、连续 8 次成功回升）、全局 4 槽 + 缩略图 3 槽的两级配额、主帧「后来者接管」登记表、指定帧重出海报/背景图/缩略图（支持取景框与 `crop_for` 作用范围）。
- `web.rs` 新增：`/api/frames/plan`、`/api/frames/frame`（`t` / `width` / `crop` / `fast` / `sid`，支持 `fast` 缩略图通道与取景框预览，客户端断开或被接管时通过 `Drop` 守卫置位取消信号）、`/api/frames/apply`、`/api/frames/auto`。错误码与 Python 对齐：探测失败 400、抓帧失败 504、链接闸门排队满 429（带 `Retry-After: 3`）、取消/被接管 499（空响应）、路径越界 403 / 不存在 404 / 参数错误 400 或 422。`apply` 会补建任务记录、`mark_ok`、写入 `frame_at` 并回写文件签名，后续整轮重刮按手选位置抓帧。
- 选帧缓存目录为 `state.db` 同级的 `framecache/`，与 Python 版共用同一套缓存文件名。

验证方式：

- `cd rust && cargo test --lib`：77 项单元测试全部通过（新增 `picker` 7 项：候选点、取景框解析、缓存键与 Python 同哈希、来源闸门降级/恢复、裁切与缩放复用、接管登记表）。
- `python tools/check_rust_phase2_picker.py`：74 项端到端检查全部通过。脚本用带调用日志的伪 ffprobe/ffmpeg 跑真实 Rust 进程：`plan` 字段与候选点逐项对照 Python、探测缓存只调一次 ffprobe；抓帧缓存文件名/内容/命中刷新、`reuse_full` 缩放不调 ffmpeg、取景框预览裁切尺寸与缓存名对照 Python；`apply` 产物尺寸、默认 kinds、取景框三种 `crop_for` 文案、新建记录与标题保留、错误入参；`auto` 清零 `frame_at`；删海报后全量重刮按 `-ss 30.000` 抓帧并保留手选位置；同 `sid` 新主帧接管旧请求（旧请求 <2 秒内返回 499）。
- `python tools/check_rust_phase1.py`（50 项）与 `python tools/check_rust_phase2.py`（70 项）回归通过。

阶段二尚未接入：`thumbs`（列表缩略图缓存）、`folderart`（文件夹封面）、`mediaserver`（Emby/Jellyfin 刷新；`apply` 的刷新提示暂不触发）、`watcher` / `scheduler`（自动化与实时监听），以及网页剩余文件管理 / 设置 / 日志等路由。

## 九、阶段二续：缩略图缓存（thumbs）落地记录

已实现模块：`thumbs`，并在 `web` / `main` 接入图片与缩略图路由。

- `thumbs.rs`：源图指纹（`路径|mtime_ns|字节数`，Windows 上 `SystemTime` 底层为 100ns FILETIME，转 Unix 纳秒与 Python `st_mtime_ns` 一致）、缓存文件名（sha1 前 20 位 + `.jpg`，与 Python 版同算法共用 `thumbs/` 目录）、宽度夹取 16～512、原图不比目标宽度宽时直出原图、按输出文件名加锁去重、JPEG 82 质量重采样（高度用银行家舍入对齐 Python `round`）、每写 50 张按 14 天 TTL 与 2000 张上限清扫、缓存命中刷新 mtime、临时 `.part` 文件原子替换、失败落回原图。
- `web.rs` 新增：`GET /api/files/image`（`path` / `kind=poster|fanart|thumb` / `w`，按 strm 推产物路径；原图或缩略图，`Cache-Control: private, max-age=86400`）与 `GET /api/files/art-image`（媒体库内任意 `.jpg/.jpeg/.png/.webp`，按扩展名给媒体类型，PNG 传 `w` 时压成 JPEG）。参数错误 422、路径越界 403、相对路径 400、产物/图片不存在 404，未登录 401。
- `main.rs`：装配 `ThumbCache`，缓存目录为 `state.db` 同级 `thumbs/`，与 Python 版共用。

验证方式：

- `cd rust && cargo test --lib`：84 项单元测试全部通过（新增 `thumbs` 7 项：Python 哈希夹具、零宽度与缺文件退回原图、缩放与缓存命中、原图较小直出、坏图兜底、并发共用一个缓存文件、过期清扫）。
- `python tools/check_rust_phase2_thumbs.py`：47 项端到端检查全部通过。真实 Rust 进程 + Pillow 造图：鉴权与参数校验；原图字节与响应头；缩略图尺寸 96×144 / 144×81 / 64×36 / 512×768；缓存文件名按 Python 指纹公式核对；Python 预生成缓存 Rust 复用且字节一致、Rust 生成缓存 Python 认同一路径；命中刷新 mtime；原图较小不生成缓存；源图更新后自动换新缓存；`art-image` 的 JPG/PNG、原图/缩略图、媒体类型与 404/403；8 路并发只落一个缓存文件。
- `python tools/check_rust_phase1.py`（50 项）、`python tools/check_rust_phase2.py`（70 项）、`python tools/check_rust_phase2_picker.py`（74 项）回归通过。

阶段二尚未接入：`folderart`（文件夹封面；`/api/files/art-candidates`、`art-pin` 等路由随它一起）、`mediaserver`（Emby/Jellyfin 刷新）、`watcher` / `scheduler`（自动化与实时监听），以及文件管理其余路由（列表、删除、重命名、设置页、日志页等）。

## 十、阶段二续：文件夹封面（folderart）落地记录

已实现模块：`folderart`，并在 `web` 接入三条文件夹封面路由。

- `folderart.rs`：
  - 渲染：`safe_stem`（非法字符替换、结尾点/空格清理、超长截断、空名退 `folder`）、源图加载转 RGB（支持 JPEG/PNG/WebP）、超宽缩到 1200（高按银行家舍入）、`_trim_band`（裁底部 16% 旧名字条）、`_crop_backdrop`（偏上 42% 居中裁 16:9）、底部渐变名字条 + 自动字号（12 起逐档试装，装不下截断加省略号）+ 白色文字黑色描边（`ab_glyph` 字形光栅化 + 圆盘描边膨胀）、JPEG 90 编码；字体候选与 Python 一致（微软雅黑 Bold → 文泉驿 → Noto → DejaVu），没有可用字体时返回 `None` 让调用方退到只转码。
  - 文件辅助：`is_derived_poster`、`own_art_names`、`legacy_nfo`（只认只有 title/sorttitle 且 sorttitle 等于目录名的旧 NFO）、`redundant_art`（只删与正本字节完全一样的 `backdrop.jpg` / `<目录名>-poster.jpg` / `<目录名>-fanart.jpg`）、`first_poster`（BFS 60 层上限，优先 `-poster.jpg`，跳过本层产物和衍生物）、`poster_candidates`（BFS 200 目录上限、正片海报 rank0 优先于子目录 folder 类 rank1，同 rank 按深度、名字排序，最多 120 条）、`current_art_source`（按字节反查）、`tree_stats`（后序一次扫完整棵树，4000 目录预算 / 深度 12 上限）、`chain_to_root`、`write_folder_art`（三份产物要么齐要么整体重画；已齐且非 force 只做清理；源图是本层旧封面时先裁旧名字条；压不上字退只转码；坏图一个字节不写；写入失败与清理计数）。
- `web.rs` 新增：`POST /api/files/folder-poster`（`dirs` / `paths` / `force`，只补 `total>0 && own==0` 且不是扫描根的中间层；向上补到扫描根下一层；指定封面优先、失效退回自动挑；空目标与各类汇总文案与 Python 逐字一致）、`GET /api/files/art-candidates`（候选列表与 `pinned` / `current` / 提示文案）、`POST /api/files/art-pin`（指定、换指定、取消指定并立即重画、落库 `folder_art`；坏图 400、文件夹外 403、非图片 400、目录不存在 404）。媒体服务器通知在阶段三接入 `ServerPool` 前按「未配服务器」文案返回。
- 依赖：新增 `ab_glyph`（字体光栅化）；`image` 增加 `webp` 特性。
- 路径比较与落库键：先 `canonicalize`（去 `\\?\` 前缀）再与扫描根比对；`folder_art` 表键仍走 `norm_path_key`（Windows 小写），与列表、items 的 `folder_pin` 一致。

验证方式：

- `cd rust && cargo test --lib`：96 项单元测试全部通过（新增 `folderart` 12 项：`safe_stem` 规则、缩放/裁边/背景裁切尺寸、只转码永远是 JPEG、封面/背景出图尺寸、渐变条与白字黑描边、首张海报选择与衍生物排除、候选排序与字段、写入与旧文件清理、坏源图/PNG 源图、指定源重画、树统计与链条、旧 NFO 判定）。
- `python tools/check_rust_phase2_folderart.py`：74 项端到端检查全部通过。真实 Rust 进程 + Pillow 造图：鉴权与 400/403/404/422；只补中间层、直接放视频层不补；产物尺寸与 Python `render_cover` / `render_backdrop` 逐项对照（800×1200 / 800×450、600×900 / 600×338）；已就绪跳过且不重写；旧版 NFO 与字节相同的多余副本被清理、用户自己的图不动；force 重画；指定封面优先并在失效后退回自动挑；选底层文件向上补到扫描根下一层；无源图 / 空目标 / 越界计数文案；候选排序与字段；指定 / 换指定 / 取消指定；源图为本层旧封面时裁旧名字条后重画（800×1008 与 Python `encode_jpeg(crop_band=True)` 对照）；坏图不覆盖旧封面且不改记录；坏图、非图片、跨目录、库外、不存在图片的错误码；取消指定无源图的专用提示；候选图 `art-image` 预览。
- `python tools/check_rust_phase1.py`（50 项）、`check_rust_phase2.py`（70 项）、`check_rust_phase2_picker.py`（74 项）、`check_rust_phase2_thumbs.py`（47 项）回归通过。

阶段二尚未接入：`mediaserver`（Emby / Jellyfin 刷新；folder-poster / art-pin 的 `notified` 暂固定 0）、`watcher` / `scheduler`（自动化与实时监听），以及文件管理其余路由（列表、删除、重命名、设置页、日志页等）。

## 十一、阶段二续：媒体服务器联动（mediaserver）落地记录

已实现模块：`mediaserver`，并在 `web` / `main` / `worker` 接入全部联动点。

- `mediaserver.rs`：
  - `MediaServerClient`：三种鉴权写法（`Authorization: MediaBrowser Token="..."` → `X-Emby-Token` → `?api_key=`）依次尝试并记住可用方式；401/403 归为鉴权失败并换下一种，全部失败输出「鉴权失败：… 三种认证头都试过」；超时 / 连不上 / SSL 证书校验失败分别给出可读原因。
  - `detect_kind`（`/System/Info/Public` 识别 Emby / Jellyfin，识别不了退 Jellyfin）、`info` / `test`、`map_path`（统一正斜杠，支持 Windows 反斜杠做前缀替换）。
  - `path_index`：每页 500 条拉 `Movie,Episode,Video,MusicVideo`，同时登记原路径与去掉 `.strm` 两种键；不带图片状态的索引可短时复用（≤8 条路径时 30 秒；批量刷新与回查永远拉新鲜索引）。
  - `refresh_item`：body 与 query 同写 `MetadataRefreshMode=Default` / `ImageRefreshMode=Default` / `ReplaceAllMetadata=false` / `ReplaceAllImages=false`（绝不下发替换所有图像）；`scan_library` 并清索引缓存；`notify_dirs` 走 `/Library/Media/Updated`。
  - `refresh_paths`：同一条目被多条路径命中只刷一次、最多 6 路并发（`pause` 可限速）、缺失前 50 / 失败前 20、`文件名: 原因` 失败条目与缺失提示日志；`audit_images` 回查海报状态。
  - `ServerPool`：启用服务器列表、客户端与 60 秒连通状态缓存、`snapshot` / `test_all` / `refresh`（含回查、扫描、目录标脏）/ `scan_all` / `notify_dirs`。
- `worker.rs`：`Runner` 增加 `set_on_refresh` 钩子，一轮刮削结束且未取消时把本轮真正刮到的路径交给 `ServerPool::refresh`（失败只记日志，不影响刮削结果）；`main.rs` 装配 `ServerPool`、启动时探活并打印「未配置媒体服务器，只生成文件」。
- `web.rs`：
  - `AppState` 新增 `servers: Arc<ServerPool>` 与 `manual_refresh: Arc<Mutex<ManualRefresh>>`；`/api/status` 的 `servers` 改为真实快照，`refresh` 反映手动补图后台进度。
  - 新增 `GET /api/servers`、`POST /api/servers/test|scan|refresh`（`limit` 1–5000；无启用服务器 / 无记录 / 重复点击 409 文案与 Python 对齐；手动补图后台线程完成后把文件所在目录去重排序取前 300 个再标脏）。
  - `POST /api/frames/apply`：默认（`refresh` 未传或为真）且有启用服务器时后台刷新该文件，文案追加「，正在通知媒体服务器刷新」。
  - `POST /api/files/folder-poster`：写入成功或「跳过但清理了旧版 NFO / 多余副本」的层记入 `touched`；有启用服务器时 `notified = len(touched)` 并后台 `notify_dirs`，文案后缀区分「；已通知媒体服务器重扫这些目录」与「；Emby / Jellyfin 里刷新元数据后生效」。
  - `POST /api/files/art-pin`：指定 / 恢复自动后同步 `notify_dirs([dir])`，`notified` 取成功服务器数，文案落到「并已通知媒体服务器重扫这一层」或失败 / 未配服务器提示。

验证方式：

- `cd rust && cargo test --lib`：108 项单元测试全部通过（新增 `mediaserver` 12 项：鉴权回退与记忆、三种写法全拒文案、类型识别、路径映射、刷新参数与同条目去重、分页与缓存、目录通知、回查、连通缓存与失败、刷新/回查/扫描）。
- `python tools/check_rust_phase2_mediaserver.py`：67 项端到端检查全部通过。真实 Rust 进程 + 假 Emby（正常 / 密钥错误 / 连不上三台）：未登录 401、状态字段与 60 秒缓存、强制复测、媒体库扫描；手动补图进度 / 409 / 同条目去重 / 缺失与失败统计 / 刷新参数 / 索引缓存复用与扫描后作废；folder-poster 写入与只清理层通知、已就绪跳过不通知；art-pin 指定与恢复自动同步通知；选帧后台刷新与 `refresh=false`；扫描刮削结束后自动刷新钩子；未配置服务器进程的各类文案。
- 回归：phase1（50）、phase2（70）、picker（74）、thumbs（47）、folderart（74）全部通过。

阶段二尚未接入：`watcher` / `scheduler`（自动化与实时监听），以及文件管理其余路由（列表、删除、重命名、设置页、日志页等）；设置页保存服务器配置后调用 `ServerPool::reset_cache` 与 `/api/config` 密钥脱敏一并在阶段三接入。

## 十二、阶段二续：自动化（watcher / scheduler）落地记录

已实现模块：`watcher`（实时监听）与 `scheduler`（定时调度），并在 `web` / `main` 接入自动化接口与启动流程。至此阶段二（扫描刮削、picker、thumbs、folderart、mediaserver、自动化）全部收口。

- `watcher.rs`（依赖 `notify = "8"`）：
  - 全局唯一 `RecommendedWatcher`，按目录引用计数共享 watch（多任务同目录只 watch 一次）；后台线程收事件后只做过滤与入队，不阻塞事件循环。
  - 事件过滤：忽略 `Access`、目录创建/删除、目录路径、`is_dir()`；只认 `is_media_file` 且扩展名在 `scan.extensions` 内；重命名只认目标路径；路径统一走 `norm_key`（绝对路径、`..` 词法消解、Windows 小写化与分隔符统一）后按 `base + sep` 做前缀匹配。
  - 自检探针：每个目录写 `.strm-watch-probe-{8hex}.tmp` 等事件（默认 6 秒，测试可缩短），按目录分桶的 `Signal`（`Mutex<bool>` + `Condvar`，按 deadline 循环等待）；同目录共享一次自检；收不到事件则标记降级、`stop_watch` 并给出与 Python 对齐的文案。
  - 防抖：按任务静默 `debounce_sec` 秒（默认 60、夹取 10～900）后把累积路径整批交给回调；入队失败（上一轮还在跑）退回 pending 并 30 秒后重试；`state(task)` 暴露 `active / checking / pending` 给前端。
  - API：`sync(tasks)`、`state(task_id)`、`states()`、`stop()`、`available()/unavailable_reason()`。
- `scheduler.rs`：
  - 任务持久化在 `state.db` 的 `meta` 键 `auto_tasks`（JSON 数组），不写回 `config.yaml`；字段与 Python 对齐（`id / name / scope / interval_minutes / full / enabled / debounce_sec / keep_watch / next_run / last_run / last_result / runs / created`）。
  - `Scheduler` 用 `Arc::new_cyclic` 把弱引用交给 `Watcher` 批次回调；1 秒 tick 线程（条件变量等待，停止时立即可唤醒）：`settle`（把上一轮成功/失败数写回上次触发任务）→ 到期任务派发（`busy` 时 `_reschedule` 顺延）。
  - `fire`：非空 `scope` 只 `scan_rows` 递归该目录并只处理范围内路径（`register_ready=false` 避免复活已删任务）；空范围跑全库；写入 `runs / last_run / last_result` 并顺延 `next_run`；实时触发的 `fire_files` 以 `mode == "full"` 决定 force。
  - `_new_or_changed` 去重：文件不存在忽略；无记录按产物齐全与否分组（齐全的只记日志不登记）；有记录且 `status in (ok, skipped)` 且 size/mtime 相同（差值 < 1 秒）跳过。
  - `save` 校验与 Python 文案逐字对齐（间隔 5～10080 分钟、执行方式增量/全量、容器内绝对路径、必须在媒体库根范围内、静默 10 秒起且为整数秒、间隔整数分钟等）；默认任务名取目录名；间隔不变不重算 `next_run`；`next_run` 按 `now / last_run + interval` 规则计算。
  - 兼容旧配置：`meta.interval_minutes >= 5` 首次启动迁移为一条「全部媒体库」全量任务并记迁移日志；停用任务清空 `next_run`。
  - `autostart` 开关写回 `config.yaml` 的 `scan.autostart`；`status()` 输出 `count / enabled_count / enabled / autostart / next_run / running_task / watch_available / watch_reason / watch_count / busy / now`。
- `worker.rs`：新增 `succeeded()` / `failed()` 读取，供调度器 `settle` 写回本轮结果。
- `web.rs`：
  - `AppState` 新增 `scheduler`；`/api/status` 的 `schedule` 改为 `scheduler.status()`，`autostart` 取真实开关。
  - 新增路由：`GET /api/automation`、`GET /api/automation/browse`、`POST /api/automation/save|delete|toggle|run|autostart`。
  - `browse`：`resolved_roots / resolved_within_roots / items / parent / inRoot`；跳过 `.` 开头与 `folderart::SKIP_DIR_NAMES`，小写排序、最多 500 项；越界 403、相对路径 400、目录不存在 404。
  - 自动化页 payload 对齐：`ok / message / tasks / roots / status / autostart`，`status.next_text` 由 `when_text` 生成「MM-DD HH:MM（N 分钟后）」；错误统一 `{"detail": "..."}`。
- `main.rs`：
  - 启动时装配 `Scheduler`；`scan.autostart && mode != manual` 时按 `decide_full`（full / incremental / auto 读 `first_run_done`）自动开始首轮并记日志；否则提示需手动开始或无任务。
  - `no_web` 与网页分支均启动调度器；网页分支打印「自动化已启用：N 条任务（网页「自动化」页可改）」；优雅退出时 `scheduler.stop()` 后再停 worker。
  - 帮助文案标题与包含列表补上自动化调度，并说明设置页、日志页与文件管理其余路由在后续批次接入。

验证方式：

- `cd rust && cargo test --lib`：120 项单元测试全部通过（新增 `watcher` 6 项：路径归一化、目录集合与范围收窄、自检+防抖+扩展名过滤、探针失败降级并移除监听、多目录探针隔离、任务同步停用与范围外忽略；新增 `scheduler` 7 项：旧间隔迁移、保存校验与归一化、任务落 `meta` 且重启状态干净、范围触发只碰范围内并报告空范围、实时入队去重与孤儿复用、到期派发与结果回写）。
- `cargo build`：构建成功，无警告。
- `python tools/check_rust_phase2_automation.py`：92 项端到端检查全部通过。真实 Rust 进程 + 伪 ffmpeg/ffprobe（含 3 秒慢任务）：空状态与 `/api/status` 接线；`browse` 排序/跳过/越界/相对/不存在；9 项参数校验文案与状态码；任务 CRUD、默认名、落库 `meta.auto_tasks`、下次时间重算与停用/启用；立即执行范围扫描、settle 结果回写、空范围提示；慢任务运行中再次触发跳过并顺延；实时监听自检通过、探针无残留、成批入队、非媒体不触发、删任务后不再触发；`autostart` 写回 `config.yaml`、重启恢复任务/计数/下次时间、自动首轮；日志断言；旧配置 `interval_minutes=30` 迁移为「全部媒体库」全量任务。
- 回归：phase1（50）、phase2（70）、picker（74）、thumbs（47）、folderart（74）、mediaserver（67）全部通过。`check_rust_phase2_mediaserver.py` 的 [7] 原本依赖「测试跑得够慢」让 30 秒索引缓存过期，属于时序竞争；现改为开始 [7] 前若索引缓存未过期则等到过期，断言不再受运行速度影响。

阶段二已全部收口。后续（阶段三）：设置页保存与 `/api/config` 脱敏（含保存服务器配置后调用 `ServerPool::reset_cache`）、日志页、文件管理其余路由（列表、删除、重命名等）。

## 十三、阶段三续：设置页保存与 /api/config 脱敏落地记录

已实现配置热更新基础设施与设置页接口，并在 `web` / `main` / 各运行组件接入。

- `config.rs`：新增 `SharedConfig`（`Arc<RwLock<Arc<Config>>>` 句柄，`load()` 取当前快照、`replace()` 整份替换），实现 `From<Config>` / `From<Arc<Config>>`，各模块改为持有同一个句柄；下一次读取即新配置，无需重启。
- 运行组件接入 `SharedConfig`：
  - `worker.rs`：`Runner::new` 接受 `impl Into<SharedConfig>`；快照 / 扫描 / 缺产物检查 / drain / 单条处理按次取当前配置。
  - `picker.rs`：`FramePicker` 的抓帧超时、探测超时与出图参数按次读取。
  - `scheduler.rs`：`Scheduler` 的范围校验、扩展名、旧间隔迁移都读共享配置；`autostart` 去掉独立原子量，直接读配置并写回 `config.yaml`；`reconfigure(false)` 保持不变。
  - `watcher.rs`：监听根目录与扫描扩展名按次读取。
  - `mediaserver.rs`：`ServerPool` 的启用服务器列表读共享配置，`reset_cache()` 清空客户端与 30/60 秒状态缓存。
  - `main.rs`：启动加载后包成 `SharedConfig`，同一句柄交给 `ServerPool` / `Runner` / `Scheduler` / `FramePicker` / `AppState`。
- `web.rs` 新增：
  - `GET /api/config`：返回完整生效配置（含 `source` / `migration_notes`）；`servers[].api_key` 长度 > 12 显示前 6 + 「…」 + 后 4，≤ 12 且非空显示「已配置」，空保持空；`links.refresh_token` 非空显示「已配置」；响应不出现任何密钥明文。
  - `GET /api/settings`：`config_file / config_exists / scan / scrape（含 images 摘要）/ links（含 host_map，不含 refresh_token）/ servers（api_key 恒空 + has_key）/ account`，字段与 Python `_settings_payload` 对齐。
  - `POST /api/settings`：逐项校验（目录绝对路径与至少一个、扫描 / 刮削 / 115 各数字字段整数与范围、扫描模式 / 定时方式 / 海报模式 / 覆盖策略枚举、`servers` 列表与启用必填、地址协议、路径映射格式、服务器超时 5–300），任一失败 400 `{"detail": ...}` 且不改内存与文件；通过后 `validate()` 取 notes → 写回 yaml（注释头与 Python 一致）→ 替换共享配置 → `links::configure` → `ServerPool::reset_cache()` → `Scheduler::reconfigure(true)`；返回设置页结构并附 `schedule / message / notes`，海报模式变化追加「已生成的海报不会自动重画…开始重刮」提示，写文件失败时文案改为「设置已在本次运行生效，但写文件失败：…」。
  - 服务器保存语义与 Python 对齐：留空 `api_key` 按同名沿用旧密钥、名称缺省 `{kind}-{n}` 并去重、`url` 去尾斜杠、`path_map` 去空白键、`refresh_after / verify_after` 缺省 true、`scan_after / insecure` 缺省 false、`timeout` 缺省 30。
  - `links.host_map` 只收 `host[:port]=地址`：键去空白转小写，空值或键里带 `://` 的丢弃。
- `main.rs`：帮助文案与启动日志补上设置页与配置脱敏。

验证方式：

- `cd rust && cargo test --lib`：123 项单元测试全部通过（新增 `web` 3 项：密钥打码按字符数、`as_int_range` 文案与宽松整数解析、设置部分更新与服务器密钥沿用 / 校验失败不改 draft）。
- `cargo build`：构建成功，无警告。
- `python tools/check_rust_phase3_settings.py`：80 项端到端检查全部通过。真实 Rust 进程 + 假 Emby + 临时 config.yaml：未登录 401；GET /api/settings 全字段与 has_key；GET /api/config 长 / 短 / 空密钥与 refresh_token 脱敏且无明文；35 项参数校验文案且失败后内存与文件均未改；保存成功验证目录去重规范化、部分更新、服务器旧密钥沿用 / 新服务器默认值 / 地址去尾斜杠、host_map 清洗、海报模式提示、yaml 落盘内容；立即生效验证 /api/status 的并发 / 模式 / 间隔 / images、/api/links 闸门参数、/api/automation 目录收窄后任务标「监控目录已不在媒体库内，等改设置」与重排日志、ServerPool 清缓存后 /api/status 与 /api/servers 同步新列表；重启后设置页、脱敏与自动化任务保留。
- 回归：phase1（50）、phase2（70）、picker（74）、thumbs（47）、folderart（74）、mediaserver（67）、automation（92）全部通过。

阶段三尚未接入：日志页（`/api/logs`、`/api/logs/file`、`/api/logs/download`）与文件管理其余路由（`/api/files` 列表、`/api/files/expand|delete|scrape` 等）。

## 十四、阶段三续：日志页、文件管理、任务树、单条刮削与直链台账落地记录

已实现阶段三剩余路由，Python 版 55 条 `/api` 路由全部接入，前端无需改动。

- `worker.rs`：
  - 新增 `SingleRuns`（`Mutex<HashMap<String, Arc<AtomicBool>>>`）：`claim(path)` 已在跑返回 `None`、`release`、`abort_all() -> usize`、`paths()`（排序）、`len()`、`is_empty()`；单条任务不进 `Runner` 状态机。
  - `Runner` 持有 `singles: Arc<SingleRuns>`；新增 `single_snapshot()`（`/api/status` 的 `single = {"count", "paths"}` 为真实值）、`abort_singles()`、`spawn_single(paths, force) -> Vec<String>`、`run_single`。
  - `spawn_single`：跳过已在跑、`status == "running"`、孤儿但产物齐全（`ensure` + `mark_skipped` 后 release）的文件；对无记录文件 `ensure` 登记；`mark_running` 后起线程 `run_single`。
  - `run_single` 调 `worker::process(&cfg, &target, frame_at, Some(abort), force)`：未完成时 release；`Aborted / ProbeAborted` → `reset_one`；`Deferred` → `defer_one(retry_delay(1, "transient"))`；失败记 `[单独失败] {stem60} | {reason}`（非 permanent 才退避）；跳过 `[单独跳过]`；成功 `mark_ok(size, mtime)` 并记 `[单独完成] {title60} | {elapsed:.1}s | 海报 … 背景 … NFO …`，然后 `refresh_servers`。日志来源 `"web"`，排队记 `[单独排队] {stem60} | {exc}`。
- `web.rs`：
  - **日志页**：`GET /api/logs`（`limit` 1–1000 默认 200、`level` 默认 DEBUG、`q`、`since >= 0` 默认 0；越界/非法 422 `limit 需在 1 到 1000 之间` / `since 需大于等于 0`；返回 `{logs, last_id}`）；`GET /api/logs/file`（`limit` 1–2000 默认 300，422 `limit 需在 1 到 2000 之间`；返回 `{path, lines}`）；`GET /api/logs/download`（`which == "errors"` 取错误日志否则主日志；缺失/非文件/读失败 → 404 `日志文件不存在（可能 log.dir 未配置或还没写）`；`text/plain; charset=utf-8` + `Content-Disposition`，纯 ASCII 用 `filename="…"`，否则 ASCII 替换并附 `filename*=UTF-8''…`）。
  - **文件管理**：`GET /api/files`（`path` 缺省取首个根，`resolved_within_roots` 失败 400 相对路径 / 403 越界，非目录 404 `目录不存在`；面包屑与 `parent`；目录行 `name,path,count,scraped,poster,own,art,subs,depth,pinned,pin_name,mtime`；文件行 `path,name,size,mtime,status(无记录 "new"),reason,title,duration,frame_at,dir_depth,folder_art,folder_pin,pin_name,artifacts`；目录永远在文件前、各自排序，`limit` 默认 500（1–2000，否则 422），文件超限标 `truncated`；`dir_summary` 栈扫描上限 5000，跳过 `.` 开头与 `folderart::SKIP_DIR_NAMES`）。
  - `POST /api/files/expand`：`dirs` 去空白滤空（空 → 400 `没有选中目录`），`recursive` 默认 true，`limit` 真值转 int 否则 5000；逐目录记错误 `{raw}：{detail}` / `{raw}：不是目录` / `{raw}：读取失败 {exc}`；DFS 扫到 `found.len() >= limit` 置 `truncated=True` 并 break；`found.sort()`；返回 `{ok, per, paths, count, truncated, message}`，`message` 为错误拼接或 `展开 {len(per)} 个目录，共 {total} 个 strm`。
  - `POST /api/files/delete`：`paths` 空 → 400 `没有选中文件`；`what` 数组非空过滤含 poster/fanart/thumb/nfo 的类型，全无效 → 400 `没有选中要删除的产物类型`，缺省/null 四类全选；`reset` 默认 true（重置进 `reset_many` 并计 `touched`）；逐条删除存在的产物计 `removed`，解析失败/删除异常进 `errors`；返回 `ok, removed, reset, errors[:5], message`（`已删除 {removed} 个产物文件` + 若重置 `，{touched} 条记录已重置，下次开始任务会重新生成`；`removed == 0 && errors 空` → `选中的文件本来就没有这些产物`）；日志 `文件管理：删除 {removed} 个产物，重置 {touched} 条记录`。
  - `POST /api/files/scrape`：`now` 真值或 `queued.len() == 1` → `spawn_single`，文案 `已开始重刮/已开始单独刮削 {n} 个文件{tail}` + `single: true`；`started` 空 → `ok: false, started: false, message: "这个文件正在执行中，等它跑完"`；全 ready → `选中的 {n} 个文件产物都齐了，不用重刮（要覆盖旧图就点「开始重刮」）`；全被拒 → `选中的 {rejected} 个文件不在媒体库目录里（或已经被移动/删除），刷新列表再看`；多条且 `runner.busy()` → `add_scope` 后 `已加入队列 {n} 个，{tip}{tail}`（tip 按暂停 / 顺带处理 / 收尾中区分）；否则 `runner.start(false, Some(queued), force, true)` → `已开始重刮选中的/已开始刮削选中的 {n} 个文件{tail}`；`tail = "，{ready} 个产物已齐全跳过"`；就绪判断 `force ? false : product_state(...)`，`ensure` 仅新 ready、`mark_skipped_many` 仅原状态非 ok/skipped、`reset_many(queued)`。
  - **暂停/取消联动**：`/api/task/pause` 与 `/api/task/cancel` 同时停批量与单条并合并文案：`已暂停；另有 {n} 个单条任务已中断并退回待处理` / `已中断 {n} 个单条任务，已退回待处理` / `已取消；另有 {n} 个单条任务已中断并退回待处理` / 原批量文案。
  - **任务列表分组 / 目录树 / 移除**：`GET /api/items/groups`（`limit` 默认 400，1–2000，422；`dir_groups` → `decorate_groups` 补 `rel/depth/folder_art/pinned/pin_name`；返回 `{groups, total, truncated: total >= limit, counts}`）；`GET /api/items/tree`（`dir_groups(..., 2000, ...)` → `decorate_groups` → `libs_of` 聚合各库 `dirs/total/ok/skipped/failed/pending/running/done/pct`；`root` 按 `norm_path_key` 匹配媒体库否则保留原值，缺省首个库；`kept = under_root(root)` 截断到 `limit` 后 `truncated = total >= limit`；`build_tree` 按 `rel` 拆链补中间层 `kind:"dir", hasItems:false`，叶 `kind = chain.len() == 1 ? "root" : "leaf"`，`rollup_tree` 回滚子树统计与 `dirs`；排序 `name/added/updated` 或默认 `(-running, -failed, -pending, path)`，`desc` 仅对前三种生效）；`POST /api/items/delete`（`paths` + `dirs` 的 `paths_in(dir, recursive)` 去重；空 → 400 `没有选中任务`；`running` 记录跳过计 `skipped`；`purge` 时删四类产物计 `purged`，库外路径只跳过磁盘不记错误；`store.delete(&removable)`；日志 `任务列表：移除 {removed} 条记录，删除 {purged} 个产物，跳过 {skipped} 条处理中`；文案含 `已从任务列表移除 {removed} 条`、`，删除 {purged} 个产物文件`、`，{skipped} 条正在处理已跳过`；记录全不在时按是否删了产物给 `这些任务不在列表里了，已删掉 {purged} 个产物文件` 或 `这些任务已经不在列表里了，刷新看看`）。
  - **直链台账**：`GET /api/links` 扩展为 `links::status()` + `ok: true` + `queue: {pending, retry_waiting, retry_due}`；`mask_url` 去 `user:pass@`、去路径与查询、`url` 字符数 > 12 留末 6 位否则尾空（无 `://` 或空 scheme → `***`）；`GET /api/links/list`（`limit` 默认 50，1–500 否则 422；`state` 过滤；返回 `{ok, items, total: len}`，`url` 打码）；`POST /api/links/retry`（`all` 真值 → `store.reset(&["failed"])` 文案 `已放回 {count} 个失败任务，仍按网盘节奏排队执行`；否则 `paths` 非空否则 400 `要给 paths 或 all=true`，`store.reset_many` 文案 `已放回 {count} 个任务，仍按网盘节奏排队执行`）；`POST /api/links/refresh`（缺 `path` 400 `缺少 path`；`links::refresh` 失败按 reason 映射 missing→404 / budget→429 + `Retry-After: 5` / disabled→503 / 其他 400；成功返回 `{ok: true, path, url, changed, state, message}`，`url` 打码，空 message 回退 `已刷新` / `刷新失败`）。
- `main.rs`：帮助文案与启动日志补上日志页、文件管理、任务树、单条刮削与直链台账，并注明 55 条 `/api` 路由已全部接入、无网页命令行模式（`--full/--once/--scan-only/--doctor`）尚未实现。

验证方式：

- `cd rust && cargo test --lib`：125 项单元测试全部通过（新增 `worker` 1 项：`SingleRuns` 占位互斥、路径快照与全量中断；新增 `web` 1 项：`mask_url` 与 `content_disposition` 与 Python 对齐）。
- `cargo build`：构建成功，无警告。
- `python tools/check_rust_phase3_files_logs.py`：160 项端到端检查全部通过。真实 Rust 进程 + 伪 ffmpeg/ffprobe（命令行含 `slow` 睡 3 秒）+ 双媒体库夹具：新路由未登录 401；日志环形缓冲级别/关键字/`since`/`limit` 与 422 文案、文件尾行、下载主日志/错误日志与 404 文案；`/api/files` 根与子目录字段、目录汇总、搜索、排序、`limit` 截断、相对/越界/不存在错误；`expand` 递归/非递归/多目录/截断/部分失败/全失败文案；`files/delete` 指定与默认产物、`reset=false`、无产物文案、无效 `what`、空 `paths`、库外与相对路径错误；`items/groups` 与 `items/tree` 统计、装饰字段、媒体库聚合、中间层节点、排序、未知 `root`、截断；`items/delete` 运行中跳过、`purge`、按目录、重复去重；单条立即刮削（单文件、慢任务暂停中断、`force` 重刮、`now` 多条、批量入队、并入范围、暂停提示）与 `/api/files/scrape` 全部分支；`/api/links` 扩展字段、`links/list` 打码/过滤/分页/422、`refresh` 两种结果与 404、`retry` 按路径与 `all=true`；`art-pin` 后列表/文件行/分组的 `pinned/pin_name/folder_pin`；关键日志文本断言。
- 回归：phase1（50）、phase2（70）、picker（74）、thumbs（47）、folderart（74）、mediaserver（67）、automation（92）、phase3_settings（80）全部通过。

阶段三全部收口。剩余未移植项：无网页命令行模式（`--full` / `--once` / `--scan-only` / `--doctor`，当前仅解析参数并记一条警告）。

## 十五、阶段四首批：命令行模式、Rust 镜像与 CI、双跑比对落地记录

按阶段四顺序推进：先把代码侧不依赖飞牛的三块做完，再做飞牛实网验证与 `v2.0.0` 发布。

- `rust/src/main.rs`：
  - 参数解析补全：`--full` / `--once` / `--scan-only` / `--doctor` 从「忽略并告警」改为真实行为（帮助文案同步）；`--no-web`、`-c/--config`、`--log-level` 保持原样。
  - 启动环境日志 `log_environment`（对齐 Python `main.py`）：`Rust {版本} / {os}-{arch}`、`ffmpeg` / `ffprobe` 路径与 `-version` 首行（最多 70 字，空则「版本未知」，执行超时 10 秒并落在临时目录以免污染工作目录）、`图片规格：…`、`日志文件：…`。
  - `--doctor` 自检：标题分隔线、`Rust：…` 行、ffmpeg/ffprobe（失败计问题）、海报/背景规格与比例校验、扫描目录存在性与可刮削文件计数、状态库可写与统计（`已有记录 N（成功 ok+skipped / 失败 failed）`）、日志文件（未写文件时告警）、`host_map` 地址改道提示、登录账号（关闭时告警 / 默认密码告警 / 账号文件不可用计问题）、媒体服务器（未配置提示、未启用提示、强制连通性测试 OK/失败、未配 `path_map` 告警；阻塞测试放在 `spawn_blocking` 里，避免 reqwest 内部运行时在 async 上下文里销毁 panic）、结尾 `自检完成，全部正常` 或 `自检完成，发现 N 个问题，见上面 ERROR` + 退出码 1；自检不改动库里 `running` 记录。
  - `--scan-only`：按 `--full` 或 `decide_full`（`full→全量 / incremental→增量 / auto→first_run_done 非 1 / 其它→增量`）启动一轮，`wait_idle` 期间 Ctrl+C 会先 `runner.stop()` 再收尾，跑完退出、不启动网页、不写 `first_run_done`。行为与 Python `main.py` 一致（Python 的 `--scan-only` 实际也走 `runner.start(full=full)` 完整一轮）。
  - `--once`：`auto_start = full || once || (autostart && mode != manual)`，按 `--full` 或 `decide_full` 启动，`wait_idle` 后写 `first_run_done=1` 并退出；`--full` 只自动开跑、不退出。
  - 自动开始且常驻时（`--full` 或 `autostart`）用后台任务等首轮空闲后写 `first_run_done=1` 并记 `首轮完成，之后按增量模式运行`（补齐 Python 版 `mark_first_run` 线程的语义）；`--no-web` 与网页模式统一通过 `log_scheduler_state` 输出「自动化已启用 N 条任务 / 自动化未启用任何任务」。
- 镜像与 CI：
  - 新增 `Dockerfile.rust`：`rust:1-bookworm` 构建阶段固定在 `$BUILDPLATFORM`，arm64 用 `gcc-aarch64-linux-gnu` 交叉编译（不在 QEMU 里编 Rust）；先编一层空源码缓存依赖，删掉本包产物后再编 `src`；运行阶段 `debian:bookworm-slim` + `ffmpeg` / `tzdata` / `ca-certificates` / `curl` / `fonts-wqy-microhei`，复用 `entrypoint.sh` / `static/` / `config.example.yaml`，`HEALTHCHECK` 走 `curl /api/health`，默认 `CMD ["/app/strm-scraper-rs"]`，设置 `WS_STATIC_DIR=/app/static`。
  - 新增 `.github/workflows/docker-rust.yml`：与 Python 版并行构建推送，标签只带 `-rs` 后缀（`latest-rs`、`sha-<短哈希>-rs`，发版 git 标签本身形如 `v2.0.0-rs` 直接作镜像标签），gha 缓存分 `scope=rust`；`docker.yml` 在 build 任务加 `if: github.ref_type != 'tag' || !endsWith(github.ref_name, '-rs')`，Rust 发版标签不触发 Python 镜像（同一 push 事件同时写 `tags` 与 `tags-ignore` 会让工作流解析失败，已改掉）。
  - `.dockerignore` 增加 `rust/target`、`rust/.cargo`。
- 双跑比对：新增 `tools/check_rust_dualrun.py`（51 项）：同一确定夹具（固定文件/目录 mtime、5 个 strm、状态 ok/failed/skipped/pending、一条直链台账）分别起 Python 版与 Rust 版，比对 21 个只读请求的响应（`health / status / config / settings / files ×5 / items ×3 / items/groups / items/tree ×2 / links / links/list ×3 / automation / servers`，归一化工作目录、端口、易变时间字段与产物字节数），再各触发一次单条立即刮削对比任务记录（`status` / `attempts` / `artifacts` 槽位等）与产物（文件名、图片尺寸格式、NFO 文本忽略 dateadded），刮完再比 `files` 与 `items/groups`。
  - 已知差异（脚本内显式核对而非隐藏）：`/api/links/list?limit=0` 等 FastAPI Query 约束的 422 响应体，Python 为结构化 `detail` 数组，Rust 为中文文案字符串（前端 toast 对字符串更友好）；两边状态码一致、详情非空。
- 测试修正：`tools/check_rust_phase2_picker.py` 的伪 ffprobe 改为记录命令行参数，`read_log` 过滤启动时的 `-version` 版本探测，不再把环境日志的版本检查算成选帧/探测调用。

验证方式：

- `cargo test --lib`：125 项通过；`cargo build` 无警告。
- `python tools/check_rust_phase4_cli.py`：75 项通过（参数解析 / 环境日志 / `--doctor` 正常与问题场景 / `--scan-only` / `--once` / `--full` 带网页写首轮标记 / `--no-web` 常驻且不监听端口）。
- `python tools/check_rust_dualrun.py`：51 项通过。
- 回归：phase1（50）、phase2（70）、picker（74）、thumbs（47）、folderart（74）、mediaserver（67）、automation（92）、phase3_settings（80）、phase3_files_logs（160）全部通过。

阶段四剩余：推送 main 验证 Rust 镜像构建（`latest-rs` / `sha-…-rs`）、飞牛实网验证（115 真实直链、Emby 刷新、暂停/取消、选帧断连）、打 `v2.0.0-rs` 标签发布。

## 十六、阶段四收尾：飞牛实网验证、Rust 镜像构建修复与 v2.0.0-rs 发布

飞牛实网验证（fnos-cli，profile home，FN Connect 443；本机到 NAS 的 6666 / 6670 不通，验证脚本在容器内执行，报告经 paste.rs → ntfy 回传）：

- 准备：拉 `3548784/strm-scraper:latest-rs`；把生产 `/vol2/1000/strm-scraper` 的 `config.yaml` / `state.db` / `auth.json` 复制到 `/vol2/1000/strm-scraper-rs-test` 作 `/config`（旧库副本，777 条记录，不动正式库）；从真实媒体库复制 5 个 strm 到 `/vol2/1000/strm-rs-media/case1..5/` 作 `/media`；容器环境沿用生产 `WS_LINKS__HOST_MAP__…=192.168.31.202:5211` 与 `TZ=Asia/Shanghai`，另加 `WS_SCAN__ROOTS=/media`、`WS_SCAN__MODE=manual`、`WS_SCAN__AUTOSTART=false`、`WS_WEB__PORT=6666`、`WS_WEB__AUTH__ENABLED=false`，宿主端口 6670→6666；正式 Python 容器（v1.3.0，6666）全程未动。
- 结果：
  - `--doctor` 退出码 0、全部正常（Rust 2.0.0 / linux-x86_64、ffmpeg/ffprobe 5.1.9、图片规格 1000×1500 / 1920×1080 / 1000×562、状态库 777 条可写、地址改道 1 条、emby 鉴权 media_browser 通过、未配 `path_map` 既有告警）；`/api/health` 正常，容器 HEALTHCHECK 为 healthy。
  - 115 真实直链：增量任务扫描 3 个新 strm，15 秒内 3/3 成功，各生成 `-poster.jpg` / `-fanart.jpg` / `-thumb.jpg` / `.nfo`（海报 118–176 KB、背景 134–176 KB、缩略图 49–65 KB），条目 `status=ok / attempts=1`，直链台账 3 条 `state=fresh`、过期时间为 6 小时后，NFO 含 streamdetails。
  - 单条重刮（`/api/files/scrape` force）：`single:true`，5.6 秒完成 `[单独完成] movie2`，attempts 变为 2。
  - 选帧：`/api/frames/plan` 返回 6 个候选、时长与宽高；`/api/frames/frame` 返回 200 `image/jpeg` 88 KB（JPEG SOI `ffd8`）；客户端 0.15 秒断开（curl 退出码 28）后同 `sid` 接管请求 200 成功、health 正常；`/api/frames/apply` 应用 0:24 重新生成海报/背景并写入 `frame_at=23.64`。
  - 暂停 / 继续 / 取消：新登记 case4/5 后启动增量任务，1.2 秒时 state=running、active 两条；暂停 → state=paused，进行中探测被中断并退回 pending（attempts 0），容器内无残留 ffmpeg/ffprobe；继续 → running、active 恢复；取消 → 1.5 秒后 state=idle、stats pending=2，case4/5 无残留产物，日志 `本轮已取消：已处理 0（成功 0 / 失败 0），剩余 2 个待处理`。
  - Emby 刷新链路：鉴权与索引正常，测试路径在 Emby 中匹配 0 条（测试文件不在正式库路径，且配置未配 `path_map`），提交 3 条、刷新 0 条，与 Python 行为一致。
  - 实时监听：继承旧库中已启用的自动化任务（`media`，360 分钟、监听 /media），启动日志 `实时监听已启动`、`实时监听：任务 … 监听 /media（静默 60 秒后入队）`；自动化列表与 doctor 均正常加载该任务。
  - 收尾：删除测试容器、测试媒体目录与测试配置副本；正式容器保持 v1.3.0 healthy。

发现并修复的镜像构建缺陷：首次推送的 `latest-rs`（`sha-7f3a7ca-rs`、`sha-26d56f8-rs` 同）里是 437 KB 的空壳二进制——`--doctor` 无输出、服务不监听端口。原因：`rust:1-bookworm` 当前的 Cargo（1.100+）把本包产物与指纹从 `release/deps/` + `.fingerprint/` 挪到了 `release/build/<包名>/<哈希>/{out,fingerprint}`，Dockerfile 的清理 glob 没删到；而 `COPY rust/src` 带来的文件 mtime 比占位构建旧，cargo 判定最新跳过编译，把占位二进制拷进镜像（已用最小样例在本地复现）。

- 修复（提交 `74b7796`）：清理加删 `target/*/release/build/strm-scraper-rs*` 与 `target/*/release/libstrm_scraper_rs.*`；二次构建前 `find src -type f -exec touch {} +` 兜底；构建结束校验 `/out-bin` 不小于 1 MB（实际 amd64 约 16.6 MB）。
- 修复后 CI 成功：镜像二进制层由 189 KB 变为 6.39 MB；飞牛拉取新 digest（`47c13f24…`）复测通过全部项目。
- 遗留：`sha-7f3a7ca-rs`、`sha-26d56f8-rs` 两个坏标签仍在 Docker Hub / GHCR（无 API 凭据未删），建议在仓库页面手动删除；`latest-rs` 与之后的标签均为修复版。

发布 v2.0.0：`rust/Cargo.toml` 与 `Cargo.lock` 版本 2.0.0-dev → 2.0.0；README「Rust 版镜像（可选）」、`docs/DEPLOY.md` 第 9 节、`docs/dockerhub.md` 补使用说明；打附注标签 `v2.0.0-rs` 推送，`docker-rust.yml` 产出 `v2.0.0-rs`，`docker.yml` 经任务级 `if` 跳过。

## 十七、v2.0.1：选帧 8 张候选 + 缩略图按可视区懒加载

飞牛实测（12-18，生产容器 v2.0.0-rs，真实 115 直链）：打开选帧面板冷启动时 `plan` 1.6 秒、主帧 1.4 秒，12 张 260px 缩略图 3 路并发要 16.4 秒（每张 1.2–2.3 秒，由源站单帧响应决定）；放宽网盘并发到 4 路反而触发限流更慢（18.5 秒），给 ffmpeg 加 `-noaccurate_seek` / `-skip_frame nokey` 无提升。缓存放宽后同文件 6 小时内重开全部 8ms。

优化（1 + 2 组合）：

- `static/index.html`：默认候选从 12 张减到 8 张（`PICK_COUNT = 8`，后端 Python/Rust 的 `/api/frames/plan` 默认 `count` 同步改为 8）；缩略图条改用 `IntersectionObserver`（root 为横向滚动的 `#pickStrip`，提前量 60px）按可视区懒加载，先抓屏幕上看得见的几格，滚到哪补到哪；3 路并发改由队列 `pumpStrip()` 驱动，`im.dataset.busy` 防止滚动重复入队，失败格仍点击重试、重试也走队列；换文件 / 关面板 `resetStrip()` 断开观察并作废队列（整批替换状态对象，旧请求回调不干扰新一批）。
- 不动后端抓帧、限流与缓存逻辑；Python 与 Rust 共用同一份前端，两版一致生效。
- 验收：`tools/check_pick_perf.py` 更新为 8 张候选 + 窄视口验证懒加载（首批只抓可视区、滚到底补齐 8 个时间点、失败重试与取消逻辑保持），全量 **39 项通过**；`tools/check_pick_layout.py` 更新候选数断言，**175 项通过**；`tools/check_rust_phase2_picker.py` **74 项通过**；`cargo test --lib` **125 项通过**。
- 发布：`rust/Cargo.toml` / `Cargo.lock` 版本 2.0.1，打附注标签 `v2.0.1-rs` 触发 Rust 镜像构建，飞牛正式容器由 `v2.0.0-rs` 切到 `v2.0.1-rs`（配置、状态库、挂载与环境变量不变）。
