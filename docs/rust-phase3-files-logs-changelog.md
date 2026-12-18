# strm-scraper Rust 版 · 阶段三变更说明（第二批：日志页 / 文件管理 / 任务树 / 单条刮削 / 直链台账）

> 第一批（设置页保存、`/api/config` 脱敏、`SharedConfig` 热更新）见 `docs/rust-phase3-changelog.md`。
> 本批完成后，Python 版 `scraper/web.py` 的 55 条 `/api` 路由在 Rust 版全部接入，前端零改动。

## 一、变更概述

- 新增 13 条路由：`/api/logs`、`/api/logs/file`、`/api/logs/download`、`/api/files`、`/api/files/expand`、`/api/files/delete`、`/api/files/scrape`、`/api/items/groups`、`/api/items/tree`、`/api/items/delete`、`/api/links/list`、`/api/links/retry`、`/api/links/refresh`。
- 新增单条立即刮削机制（`SingleRuns` + `Runner::spawn_single`）：不进批量状态机，可单独中止，`/api/status` 的 `single` 为真实值。
- `/api/task/pause`、`/api/task/cancel` 同时作用于批量与单条任务并合并文案。
- `/api/links` 补齐 `ok` 与 `queue` 字段；台账列表直链打码。
- 路由行为、响应字段、中文文案、错误码与 Python `scraper/web.py` 逐条对齐。

## 二、变更文件总览

| 文件 | 变更 |
|---|---|
| `rust/src/worker.rs` | 新增 `SingleRuns`；`Runner` 加 `singles`、`single_snapshot`、`abort_singles`、`spawn_single`、`run_single`；单测 1 项 |
| `rust/src/web.rs` | 新增 13 条路由与辅助函数（日志、文件列表/展开/删除/刮削、分组/目录树/删除、台账打码/列表/重试/刷新）；暂停/取消联动；单测 1 项 |
| `rust/src/main.rs` | 帮助文案与启动日志补上新路由，注明 55 条路由已全部接入 |
| `tools/check_rust_phase3_files_logs.py` | 新增端到端验收脚本（160 项） |
| `docs/rust-port-plan.md` | 追加第十四节落地记录 |
| `docs/rust-phase3-files-logs-changelog.md` | 本文档 |

## 三、详细变更

### 3.1 日志页

| 路由 | 参数 | 行为 |
|---|---|---|
| `GET /api/logs` | `limit` 1–1000 默认 200；`level` 默认 `DEBUG`；`q`；`since >= 0` 默认 0 | 调 `ring_tail`；返回 `{logs, last_id}`，每条含 `id/time/level/level_style/name/item/message`；越界或非法 → 422 `limit 需在 1 到 1000 之间` / `since 需大于等于 0` |
| `GET /api/logs/file` | `limit` 1–2000 默认 300 | 返回 `{path: 主日志或 "", lines: tail_file(...)}`；422 `limit 需在 1 到 2000 之间` |
| `GET /api/logs/download` | `which=errors` 取错误日志，其余取主日志 | 文件不存在 / 非文件 / 读失败 → 404 `日志文件不存在（可能 log.dir 未配置或还没写）`；成功返回 `text/plain; charset=utf-8` + `Content-Disposition` |

`Content-Disposition` 规则：文件名为纯 ASCII 时 `attachment; filename="{name}"`；含非 ASCII/引号/反斜杠时生成 ASCII 替换名并追加 `filename*=UTF-8''{percent_quote}`。

### 3.2 文件管理

**`GET /api/files`**

- `folderart::resolved_roots` 为空 → `ok: false`，`message: 扫描目录都不存在，检查 docker volume 挂载`。
- `path` 缺省取首个扫描根；非空经 `resolved_within_roots`（相对路径 400 `路径必须是绝对路径`，越界 403 `该路径不在扫描目录内，已拒绝`），非目录 404 `目录不存在`。
- 面包屑按命中的扫描根拼；`breadcrumb.len() > 1` 时 `parent = current.parent`。
- 条目分目录 / 文件两组，各自排序：`size`、`added`（mtime）、其他按 `name` 小写，`desc` 反转；目录永远在文件前；文件超 `limit`（默认 500，1–2000，越界 422）标 `truncated`。
- 目录行：`name, path, count, scraped, poster, own, art, subs, depth, pinned, pin_name, mtime`（来自 `dir_summary`：栈扫描上限 5000；`-poster.jpg` / `.nfo` / `-fanart.jpg` 统计 `scraped` 与 `poster`；顶层另算 `own`、`art`（`folder.jpg / poster.jpg / cover.jpg`）、`subs`；跳过 `.` 开头与 `folderart::SKIP_DIR_NAMES`）。
- 文件行：`path, name, size, mtime, status（无记录为 "new"）, reason, title, duration（1 位小数）, frame_at（2 位小数）, dir_depth, folder_art, folder_pin, pin_name, artifacts`。

