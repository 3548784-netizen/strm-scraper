# strm-scraper Rust 版 · 阶段三变更说明

- **变更范围**：阶段三第一批 —— 设置页读写、`/api/config` 脱敏、配置热更新
- **日期**：2026-12-18
- **状态**：已完成并通过验证；未提交、未打 tag、未发布
- **不包含**：日志页（`/api/logs*`）、文件管理其余路由（`/api/files` 列表、`expand`、`delete`、`scrape` 等）

## 一、变更概述

本次解决两个问题：

1. **保存设置不生效**：此前 `Runner`、`FramePicker`、`Scheduler`、`Watcher`、`ServerPool`、`AppState` 各自持有 `Arc<Config>` 这份**不可变快照**，改动配置后只能重启进程。本次引入进程内共享配置句柄 `SharedConfig`，保存设置后整份替换，各组件下一次操作即读到新配置，无需重启。
2. **密钥泄露风险**：`/api/config` 直接输出完整配置，会把媒体服务器 `api_key` 与直链刷新令牌 `links.refresh_token` 明文带回浏览器；同时 Rust 版此前缺少 `/api/settings` 的读取与保存接口。本次按 Python 版行为补齐，并对密钥脱敏。

变更后接口行为与 Python 版对齐：字段名、校验文案、保存语义、服务器默认值与密钥沿用规则均逐条核对。

## 二、变更文件总览

| 文件 | 类型 | 变更摘要 |
|---|---|---|
| `rust/src/config.rs` | 修改 | 新增 `SharedConfig` 共享配置句柄（`Arc<RwLock<Arc<Config>>>`）及 `From<Config>` / `From<Arc<Config>>` 转换 |
| `rust/src/worker.rs` | 修改 | `Runner` 改持 `SharedConfig`，快照、扫描、缺产物检查、单条处理按次读取当前配置 |
| `rust/src/picker.rs` | 修改 | `FramePicker` 改持 `SharedConfig`，抓帧与探测超时、出图参数按次读取 |
| `rust/src/scheduler.rs` | 修改 | `Scheduler` 改持 `SharedConfig`；`autostart` 去掉独立原子量，直接读写共享配置；范围校验、扩展名、旧间隔迁移读当前配置 |
| `rust/src/watcher.rs` | 修改 | `Watcher` 改持 `SharedConfig`，监听根目录与扫描扩展名按次读取 |
| `rust/src/mediaserver.rs` | 修改 | `ServerPool` 改持 `SharedConfig`，启用服务器列表实时读取；`reset_cache()` 清空客户端与状态缓存 |
| `rust/src/web.rs` | 修改 | 新增 `GET /api/config` 脱敏、`GET /api/settings`、`POST /api/settings`；`AppState.cfg` 改为 `SharedConfig`；新增 3 项单元测试 |
| `rust/src/main.rs` | 修改 | 启动时把配置包成 `SharedConfig` 并在各组件间共享；帮助文案与启动日志补充设置页说明 |
| `tools/check_rust_phase3_settings.py` | 新增 | 80 项端到端验收脚本（真实 Rust 进程 + 假 Emby + 临时 `config.yaml`） |

未新增任何配置字段，`config.yaml` 结构与旧版完全一致，没有 schema 变更或迁移步骤。

## 三、详细变更

### 3.1 配置热更新基础（`config.rs`）

```rust
#[derive(Clone)]
pub struct SharedConfig {
    inner: Arc<RwLock<Arc<Config>>>,
}

impl SharedConfig {
    pub fn new(cfg: Config) -> Self;
    pub fn from_arc(cfg: Arc<Config>) -> Self;
    pub fn load(&self) -> Arc<Config>;      // 取当前配置快照
    pub fn replace(&self, cfg: Config) -> Arc<Config>; // 整份替换
}
```

- 所有组件共享**同一个** `SharedConfig` 句柄（克隆成本仅为一次 `Arc` 引用计数），读路径为读锁 + `Arc` 克隆，开销可忽略。
- 各组件构造函数参数由 `Arc<Config>` 改为 `impl Into<SharedConfig>`，现有测试里传 `Arc<Config>` 的调用无需修改，保持兼容。
- 读锁中毒时退回内部值，不会因某次写入异常导致后续读取 panic。

### 3.2 `GET /api/config` 脱敏

返回完整生效配置（含 `source`、`migration_notes`），密钥字段按以下规则处理，响应内不出现任何密钥明文：

| 字段 | 原值 | 返回 |
|---|---|---|
| `servers[].api_key` | 长度 > 12 | 前 6 位 + `…` + 后 4 位（按**字符数**而非字节数计，非 ASCII 密钥不会截断出错） |
| `servers[].api_key` | 长度 1–12 | `已配置` |
| `servers[].api_key` | 空 | 空字符串 |
| `links.refresh_token` | 非空 | `已配置` |
| `links.refresh_token` | 空 | 保持空 |

