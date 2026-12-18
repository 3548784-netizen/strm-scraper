//! 实时监听：目录里一出现新的 strm 就入队刮削，不用等下一轮定时。
//!
//! 对应 Python 的 `scraper/watcher.py`。定时轮询间隔短了扛不住整库遍历，
//! 实时监听走操作系统文件事件，只处理新落地的那几个文件。
//!
//! 必须处理的现实问题：
//! - **事件风暴**：批量生成一次就是几百上千个文件，收到事件先攒着，静默
//!   一段时间（默认 60 秒）再一次性入队；
//! - **自己触发自己**：刮削会写出海报、NFO、缩略图，只认扫描扩展名；
//! - **监听可能根本不生效**：网络盘 / 挂载盘 / 容器跨系统挂载收不到事件。
//!   启用后先写一个探针文件自检，收不到就明确降级为定时轮询并写明原因。

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use notify::event::{CreateKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as NotifyWatcher};
use serde_json::{json, Map, Value};

use crate::config::SharedConfig;
use crate::logs::{log_error, log_info, log_warn};
use crate::media::{is_media_file, wanted_extensions};

pub const MIN_DEBOUNCE: i64 = 10;
pub const MAX_DEBOUNCE: i64 = 900;
pub const DEFAULT_DEBOUNCE: i64 = 60;
pub const PROBE_WAIT_SECS: f64 = 6.0;
pub const PROBE_PREFIX: &str = ".strm-watch-probe";
pub const BUSY_RETRY_SECS: f64 = 30.0;

/// 攒够一批文件后的回调：返回 true 表示真的入队了；返回 false
/// （比如上一轮还在跑）会把这批文件留着稍后再试。
pub type BatchCallback = Arc<dyn Fn(&str, &[String]) -> bool + Send + Sync>;

/// 可等待的信号（探针命中 / 定时器取消共用）。
#[derive(Clone)]
struct Signal {
    state: Arc<(Mutex<bool>, Condvar)>,
}

impl Signal {
    fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn set(&self) {
        let (lock, cv) = &*self.state;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }

    fn wait(&self, seconds: f64) -> bool {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*guard {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _timeout) = cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
        true
    }

    fn ptr_eq(&self, other: &Signal) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }
}

/// 可取消的一次性定时器（对应 Python `threading.Timer`）。
struct Timer {
    cancelled: Signal,
}

impl Timer {
    fn new(delay_secs: f64, fire: impl FnOnce() + Send + 'static) -> Self {
        let cancelled = Signal::new();
        let signal = cancelled.clone();
        let _ = std::thread::Builder::new()
            .name("ws-watch-timer".into())
            .spawn(move || {
                let (lock, cv) = &*signal.state;
                let mut flag = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *flag {
                    return;
                }
                let deadline = Instant::now() + Duration::from_secs_f64(delay_secs.max(0.0));
                loop {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (guard, _timeout) = cv
                        .wait_timeout(flag, deadline - now)
                        .unwrap_or_else(|e| e.into_inner());
                    flag = guard;
                    if *flag {
                        return;
                    }
                }
                if *flag {
                    return;
                }
                drop(flag);
                fire();
            });
        Self { cancelled }
    }

    fn cancel(&self) {
        self.cancelled.set();
    }
}

struct WatcherInner {
    /// 全局唯一的 notify watcher；第一次启用监听时创建
    observer: Option<RecommendedWatcher>,
    /// task_id -> 该任务正在监听的目录列表
    watches: HashMap<String, Vec<String>>,
    /// task_id -> 匹配事件用的目录列表
    dirs: HashMap<String, Vec<String>>,
    /// task_id -> 等待入队的文件
    pending: HashMap<String, HashSet<String>>,
    /// task_id -> 防抖定时器
    timers: HashMap<String, Timer>,
    /// task_id -> 界面显示的状态
    state: HashMap<String, Map<String, Value>>,
    /// 目录（规范键） -> (原始目录, 监听引用计数)
    dir_refs: HashMap<String, (String, usize)>,
    /// 目录（规范键） -> 正在等这个目录探针事件的信号集合
    probes: HashMap<String, Vec<Signal>>,
    /// 防止旧的自检线程覆盖重启后的状态
    probe_gen: HashMap<String, u64>,
}