**`POST /api/files/expand`**

- `dirs` 去空白滤空，空 → 400 `没有选中目录`；`recursive` 默认 true；`limit` 取真值转 int，否则 5000。
- 逐目录：解析失败记 `{raw}：{detail}`，非目录记 `{raw}：不是目录`，读取异常记 `{raw}：读取失败 {exc}`；DFS 扫描，当前目录扫完且 `found.len() >= limit` 时置 `truncated = true` 并结束；`found.sort()`；`per[raw] = found`。
- 返回 `{ok, per, paths, count, truncated, message}`：`ok = errors 为空或 total > 0`；`message = errors.join("；")` 或 `展开 {len(per)} 个目录，共 {total} 个 strm`。

**`POST /api/files/delete`**

- `paths` 空 → 400 `没有选中文件`。
- `what`：数组且非空时只保留含 `poster/fanart/thumb/nfo` 的类型，全被过滤 → 400 `没有选中要删除的产物类型`；缺省或 `null` 四类全选。
- `reset` 默认 true：重置进 `reset_many` 并计 `touched`。
- 逐条删除存在的产物计 `removed`；解析失败或删除出错记 `{name}：{exc}` 进 `errors`。
- 文案：`已删除 {removed} 个产物文件` + 若重置且 `touched > 0` 追加 `，{touched} 条记录已重置，下次开始任务会重新生成`；`removed == 0` 且无错误 → `选中的文件本来就没有这些产物`。
- 返回 `{ok, removed, reset, errors[:5], message}`；日志 `文件管理：删除 {removed} 个产物，重置 {touched} 条记录`。

**`POST /api/files/scrape`**

- 逐条 `resolved_within_roots`，失败计入被拒；就绪判断 `force ? false : product_state(...)`，ready 计入跳过。
- 分支：
  1. `now` 为真或 `queued.len() == 1` → `spawn_single`；成功 `已开始重刮/已开始单独刮削 {n} 个文件{tail}` 且 `single: true`。
  2. `started` 为空 → `ok: false, started: false`，`message: 这个文件正在执行中，等它跑完`。
  3. 全部就绪 → `选中的 {n} 个文件产物都齐了，不用重刮（要覆盖旧图就点「开始重刮」）`。
  4. 全部被拒 → `选中的 {rejected} 个文件不在媒体库目录里（或已经被移动/删除），刷新列表再看`。
  5. 多条且 `runner.busy()` → `add_scope` 后 `已加入队列 {n} 个，{tip}{tail}`；`tip`：`任务已暂停，点「继续任务」后处理` / `当前任务会顺带处理` / `本轮正在收尾，等它停下再点「开始任务」`。
  6. 否则 `runner.start(false, Some(queued), force, true)` → `已开始重刮选中的/已开始刮削选中的 {n} 个文件{tail}`。
- `tail = "，{ready} 个产物已齐全跳过"`；`ensure` 只登记新 ready，`mark_skipped_many` 只动原状态非 ok/skipped 的记录，`reset_many(queued)`。

### 3.3 单条立即刮削（`worker.rs`）

- `SingleRuns`：`Mutex<HashMap<String, Arc<AtomicBool>>>`。
  - `claim(path)`：已在跑返回 `None`，否则插入中止标志返回 `Some`。
  - `release(path)`、`abort_all() -> usize`、`paths()`（排序）、`len()`、`is_empty()`。
- `Runner::spawn_single(paths, force) -> Vec<String>`：跳过已在跑、`status == "running"`、孤儿但产物齐全（`ensure` + `mark_skipped` 后 release）的文件；对无记录文件 `ensure` 登记；`mark_running` 后起线程 `run_single`。
- `run_single`：调 `worker::process(&cfg, &target, frame_at, Some(abort), force)`：
  - 未完成时 `release`；
  - `Aborted / ProbeAborted` → `reset_one`（退回待处理）；
  - `Deferred` → `defer_one(retry_delay(1, "transient"))`；
  - 失败：`mark_failed`（非 permanent 才按 `retry_delay` 退避），日志 `[单独失败] {stem60} | {reason}`；
  - 跳过：日志 `[单独跳过]`；
  - 成功：`mark_ok(size, mtime)`，日志 `[单独完成] {title60} | {elapsed:.1}s | 海报 … 背景 … NFO …`，随后 `refresh_servers`。