> 注意：`/api/config` 返回的是展示用脱敏视图，**不能**把它的返回值原样回写给 `POST /api/settings`，否则掩码会被当作新密钥。设置页回写请走 `GET /api/settings` 的数据（`api_key` 恒空、`has_key` 标识是否已配置），提交时留空即沿用旧密钥。

### 3.3 `GET /api/settings`

返回设置页结构（与 Python `_settings_payload` 对齐）：

- `ok`
- `config_file`：当前配置文件路径（无 `source` 时取默认 `/config/config.yaml`）
- `config_exists`：配置文件是否存在
- `scan`：`roots / recursive / concurrency / timeout / probe_timeout / mode / autostart / interval_minutes / schedule_mode`
- `scrape`：`frames / poster_mode / overwrite / jpeg_quality / write_nfo / write_poster / write_fanart / thumb / images`
  - `images` 为 `Config::image_summary()` 生成的海报 / 背景图 / 缩略图尺寸摘要
- `links`：`enabled / max_inflight / per_host_inflight / rate_per_minute / min_gap_ms / batch_size / retry_base_seconds / retry_max_attempts / link_ttl_minutes / host_map`（**不含** `refresh_token`）
- `servers[]`：`name / type / enabled / url / api_key(恒为空) / has_key / timeout / path_map / refresh_after / verify_after / scan_after / insecure`
- `account`：`username / auth_enabled / session_hours / default_password`

未登录访问与其他接口一致返回 401。

### 3.4 `POST /api/settings`

处理流程：

1. 解析 JSON 请求体，任意结构错误返回 400 `{"detail": ...}`。
2. 复制当前配置为 `draft`，按提交字段**部分更新**（未提交的字段保持原值）。
3. 逐项校验；**任一项不合法整单拒绝**（400），不改内存配置、不改 `config.yaml`。
4. `draft.validate()` 做归一化并收集 `notes`（含 `migration_notes`）。
5. `draft.save(None)` 写回 `config.yaml`（带注释头）；写失败不阻止生效，返回文案为「设置已在本次运行生效，但写文件失败：…」。
6. 替换共享配置并立即作用到运行组件：`links::configure`（重建 115 限速与闸门）→ `state.servers.reset_cache()`（清空服务器客户端与状态缓存）→ `state.scheduler.reconfigure(true)`（按新目录 / 扩展名重排自动化任务与监听，并记日志）。
7. 返回设置页结构，并附加 `schedule`（调度器当前状态）、`message`、`notes`。

#### 校验规则与文案

