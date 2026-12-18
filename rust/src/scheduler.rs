//! 自动化任务：到点自动扫库 + 刮新文件，以及实时监听入队。
//!
//! 对应 Python 的 `scraper/scheduler.py`。一个任务 = 一条「监控范围 + 触发方式
//! + 执行方式」的规则；范围可以是某个媒体库根目录，也可以是库里的子文件夹。
//! 触发方式有定时（每 N 分钟）与实时（监听目录，新 strm 落地即入队，和定时
//! 各开各的）。任务存在 state.db 的 meta `auto_tasks` 里，不写回 yaml；
//! 增删改立即生效，重启后接着按上次的时间跑。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use serde_json::{json, Map, Value};

use crate::config::SharedConfig;
use crate::logs::{log_error, log_info, log_warn};
use crate::media::{scan_rows, signature, split_by_products};
use crate::state::StateStore;
use crate::watcher::{norm_key, BatchCallback, Watcher, DEFAULT_DEBOUNCE, MIN_DEBOUNCE};
use crate::worker::Runner;

pub const META_TASKS: &str = "auto_tasks";
pub const MIN_INTERVAL: i64 = 5;
pub const DEFAULT_INTERVAL: i64 = 360;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchedError {
    NotFound(String),
    Invalid(String),
}

struct SchedInner {
    tasks: Vec<Map<String, Value>>,
    /// 正在由哪条任务触发（跑完把成功 / 失败数写回这条任务）
    running_task: Option<String>,
}

pub struct Scheduler {
    cfg: SharedConfig,
    runner: Arc<Runner>,
    store: Arc<StateStore>,
    inner: Mutex<SchedInner>,
    stop_flag: Mutex<bool>,
    stop_cv: Condvar,
    thread: Mutex<Option<JoinHandle<()>>>,
    watch: Arc<Watcher>,
}