- 日志来源 `"web"`；排队失败记 `[单独排队] {stem60} | {exc}`。
- `/api/status` 的 `single` 改为 `single_snapshot()`（`{"count", "paths"}` 真实值）。
- `/api/task/pause` 与 `/api/task/cancel` 同时中断单条任务并合并文案：
  - 仅单条被中断（暂停）：`已中断 {n} 个单条任务，已退回待处理`；
  - 批量与单条同时：`已暂停；另有 {n} 个单条任务已中断并退回待处理` / `已取消；另有 {n} 个单条任务已中断并退回待处理`；
  - 无单条任务在跑：保持原批量文案。

### 3.4 任务列表：分组 / 目录树 / 移除

**`GET /api/items/groups`**：`status / q / limit（默认 400，1–2000，否则 422）/ sort / order`；`store.dir_groups` → `decorate_groups` 补 `rel`（按根路径长度降序匹配 `clean_abs_path(root)`）、`depth`、`folder_art`（`depth >= 2` 时看目录本身有无封面，否则 true）、`pinned / pin_name`；返回 `{groups, total, truncated: total >= limit, counts}`。

**`GET /api/items/tree`**：

1. `dir_groups(..., 2000, ...)` → `decorate_groups` → `libs_of`：按 `resolved_roots` 顺序给每个库聚合 `dirs`（分组条数）与 `total/ok/skipped/failed/pending/running`，`done = ok + skipped`，`pct = round(100 * done / total)`。
2. `root` 按 `norm_path_key` 匹配媒体库，否则保留原值；缺省取 `libs[0]`。
3. `kept = groups under_root(root)` 截断到 `limit`，`total = len(kept)`，`truncated = total >= limit`（截断后判断）。
4. `build_tree`：按 `rel` 拆链（用路径实际分隔符），中间层节点 `kind: "dir", hasItems: false`，叶 `kind = chain.len() == 1 ? "root" : "leaf"`；`rollup_tree` 回滚子树统计与 `dirs`（子节点累加 + 自身 `hasItems` 再加 1）；`depth >= 1 && !hasItems` 时按目录实际封面设 `folder_art`。
5. 排序：`name/added/updated` 或默认 `(-running, -failed, -pending, path.lower)`；`desc` 仅对 `name/added/updated` 生效。
6. 节点字段：`path, name, parent, kind, hasItems, depth, children, dirs, total, ok, skipped, failed, pending, running, done, pct, added, updated, folder_art, pinned, pin_name`。
7. 返回 `{nodes, root, libs, total, truncated, counts}`。

**`POST /api/items/delete`**：

- `paths` + `dirs`（`store.paths_in(dir, recursive)`，`recursive` 默认 true）去重；空 → 400 `没有选中任务`。
- `status == "running"` 的记录跳过计 `skipped`；`purge` 时对可删项删四类产物计 `purged`，库外路径只跳过磁盘不记错误；`store.delete(&removable)`。
- 日志 `任务列表：移除 {removed} 条记录，删除 {purged} 个产物，跳过 {skipped} 条处理中`。
- 文案：
  - `removed == 0 && skipped == 0`：`purged > 0` → `这些任务不在列表里了，已删掉 {purged} 个产物文件`（附 `errors`）；否则 `ok: false`，`message: 这些任务已经不在列表里了，刷新看看`（无 `errors` 字段）。
  - 正常：`已从任务列表移除 {removed} 条` + `，删除 {purged} 个产物文件` + `，{skipped} 条正在处理已跳过`。
- 返回 `{ok, message, removed, purged, skipped, errors[:5]}`。

### 3.5 直链台账

- `GET /api/links`：在原 `links::status()` 上补 `ok: true` 与 `queue: {pending: store.count("pending"), retry_waiting, retry_due}`。
- 打码 `mask_url`：无 `://` 或空 scheme → `***`；netloc 去掉 `user:pass@`；`url` 字符数 > 12 取末 6 位加前缀 `/…`，否则尾为空；结果 `{scheme}://{netloc}/…{tail}`。
- `GET /api/links/list`：`limit` 默认 50，1–500 否则 422；`state` 过滤；返回 `{ok, items, total: len(items)}`，每条序列化后 `url` 替换为打码值。
- `POST /api/links/retry`：`all` 为真 → `store.reset(&["failed"])`，文案 `已放回 {count} 个失败任务，仍按网盘节奏排队执行`；否则要求 `paths` 为非空列表（否则 400 `要给 paths 或 all=true`），`store.reset_many(paths, None)`，文案 `已放回 {count} 个任务，仍按网盘节奏排队执行`。
- `POST /api/links/refresh`：缺 `path` → 400 `缺少 path`；调 `links::refresh(Path)`；失败按 reason 映射：missing → 404、budget → 429（附 `Retry-After: 5`）、disabled → 503、其他 → 400，`message` 为空时回退 `刷新失败`；成功返回 `{ok: true, path, url（打码）, changed, state, message}`，`message` 为空时回退 `已刷新`。