| 项 | 规则 | 失败文案（400） |
|---|---|---|
| `scan.roots` | 支持数组或按行拆分的字符串；空项忽略；必须绝对路径；规范化并去重；至少保留一个 | `媒体库目录要写容器内的绝对路径：{path}` / `至少要保留一个媒体库目录` |
| `scan.recursive` / `autostart` | 按 Python 真值语义转换 | — |
| `scan.schedule_mode` | `incremental` / `full`（不区分大小写） | `定时执行方式只能是 incremental / full` |
| `scan.mode` | `auto` / `full` / `incremental` / `manual` | `扫描模式只能是 auto / full / incremental / manual` |
| `scan.concurrency` | 整数 1–16 | `并发数要填整数` / `并发数需在 1–16 之间` |
| `scan.timeout` | 整数 30–3600 | `单个任务超时要填整数` / `单个任务超时需在 30–3600 之间` |
| `scan.probe_timeout` | 整数 5–600 | `探测超时要填整数` / `探测超时需在 5–600 之间` |
| `scan.interval_minutes` | 整数 0–10080 | `定时间隔要填整数` / `定时间隔需在 0–10080 之间` |
| `scrape.frames` | 整数 1–10 | `采样帧数要填整数` / `采样帧数需在 1–10 之间` |
| `scrape.poster_mode` | `crop` / `blur` / `gradient`；提交后标记 `mode_explicit`，不再被旧默认值迁移覆盖 | `海报模式只能是 crop / blur / gradient` |
| `scrape.overwrite` | `missing` / `always` | `覆盖策略只能是 missing / always` |
| `scrape.jpeg_quality` | 整数 60–100 | `JPEG 质量要填整数` / `JPEG 质量需在 60–100 之间` |
| `scrape.write_nfo / write_poster / write_fanart` | 布尔 | — |
| `scrape.thumb` | 布尔；提交后标记 `enabled_explicit` | — |
| `servers` | 必须是列表或 `null`（`null` 视为不修改） | `servers 应该是列表` |
| 服务器 `type` | `jellyfin` / `emby` / `auto`，其他值归为 `auto` | — |
| 服务器 `name` | 缺省为 `{type}-{序号}`；重名追加 `-{序号}` 去重 | — |
| 服务器 `url` | 去首尾空白与结尾 `/`；非空时必须以 `http://` 或 `https://` 开头 | `「{name}」的地址要以 http:// 或 https:// 开头` |
| 服务器 `api_key` | 留空且存在同名旧服务器时**沿用旧密钥** | — |
| 服务器启用 | 启用时 `url` 与密钥都必须非空 | `「{name}」已启用，地址和 API 密钥都要填` |
| 服务器 `path_map` | 对象（键去空白，空键丢弃，值去空白）/ 空对象 / `null` / 空字符串 / 空数组均可 | `「{name}」的路径映射格式不对` |
| 服务器 `timeout` | 整数 5–300，缺省 30（0 / false / null 也取 30） | `「{name}」的超时要填整数` / `「{name}」的超时需在 5–300 之间` |
| 服务器布尔项 | `refresh_after` / `verify_after` 缺省 `true`；`scan_after` / `insecure` 缺省 `false` | — |
| `links.enabled` | 布尔 | — |
| `links.max_inflight` | 整数 1–64 | `网盘全局并发要填整数` / `网盘全局并发需在 1–64 之间` |
| `links.per_host_inflight` | 整数 1–64 | `单域名并发要填整数` / `单域名并发需在 1–64 之间` |
| `links.rate_per_minute` | 整数 1–100000（存为浮点） | `每分钟请求数要填整数` / `每分钟请求数需在 1–100000 之间` |
| `links.min_gap_ms` | 整数 0–60000 | `请求最小间隔要填整数` / `请求最小间隔需在 0–60000 之间` |
| `links.batch_size` | 整数 1–10000 | `单轮在途任务数要填整数` / `单轮在途任务数需在 1–10000 之间` |
| `links.retry_base_seconds` | 整数 1–86400（存为浮点） | `重试基准间隔要填整数` / `重试基准间隔需在 1–86400 之间` |
| `links.retry_max_attempts` | 整数 0–100 | `最大重试次数要填整数` / `最大重试次数需在 0–100 之间` |
| `links.link_ttl_minutes` | 整数 1–100000 | `直链有效期要填整数` / `直链有效期需在 1–100000 之间` |
| `links.host_map` | 只收 `键=地址` 形式：键去空白并转小写，键或值为空、或键里带 `://` 的条目丢弃 | — |

补充说明：

- 数字字段采用宽松解析：布尔取 `1/0`，浮点截断取整，字符串 `trim()` 后解析，符合 Python `int()` 的宽松习惯。
- 保存成功文案为「设置已保存并立即生效」；若海报模式有变化，追加提示：「海报模式已改成 {mode}，已生成的海报不会自动重画——到「文件管理」勾上要换的目录点「开始重刮」」。

### 3.5 运行组件的热生效行为

| 组件 | 下一次读取时生效的内容 |
|---|---|
| `Runner` | 并发数、扫描扩展名、扫描根目录、链接闸门设置、单条处理所用全部参数（缺产物检查、drain 循环、每文件处理均按次取当前配置快照） |
| `FramePicker` | 抓帧超时、探测超时、出图与采样参数 |
| `Scheduler` | 目录范围校验、扫描扩展名、旧间隔迁移、`autostart`；保存后 `reconfigure(true)` 触发任务重排与监听同步，目录被移出媒体库的任务会标记「监控目录已不在媒体库内，等改设置」 |
| `Watcher` | 监听根目录与扫描扩展名（随 `reconfigure` 同步增删监听目录） |
| `ServerPool` | 启用服务器列表；保存设置时 `reset_cache()` 清空客户端与状态缓存，使服务器列表、状态立即与新配置一致 |
| `AppState`（接口层） | `/api/status`、`/api/config`、`/api/settings` 等全部即时反映新配置 |

注意：正在执行中的任务不会被打断，新参数从下一个文件 / 下一轮开始适用；`autostart` 仅在进程启动时决定是否自动开始首轮。

### 3.6 启动与文案（`main.rs`）

- 配置加载成功后包成 `SharedConfig`，同一句柄交给 `ServerPool`、`Runner`、`Scheduler`、`FramePicker` 与 `AppState`。
- 帮助文案标题与功能清单补充设置页与配置脱敏，并注明日志页与文件管理其余路由在后续批次接入；启动日志同步更新。

### 3.7 单元测试（`web.rs` 新增 3 项）