impl Scheduler {
    pub fn new(
        cfg: impl Into<SharedConfig>,
        runner: Arc<Runner>,
        store: Arc<StateStore>,
    ) -> Arc<Self> {
        let cfg: SharedConfig = cfg.into();
        let sched = Arc::new_cyclic(|weak: &Weak<Scheduler>| {
            let weak_cb = weak.clone();
            let on_batch: BatchCallback = Arc::new(move |tid: &str, paths: &[String]| -> bool {
                match weak_cb.upgrade() {
                    Some(sched) => sched.fire_files(tid, paths),
                    None => false,
                }
            });
            let watch = Watcher::new(cfg.clone(), on_batch);
            Self {
                cfg: cfg.clone(),
                runner: Arc::clone(&runner),
                store: Arc::clone(&store),
                inner: Mutex::new(SchedInner {
                    tasks: Vec::new(),
                    running_task: None,
                }),
                stop_flag: Mutex::new(false),
                stop_cv: Condvar::new(),
                thread: Mutex::new(None),
                watch,
            }
        });
        sched.load();
        sched
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, SchedInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn autostart(&self) -> bool {
        self.cfg.load().scan.autostart
    }

    /// 全局开关「容器启动后先跑一轮整库」：立刻生效并写回配置。
    pub fn set_autostart(&self, enabled: bool) -> Result<PathBuf, String> {
        let mut draft = (*self.cfg.load()).clone();
        draft.scan.autostart = enabled;
        let result = draft.save(None);
        self.cfg.replace(draft);
        result
    }

    // ---------- 任务存取 ----------

    /// 给前端看的任务列表（按创建顺序），顺带拼上实时监听状态。
    pub fn tasks(&self) -> Vec<Value> {
        let snapshot: Vec<Map<String, Value>> = self.lock_inner().tasks.clone();
        snapshot
            .into_iter()
            .map(|mut task| {
                let id = task.get("id").map(py_str).unwrap_or_default();
                task.insert("watchState".into(), self.watch.state(&id));
                Value::Object(task)
            })
            .collect()
    }

    pub fn get(&self, task_id: &str) -> Option<Value> {
        self.lock_inner()
            .tasks
            .iter()
            .find(|t| t.get("id").map(py_str).as_deref() == Some(task_id))
            .cloned()
            .map(Value::Object)
    }

    /// 新建或修改一条任务，返回保存后的任务。
    pub fn save(
        &self,
        payload: &Map<String, Value>,
        task_id: Option<&str>,
    ) -> Result<Map<String, Value>, SchedError> {
        let mut id = task_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if id.is_none() {
            let raw = payload.get("id").map(py_str).unwrap_or_default();
            let trimmed = raw.trim().to_string();
            if !trimmed.is_empty() {
                id = Some(trimmed);
            }
        }
        let id = id.unwrap_or_default();

        let mut inner = self.lock_inner();
        let existing_idx = inner
            .tasks
            .iter()
            .position(|t| t.get("id").map(py_str).as_deref() == Some(id.as_str()));
        if !id.is_empty() && existing_idx.is_none() {
            return Err(SchedError::NotFound(
                "这条任务不存在，可能已经被删掉了".into(),
            ));
        }
        let mut base: Map<String, Value> = match existing_idx {
            Some(idx) => inner.tasks[idx].clone(),
            None => {
                let mut map = Map::new();
                map.insert("id".into(), json!(new_task_id()));
                map.insert("runs".into(), json!(0));
                map.insert("last_run".into(), Value::Null);
                map.insert("last_result".into(), json!(""));
                map.insert("next_run".into(), Value::Null);
                map
            }
        };

        // 名字：显式给空就用原名；原名也没有就用范围最后一级目录名
        let raw_name = if py_truthy(payload.get("name")) {
            payload.get("name")
        } else if py_truthy(base.get("name")) {
            base.get("name")
        } else {
            None
        };
        let mut name = py_str_opt(raw_name).trim().to_string();

        let raw_scope = match payload.get("scope") {
            Some(v) => py_str(v),
            None => base.get("scope").map(py_str).unwrap_or_default(),
        };
        let scope = self.clean_scope(&raw_scope)?;
        if name.is_empty() {
            name = default_name(&scope);
        }

        let raw_mode = match payload.get("mode") {
            Some(v) => py_str(v),
            None => base
                .get("mode")
                .map(py_str)
                .unwrap_or_else(|| "incremental".to_string()),
        };
        let mode = raw_mode.to_lowercase();
        if mode != "incremental" && mode != "full" {
            return Err(SchedError::Invalid("执行方式只能是增量或全量".into()));
        }

        let interval = match payload.get("interval_minutes") {
            Some(v) => as_int(v),
            None => match base.get("interval_minutes") {
                Some(v) => as_int(v),
                None => Some(DEFAULT_INTERVAL),
            },
        }
        .ok_or_else(|| SchedError::Invalid("间隔要填整数分钟".into()))?;
        if interval < MIN_INTERVAL {
            return Err(SchedError::Invalid(format!(
                "间隔不能小于 {MIN_INTERVAL} 分钟"
            )));
        }
        if interval > 10080 {
            return Err(SchedError::Invalid("间隔最多 7 天（10080 分钟）".into()));
        }

        let enabled = match payload.get("enabled") {
            Some(v) => py_truthy(Some(v)),
            None => base
                .get("enabled")
                .map(|v| py_truthy(Some(v)))
                .unwrap_or(true),
        };
        // 实时监听：和定时并行，互不影响
        let watch = match payload.get("watch") {
            Some(v) => py_truthy(Some(v)),
            None => base
                .get("watch")
                .map(|v| py_truthy(Some(v)))
                .unwrap_or(false),
        };
        let debounce = match payload.get("debounce_sec") {
            Some(v) => as_int(v),
            None => match base.get("debounce_sec") {
                Some(v) => as_int(v),
                None => Some(DEFAULT_DEBOUNCE),
            },
        }
        .ok_or_else(|| SchedError::Invalid("静默时间要填整数秒".into()))?;
        if watch && debounce < MIN_DEBOUNCE {
            return Err(SchedError::Invalid(format!(
                "静默时间不能小于 {MIN_DEBOUNCE} 秒"
            )));
        }

        let now = now_ts();
        let previous_interval = base.get("interval_minutes").and_then(as_int);
        base.insert("name".into(), json!(truncate_chars(&name, 60)));
        base.insert("scope".into(), json!(scope));
        base.insert("mode".into(), json!(mode));
        base.insert("interval_minutes".into(), json!(interval));
        base.insert("enabled".into(), json!(enabled));
        base.insert("watch".into(), json!(watch));
        base.insert("debounce_sec".into(), json!(debounce));
        if enabled {
            // 只开实时、不想定时兜底的场景：间隔留着但不排下一次
            let reset = matches!(base.get("next_run"), None | Some(Value::Null))
                || previous_interval != Some(interval)
                || py_truthy(payload.get("reset_timer"));
            if reset {
                base.insert("next_run".into(), json!(now + interval as f64 * 60.0));
            }
        } else {
            base.insert("next_run".into(), Value::Null);
        }

        let saved = base.clone();
        match existing_idx {
            Some(idx) => inner.tasks[idx] = base,
            None => inner.tasks.push(base),
        }
        drop(inner);
        self.persist();
        self.sync_watch();
        let display_scope = {
            let sc = saved.get("scope").map(py_str).unwrap_or_default();
            if sc.is_empty() {
                "全部媒体库".to_string()
            } else {
                sc
            }
        };
        log_info(
            "scheduler",
            &format!(
                "自动化任务已保存：{}（{}，每 {} 分钟{}）",
                saved.get("name").map(py_str).unwrap_or_default(),
                display_scope,
                interval,
                if py_truthy(saved.get("watch")) {
                    "，实时监听开"
                } else {
                    ""
                }
            ),
        );
        Ok(saved)
    }

    pub fn remove(&self, task_id: &str) -> bool {
        let removed = {
            let mut inner = self.lock_inner();
            let before = inner.tasks.len();
            inner
                .tasks
                .retain(|t| t.get("id").map(py_str).as_deref() != Some(task_id));
            let removed = inner.tasks.len() != before;
            if inner.running_task.as_deref() == Some(task_id) {
                inner.running_task = None;
            }
            removed
        };
        if removed {
            self.persist();
            self.sync_watch();
            log_info("scheduler", &format!("自动化任务已删除：{task_id}"));
        }
        removed
    }

    pub fn set_enabled(
        &self,
        task_id: &str,
        enabled: bool,
    ) -> Result<Map<String, Value>, SchedError> {
        let saved = {
            let mut inner = self.lock_inner();
            let now = now_ts();
            let task = inner
                .tasks
                .iter_mut()
                .find(|t| t.get("id").map(py_str).as_deref() == Some(task_id));
            let Some(task) = task else {
                return Err(SchedError::NotFound("这条任务不存在".into()));
            };
            task.insert("enabled".into(), json!(enabled));
            if enabled {
                let interval = task
                    .get("interval_minutes")
                    .and_then(as_int)
                    .unwrap_or(DEFAULT_INTERVAL);
                task.insert("next_run".into(), json!(now + interval as f64 * 60.0));
            } else {
                task.insert("next_run".into(), Value::Null);
            }
            task.clone()
        };
        self.persist();
        self.sync_watch();
        log_info(
            "scheduler",
            &format!(
                "自动化任务「{}」已{}",
                saved.get("name").map(py_str).unwrap_or_default(),
                if enabled { "启用" } else { "停用" }
            ),
        );
        Ok(saved)
    }

    pub fn run_now(
        &self,
        task_id: &str,
        reason: &str,
    ) -> Result<Map<String, Value>, SchedError> {
        let task = self
            .lock_inner()
            .tasks
            .iter()
            .find(|t| t.get("id").map(py_str).as_deref() == Some(task_id))
            .cloned();
        match task {
            Some(task) => Ok(self.fire(&task, reason)),
            None => Err(SchedError::NotFound("这条任务不存在".into())),
        }
    }

    // ---------- 状态 ----------

    pub fn status(&self) -> Value {
        let (count, enabled_count, next_run, running_task, watch_count) = {
            let inner = self.lock_inner();
            let enabled: Vec<&Map<String, Value>> = inner
                .tasks
                .iter()
                .filter(|t| py_truthy(t.get("enabled")))
                .collect();
            let next_runs: Vec<f64> = enabled
                .iter()
                .filter(|t| py_truthy(t.get("next_run")))
                .filter_map(|t| t.get("next_run").and_then(as_f64))
                .collect();
            let next_run = next_runs.into_iter().fold(None, |acc: Option<f64>, v| {
                Some(match acc {
                    Some(cur) => cur.min(v),
                    None => v,
                })
            });
            let watch_count = enabled
                .iter()
                .filter(|t| py_truthy(t.get("watch")))
                .count();
            (
                inner.tasks.len(),
                enabled.len(),
                next_run,
                inner.running_task.clone(),
                watch_count,
            )
        };
        let mut payload = Map::new();
        payload.insert("count".into(), json!(count));
        payload.insert("enabled_count".into(), json!(enabled_count));
        payload.insert("enabled".into(), json!(enabled_count > 0));
        payload.insert("autostart".into(), json!(self.autostart()));
        payload.insert(
            "next_run".into(),
            next_run.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        payload.insert(
            "running_task".into(),
            running_task
                .map(|v| json!(v))
                .unwrap_or(Value::Null),
        );
        payload.insert("watch_available".into(), json!(self.watch.available()));
        payload.insert(
            "watch_reason".into(),
            json!(self.watch.unavailable_reason()),
        );
        payload.insert("watch_count".into(), json!(watch_count));
        payload.insert("busy".into(), json!(self.runner.busy()));
        payload.insert("now".into(), json!(now_ts()));
        Value::Object(payload)
    }

    // ---------- 线程 ----------

    pub fn start(self: &Arc<Self>) {
        {
            let mut thread = self.thread.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(handle) = thread.as_ref() {
                if !handle.is_finished() {
                    return;
                }
            }
            {
                let mut stop = self.stop_flag.lock().unwrap_or_else(|e| e.into_inner());
                *stop = false;
            }
            let owner = Arc::clone(self);
            match std::thread::Builder::new()
                .name("ws-scheduler".into())
                .spawn(move || owner.loop_thread())
            {
                Ok(handle) => *thread = Some(handle),
                Err(exc) => log_error("scheduler", &format!("启动定时线程失败：{exc}")),
            }
        }
        self.sync_watch();
    }

    pub fn stop(&self) {
        {
            let mut stop = self.stop_flag.lock().unwrap_or_else(|e| e.into_inner());
            *stop = true;
            self.stop_cv.notify_all();
        }
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        self.watch.stop();
    }

    /// 媒体库目录改过之后调用：把不在库里的范围标出来，时间不动。
    pub fn reconfigure(&self, announce: bool) {
        {
            let mut inner = self.lock_inner();
            for task in inner.tasks.iter_mut() {
                let scope = task.get("scope").map(py_str).unwrap_or_default();
                if !scope.is_empty() && !self.scope_exists(&scope) {
                    task.insert(
                        "last_result".into(),
                        json!("监控目录已不在媒体库内，等改设置"),
                    );
                }
            }
        }
        if announce {
            let count = self.lock_inner().tasks.len();
            log_info(
                "scheduler",
                &format!("自动化任务已按新设置重新排期（共 {count} 条）"),
            );
        }
        self.sync_watch();
    }

    // ---------- 内部 ----------

    fn loop_thread(self: Arc<Self>) {
        loop {
            {
                let stop = self.stop_flag.lock().unwrap_or_else(|e| e.into_inner());
                if *stop {
                    return;
                }
                let (guard, _) = self
                    .stop_cv
                    .wait_timeout(stop, Duration::from_secs(1))
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    return;
                }
            }
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.tick()));
            if let Err(payload) = outcome {
                let message = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "未知异常".to_string()
                };
                log_error("scheduler", &format!("定时任务执行出错：{message}"));
            }
        }
    }

    fn tick(&self) {
        self.settle();
        let now = now_ts();
        let due: Vec<Map<String, Value>> = {
            let inner = self.lock_inner();
            inner
                .tasks
                .iter()
                .filter(|t| {
                    py_truthy(t.get("enabled"))
                        && py_truthy(t.get("next_run"))
                        && t.get("next_run")
                            .and_then(as_f64)
                            .map(|nr| now >= nr)
                            .unwrap_or(false)
                })
                .cloned()
                .collect()
        };
        for task in due {
            if self.runner.busy() {
                // 前面的任务还没跑完，这条顺延，别堆着
                let id = task.get("id").map(py_str).unwrap_or_default();
                self.reschedule(&id, true);
                continue;
            }
            self.fire(&task, "定时");
        }
    }

    /// 上一轮跑完了，把结果写回触发它的那条任务。
    fn settle(&self) {
        let result = {
            let mut inner = self.lock_inner();
            let Some(task_id) = inner.running_task.clone() else {
                return;
            };
            if self.runner.busy() {
                return;
            }
            inner.running_task = None;
            let result = format!(
                "完成：成功 {}，失败 {}",
                self.runner.succeeded(),
                self.runner.failed()
            );
            if let Some(task) = inner
                .tasks
                .iter_mut()
                .find(|t| t.get("id").map(py_str).as_deref() == Some(task_id.as_str()))
            {
                task.insert("last_result".into(), json!(result));
            }
            result
        };
        self.persist();
        log_info("scheduler", &format!("自动化本轮{result}"));
    }

    fn reschedule(&self, task_id: &str, skip_note: bool) {
        {
            let mut inner = self.lock_inner();
            let now = now_ts();
            if let Some(task) = inner
                .tasks
                .iter_mut()
                .find(|t| t.get("id").map(py_str).as_deref() == Some(task_id))
            {
                if py_truthy(task.get("enabled")) {
                    let interval = task
                        .get("interval_minutes")
                        .and_then(as_int)
                        .unwrap_or(DEFAULT_INTERVAL);
                    task.insert("next_run".into(), json!(now + interval as f64 * 60.0));
                }
                if skip_note {
                    task.insert("last_result".into(), json!("上一轮还在跑，本次跳过"));
                }
            }
        }
        self.persist();
    }

    fn sync_watch(&self) {
        let tasks = self.tasks();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.watch.sync(&tasks);
        }));
        if let Err(payload) = outcome {
            let message = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "未知异常".to_string()
            };
            log_error("scheduler", &format!("实时监听同步失败：{message}"));
        }
    }

    /// 从监听到的文件里挑出真正需要处理的。
    ///
    /// 已经刮好、而且文件没动过的直接跳过；任务记录被删掉但产物还在磁盘上的，
    /// 也直接复用，不能因为 state.db 里少了这一行就把已有结果重新刮一遍。
    fn new_or_changed(&self, paths: &[String]) -> Vec<String> {
        let files: Vec<String> = paths
            .iter()
            .filter(|p| Path::new(p.as_str()).is_file())
            .cloned()
            .collect();
        let cfg = self.cfg.load();
        let scrape = &cfg.scrape;
        let flags = (
            scrape.write_nfo,
            scrape.write_poster,
            scrape.write_fanart,
            scrape.thumb.enabled,
        );
        let known = match self.store.get_many(paths) {
            Ok(map) => map,
            Err(exc) => {
                log_warn("scheduler", &format!("读取刮削记录失败：{exc}"));
                HashMap::new()
            }
        };
        let mut todo: Vec<String> = Vec::new();
        let mut fresh: Vec<String> = Vec::new();
        for path in &files {
            let (size, mtime) = signature(Path::new(path));
            match known.get(path) {
                None => fresh.push(path.clone()),
                Some(item) => {
                    let same = (item.status == "ok" || item.status == "skipped")
                        && item.size == size as i64
                        && (item.mtime - mtime).abs() < 1.0;
                    if same {
                        continue;
                    }
                    todo.push(path.clone());
                }
            }
        }
        if !fresh.is_empty() {
            let (ready, missing) =
                split_by_products(&fresh, flags.0, flags.1, flags.2, flags.3);
            if !ready.is_empty() {
                log_info(
                    "scheduler",
                    &format!(
                        "监听：{} 个文件产物齐全（记录已删，不再登记）",
                        ready.len()
                    ),
                );
            }
            todo.extend(missing);
        }
        todo
    }

    /// 实时监听攒够一批文件后走这里：只处理这几个文件，不整库扫描。
    fn fire_files(&self, task_id: &str, paths: &[String]) -> bool {
        let task = self
            .lock_inner()
            .tasks
            .iter()
            .find(|t| t.get("id").map(py_str).as_deref() == Some(task_id))
            .cloned();
        let Some(task) = task else {
            return false;
        };
        if !py_truthy(task.get("enabled")) {
            return false;
        }
        if self.runner.busy() {
            return false;
        }
        let todo = self.new_or_changed(paths);
        if todo.is_empty() {
            return true; // 都是刮好且没变过的，不用跑
        }
        let full = task.get("mode").map(py_str).as_deref() == Some("full");
        let started = self.runner.start(false, Some(todo.clone()), full, true);
        if !started {
            return false;
        }
        {
            let mut inner = self.lock_inner();
            let now = now_ts();
            inner.running_task = Some(task_id.to_string());
            if let Some(item) = inner
                .tasks
                .iter_mut()
                .find(|t| t.get("id").map(py_str).as_deref() == Some(task_id))
            {
                let runs = item.get("runs").and_then(as_int).unwrap_or(0) + 1;
                item.insert("runs".into(), json!(runs));
                item.insert("last_run".into(), json!(now));
                item.insert(
                    "last_result".into(),
                    json!(format!("实时触发：{} 个新文件", todo.len())),
                );
            }
        }
        self.persist();
        true
    }

    fn fire(&self, task: &Map<String, Value>, reason: &str) -> Map<String, Value> {
        let task_id = task.get("id").map(py_str).unwrap_or_default();
        let name = task.get("name").map(py_str).unwrap_or_default();
        let now = now_ts();
        if self.runner.busy() {
            self.reschedule(&task_id, true);
            log_info(
                "scheduler",
                &format!("{reason}触发跳过：「{name}」排队中，上一轮还在跑"),
            );
            return fire_result(
                false,
                false,
                "上一轮还没跑完，这次先跳过（已顺延到下一轮）",
            );
        }

        let full = task.get("mode").map(py_str).as_deref() == Some("full");
        let scope = task.get("scope").map(py_str).unwrap_or_default();
        let started;
        if !scope.is_empty() {
            let paths = self.collect(&scope);
            if paths.is_empty() {
                self.reschedule(&task_id, false);
                {
                    let mut inner = self.lock_inner();
                    if let Some(item) = inner
                        .tasks
                        .iter_mut()
                        .find(|t| t.get("id").map(py_str).as_deref() == Some(task_id.as_str()))
                    {
                        item.insert(
                            "last_result".into(),
                            json!("监控目录里没有 strm 文件"),
                        );
                    }
                }
                self.persist();
                return fire_result(false, false, "监控目录里没有 strm 文件，检查一下路径");
            }
            // 范围模式：只碰这个目录里的文件。register_ready=False：后台例行
            // 扫描，用户从列表里删掉的任务（产物还齐）不要重新登记回来。
            started = self.runner.start(false, Some(paths), full, false);
        } else {
            started = self.runner.start(full, None, full, true);
        }

        let mut next_for_log: Option<f64> = None;
        let mut still_enabled = false;
        {
            let mut inner = self.lock_inner();
            if let Some(item) = inner
                .tasks
                .iter_mut()
                .find(|t| t.get("id").map(py_str).as_deref() == Some(task_id.as_str()))
            {
                still_enabled = py_truthy(item.get("enabled"));
                if still_enabled {
                    let interval = item
                        .get("interval_minutes")
                        .and_then(as_int)
                        .unwrap_or(DEFAULT_INTERVAL);
                    let next = now + interval as f64 * 60.0;
                    item.insert("next_run".into(), json!(next));
                    next_for_log = Some(next);
                }
                if started {
                    let runs = item.get("runs").and_then(as_int).unwrap_or(0) + 1;
                    item.insert("runs".into(), json!(runs));
                    item.insert("last_run".into(), json!(now));
                    item.insert(
                        "last_result".into(),
                        json!(if full {
                            "正在跑（全量重刮）"
                        } else {
                            "正在跑（增量）"
                        }),
                    );
                }
            }
            if started {
                inner.running_task = Some(task_id.clone());
            }
        }
        if !started {
            return fire_result(false, false, "任务已经在跑了");
        }

        self.persist();
        let scope_note = if scope.is_empty() {
            "（全部媒体库）".to_string()
        } else {
            format!("（只跑 {scope}）")
        };
        let next_note = if still_enabled {
            format!(
                "，下次 {}",
                next_for_log.map(fmt_ts).unwrap_or_else(|| "—".to_string())
            )
        } else {
            String::new()
        };
        log_info(
            "scheduler",
            &format!(
                "{reason}触发「{name}」：{}扫描{scope_note}{next_note}",
                if full { "全量" } else { "增量" }
            ),
        );
        fire_result(
            true,
            true,
            &format!(
                "「{name}」已开始{}扫描{}",
                if full { "全量" } else { "增量" },
                if scope.is_empty() {
                    String::new()
                } else {
                    format!("，只处理 {scope}")
                }
            ),
        )
    }

    fn scope_exists(&self, scope: &str) -> bool {
        let resolved = resolve_for_compare(scope);
        Path::new(&resolved).is_dir()
    }

    fn roots_for_scope(&self) -> Vec<String> {
        self.cfg
            .load()
            .scan
            .roots
            .iter()
            .map(|root| resolve_for_compare(root))
            .collect()
    }

    /// 空 = 全部媒体库；否则必须是媒体库根目录或它下面的子目录。
    fn clean_scope(&self, raw: &str) -> Result<String, SchedError> {
        let text = raw.trim();
        if text.is_empty() {
            return Ok(String::new());
        }
        if !Path::new(text).is_absolute() {
            return Err(SchedError::Invalid(
                "监控目录要写容器内的绝对路径".into(),
            ));
        }
        let target = resolve_for_compare(text);
        let target_key = norm_key(&target);
        let sep = if cfg!(windows) { '\\' } else { '/' };
        for root in self.roots_for_scope() {
            let root_key = norm_key(&root);
            if target_key == root_key
                || target_key.starts_with(&format!("{root_key}{sep}"))
            {
                return Ok(target);
            }
        }
        Err(SchedError::Invalid(
            "这个目录不在媒体库范围内，先在设置里把上级目录加进去".into(),
        ))
    }

    /// 把监控目录展开成 strm 列表（递归子目录）。
    fn collect(&self, scope: &str) -> Vec<String> {
        if !self.scope_exists(scope) {
            return Vec::new();
        }
        let cfg = self.cfg.load();
        scan_rows(
            &[scope.to_string()],
            &cfg.scan.extensions,
            true,
            None,
        )
        .into_iter()
        .map(|row| row.0)
        .collect()
    }

    fn load(&self) {
        let raw = self.store.get_meta(META_TASKS, "").unwrap_or_default();
        let mut loaded: Vec<Map<String, Value>> = Vec::new();
        if !raw.is_empty() {
            match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Array(items)) => {
                    for item in items {
                        if let Value::Object(map) = item {
                            if map.get("id").map(|v| py_truthy(Some(v))).unwrap_or(false) {
                                loaded.push(map);
                            }
                        }
                    }
                }
                _ => log_warn("scheduler", "自动化任务记录解析失败，已忽略"),
            }
        }
        if loaded.is_empty() {
            // 老版本只有一个全局间隔：升级后自动变成一条「全部媒体库」任务
            let cfg = self.cfg.load();
            let interval = cfg.scan.interval_minutes.max(0);
            if interval >= MIN_INTERVAL {
                let mode = if cfg.scan.schedule_mode == "full" {
                    "full"
                } else {
                    "incremental"
                };
                let mut task = Map::new();
                task.insert("id".into(), json!(new_task_id()));
                task.insert("name".into(), json!("全部媒体库"));
                task.insert("scope".into(), json!(""));
                task.insert("mode".into(), json!(mode));
                task.insert("interval_minutes".into(), json!(interval));
                task.insert("enabled".into(), json!(true));
                task.insert(
                    "next_run".into(),
                    json!(now_ts() + interval as f64 * 60.0),
                );
                task.insert("last_run".into(), Value::Null);
                task.insert("last_result".into(), json!(""));
                task.insert("runs".into(), json!(0));
                loaded.push(task);
                log_info(
                    "scheduler",
                    &format!("已把原来的「每 {interval} 分钟」定时设置转成一条自动化任务"),
                );
            }
        }
        for task in loaded.iter_mut() {
            let defaults: [(&str, Value); 9] = [
                ("scope", json!("")),
                ("mode", json!("incremental")),
                ("interval_minutes", json!(DEFAULT_INTERVAL)),
                ("enabled", json!(true)),
                ("last_run", Value::Null),
                ("last_result", json!("")),
                ("runs", json!(0)),
                ("watch", json!(false)),
                ("debounce_sec", json!(DEFAULT_DEBOUNCE)),
            ];
            for (key, value) in defaults {
                if !task.contains_key(key) {
                    task.insert(key.to_string(), value);
                }
            }
            if !py_truthy(task.get("enabled")) {
                task.insert("next_run".into(), Value::Null);
            } else if !py_truthy(task.get("next_run")) {
                let interval = task
                    .get("interval_minutes")
                    .and_then(as_int)
                    .unwrap_or(DEFAULT_INTERVAL);
                task.insert(
                    "next_run".into(),
                    json!(now_ts() + interval as f64 * 60.0),
                );
            }
        }
        let count = loaded.len();
        let mut inner = self.lock_inner();
        inner.tasks = loaded;
        drop(inner);
        if count > 0 {
            log_info("scheduler", &format!("已载入 {count} 条自动化任务"));
        }
    }

    fn persist(&self) {
        let payload = {
            let inner = self.lock_inner();
            serde_json::to_string(
                &inner
                    .tasks
                    .iter()
                    .cloned()
                    .map(Value::Object)
                    .collect::<Vec<_>>(),
            )
            .unwrap_or_else(|_| "[]".to_string())
        };
        if let Err(exc) = self.store.set_meta(META_TASKS, &payload) {
            log_warn("scheduler", &format!("自动化任务写库失败：{exc}"));
        }
    }
}