pub struct Watcher {
    cfg: SharedConfig,
    on_batch: BatchCallback,
    inner: Mutex<WatcherInner>,
    lifecycle: Mutex<()>,
    probe_wait_ms: AtomicU64,
    next_gen: AtomicU64,
    probe_force_fail: AtomicBool,
}

impl Watcher {
    pub fn new(cfg: impl Into<SharedConfig>, on_batch: BatchCallback) -> Arc<Self> {
        Arc::new(Self {
            cfg: cfg.into(),
            on_batch,
            inner: Mutex::new(WatcherInner {
                observer: None,
                watches: HashMap::new(),
                dirs: HashMap::new(),
                pending: HashMap::new(),
                timers: HashMap::new(),
                state: HashMap::new(),
                dir_refs: HashMap::new(),
                probes: HashMap::new(),
                probe_gen: HashMap::new(),
            }),
            lifecycle: Mutex::new(()),
            probe_wait_ms: AtomicU64::new((PROBE_WAIT_SECS * 1000.0) as u64),
            next_gen: AtomicU64::new(1),
            probe_force_fail: AtomicBool::new(false),
        })
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, WatcherInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn available(&self) -> bool {
        true
    }

    pub fn unavailable_reason(&self) -> &'static str {
        ""
    }

    /// 仅供测试缩短自检等待时间。
    pub fn set_probe_wait(&self, seconds: f64) {
        self.probe_wait_ms
            .store((seconds.max(0.05) * 1000.0) as u64, Ordering::SeqCst);
    }

    /// 仅供测试模拟「这个目录收不到文件事件」。
    #[cfg(test)]
    pub fn force_probe_fail(&self, fail: bool) {
        self.probe_force_fail.store(fail, Ordering::SeqCst);
    }

    /// 任务要监听的目录：留空就是全部媒体库根目录。
    pub fn dirs_for(&self, scope: &str) -> Vec<String> {
        let text = scope.trim();
        if !text.is_empty() {
            if Path::new(text).is_dir() {
                return vec![text.to_string()];
            }
            return Vec::new();
        }
        self.cfg
            .load()
            .scan
            .roots
            .iter()
            .filter(|root| Path::new(root).is_dir())
            .cloned()
            .collect()
    }