- `mask_api_key_matches_python`：长密钥（含非 ASCII，按字符计）、短密钥、空密钥的掩码结果。
- `as_int_range_errors_match_python`：宽松整数解析与越界 / 非整数的错误文案。
- `apply_settings_is_partial_and_reuses_server_keys`：部分更新、服务器留空沿用旧密钥、校验失败不修改 `draft`。

## 四、接口变更清单

| 接口 | 变更 |
|---|---|
| `GET /api/config` | 新增；`servers[].api_key` 与 `links.refresh_token` 脱敏后返回 |
| `GET /api/settings` | 新增；返回设置页结构与 `has_key` 标志，不含任何密钥明文 |
| `POST /api/settings` | 新增；部分更新 + 整单校验 + 落盘 + 热生效，返回设置页结构附 `schedule / message / notes` |
| `GET /api/status` | 行为不变（跟随配置变化） |
| 其他既有接口 | 无签名变化；`AppState` 内部字段类型由 `Arc<Config>` 变为 `SharedConfig` |

## 五、兼容性、风险与使用注意

**兼容性**

- `config.yaml` 无字段增删，旧配置文件可直接使用。
- 服务器保存语义与 Python 版一致：留空密钥沿用同名旧值；通过设置页保存不会丢失原有密钥。
- 各组件构造函数传 `Arc<Config>` 仍可编译（`impl Into<SharedConfig>`），既有测试无需改动。

**使用注意**

- **保存设置会整份重写 `config.yaml`**（既有的 `save()` 行为：写出完整生效配置，不保留原注释）。手工写在配置文件里的注释在网页保存一次后会丢失。
- 写盘失败时设置仍在本次运行生效，仅返回文案提示；重启后会回到磁盘上的旧配置。
- 保存设置会重置媒体服务器缓存，紧接着的扫描 / 刷新可能立即重新拉取服务器索引（全库索引有 30 秒复用缓存，原本命中缓存的情况下会变慢一点）。
- 修改并发数、115 连接节奏等只影响后续新提交的任务，不会中断正在执行的任务。
- 修改目录 / 扩展名会触发自动化任务重排：范围已不在媒体库内的任务会被标记并提示，实时监听会同步增删监视目录。
- `/api/config` 为脱敏展示视图，回写设置请用 `/api/settings` 的数据或留空密钥。

**测试脚本调整**

- 无。`check_rust_phase2_mediaserver.py` 在阶段二收尾时已修复索引缓存 30 秒 TTL 引起的时序竞争（本阶段无新增改动）。

## 六、验证记录

| 验证项 | 结果 |
|---|---|
| `cd rust && cargo test --lib` | **123 项全部通过**（本轮新增 `web` 3 项） |
| `cargo build` | 成功，无警告 |
| `tools/check_rust_phase3_settings.py` | **80 项全部通过** |
| 回归 `check_rust_phase1.py` | 50 项通过 |
| 回归 `check_rust_phase2.py` | 70 项通过 |
| 回归 `check_rust_phase2_picker.py` | 74 项通过 |
| 回归 `check_rust_phase2_thumbs.py` | 47 项通过 |
| 回归 `check_rust_phase2_folderart.py` | 74 项通过 |
| 回归 `check_rust_phase2_mediaserver.py` | 67 项通过 |
| 回归 `check_rust_phase2_automation.py` | 92 项通过 |

新增验收脚本 `check_rust_phase3_settings.py` 覆盖范围：

1. 启动、未登录 401、登录后 `GET /api/settings` 全字段与 `has_key`；
2. `GET /api/config` 长 / 短 / 空三种密钥与 `refresh_token` 脱敏，响应中无任何明文；
3. 35 项参数校验文案与状态码，且每次失败后内存配置与 `config.yaml` 均未改动；
4. 保存成功：目录去重规范化、部分更新、服务器旧密钥沿用 / 新服务器默认值 / 地址去尾斜杠、`host_map` 清洗、海报模式提示、`config.yaml` 落盘内容；
5. 立即生效：`/api/status` 的并发 / 模式 / 间隔 / images、`/api/links` 闸门参数、`/api/automation` 目录收窄后任务提示与重排日志、清缓存后 `/api/status` 与 `/api/servers` 同步新服务器列表；
6. 重启后设置页内容、脱敏行为与自动化任务均保留。

## 七、尚未包含与后续安排

阶段三尚未接入的部分，留待下一批：

- 日志页：`/api/logs`、`/api/logs/file`、`/api/logs/download`
- 文件管理其余路由：`/api/files` 列表、`/api/files/expand|delete|scrape` 等

相关文档：`docs/rust-port-plan.md` 第十三节已记录本次落地细节。