// ---------- 小工具 ----------

fn new_task_id() -> String {
    format!("t{:08x}", rand::random::<u32>())
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn fire_result(ok: bool, started: bool, message: &str) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("ok".into(), json!(ok));
    map.insert("started".into(), json!(started));
    map.insert("message".into(), json!(message));
    map
}

fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// 模拟 Python 的 `str(x or "")`。
fn py_str(value: &Value) -> String {
    if !py_truthy(Some(value)) {
        return String::new();
    }
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(_) => "True".to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn py_str_opt(value: Option<&Value>) -> String {
    value.map(py_str).unwrap_or_default()
}

fn as_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn default_name(scope: &str) -> String {
    let text = scope.trim();
    if text.is_empty() {
        return "全部媒体库".to_string();
    }
    match Path::new(text).file_name() {
        Some(name) if !name.is_empty() => name.to_string_lossy().to_string(),
        _ => "自动化任务".to_string(),
    }
}

fn fmt_ts(ts: f64) -> String {
    if ts == 0.0 || !ts.is_finite() {
        return "—".to_string();
    }
    match Local.timestamp_opt(ts as i64, 0).single() {
        Some(dt) => dt.format("%m-%d %H:%M").to_string(),
        None => "—".to_string(),
    }
}

fn strip_verbatim(text: &str) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        if rest.len() >= 2 && rest.as_bytes().get(1) == Some(&b':') {
            return rest.to_string();
        }
        if let Some(unc) = rest.strip_prefix(r"UNC\") {
            return format!(r"\\{unc}");
        }
        return rest.to_string();
    }
    text.to_string()
}