## 四、接口变更清单

| 新增路由 | 说明 |
|---|---|
| `GET /api/logs` | 环形缓冲日志筛选 |
| `GET /api/logs/file` | 主日志文件尾行 |
| `GET /api/logs/download` | 下载主日志 / 错误日志 |
| `GET /api/files` | 目录浏览、目录汇总、文件状态 |
| `POST /api/files/expand` | 目录展开为 strm 列表 |
| `POST /api/files/delete` | 删除产物并重置记录 |
| `POST /api/files/scrape` | 单条立即刮削 / 交给批量队列 |
| `GET /api/items/groups` | 任务按文件夹分组 |
| `GET /api/items/tree` | 任务目录树 + 媒体库聚合 |
| `POST /api/items/delete` | 移除任务记录（可选清产物） |
| `GET /api/links/list` | 直链台账明细（打码） |
| `POST /api/links/retry` | 失败任务放回队列 |
| `POST /api/links/refresh` | 刷新单条 strm 台账 |

| 变更路由 | 变化 |
|---|---|
| `GET /api/status` | `single` 改为真实值（原为空占位） |
| `POST /api/task/pause` | 同时中断单条任务并合并文案 |
| `POST /api/task/cancel` | 同时中断单条任务并合并文案 |
| `GET /api/links` | 补 `ok` 与 `queue` 字段 |

## 五、兼容性、风险与使用注意

- 单条刮削不进批量状态机：`/api/status.state` 仍为批量任务状态，进度看 `single`；`/api/items/tree` 的 `running` 统计来自状态库记录，单条任务处理期间对应记录为 `running`，会正常计入。
- `/api/files/scrape` 的 `force` 只影响本次请求：`force=true` 时即使产物齐全也会重刮，并覆盖旧图。
- `/api/files/delete` 默认重置任务记录（`status` 回 `pending`、清空 `reason`）；只想删文件不想重刮时显式传 `reset: false`。
- `/api/items/delete` 的 `purge` 只删产物不删 `.strm` 源文件；库外路径的产物会被静默跳过（不计 `errors`）。
- `dir_summary` 有 5000 项上限，超大目录树只统计前 5000 项；`truncated` 只在文件数超过 `limit` 时为真。
- `expand` 的 `truncated` 是「扫完当前目录后已达上限」，因此 `count` 可能恰好等于 `limit` 且 `truncated=true`。
- `links/refresh` 在未配置刷新钩子时只按 strm 内容更新台账，`message` 会说明无法验证链接可用性。

## 六、验证记录

- `cargo check` / `cargo build`：构建成功，无警告。
- `cargo test --lib`：125 项全部通过。本批新增 2 项：`worker::tests::single_runs_claim_release_and_abort`（占位互斥、路径快照、全量中断与释放）、`web::tests::mask_url_and_content_disposition_match_python`（打码与下载头文案）。
- `./.venv/Scripts/python.exe tools/check_rust_phase3_files_logs.py`：160 项全部通过（真实 Rust 进程 + 伪 ffmpeg/ffprobe + 双媒体库夹具，`slow` 文件睡 3 秒）。
- 回归既有脚本：`check_rust_phase1.py` 50 项、`check_rust_phase2.py` 70 项、`check_rust_phase2_picker.py` 74 项、`check_rust_phase2_thumbs.py` 47 项、`check_rust_phase2_folderart.py` 74 项、`check_rust_phase2_mediaserver.py` 67 项、`check_rust_phase2_automation.py` 92 项、`check_rust_phase3_settings.py` 80 项，全部通过。

验收脚本调试中修掉的均为测试夹具 / 断言与服务端既定行为不一致的问题，未改动 Rust 逻辑：
- 启动时 `running` 记录恢复为 `pending` 并写入错误日志（先删错误日志再测 404；在分组 / 删除用例前用 DB 把记录置回 `running`）；
- Windows 下 `rel` 使用反斜杠；
- `tree` 的父节点统计包含子节点汇总（`电影A` 节点 `total=3, pct=33`）；
- 根目录仅 1 个文件时 `limit=1` 不会置 `truncated`，改用含 2 个文件的子目录；
- `expand` 的 `limit=1` 返回 `count=1, truncated=true`，部分失败用例改用含文件的目录；
- `files/delete` 默认 `what` 只剩缩略图 1 个产物；
- `links/list` 用例前清空前序刮削写入的台账记录。

## 七、尚未包含与后续安排

- 无网页命令行模式（`--full` / `--once` / `--scan-only` / `--doctor`）尚未移植，当前只解析参数并记一条警告。
- 本批未提交、未打 tag、未发布；`Cargo.toml` 版本保持 `2.0.0-dev`。