    /// 按当前任务列表启停监听；改动任务后调用一次即可。
    pub fn sync(self: &Arc<Self>, tasks: &[Value]) {
        let _life = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let mut wanted: Vec<(String, Vec<String>, i64)> = Vec::new();
        for task in tasks {
            let id = task
                .get("id")
                .map(py_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if id.is_empty() || !truthy(task.get("enabled")) || !truthy(task.get("watch")) {
                continue;
            }
            let dirs = self.dirs_for(&task.get("scope").map(py_str).unwrap_or_default());
            if dirs.is_empty() {
                continue;
            }
            let debounce = task
                .get("debounce_sec")
                .and_then(as_int)
                .unwrap_or(DEFAULT_DEBOUNCE)
                .clamp(MIN_DEBOUNCE, MAX_DEBOUNCE);
            wanted.push((id, dirs, debounce));
        }

        let to_stop: Vec<String> = {
            let g = self.lock_inner();
            g.watches
                .keys()
                .filter(|tid| !wanted.iter().any(|(id, _, _)| id == *tid))
                .cloned()
                .collect()
        };
        for tid in to_stop {
            self.stop_watch(&tid);
        }
        {
            let mut g = self.lock_inner();
            let keep: HashSet<String> = wanted.iter().map(|(id, _, _)| id.clone()).collect();
            let stale: Vec<String> = g
                .state
                .keys()
                .filter(|tid| !keep.contains(*tid) && !g.watches.contains_key(*tid))
                .cloned()
                .collect();
            for tid in stale {
                g.state.remove(&tid);
            }
        }
        for (tid, dirs, debounce) in wanted {
            let same = {
                let g = self.lock_inner();
                let same_dirs = g.dirs.get(&tid).map(|d| d == &dirs).unwrap_or(false);
                let same_debounce = g
                    .state
                    .get(&tid)
                    .and_then(|s| s.get("debounce"))
                    .and_then(as_int)
                    == Some(debounce);
                same_dirs && same_debounce && g.watches.contains_key(&tid)
            };
            if same {
                continue;
            }
            self.stop_watch(&tid);
            self.start_watch(&tid, &dirs, debounce);
        }
    }

    pub fn state(&self, task_id: &str) -> Value {
        let g = self.lock_inner();
        let mut data = g.state.get(task_id).cloned().unwrap_or_default();
        data.insert(
            "pending".into(),
            json!(g.pending.get(task_id).map(|s| s.len()).unwrap_or(0)),
        );
        Value::Object(data)
    }

    pub fn states(&self) -> Map<String, Value> {
        let g = self.lock_inner();
        let mut out = Map::new();
        for tid in g.state.keys() {
            let mut data = g.state.get(tid).cloned().unwrap_or_default();
            data.insert(
                "pending".into(),
                json!(g.pending.get(tid).map(|s| s.len()).unwrap_or(0)),
            );
            out.insert(tid.clone(), Value::Object(data));
        }
        out
    }

    pub fn stop(&self) {
        let _life = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let tids: Vec<String> = {
            let g = self.lock_inner();
            g.watches.keys().cloned().collect()
        };
        for tid in tids {
            self.stop_watch(&tid);
        }
        let mut g = self.lock_inner();
        let observer = g.observer.take();
        g.dir_refs.clear();
        drop(g);
        drop(observer);
    }

    // ---------- 内部 ----------

    fn ensure_observer(self: &Arc<Self>) -> Result<(), String> {
        {
            let g = self.lock_inner();
            if g.observer.is_some() {
                return Ok(());
            }
        }
        let weak: Weak<Watcher> = Arc::downgrade(self);
        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                if let Some(owner) = weak.upgrade() {
                    owner.handle_event(event);
                }
            }
        })
        .map_err(|exc| exc.to_string())?;
        let mut g = self.lock_inner();
        if g.observer.is_none() {
            g.observer = Some(watcher);
            log_info("watcher", "实时监听已启动");
        }
        Ok(())
    }

    fn handle_event(self: &Arc<Self>, event: Event) {
        // 目录事件跳过；访问事件（读一下 / 打开一下）不算变化
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        if matches!(
            event.kind,
            EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
        ) {
            return;
        }
        // 重命名会带两条路径（from / to），只认目标路径
        let Some(path) = event.paths.last() else {
            return;
        };
        if path.as_os_str().is_empty() || path.is_dir() {
            return;
        }
        self.on_event_path(&path.to_string_lossy());
    }

    fn on_event_path(self: &Arc<Self>, path: &str) {
        let name = Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.is_empty() {
            return;
        }
        if name.starts_with(PROBE_PREFIX) {
            let parent = Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let key = norm_key(&parent);
            let signals = {
                let g = self.lock_inner();
                g.probes.get(&key).cloned().unwrap_or_default()
            };
            for signal in signals {
                signal.set();
            }
            return;
        }
        if !self.wanted(&name) {
            return;
        }
        let target = norm_key(path);
        let mut g = self.lock_inner();
        let sep = if cfg!(windows) { '\\' } else { '/' };
        let mut hits: Vec<String> = Vec::new();
        for (tid, dirs) in g.dirs.iter() {
            let mut hit = false;
            for directory in dirs {
                let base = norm_key(directory);
                if target == base || target.starts_with(&format!("{base}{sep}")) {
                    hit = true;
                    break;
                }
            }
            if hit {
                hits.push(tid.clone());
            }
        }
        for tid in hits {
            g.pending
                .entry(tid.clone())
                .or_default()
                .insert(path.to_string());
            self.arm_locked(&mut g, &tid, None);
        }
    }

    fn wanted(&self, name: &str) -> bool {
        // 只认扫描扩展名：刮削写出的海报 / NFO 不算，否则自己触发自己
        let extensions = self.cfg.load().scan.extensions.clone();
        is_media_file(name, &wanted_extensions(&extensions))
    }

    fn arm_locked(self: &Arc<Self>, g: &mut WatcherInner, tid: &str, delay: Option<f64>) {
        if let Some(old) = g.timers.remove(tid) {
            old.cancel();
        }
        let seconds = delay.unwrap_or_else(|| {
            g.state
                .get(tid)
                .and_then(|s| s.get("debounce"))
                .and_then(as_int)
                .filter(|v| *v > 0)
                .unwrap_or(DEFAULT_DEBOUNCE) as f64
        });
        let weak = Arc::downgrade(self);
        let tid_owned = tid.to_string();
        let timer = Timer::new(seconds, move || {
            if let Some(owner) = weak.upgrade() {
                owner.flush(&tid_owned);
            }
        });
        g.timers.insert(tid.to_string(), timer);
    }

    fn flush(self: &Arc<Self>, tid: &str) {
        let paths: Vec<String> = {
            let mut g = self.lock_inner();
            let set = g.pending.remove(tid).unwrap_or_default();
            g.timers.remove(tid);
            let mut list: Vec<String> = set.into_iter().collect();
            list.sort();
            list
        };
        if paths.is_empty() {
            return;
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.on_batch)(tid, &paths)
        }));
        let started = match outcome {
            Ok(started) => started,
            Err(payload) => {
                let message = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "未知异常".to_string()
                };
                log_error("watcher", &format!("实时监听入队失败：{message}"));
                false
            }
        };
        if started {
            log_info(
                "watcher",
                &format!("实时监听：任务 {tid} 入队 {} 个新文件", paths.len()),
            );
            return;
        }
        // 上一轮还在跑：留着，过一会儿再试，别丢
        {
            let mut g = self.lock_inner();
            g.pending
                .entry(tid.to_string())
                .or_default()
                .extend(paths.iter().cloned());
            self.arm_locked(&mut g, tid, Some(BUSY_RETRY_SECS));
        }
        log_info(
            "watcher",
            &format!(
                "实时监听：上一轮还没跑完，{} 个文件 {:.0} 秒后再试",
                paths.len(),
                BUSY_RETRY_SECS
            ),
        );
    }

    fn start_watch(self: &Arc<Self>, tid: &str, dirs: &[String], debounce: i64) {
        if let Err(exc) = self.ensure_observer() {
            let mut state = Map::new();
            state.insert("active".into(), json!(false));
            state.insert("debounce".into(), json!(debounce));
            state.insert("reason".into(), json!(format!("监听目录失败：{exc}")));
            self.lock_inner().state.insert(tid.to_string(), state);
            log_warn(
                "watcher",
                &format!("实时监听启动失败 {}：{exc}", dirs.join("、")),
            );
            return;
        }
        // 注册目录监听（同一目录多个任务共享一次 watch）
        let mut added: Vec<String> = Vec::new();
        let mut failure: Option<String> = None;
        {
            let mut g = self.lock_inner();
            for dir in dirs {
                let key = norm_key(dir);
                if let Some(slot) = g.dir_refs.get_mut(&key) {
                    slot.1 += 1;
                    continue;
                }
                let result = match g.observer.as_mut() {
                    Some(observer) => observer.watch(Path::new(dir), RecursiveMode::Recursive),
                    None => Err(notify::Error::generic("watcher 未初始化")),
                };
                match result {
                    Ok(()) => {
                        g.dir_refs.insert(key, (dir.clone(), 1));
                        added.push(dir.clone());
                    }
                    Err(exc) => {
                        failure = Some(exc.to_string());
                        break;
                    }
                }
            }
            if let Some(exc) = failure.clone() {
                for dir in &added {
                    let key = norm_key(dir);
                    let mut remove = false;
                    if let Some(slot) = g.dir_refs.get_mut(&key) {
                        slot.1 -= 1;
                        remove = slot.1 == 0;
                    }
                    if remove {
                        if let Some((path, _)) = g.dir_refs.remove(&key) {
                            if let Some(observer) = g.observer.as_mut() {
                                let _ = observer.unwatch(Path::new(&path));
                            }
                        }
                    }
                }
                let mut state = Map::new();
                state.insert("active".into(), json!(false));
                state.insert("debounce".into(), json!(debounce));
                state.insert("reason".into(), json!(format!("监听目录失败：{exc}")));
                g.state.insert(tid.to_string(), state);
            }
        }
        if let Some(exc) = failure {
            log_warn(
                "watcher",
                &format!("实时监听启动失败 {}：{exc}", dirs.join("、")),
            );
            return;
        }

        let gen = self.next_gen.fetch_add(1, Ordering::SeqCst);
        {
            let mut g = self.lock_inner();
            g.watches.insert(tid.to_string(), dirs.to_vec());
            g.dirs.insert(tid.to_string(), dirs.to_vec());
            g.pending.insert(tid.to_string(), HashSet::new());
            let mut state = Map::new();
            state.insert("active".into(), json!(false));
            state.insert("checking".into(), json!(true));
            state.insert("debounce".into(), json!(debounce));
            state.insert("reason".into(), json!("正在确认能不能收到文件事件…"));
            g.state.insert(tid.to_string(), state);
            g.probe_gen.insert(tid.to_string(), gen);
        }
        log_info(
            "watcher",
            &format!(
                "实时监听：任务 {tid} 监听 {}（静默 {debounce} 秒后入队）",
                dirs.join("、")
            ),
        );
        let owner = Arc::clone(self);
        let tid_owned = tid.to_string();
        let first = dirs[0].clone();
        let _ = std::thread::Builder::new()
            .name(format!("watch-probe-{tid}"))
            .spawn(move || owner.probe(&tid_owned, &first, gen));
    }

    fn stop_watch(&self, tid: &str) {
        let handles: Vec<String>;
        let timer: Option<Timer>;
        {
            let mut g = self.lock_inner();
            handles = g.watches.remove(tid).unwrap_or_default();
            g.dirs.remove(tid);
            timer = g.timers.remove(tid);
            g.pending.remove(tid);
            g.probe_gen.remove(tid);
            if let Some(state) = g.state.get_mut(tid) {
                state.insert("active".into(), json!(false));
            }
            for dir in &handles {
                let key = norm_key(dir);
                let mut remove = false;
                if let Some(slot) = g.dir_refs.get_mut(&key) {
                    slot.1 = slot.1.saturating_sub(1);
                    remove = slot.1 == 0;
                }
                if remove {
                    if let Some((path, _)) = g.dir_refs.remove(&key) {
                        if let Some(observer) = g.observer.as_mut() {
                            let _ = observer.unwatch(Path::new(&path));
                        }
                    }
                }
            }
        }
        if let Some(timer) = timer {
            timer.cancel();
        }
    }

    // ---------- 自检 ----------

    fn probe(self: &Arc<Self>, tid: &str, directory: &str, gen: u64) {
        let ok = self.probe_once(directory);
        let mut stopped = false;
        {
            let mut g = self.lock_inner();
            if !g.watches.contains_key(tid) || g.probe_gen.get(tid) != Some(&gen) {
                return;
            }
            let state = g.state.entry(tid.to_string()).or_default();
            state.insert("checking".into(), json!(false));
            if ok {
                state.insert("active".into(), json!(true));
                state.insert("reason".into(), json!(""));
            } else {
                state.insert("active".into(), json!(false));
                state.insert(
                    "reason".into(),
                    json!(
                        "这个目录收不到文件事件，实时监听已停用，改回定时轮询（网络盘 / 挂载盘 / 容器跨系统挂载都这样）"
                    ),
                );
                stopped = true;
            }
        }
        if !stopped {
            log_info("watcher", &format!("实时监听自检通过：{directory}"));
            return;
        }
        log_warn(
            "watcher",
            &format!("实时监听自检失败，任务 {tid} 降级为定时轮询：{directory}"),
        );
        self.stop_watch(tid);
    }

    fn probe_once(&self, directory: &str) -> bool {
        if self.probe_force_fail.load(Ordering::SeqCst) {
            return false;
        }
        let suffix = format!("{:08x}", rand::random::<u32>());
        let probe = Path::new(directory).join(format!("{PROBE_PREFIX}-{suffix}.tmp"));
        let key = norm_key(directory);
        let signal = Signal::new();
        {
            let mut g = self.lock_inner();
            g.probes
                .entry(key.clone())
                .or_default()
                .push(signal.clone());
        }
        let ok = match std::fs::write(&probe, b"probe") {
            Ok(()) => {
                let seconds = self.probe_wait_ms.load(Ordering::SeqCst) as f64 / 1000.0;
                signal.wait(seconds)
            }
            Err(exc) => {
                log_info(
                    "watcher",
                    &format!("实时监听自检写不了探针文件 {}：{exc}", probe.display()),
                );
                false
            }
        };
        {
            let mut g = self.lock_inner();
            if let Some(bucket) = g.probes.get_mut(&key) {
                bucket.retain(|s| !s.ptr_eq(&signal));
                if bucket.is_empty() {
                    g.probes.remove(&key);
                }
            }
        }
        let _ = std::fs::remove_file(&probe);
        ok
    }
}