fn lexical_abs(raw: &str) -> String {
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().to_string()
}

/// 像 Python `Path.resolve()` 一样拿规范路径；不存在时退回词法绝对路径。
fn resolve_for_compare(raw: &str) -> String {
    let path = Path::new(raw);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    match std::fs::canonicalize(&abs) {
        Ok(resolved) => strip_verbatim(&resolved.to_string_lossy()),
        Err(_) => lexical_abs(&abs.to_string_lossy()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::media::signature;
    use std::fs;

    fn make_cfg(roots: Vec<String>) -> Arc<Config> {
        let mut cfg = Config::default();
        cfg.scan.roots = roots;
        cfg.scan.extensions = vec![".strm".into()];
        Arc::new(cfg)
    }

    fn make_sched(root: &Path) -> (Arc<Scheduler>, Arc<StateStore>) {
        let store = Arc::new(StateStore::open_in_memory().unwrap());
        let cfg = make_cfg(vec![root.to_string_lossy().to_string()]);
        let runner = Runner::new(cfg.clone(), store.clone());
        (Scheduler::new(cfg, runner, store.clone()), store)
    }

    #[test]
    fn legacy_interval_becomes_one_default_task() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StateStore::open_in_memory().unwrap());
        let mut cfg = Config::default();
        cfg.scan.roots = vec![dir.path().to_string_lossy().to_string()];
        cfg.scan.interval_minutes = 30;
        cfg.scan.schedule_mode = "full".into();
        let cfg = Arc::new(cfg);
        let runner = Runner::new(cfg.clone(), store.clone());
        let sched = Scheduler::new(cfg, runner, store);
        let tasks = sched.tasks();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["name"], json!("全部媒体库"));
        assert_eq!(tasks[0]["interval_minutes"], json!(30));
        assert_eq!(tasks[0]["mode"], json!("full"));
        assert_eq!(tasks[0]["watch"], json!(false));
        assert!(tasks[0]["next_run"].as_f64().unwrap() > now_ts() + 1700.0);
        let st = sched.status();
        assert_eq!(st["count"], json!(1));
        assert_eq!(st["enabled_count"], json!(1));
        assert_eq!(st["enabled"], json!(true));
        assert!(st["next_run"].as_f64().is_some());
    }

    #[test]
    fn save_validates_and_normalizes_like_python() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("子目录");
        fs::create_dir_all(&sub).unwrap();
        let (sched, _store) = make_sched(dir.path());

        // 间隔太小 / 太大 / 非法执行方式 / 越界目录 / 改不存在的任务
        let bad = |payload: Value| -> SchedError {
            let map = payload.as_object().unwrap().clone();
            sched.save(&map, None).unwrap_err()
        };
        assert_eq!(
            bad(json!({"name": "x", "interval_minutes": 1, "scope": ""})),
            SchedError::Invalid(format!("间隔不能小于 {MIN_INTERVAL} 分钟"))
        );
        assert_eq!(
            bad(json!({"name": "x", "interval_minutes": 90000, "scope": ""})),
            SchedError::Invalid("间隔最多 7 天（10080 分钟）".into())
        );
        assert_eq!(
            bad(json!({"name": "x", "interval_minutes": 60, "scope": "", "mode": "whatever"})),
            SchedError::Invalid("执行方式只能是增量或全量".into())
        );
        let outside = if cfg!(windows) {
            "C:////definitely-not-in-roots"
        } else {
            "/etc"
        };
        assert_eq!(
            bad(json!({"name": "x", "interval_minutes": 60, "scope": outside})),
            SchedError::Invalid("这个目录不在媒体库范围内，先在设置里把上级目录加进去".into())
        );
        assert_eq!(
            sched
                .save(
                    json!({"id": "nope", "name": "x", "interval_minutes": 60})
                        .as_object()
                        .unwrap(),
                    None
                )
                .unwrap_err(),
            SchedError::NotFound("这条任务不存在，可能已经被删掉了".into())
        );
        assert_eq!(
            bad(json!({"name": "x", "interval_minutes": 60, "watch": true, "debounce_sec": 3})),
            SchedError::Invalid(format!("静默时间不能小于 {MIN_DEBOUNCE} 秒"))
        );

        // 新建：默认名取目录名；next_run 约等于 interval 后
        let saved = sched
            .save(
                json!({
                    "scope": sub.to_string_lossy(),
                    "mode": "incremental",
                    "interval_minutes": 30,
                    "enabled": true,
                })
                .as_object()
                .unwrap(),
                None,
            )
            .unwrap();
        assert_eq!(saved["name"], json!("子目录"));
        let id = saved["id"].as_str().unwrap().to_string();
        let next = saved["next_run"].as_f64().unwrap();
        assert!((next - (now_ts() + 1800.0)).abs() < 120.0);
        assert_eq!(saved["watch"], json!(false));
        assert_eq!(saved["debounce_sec"], json!(60));

        // 修改：改间隔立刻重算下次时间
        let changed = sched
            .save(
                json!({
                    "id": id, "scope": sub.to_string_lossy(),
                    "interval_minutes": 60, "enabled": true,
                })
                .as_object()
                .unwrap(),
                None,
            )
            .unwrap();
        let next = changed["next_run"].as_f64().unwrap();
        assert!((next - (now_ts() + 3600.0)).abs() < 120.0);

        // 停用后没有下次时间；启用后恢复
        let off = sched.set_enabled(&id, false).unwrap();
        assert_eq!(off["enabled"], json!(false));
        assert_eq!(off["next_run"], Value::Null);
        let on = sched.set_enabled(&id, true).unwrap();
        assert!(on["next_run"].as_f64().is_some());

        // 删除 / 重复删除
        assert!(sched.remove(&id));
        assert!(!sched.remove(&id));
        assert_eq!(
            sched.set_enabled(&id, true).unwrap_err(),
            SchedError::NotFound("这条任务不存在".into())
        );
    }

    #[test]
    fn tasks_persist_in_meta_and_reload_fresh_state() {
        let dir = tempfile::tempdir().unwrap();
        let (sched, store) = make_sched(dir.path());
        let saved = sched
            .save(
                json!({
                    "name": "全库兜底", "scope": "",
                    "interval_minutes": 600, "enabled": false,
                    "watch": true, "debounce_sec": 45,
                })
                .as_object()
                .unwrap(),
                None,
            )
            .unwrap();
        let id = saved["id"].as_str().unwrap();
        assert_eq!(saved["next_run"], Value::Null);
        // 停用的任务不排时间也不监听
        assert_eq!(sched.status()["next_run"], Value::Null);
        assert_eq!(sched.status()["watch_count"], json!(0));
        let raw = store.get_meta(META_TASKS, "").unwrap();
        assert!(raw.contains("全库兜底"), "{raw}");
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed[0]["debounce_sec"], json!(45));

        // 用同一份 meta 再建一个调度器：任务还在，停用的仍停用
        let cfg = Arc::new(Config {
            scan: crate::config::ScanConfig {
                roots: vec![dir.path().to_string_lossy().to_string()],
                ..Config::default().scan
            },
            ..Config::default()
        });
        let runner = Runner::new(cfg.clone(), store.clone());
        let again = Scheduler::new(cfg, runner, store);
        let tasks = again.tasks();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["id"], json!(id));
        assert_eq!(tasks[0]["enabled"], json!(false));
        assert_eq!(tasks[0]["watch"], json!(true));
        assert!(tasks[0].get("watchState").is_some());
        assert!(again.remove(id));
    }

    #[test]
    fn fire_scope_only_touches_scope_and_reports_empty() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("范围");
        fs::create_dir_all(&sub).unwrap();
        // 范围外 & 范围内各一个无效 strm（地址无法解析，worker 很快失败）
        fs::write(dir.path().join("外面.strm"), "not-a-url\n").unwrap();
        fs::write(sub.join("内.strm"), "not-a-url\n").unwrap();
        let (sched, _store) = make_sched(dir.path());
        let saved = sched
            .save(
                json!({
                    "name": "只扫范围", "scope": sub.to_string_lossy(),
                    "interval_minutes": 60, "enabled": true,
                })
                .as_object()
                .unwrap(),
                None,
            )
            .unwrap();
        let id = saved["id"].as_str().unwrap().to_string();
        let result = sched.run_now(&id, "网页手动").unwrap();
        assert_eq!(result["ok"], json!(true), "{result:?}");
        assert_eq!(result["started"], json!(true));
        assert!(result["message"].as_str().unwrap().contains("只处理"));
        let tasks = sched.tasks();
        let row = tasks
            .iter()
            .find(|t| t["id"] == json!(id))
            .unwrap();
        assert_eq!(row["runs"], json!(1));
        assert!(row["last_run"].as_f64().is_some());
        assert_eq!(row["last_result"], json!("正在跑（增量）"));
        // 等 worker 跑完（探测失败很快）
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline && sched.runner.busy() {
            std::thread::sleep(Duration::from_millis(100));
        }
        // settle 由定时线程做；手动调一次 settle 验证结果回写
        sched.settle();
        let row = sched
            .tasks()
            .into_iter()
            .find(|t| t["id"] == json!(id))
            .unwrap();
        assert!(row["last_result"]
            .as_str()
            .unwrap()
            .starts_with("完成：成功"), "{}", row["last_result"]);
        // 下一次时间已顺延
        assert!(row["next_run"].as_f64().unwrap() > now_ts() + 3000.0);

        // 空范围：明确提示没文件
        let empty = dir.path().join("空");
        fs::create_dir_all(&empty).unwrap();
        let saved2 = sched
            .save(
                json!({"scope": empty.to_string_lossy(), "interval_minutes": 30})
                    .as_object()
                    .unwrap(),
                None,
            )
            .unwrap();
        let id2 = saved2["id"].as_str().unwrap().to_string();
        let r2 = sched.run_now(&id2, "定时").unwrap();
        assert_eq!(r2["ok"], json!(false));
        assert_eq!(r2["started"], json!(false));
        assert!(r2["message"].as_str().unwrap().contains("没有 strm"));
        let row2 = sched
            .tasks()
            .into_iter()
            .find(|t| t["id"] == json!(id2))
            .unwrap();
        assert_eq!(row2["last_result"], json!("监控目录里没有 strm 文件"));
    }

    #[test]
    fn tick_fires_due_task_and_settles_result() {
        let dir = tempfile::tempdir().unwrap();
        let scope = dir.path().join("定时");
        fs::create_dir_all(&scope).unwrap();
        fs::write(scope.join("x.strm"), "not-a-url\n").unwrap();
        let (sched, _store) = make_sched(dir.path());
        let saved = sched
            .save(
                json!({
                    "name": "到点就扫", "scope": scope.to_string_lossy(),
                    "interval_minutes": 5, "enabled": true,
                })
                .as_object()
                .unwrap(),
                None,
            )
            .unwrap();
        let id = saved["id"].as_str().unwrap().to_string();
        // 把下次时间拨到过去，模拟「到点了」
        {
            let mut inner = sched.lock_inner();
            let task = inner
                .tasks
                .iter_mut()
                .find(|t| t["id"] == json!(id))
                .unwrap();
            task.insert("next_run".into(), json!(now_ts() - 1.0));
        }
        sched.tick();
        let row = sched.get(&id).unwrap();
        assert_eq!(row["runs"], json!(1), "{row}");
        assert_eq!(row["last_result"], json!("正在跑（增量）"));
        assert!(row["next_run"].as_f64().unwrap() > now_ts() + 200.0);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline && sched.runner.busy() {
            std::thread::sleep(Duration::from_millis(100));
        }
        sched.settle();
        let row = sched.get(&id).unwrap();
        assert!(row["last_result"]
            .as_str()
            .unwrap()
            .starts_with("完成：成功"), "{}", row["last_result"]);
    }

    #[test]
    fn new_or_changed_skips_ready_unchanged_and_reuses_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let done = dir.path().join("已刮好.strm");
        let broken = dir.path().join("上次失败.strm");
        let fresh = dir.path().join("新来的.strm");
        let orphan = dir.path().join("记录删了.strm");
        for p in [&done, &broken, &fresh, &orphan] {
            fs::write(p, "http://example.invalid/x.mkv\n").unwrap();
        }
        let (sched, store) = make_sched(dir.path());
        // done / broken 有记录；done=ok，broken=failed；orphan 无记录但产物齐全
        let rows: Vec<(String, i64, f64)> = [&done, &broken]
            .iter()
            .map(|p| {
                let (s, m) = signature(p);
                (p.to_string_lossy().to_string(), s as i64, m)
            })
            .collect();
        store.ensure(&rows).unwrap();
        store
            .mark_ok(&done.to_string_lossy(), "", 120.0, None, None)
            .unwrap();
        store
            .mark_failed(&broken.to_string_lossy(), "boom", 0.0)
            .unwrap();
        // 给 orphan 造齐产物（按当前配置：nfo/poster/fanart/thumb）
        let orphan_str = orphan.to_string_lossy().to_string();
        let target = crate::media::build_target(Path::new(&orphan_str));
        fs::write(&target.nfo, "x").unwrap();
        fs::write(&target.poster, "x").unwrap();
        fs::write(&target.fanart, "x").unwrap();
        fs::write(&target.thumb, "x").unwrap();
        let todo = sched.new_or_changed(&[
            done.to_string_lossy().to_string(),
            broken.to_string_lossy().to_string(),
            fresh.to_string_lossy().to_string(),
            orphan_str.clone(),
        ]);
        let mut names: Vec<String> = todo
            .iter()
            .map(|p| Path::new(p).file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["上次失败.strm", "新来的.strm"]);
    }
}