// ---------- 路径与 JSON 小工具 ----------

/// 统一成可比较的绝对路径（Windows 上大小写不敏感、分隔符统一）。
pub fn norm_key(raw: &str) -> String {
    let abs = if Path::new(raw).is_absolute() {
        lexical_abs(raw)
    } else {
        let cwd = std::env::current_dir().unwrap_or_default();
        lexical_abs(&cwd.join(raw).to_string_lossy())
    };
    let mut out = abs;
    if cfg!(windows) {
        out = out.replace('/', "\\").to_lowercase();
    }
    let sep = if cfg!(windows) { '\\' } else { '/' };
    while out.ends_with(sep) {
        out.pop();
    }
    out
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

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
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

fn py_str(value: &Value) -> String {
    if !truthy(Some(value)) {
        return String::new();
    }
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(_) => "True".to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::fs;
    use std::sync::Mutex as StdMutex;

    fn fake_cfg(roots: Vec<String>) -> Arc<Config> {
        let mut cfg = Config::default();
        cfg.scan.roots = roots;
        cfg.scan.extensions = vec![".strm".into()];
        Arc::new(cfg)
    }

    fn wait_until(mut pred: impl FnMut() -> bool, timeout_secs: f64) -> bool {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs);
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        pred()
    }

    #[test]
    fn norm_key_is_case_and_separator_insensitive() {
        let a = norm_key("/tmp/media/");
        let b = norm_key("/tmp/media");
        assert_eq!(a, b);
        if cfg!(windows) {
            assert_eq!(norm_key("C:/Media"), norm_key("c:\\media\\"));
        }
    }

    #[test]
    fn dirs_for_scope_and_roots() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = fake_cfg(vec![dir.path().to_string_lossy().to_string()]);
        let watcher = Watcher::new(cfg, Arc::new(|_, _| true));
        let root = dir.path().to_string_lossy().to_string();
        assert_eq!(watcher.dirs_for(&root), vec![root.clone()]);
        assert_eq!(watcher.dirs_for(""), vec![root]);
        assert!(watcher.dirs_for("/no/such/dir-xyz").is_empty());
        assert!(watcher.available());
        assert_eq!(watcher.unavailable_reason(), "");
    }

    #[test]
    fn watch_self_check_debounces_and_filters_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let deep = dir.path().join("子目录").join("再深一层");
        fs::create_dir_all(&deep).unwrap();
        let batches: Arc<StdMutex<Vec<Vec<String>>>> = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::clone(&batches);
        let callback: BatchCallback = Arc::new(move |_tid, paths| {
            sink.lock().unwrap().push(paths.to_vec());
            true
        });
        let watcher = Watcher::new(fake_cfg(vec![root.clone()]), callback);
        watcher.set_probe_wait(2.0);
        watcher.sync(&[json!({
            "id": "t1", "enabled": true, "watch": true,
            "scope": root, "debounce_sec": MIN_DEBOUNCE
        })]);
        assert!(
            wait_until(|| watcher.state("t1").get("active") == Some(&json!(true)), 8.0),
            "自检没通过：{}",
            watcher.state("t1")
        );
        // 自检探针文件不留在目录里
        let leftovers: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(PROBE_PREFIX))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        fs::write(dir.path().join("a.strm"), "http://example.invalid/a.mkv\n").unwrap();
        fs::write(deep.join("b.strm"), "http://example.invalid/b.mkv\n").unwrap();
        fs::write(dir.path().join("别管我.txt"), "x").unwrap();
        fs::write(dir.path().join("poster.jpg"), b"\xff\xd8\xff").unwrap();
        assert!(
            wait_until(|| !batches.lock().unwrap().is_empty(), 18.0),
            "没收到入队回调"
        );
        std::thread::sleep(Duration::from_millis(700));
        let got = batches.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        let mut names: Vec<String> = got[0]
            .iter()
            .map(|p| Path::new(p).file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["a.strm", "b.strm"]);
        assert!(got[0]
            .iter()
            .any(|p| Path::new(p).parent().unwrap().ends_with("再深一层")));
        watcher.stop();
    }

    #[test]
    fn failed_probe_downgrades_and_removes_watch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let watcher = Watcher::new(fake_cfg(vec![root.clone()]), Arc::new(|_, _| true));
        watcher.set_probe_wait(0.3);
        watcher.force_probe_fail(true);
        watcher.sync(&[json!({
            "id": "t9", "enabled": true, "watch": true,
            "scope": root, "debounce_sec": MIN_DEBOUNCE
        })]);
        assert!(wait_until(
            || {
                let st = watcher.state("t9");
                st.get("active") == Some(&json!(false))
                    && st
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .map(|s| s.contains("定时轮询"))
                        .unwrap_or(false)
            },
            4.0
        ));
        let g = watcher.lock_inner();
        assert!(!g.watches.contains_key("t9"));
        drop(g);
        watcher.stop();
    }

    #[test]
    fn probes_are_isolated_per_directory() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let dir_c = tempfile::tempdir().unwrap();
        let watcher = Watcher::new(fake_cfg(Vec::new()), Arc::new(|_, _| true));
        watcher.set_probe_wait(2.0);

        let w = Arc::clone(&watcher);
        let a_handle = std::thread::spawn(move || {
            w.probe_once(&dir_a.path().to_string_lossy())
        });
        std::thread::sleep(Duration::from_millis(150));
        // 别的目录的事件不能让它自检通过
        watcher.on_event_path(
            &dir_b
                .path()
                .join(format!("{PROBE_PREFIX}-deadbeef.tmp"))
                .to_string_lossy(),
        );
        assert!(!a_handle.join().unwrap());

        let results: Arc<StdMutex<Vec<bool>>> = Arc::new(StdMutex::new(Vec::new()));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let w = Arc::clone(&watcher);
            let d = dir_c.path().to_string_lossy().to_string();
            let sink = Arc::clone(&results);
            handles.push(std::thread::spawn(move || {
                // 先自检再把结果写进共享列表：别把互斥锁带进 probe_once，
                // 否则两个线程会串行等待，第二个根本登记不上
                let ok = w.probe_once(&d);
                sink.lock().unwrap().push(ok);
            }));
        }
        // 等两个探针都登记好再触发事件，避免线程调度慢造成的假失败
        let key_c = norm_key(&dir_c.path().to_string_lossy());
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let count = watcher
                .lock_inner()
                .probes
                .get(&key_c)
                .map(|v| v.len())
                .unwrap_or(0);
            if count == 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "探针只登记了 {count} 个：{:?}",
                watcher.lock_inner().probes.keys().collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        watcher.on_event_path(
            &dir_c
                .path()
                .join(format!("{PROBE_PREFIX}-cafebabe.tmp"))
                .to_string_lossy(),
        );
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*results.lock().unwrap(), vec![true, true]);
        watcher.stop();
    }

    #[test]
    fn sync_stops_removed_tasks_and_ignores_out_of_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let sub = dir.path().join("子目录");
        fs::create_dir_all(&sub).unwrap();
        let batches: Arc<StdMutex<Vec<Vec<String>>>> = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::clone(&batches);
        let callback: BatchCallback = Arc::new(move |_tid, paths| {
            sink.lock().unwrap().push(paths.to_vec());
            true
        });
        let watcher = Watcher::new(fake_cfg(vec![root.clone()]), callback);
        watcher.set_probe_wait(2.0);
        watcher.sync(&[json!({
            "id": "t1", "enabled": true, "watch": true,
            "scope": root, "debounce_sec": MIN_DEBOUNCE
        })]);
        assert!(wait_until(
            || watcher.state("t1").get("active") == Some(&json!(true)),
            8.0
        ));
        watcher.sync(&[]);
        fs::write(dir.path().join("c.strm"), "x").unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        assert!(batches.lock().unwrap().is_empty());

        // 只监听子目录：上级目录里的变化不算
        watcher.sync(&[json!({
            "id": "t2", "enabled": true, "watch": true,
            "scope": sub.to_string_lossy(), "debounce_sec": MIN_DEBOUNCE
        })]);
        assert!(wait_until(
            || watcher.state("t2").get("active") == Some(&json!(true)),
            8.0
        ));
        fs::write(dir.path().join("d.strm"), "x").unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        assert!(batches.lock().unwrap().is_empty());
        watcher.stop();
    }
}
