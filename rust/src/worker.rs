//! 单条刮削流程与并发调度（对应 Python `scraper/worker.py`）。
//!
//! 队列状态机与 Python 版一致：扫描登记 → 取空待处理队列 → 线程池抓帧出图 →
//! 暂停 / 取消立刻中断子进程并把进行中的条目退回待处理。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::config::{Config, SharedConfig};
use crate::frames::{self, FrameFailure};
use crate::links;
use crate::logs::{log_debug, log_error, log_info, log_warn};
use crate::media::{
    artifacts, build_target, product_state, scan_rows, signature, split_by_products, Artifacts,
    Target,
};
use crate::nfo;
use crate::probe::{self, ProbeFailure};
use crate::state::{Item, StateStore};
use crate::throttle;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round_ties_even() / 1000.0
}

#[derive(Debug, Clone, Default)]
pub struct ScrapeResult {
    pub ok: bool,
    pub reason: String,
    pub title: String,
    pub duration: f64,
    pub poster: bool,
    pub fanart: bool,
    pub thumb: bool,
    pub nfo: bool,
    pub sizes: Artifacts,
    pub elapsed: f64,
}

impl ScrapeResult {
    fn failed(reason: String) -> Self {
        Self {
            ok: false,
            reason,
            ..Self::default()
        }
    }
}

#[derive(Debug)]
pub enum ProcessError {
    /// 抓帧被暂停 / 取消中断
    Aborted(String),
    /// 探测进行中被暂停 / 取消
    ProbeAborted(String),
    /// 请求没发出去（排队满 / 超时）
    Deferred(links::LinkDeferred),
    /// 文件读写失败
    Io(String),
    /// 普通失败，消息可直接展示
    Failed(String),
}

struct TempWorkdir {
    path: PathBuf,
}

impl TempWorkdir {
    fn new() -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "ws-{}-{}-{}",
            std::process::id(),
            seq,
            nanos
        ));
        let _ = std::fs::create_dir_all(&path);
        Self { path }
    }
}

impl Drop for TempWorkdir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 处理一个 strm：探测 → 抓帧 → 出图 → 写 NFO。
pub fn process(
    cfg: &Config,
    target: &Target,
    frame_at: f64,
    abort: Option<&AtomicBool>,
    force: bool,
) -> Result<ScrapeResult, ProcessError> {
    let result = process_inner(cfg, target, frame_at, abort, force);
    match &result {
        Ok(res) => {
            if res.reason != "产物已存在，跳过" {
                links::note_result(&target.source, true, "");
            }
        }
        Err(ProcessError::Failed(reason)) | Err(ProcessError::Io(reason)) => {
            links::note_result(&target.source, false, reason);
        }
        _ => {}
    }
    result
}

fn map_frame_error(err: FrameFailure) -> ProcessError {
    match err {
        FrameFailure::Error(e) => ProcessError::Io(e.0),
        FrameFailure::Aborted(e) => ProcessError::Aborted(e.0),
        FrameFailure::Deferred(e) => ProcessError::Deferred(e),
    }
}

fn process_inner(
    cfg: &Config,
    target: &Target,
    frame_at: f64,
    abort: Option<&AtomicBool>,
    force: bool,
) -> Result<ScrapeResult, ProcessError> {
    let started = std::time::Instant::now();
    let overwrite = force || cfg.scrape.overwrite == "always";
    let want_thumb = cfg.scrape.thumb.enabled;

    let (complete, missing) = product_state(
        target,
        cfg.scrape.write_nfo,
        cfg.scrape.write_poster,
        cfg.scrape.write_fanart,
        want_thumb,
    );
    if complete && !overwrite {
        return Ok(ScrapeResult {
            ok: true,
            reason: "产物已存在，跳过".to_string(),
            title: target.stem(),
            ..ScrapeResult::default()
        });
    }

    let missing_label = if missing.is_empty() {
        "无".to_string()
    } else {
        missing.join(",")
    };
    let stem50: String = target.stem().chars().take(50).collect();
    log_debug(
        "worker",
        &format!("开始处理 {stem50}（缺 {missing_label}）"),
    );

    let url = probe::resolve_source(&target.source)
        .map_err(|e| {
            if e.0.starts_with("读取 strm 失败") || e.0.starts_with("找不到 ffprobe") {
                ProcessError::Failed(e.0)
            } else {
                ProcessError::Failed(e.0)
            }
        })?;
    // 上一次撞到限流的话，这里先等它到期；等待期间点暂停能立刻退出
    if !throttle::GUARD.wait_blocking(abort) {
        return Err(ProcessError::Aborted("任务已暂停".to_string()));
    }
    let info = probe::probe(&url, cfg.scan.probe_timeout, abort).map_err(|e| match e {
        ProbeFailure::Error(e) => ProcessError::Failed(e.0),
        ProbeFailure::Aborted(e) => ProcessError::ProbeAborted(e.0),
        ProbeFailure::Deferred(e) => ProcessError::Deferred(e),
    })?;
    let title = nfo::display_title(&target.stem());

    let need_image = (cfg.scrape.write_poster && (overwrite || missing.iter().any(|m| m == "poster")))
        || (cfg.scrape.write_fanart && (overwrite || missing.iter().any(|m| m == "fanart")))
        || (want_thumb && (overwrite || missing.iter().any(|m| m == "thumb")));

    let mut made_poster = false;
    let mut made_fanart = false;
    let mut made_thumb = false;
    if need_image {
        let workdir = TempWorkdir::new();
        let best: PathBuf;
        if frame_at > 0.0 {
            best = workdir.path.join("f_manual.jpg");
            let mut seconds = frame_at;
            if info.duration > 1.0 {
                seconds = seconds.min(info.duration - 1.0);
            }
            let ok = frames::capture_at(
                &url,
                seconds,
                &best,
                cfg.scan.timeout,
                0,
                abort,
            )
            .map_err(|e| match e {
                FrameFailure::Error(e) => ProcessError::Failed(e.0),
                FrameFailure::Aborted(e) => ProcessError::Aborted(e.0),
                FrameFailure::Deferred(e) => ProcessError::Deferred(e),
            })?;
            if !ok {
                return Err(ProcessError::Failed(format!(
                    "手动选的 {} 这一帧抓不下来，链接可能已失效，可以在网页上重新选一个时间点",
                    clock(seconds)
                )));
            }
            let stem40: String = target.stem().chars().take(40).collect();
            log_debug(
                "worker",
                &format!("{stem40} 使用手动选定的 {}", clock(seconds)),
            );
        } else {
            let positions = frames::pick_positions(&cfg.scrape.frame_positions, cfg.scrape.frames);
            let (picked, count) = frames::capture_best(
                &url,
                info.duration,
                &positions,
                &workdir.path,
                cfg.scan.timeout,
                abort,
            )
            .map_err(|e| match e {
                FrameFailure::Error(e) => ProcessError::Failed(e.0),
                FrameFailure::Aborted(e) => ProcessError::Aborted(e.0),
                FrameFailure::Deferred(e) => ProcessError::Deferred(e),
            })?;
            best = picked;
            let stem40: String = target.stem().chars().take(40).collect();
            let name = best
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            log_debug(
                "worker",
                &format!("{stem40} 抓到 {count} 帧，选用 {name}"),
            );
        }

        if cfg.scrape.write_poster && (overwrite || missing.iter().any(|m| m == "poster")) {
            frames::make_poster(
                &best,
                &target.poster,
                cfg.scrape.poster.width,
                cfg.scrape.poster.height,
                &cfg.scrape.poster.mode,
                cfg.scrape.jpeg_quality,
            )
            .map_err(map_frame_error)?;
            made_poster = true;
        }
        if cfg.scrape.write_fanart && (overwrite || missing.iter().any(|m| m == "fanart")) {
            frames::make_fanart(
                &best,
                &target.fanart,
                cfg.scrape.fanart.width,
                cfg.scrape.fanart.height,
                cfg.scrape.jpeg_quality,
            )
            .map_err(map_frame_error)?;
            made_fanart = true;
        }
        if want_thumb && (overwrite || missing.iter().any(|m| m == "thumb")) {
            frames::make_thumb(
                &best,
                &target.thumb,
                cfg.scrape.thumb.width,
                cfg.scrape.thumb.height,
                cfg.scrape.jpeg_quality,
            )
            .map_err(map_frame_error)?;
            made_thumb = true;
        }
    }

    let mut made_nfo = false;
    if cfg.scrape.write_nfo && (overwrite || missing.iter().any(|m| m == "nfo")) {
        nfo::write_nfo(&target.nfo, &info, &title, None)
            .map_err(|e| ProcessError::Io(e.to_string()))?;
        made_nfo = true;
    }

    Ok(ScrapeResult {
        ok: true,
        title,
        duration: info.duration,
        poster: made_poster,
        fanart: made_fanart,
        thumb: made_thumb,
        nfo: made_nfo,
        sizes: artifacts(target),
        elapsed: started.elapsed().as_secs_f64(),
        ..ScrapeResult::default()
    })
}

/// 秒 → `12:34` / `1:23:45`。
pub fn clock(seconds: f64) -> String {
    let total = (seconds.max(0.0)).round_ties_even() as i64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

pub fn group_reason(reason: &str) -> String {
    reason
        .split("（原始报错：")
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn size_label(value: u64) -> String {
    if value == 0 {
        return "未生成".to_string();
    }
    if value >= 1024 * 1024 {
        format!("{:.1}MB", value as f64 / 1048576.0)
    } else {
        format!("{:.0}KB", value as f64 / 1024.0)
    }
}

struct RunnerInner {
    state: String,
    mode: String,
    processed: i64,
    succeeded: i64,
    failed: i64,
    scanned: i64,
    fail_reasons: HashMap<String, i64>,
    current: HashMap<String, f64>,
    started_at: f64,
    finished_at: f64,
    paused_at: f64,
    paused_total: f64,
    last_error: String,
    last_message: String,
    only: Option<HashSet<String>>,
    force: bool,
    register_ready: bool,
}

impl RunnerInner {
    fn settle_pause_locked(&mut self) {
        if self.paused_at > 0.0 {
            self.paused_total += (now_ts() - self.paused_at).max(0.0);
            self.paused_at = 0.0;
        }
    }

    fn net_elapsed(&self) -> f64 {
        let end = if self.finished_at > 0.0 {
            self.finished_at
        } else {
            now_ts()
        };
        let raw = if self.started_at > 0.0 {
            (end - self.started_at).max(0.0)
        } else {
            0.0
        };
        let mut paused = self.paused_total;
        if self.paused_at > 0.0 {
            paused += (end - self.paused_at).max(0.0);
        }
        (raw - paused).max(0.0)
    }
}

/// 刮削完成后的媒体服务器刷新钩子（拿到的是一轮里真正刮好的路径）。
pub type RefreshHook = Arc<dyn Fn(&[String]) + Send + Sync>;

/// 文件管理里点「刮削」的单条任务：在跑登记 + 各自的取消信号。
///
/// 单条任务不进 `Runner` 的批量状态机（不等队列、不占批量并发），所以
/// 「暂停 / 取消」走单独一条通道：把这些 abort 标志置位，探测 / 抓帧立刻
/// 中断，条目退回待处理。
#[derive(Default)]
pub struct SingleRuns {
    runs: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl SingleRuns {
    /// 登记一个文件并返回它专属的取消信号；已在跑则返回 None。
    pub fn claim(&self, path: &str) -> Option<Arc<AtomicBool>> {
        let mut g = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        if g.contains_key(path) {
            return None;
        }
        let abort = Arc::new(AtomicBool::new(false));
        g.insert(path.to_string(), Arc::clone(&abort));
        Some(abort)
    }

    pub fn release(&self, path: &str) {
        let mut g = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        g.remove(path);
    }

    /// 中断所有单条任务，返回被中断的个数。
    pub fn abort_all(&self) -> usize {
        let g = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        for abort in g.values() {
            abort.store(true, Ordering::SeqCst);
        }
        g.len()
    }

    pub fn paths(&self) -> Vec<String> {
        let g = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = g.keys().cloned().collect();
        out.sort();
        out
    }

    pub fn len(&self) -> usize {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub struct Runner {
    cfg: SharedConfig,
    store: Arc<StateStore>,
    inner: Mutex<RunnerInner>,
    abort: AtomicBool,
    stop: AtomicBool,
    paused: AtomicBool,
    cancelled: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
    on_refresh: Mutex<Option<RefreshHook>>,
    singles: Arc<SingleRuns>,
}

impl Runner {
    pub fn new(cfg: impl Into<SharedConfig>, store: Arc<StateStore>) -> Arc<Self> {
        Arc::new(Self {
            cfg: cfg.into(),
            store,
            inner: Mutex::new(RunnerInner {
                state: "idle".to_string(),
                mode: String::new(),
                processed: 0,
                succeeded: 0,
                failed: 0,
                scanned: 0,
                fail_reasons: HashMap::new(),
                current: HashMap::new(),
                started_at: 0.0,
                finished_at: 0.0,
                paused_at: 0.0,
                paused_total: 0.0,
                last_error: String::new(),
                last_message: String::new(),
                only: None,
                force: false,
                register_ready: true,
            }),
            abort: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            thread: Mutex::new(None),
            on_refresh: Mutex::new(None),
            singles: Arc::new(SingleRuns::default()),
        })
    }

    /// 设置刮削完成后的媒体服务器刷新钩子。
    pub fn set_on_refresh(&self, hook: RefreshHook) {
        *self
            .on_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    fn refresh_servers(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        let hook = self
            .on_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(hook) = hook else {
            return;
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(paths)));
        if let Err(payload) = outcome {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "未知异常".to_string()
            };
            log_warn("worker", &format!("媒体服务器刷新失败：{msg}"));
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, RunnerInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn set_scanned(&self, count: i64) {
        self.lock_inner().scanned = count;
    }

    pub fn busy(&self) -> bool {
        let g = self.lock_inner();
        matches!(g.state.as_str(), "scanning" | "running" | "paused" | "stopping")
    }

    /// 本轮已成功 / 失败的数量（调度器在一轮结束后写回任务结果）。
    pub fn succeeded(&self) -> i64 {
        self.lock_inner().succeeded
    }

    pub fn failed(&self) -> i64 {
        self.lock_inner().failed
    }

    /// 启动一轮扫描 + 刮削。已在跑就返回 False。
    pub fn start(
        self: &Arc<Self>,
        full: bool,
        only: Option<Vec<String>>,
        force: bool,
        register_ready: bool,
    ) -> bool {
        let only_set = only.map(|list| {
            list.into_iter().filter(|p| !p.is_empty()).collect::<HashSet<String>>()
        });
        let mode;
        {
            let mut g = self.lock_inner();
            if matches!(g.state.as_str(), "scanning" | "running" | "paused" | "stopping") {
                return false;
            }
            self.stop.store(false, Ordering::SeqCst);
            self.paused.store(false, Ordering::SeqCst);
            self.abort.store(false, Ordering::SeqCst);
            self.cancelled.store(false, Ordering::SeqCst);
            g.processed = 0;
            g.succeeded = 0;
            g.failed = 0;
            g.fail_reasons.clear();
            g.current.clear();
            g.started_at = now_ts();
            g.finished_at = 0.0;
            g.paused_at = 0.0;
            g.paused_total = 0.0;
            g.scanned = 0;
            g.last_error.clear();
            g.last_message.clear();
            g.state = "scanning".to_string();
            throttle::GUARD.reset();
            links::reset_gate();
            g.only = only_set;
            g.force = force;
            g.register_ready = register_ready;
            mode = if g.only.is_some() {
                "selection".to_string()
            } else if full {
                "full".to_string()
            } else {
                "incremental".to_string()
            };
            g.mode = mode.clone();
        }
        let only_len = self.lock_inner().only.as_ref().map(|s| s.len()).unwrap_or(0);
        if self.lock_inner().only.is_some() {
            log_info(
                "worker",
                &format!(
                    "任务开始（只处理勾选的 {only_len} 个文件{}）",
                    if force { "，覆盖原有产物" } else { "" }
                ),
            );
        } else {
            log_info(
                "worker",
                &format!("任务开始（{}）", if full { "全量" } else { "增量" }),
            );
        }
        let runner = Arc::clone(self);
        let handle = std::thread::Builder::new()
            .name("ws-runner".to_string())
            .spawn(move || {
                runner.run(full);
            })
            .ok();
        *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = handle;
        true
    }

    pub fn add_scope(&self, paths: &[String]) -> bool {
        let wanted: HashSet<String> = paths.iter().filter(|p| !p.is_empty()).cloned().collect();
        let mut g = self.lock_inner();
        if g.only.is_none()
            || !matches!(g.state.as_str(), "scanning" | "running" | "paused")
        {
            return false;
        }
        if let Some(only) = g.only.as_mut() {
            only.extend(wanted);
        }
        true
    }

    fn scope(&self) -> Option<Vec<String>> {
        let g = self.lock_inner();
        g.only.as_ref().map(|s| s.iter().cloned().collect())
    }

    pub fn pause(&self) -> bool {
        let active;
        {
            let mut g = self.lock_inner();
            if !matches!(g.state.as_str(), "scanning" | "running") {
                return false;
            }
            self.paused.store(true, Ordering::SeqCst);
            if g.paused_at == 0.0 {
                g.paused_at = now_ts();
            }
            self.abort.store(true, Ordering::SeqCst);
            g.state = "paused".to_string();
            active = g.current.len();
        }
        log_info(
            "worker",
            &format!("任务已暂停，{active} 个进行中的任务已中断并退回队列"),
        );
        true
    }

    pub fn resume(&self) -> bool {
        {
            let mut g = self.lock_inner();
            if !self.paused.load(Ordering::SeqCst) {
                return false;
            }
            g.settle_pause_locked();
            self.paused.store(false, Ordering::SeqCst);
            self.abort.store(false, Ordering::SeqCst);
            let alive = self
                .thread
                .lock()
                .ok()
                .and_then(|h| h.as_ref().map(|t| !t.is_finished()))
                .unwrap_or(false);
            g.state = if alive { "running" } else { "idle" }.to_string();
            if !alive {
                self.stop.store(false, Ordering::SeqCst);
                g.finished_at = now_ts();
            }
        }
        log_info("worker", "任务已继续");
        true
    }

    pub fn cancel(&self) -> bool {
        {
            let mut g = self.lock_inner();
            if !matches!(g.state.as_str(), "scanning" | "running" | "paused" | "stopping") {
                return false;
            }
            self.cancelled.store(true, Ordering::SeqCst);
            g.settle_pause_locked();
            self.paused.store(false, Ordering::SeqCst);
            self.abort.store(true, Ordering::SeqCst);
            self.stop.store(true, Ordering::SeqCst);
            g.state = "stopping".to_string();
        }
        log_warn("worker", "任务已取消，进行中的任务结果作废并退回待处理");
        true
    }

    /// 进程退出时调用，语义等同取消。
    pub fn stop(&self) {
        let mut g = self.lock_inner();
        if g.state == "idle" {
            self.stop.store(true, Ordering::SeqCst);
            self.abort.store(true, Ordering::SeqCst);
            return;
        }
        self.cancelled.store(true, Ordering::SeqCst);
        g.settle_pause_locked();
        self.paused.store(false, Ordering::SeqCst);
        self.abort.store(true, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        g.state = "stopping".to_string();
    }

    pub fn snapshot(&self) -> Value {
        let (state, mode, paused, processed, succeeded, failed, scanned, active, elapsed) = {
            let g = self.lock_inner();
            let mut active: Vec<String> = g.current.keys().cloned().collect();
            active.sort();
            (
                g.state.clone(),
                g.mode.clone(),
                self.paused.load(Ordering::SeqCst),
                g.processed,
                g.succeeded,
                g.failed,
                g.scanned,
                active,
                (g.net_elapsed() * 10.0).round_ties_even() / 10.0,
            )
        };
        let g = self.lock_inner();
        let cfg = self.cfg.load();
        let concurrency = cfg.scan.concurrency;
        let batch = links::SETTINGS
            .read()
            .map(|s| s.batch_size)
            .unwrap_or(cfg.links.batch_size);
        let effective = concurrency.min(batch);
        json!({
            "state": state,
            "mode": mode,
            "paused": paused,
            "processed": processed,
            "succeeded": succeeded,
            "failed": failed,
            "scanned": scanned,
            "active": active,
            "concurrency": concurrency,
            "effective_concurrency": effective,
            "elapsed": elapsed,
            "last_error": g.last_error,
            "last_message": g.last_message,
            "throttle": throttle::GUARD.status(),
            "links": links::status(),
            "stats": self.store.stats().unwrap_or_default(),
        })
    }

    // ---------- 单条立即执行（文件管理里点「刮削」） ----------

    /// 当前正在跑的单条任务快照，`/api/status` 的 `single` 字段。
    pub fn single_snapshot(&self) -> Value {
        json!({"count": self.singles.len(), "paths": self.singles.paths()})
    }

    /// 中断所有单条任务，返回被中断的个数。
    pub fn abort_singles(&self) -> usize {
        self.singles.abort_all()
    }

    /// 让这些文件立刻单独跑，不进批量队列。
    ///
    /// 文件管理里点单个「刮削」走这条路：不用等当前批量任务跑完，也不必把
    /// 整个目录重扫一遍。已经在跑的文件会跳过，避免同一个文件被两路同时写。
    pub fn spawn_single(self: &Arc<Self>, paths: &[String], force: bool) -> Vec<String> {
        let mut started: Vec<String> = Vec::new();
        let cfg = self.cfg.load();
        for raw in paths {
            let Some(abort) = self.singles.claim(raw) else {
                continue;
            };
            let source = PathBuf::from(raw);
            let item = match self.store.get(raw) {
                Ok(item) => item,
                Err(exc) => {
                    self.singles.release(raw);
                    log_warn("web", &format!("[单条] 起线程失败：{raw}（{exc}）"));
                    continue;
                }
            };
            if let Some(it) = &item {
                if it.status == "running" {
                    self.singles.release(raw);
                    continue;
                }
            }
            // 最后一道保险：任务记录被删过、但产物还在磁盘上就别起线程。
            if item.is_none() && !force {
                let target = build_target(&source);
                let (complete, _) = product_state(
                    &target,
                    cfg.scrape.write_nfo,
                    cfg.scrape.write_poster,
                    cfg.scrape.write_fanart,
                    cfg.scrape.thumb.enabled,
                );
                if complete {
                    let (size, mtime) = signature(&source);
                    let _ = self
                        .store
                        .ensure(&[(raw.clone(), size as i64, mtime)]);
                    let _ = self.store.mark_skipped(raw, "产物齐全，跳过");
                    self.singles.release(raw);
                    continue;
                }
            }
            // 没扫描过的文件在库里还没有记录，mark_* 都是 UPDATE，不先登记就写不进去
            if item.is_none() {
                let (size, mtime) = signature(&source);
                let _ = self
                    .store
                    .ensure(&[(raw.clone(), size as i64, mtime)]);
            }
            let _ = self.store.mark_running(raw);
            let frame_at = item.as_ref().map(|it| it.frame_at).unwrap_or(0.0);
            let runner = Arc::clone(self);
            let path = raw.clone();
            let spawned = std::thread::Builder::new()
                .name("ws-single".to_string())
                .spawn(move || {
                    runner.run_single(path, frame_at, force, abort);
                });
            if spawned.is_err() {
                self.singles.release(raw);
                log_warn("web", &format!("[单条] 起线程失败：{raw}（无法启动线程）"));
                continue;
            }
            started.push(raw.clone());
        }
        started
    }

    /// 线程池之外的独立执行，状态直接写进 state.db，前端轮询就能看到。
    fn run_single(
        self: &Arc<Self>,
        path: String,
        frame_at: f64,
        force: bool,
        abort: Arc<AtomicBool>,
    ) {
        let cfg = self.cfg.load();
        let target = build_target(Path::new(&path));
        let stem60: String = target.stem().chars().take(60).collect();
        let outcome = process(&cfg, &target, frame_at, Some(abort.as_ref()), force);
        let result: Option<ScrapeResult> = match outcome {
            Ok(res) => Some(res),
            Err(ProcessError::Aborted(_)) | Err(ProcessError::ProbeAborted(_)) => {
                let _ = self.store.reset_one(&path);
                None
            }
            Err(ProcessError::Deferred(exc)) => {
                let delay = links::retry_delay(1, "transient", None);
                let _ = self.store.defer_one(&path, delay);
                log_info("web", &format!("[单独排队] {stem60} | {exc}"));
                None
            }
            Err(ProcessError::Failed(reason)) => Some(ScrapeResult::failed(reason)),
            Err(ProcessError::Io(reason)) => {
                Some(ScrapeResult::failed(format!("文件读写失败：{reason}")))
            }
        };
        self.singles.release(&path);
        let Some(result) = result else {
            return;
        };

        if !result.ok {
            let kind = links::classify(&result.reason);
            let delay = if kind != "permanent" {
                links::retry_delay(1, kind, None)
            } else {
                0.0
            };
            let _ = self.store.mark_failed(&path, &result.reason, delay);
            log_warn("web", &format!("[单独失败] {stem60} | {}", result.reason));
            return;
        }
        if result.reason == "产物已存在，跳过" {
            let _ = self.store.mark_skipped(&path, &result.reason);
            log_info("web", &format!("[单独跳过] {stem60}（产物齐全）"));
            return;
        }
        let (size, mtime) = signature(Path::new(&path));
        let _ = self.store.mark_ok(
            &path,
            &result.title,
            result.duration,
            Some(size as i64),
            Some(mtime),
        );
        let title60: String = result.title.chars().take(60).collect();
        log_info(
            "web",
            &format!(
                "[单独完成] {title60} | {:.1}s | 海报 {} 背景 {} NFO {}",
                result.elapsed,
                size_label(result.sizes.poster),
                size_label(result.sizes.fanart),
                size_label(result.sizes.nfo)
            ),
        );
        self.refresh_servers(&[path]);
    }

    // ---------- 内部流程 ----------

    fn run(self: Arc<Self>, full: bool) {
        let runner = Arc::clone(&self);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            runner.run_inner(full)
        }));
        if let Err(payload) = outcome {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "未知异常".to_string()
            };
            log_error("worker", &format!("调度线程异常：{msg}"));
            self.lock_inner().last_error = msg;
        }
        let cancelled = self.is_cancelled();
        {
            let mut g = self.lock_inner();
            g.state = "idle".to_string();
            g.finished_at = now_ts();
            g.current.clear();
            if cancelled {
                g.last_message = "任务已取消".to_string();
            }
        }
        let last_run = format!("{}", now_ts() as i64);
        let _ = self.store.set_meta("last_run", &last_run);
        if cancelled {
            let g = self.lock_inner();
            let pending = self.store.count(Some("pending"), "", "", "").unwrap_or(0);
            log_warn(
                "worker",
                &format!(
                    "本轮已取消：已处理 {}（成功 {} / 失败 {}），剩余 {pending} 个待处理",
                    g.processed, g.succeeded, g.failed
                ),
            );
        } else {
            let (processed, succeeded, failed, net) = {
                let g = self.lock_inner();
                (g.processed, g.succeeded, g.failed, g.net_elapsed())
            };
            log_info(
                "worker",
                &format!(
                    "本轮结束：处理 {processed}，成功 {succeeded}，失败 {failed}，用时 {:.1} 分钟",
                    net / 60.0
                ),
            );
            self.log_common_failure();
        }
    }

    fn log_common_failure(&self) {
        let (reasons, processed, failed) = {
            let g = self.lock_inner();
            (g.fail_reasons.clone(), g.processed, g.failed)
        };
        if failed < 2 || processed != failed || reasons.len() != 1 {
            return;
        }
        let (reason, count) = reasons.iter().next().unwrap();
        log_warn(
            "worker",
            &format!(
                "本轮 {count} 个全部失败，原因完全相同：{reason} —— 先查地址 / 中转这一层，再怀疑单个文件"
            ),
        );
    }

    fn run_inner(self: &Arc<Self>, full: bool) -> Result<(), String> {
        let only = self.scope();
        let added = self.scan(full, only.clone())?;
        if only.is_none() {
            let pending = self.store.count(Some("pending"), "", "", "").unwrap_or(0);
            log_info(
                "worker",
                &format!("扫描完成，新登记 {added} 个文件，待处理 {pending} 个"),
            );
        } else {
            log_info(
                "worker",
                &format!(
                    "本次只处理勾选的 {} 个文件，不扫描其它目录",
                    only.as_ref().map(|v| v.len()).unwrap_or(0)
                ),
            );
        }
        {
            let mut g = self.lock_inner();
            if g.state == "scanning" {
                g.state = "running".to_string();
            }
        }
        let scraped = self.drain();
        if !self.is_cancelled() {
            self.refresh_servers(&scraped);
        }
        Ok(())
    }

    fn scan(&self, full: bool, only: Option<Vec<String>>) -> Result<usize, String> {
        let cfg = self.cfg.load();
        let flags = (
            cfg.scrape.write_nfo,
            cfg.scrape.write_poster,
            cfg.scrape.write_fanart,
            cfg.scrape.thumb.enabled,
        );
        if let Some(only) = only {
            let started = std::time::Instant::now();
            let mut sorted: Vec<String> = only.into_iter().collect();
            sorted.sort();
            let mut rows: Vec<(String, i64, f64)> = Vec::new();
            for path in sorted {
                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| round3(d.as_secs_f64()))
                    .unwrap_or(0.0);
                rows.push((path, meta.len() as i64, mtime));
            }
            let paths: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
            let before = self.store.get_many(&paths).map_err(|e| e.to_string())?;
            let force = self.lock_inner().force;
            let register_ready = self.lock_inner().register_ready;
            if force {
                self.store.ensure(&rows).map_err(|e| e.to_string())?;
                self.store.reset_many(&paths, None).map_err(|e| e.to_string())?;
            } else {
                let (ready, missing) = split_by_products(&paths, flags.0, flags.1, flags.2, flags.3);
                if !register_ready {
                    let fresh_ready: HashSet<&String> =
                        ready.iter().filter(|p| !before.contains_key(*p)).collect();
                    if !fresh_ready.is_empty() {
                        rows.retain(|r| !fresh_ready.contains(&r.0));
                        log_info(
                            "worker",
                            &format!(
                                "复用本地产物：{} 个文件产物齐全（记录已删，不再登记）",
                                fresh_ready.len()
                            ),
                        );
                    }
                }
                self.store.ensure(&rows).map_err(|e| e.to_string())?;
                self.store
                    .mark_skipped_many(&ready, "产物齐全，跳过")
                    .map_err(|e| e.to_string())?;
                self.store.reset_many(&missing, None).map_err(|e| e.to_string())?;
                if !ready.is_empty() {
                    log_info(
                        "worker",
                        &format!("复用本地产物：{} 个文件产物齐全直接跳过", ready.len()),
                    );
                }
            }
            log_info(
                "worker",
                &format!(
                    "勾选文件准备完成：{} 个，用时 {:.1} 秒",
                    rows.len(),
                    started.elapsed().as_secs_f64()
                ),
            );
            return Ok(rows.len());
        }

        let started = std::time::Instant::now();
        let progress = |count: usize| {
            self.set_scanned(count as i64);
        };
        let raw_rows = scan_rows(
            &cfg.scan.roots,
            &cfg.scan.extensions,
            cfg.scan.recursive,
            Some(&progress),
        );
        if raw_rows.is_empty() {
            return Ok(0);
        }
        let rows: Vec<(String, i64, f64)> = raw_rows
            .iter()
            .map(|(p, s, m)| (p.clone(), *s as i64, *m))
            .collect();
        let all_paths: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
        let before = self.store.get_many(&all_paths).map_err(|e| e.to_string())?;
        let added;
        let row_count: usize;
        if full {
            row_count = rows.len();
            added = self.store.ensure(&rows).map_err(|e| e.to_string())?;
            let statuses = vec![
                "ok".to_string(),
                "skipped".to_string(),
                "failed".to_string(),
            ];
            let reset = self
                .store
                .reset_many(&all_paths, Some(&statuses))
                .map_err(|e| e.to_string())?;
            log_info("worker", &format!("全量模式：重置 {reset} 个已有记录"));
        } else {
            let scope = self.scope();
            let due = self
                .store
                .requeue_due(links::retry_max_attempts(), scope.as_deref())
                .map_err(|e| e.to_string())?;
            if due > 0 {
                log_info(
                    "worker",
                    &format!("失败重试：{due} 个任务退避到期，已放回队列"),
                );
            }
            let fresh: Vec<String> = all_paths
                .iter()
                .filter(|p| !before.contains_key(*p))
                .cloned()
                .collect();
            let mut rows = rows;
            if !fresh.is_empty() {
                let (ready, _missing) =
                    split_by_products(&fresh, flags.0, flags.1, flags.2, flags.3);
                if !ready.is_empty() {
                    let drop: HashSet<&String> = ready.iter().collect();
                    rows.retain(|r| !drop.contains(&r.0));
                    log_info(
                        "worker",
                        &format!(
                            "复用本地产物：{} 个文件产物齐全，记录已删除，不再登记",
                            ready.len()
                        ),
                    );
                }
            }
            row_count = rows.len();
            added = self.store.ensure(&rows).map_err(|e| e.to_string())?;
            let mut stale: Vec<String> = Vec::new();
            for path in &all_paths {
                if let Some(item) = before.get(path) {
                    if item.status == "ok" || item.status == "skipped" {
                        stale.push(path.clone());
                    }
                }
            }
            let missing = self.missing_products(&stale);
            self.store.reset_many(&missing, None).map_err(|e| e.to_string())?;
        }
        log_info(
            "worker",
            &format!(
                "扫描完成：{} 个文件，新增 {added} 个，用时 {:.1} 秒",
                row_count,
                started.elapsed().as_secs_f64()
            ),
        );
        self.set_scanned(row_count as i64);
        Ok(added)
    }

    fn missing_products(&self, paths: &[String]) -> Vec<String> {
        if paths.is_empty() {
            return Vec::new();
        }
        let cfg = self.cfg.load();
        paths
            .iter()
            .filter(|path| {
                let target = build_target(Path::new(path));
                let (complete, _) = product_state(
                    &target,
                    cfg.scrape.write_nfo,
                    cfg.scrape.write_poster,
                    cfg.scrape.write_fanart,
                    cfg.scrape.thumb.enabled,
                );
                !complete
            })
            .cloned()
            .collect()
    }

    fn drain(self: &Arc<Self>) -> Vec<String> {
        let cfg = self.cfg.load();
        let workers = (cfg.scan.concurrency.max(1))
            .min(links::SETTINGS.read().map(|s| s.batch_size).unwrap_or(20))
            .max(1) as usize;
        let mut ok_paths: Vec<String> = Vec::new();
        let (tx, rx) = mpsc::channel::<Option<String>>();
        let mut inflight = 0usize;
        let mut last_requeue = 0.0f64;
        let mut idle_until = 0.0f64;

        loop {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let scope = self.scope();
            let scope_ref = scope.as_deref();
            if self.paused.load(Ordering::SeqCst) {
                {
                    let mut g = self.lock_inner();
                    if g.state != "paused" {
                        g.state = "paused".to_string();
                    }
                }
                while self.paused.load(Ordering::SeqCst) && !self.stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(200));
                }
                if self.stop.load(Ordering::SeqCst) {
                    break;
                }
                {
                    let mut g = self.lock_inner();
                    g.state = "running".to_string();
                }
                let pending = self.store.count(Some("pending"), "", "", "").unwrap_or(0);
                log_info("worker", &format!("任务继续，剩余 {pending} 个待处理"));
                continue;
            }

            let now_mono = now_ts();
            if now_mono - last_requeue >= 1.0 {
                last_requeue = now_mono;
                let _ = self
                    .store
                    .requeue_due(links::retry_max_attempts(), scope_ref);
            }

            let need = workers.saturating_sub(inflight);
            if need > 0 {
                let batch = self
                    .store
                    .next_pending(need as i64, scope_ref)
                    .unwrap_or_default();
                if !batch.is_empty() {
                    let paths: Vec<String> = batch.iter().map(|i| i.path.clone()).collect();
                    let _ = self.store.mark_running_many(&paths);
                    let gap = links::SETTINGS
                        .read()
                        .map(|s| s.batch_interval_ms)
                        .unwrap_or(0)
                        .max(0) as u64;
                    for item in batch {
                        {
                            let mut g = self.lock_inner();
                            g.current.insert(item.path.clone(), now_ts());
                        }
                        inflight += 1;
                        let runner = Arc::clone(self);
                        let sender = tx.clone();
                        let _ = std::thread::Builder::new()
                            .name("ws-worker".to_string())
                            .spawn(move || {
                                let out = runner.work_item(item);
                                let _ = sender.send(out);
                            });
                    }
                    if gap > 0 {
                        std::thread::sleep(Duration::from_millis(gap));
                    }
                }
            }

            if inflight == 0 {
                if !self
                    .store
                    .next_pending(1, scope_ref)
                    .unwrap_or_default()
                    .is_empty()
                {
                    continue;
                }
                let retry = self
                    .store
                    .retry_counts(scope_ref)
                    .unwrap_or_default();
                if retry.due > 0
                    && self
                        .store
                        .requeue_due(links::retry_max_attempts(), scope_ref)
                        .unwrap_or(0)
                        > 0
                {
                    continue;
                }
                if retry.waiting > 0 {
                    if idle_until == 0.0 {
                        idle_until = now_ts();
                    }
                    if now_ts() - idle_until < 60.0 {
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                }
                break;
            }

            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(out) => {
                    inflight = inflight.saturating_sub(1);
                    if let Some(path) = out {
                        ok_paths.push(path);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        if self.stop.load(Ordering::SeqCst) {
            if self.is_cancelled() {
                let running = self
                    .store
                    .reset(&["running".to_string()])
                    .unwrap_or(0);
                if running > 0 {
                    log_info("worker", &format!("已把 {running} 个进行中的任务退回待处理"));
                }
            } else if inflight > 0 {
                log_info(
                    "worker",
                    &format!("收到停止请求，等待 {inflight} 个进行中的任务收尾"),
                );
                let deadline = std::time::Instant::now()
                    + Duration::from_secs((cfg.scan.timeout + 10).max(1) as u64);
                while inflight > 0 && std::time::Instant::now() < deadline {
                    match rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(out) => {
                            inflight -= 1;
                            if let Some(path) = out {
                                ok_paths.push(path);
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
        }
        drop(tx);
        ok_paths
    }

    fn work_item(self: &Arc<Self>, item: Item) -> Option<String> {
        let target = build_target(Path::new(&item.path));
        let result: ScrapeResult;
        let force = self.lock_inner().force;
        let cfg = self.cfg.load();
        match process(
            &cfg,
            &target,
            item.frame_at,
            Some(&self.abort),
            force,
        ) {
            Ok(res) => result = res,
            Err(ProcessError::Aborted(_)) => {
                self.lock_inner().current.remove(&item.path);
                let _ = self.store.reset_one(&item.path);
                let stem60: String = target.stem().chars().take(60).collect();
                log_info(
                    "worker",
                    &format!(
                        "[中断] {stem60} | {}，已退回待处理",
                        if self.is_cancelled() {
                            "任务已取消"
                        } else {
                            "任务已暂停"
                        }
                    ),
                );
                return None;
            }
            Err(ProcessError::ProbeAborted(_)) => {
                self.lock_inner().current.remove(&item.path);
                let _ = self.store.reset_one(&item.path);
                let stem60: String = target.stem().chars().take(60).collect();
                log_info(
                    "worker",
                    &format!(
                        "[探测中断] {stem60} | {}，已退回待处理",
                        if self.is_cancelled() {
                            "任务已取消"
                        } else {
                            "任务已暂停"
                        }
                    ),
                );
                return None;
            }
            Err(ProcessError::Deferred(exc)) => {
                let delay = links::retry_delay(1, "transient", None);
                let _ = self.store.defer_one(&item.path, delay);
                self.lock_inner().current.remove(&item.path);
                let stem60: String = target.stem().chars().take(60).collect();
                log_info(
                    "worker",
                    &format!("[排队] {stem60} | {exc}，{delay:.0} 秒后重新派发"),
                );
                return None;
            }
            Err(ProcessError::Failed(reason)) => result = ScrapeResult::failed(reason),
            Err(ProcessError::Io(reason)) => {
                result = ScrapeResult::failed(format!("文件读写失败：{reason}"))
            }
        }
        let mut result = result;

        if self.is_cancelled() {
            let _ = self.store.reset_one(&item.path);
            self.lock_inner().current.remove(&item.path);
            let stem60: String = target.stem().chars().take(60).collect();
            log_info(
                "worker",
                &format!("[取消] {stem60} | 结果作废，已退回待处理"),
            );
            return None;
        }

        let (size, mtime) = signature(Path::new(&item.path));
        if result.ok {
            if result.reason == "产物已存在，跳过" {
                let _ = self.store.mark_skipped(&item.path, &result.reason);
                let stem60: String = target.stem().chars().take(60).collect();
                log_debug("worker", &format!("[跳过] {stem60}（产物齐全）"));
            } else {
                let _ = self.store.mark_ok(
                    &item.path,
                    &result.title,
                    result.duration,
                    Some(size as i64),
                    Some(mtime),
                );
                let title60: String = result.title.chars().take(60).collect();
                let thumb_part = if result.thumb {
                    format!(" 缩略图 {}", size_label(result.sizes.thumb))
                } else {
                    String::new()
                };
                log_info(
                    "worker",
                    &format!(
                        "[完成] {title60} | {:.1}s | 海报 {} 背景 {}{thumb_part} NFO {}",
                        result.elapsed,
                        size_label(result.sizes.poster),
                        size_label(result.sizes.fanart),
                        size_label(result.sizes.nfo)
                    ),
                );
            }
            self.lock_inner().succeeded += 1;
        } else {
            let attempts = item.attempts + 1;
            let kind = links::classify(&result.reason);
            let max_try = links::retry_max_attempts();
            let delay;
            if kind == "permanent" || max_try <= 0 || attempts >= max_try {
                delay = 0.0;
                result.reason.push_str("（不再自动重试，可在网页上手动重试）");
            } else {
                delay = links::retry_delay(attempts, kind, None);
            }
            let _ = self.store.mark_failed(&item.path, &result.reason, delay);
            let key = group_reason(&result.reason);
            {
                let mut g = self.lock_inner();
                g.failed += 1;
                *g.fail_reasons.entry(key).or_insert(0) += 1;
            }
            let stem60: String = target.stem().chars().take(60).collect();
            let tail = if delay > 0.0 {
                format!("，{delay:.0} 秒后重试")
            } else {
                String::new()
            };
            log_warn(
                "worker",
                &format!("[失败] {stem60} | {}{tail}", result.reason),
            );
        }

        {
            let mut g = self.lock_inner();
            g.processed += 1;
            g.current.remove(&item.path);
        }

        if result.ok && result.reason != "产物已存在，跳过" {
            Some(item.path)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::StateStore;
    use tempfile::tempdir;

    fn test_cfg() -> Config {
        let mut cfg = Config::default();
        cfg.scan.roots = Vec::new();
        cfg.scrape.write_poster = false;
        cfg.scrape.write_fanart = false;
        cfg.scrape.write_nfo = false;
        cfg.scrape.thumb.enabled = false;
        cfg
    }

    #[test]
    fn single_runs_claim_release_and_abort() {
        let runs = SingleRuns::default();
        assert!(runs.is_empty());
        let a = runs.claim("A").unwrap();
        assert!(runs.claim("A").is_none());
        let b = runs.claim("B").unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs.paths(), vec!["A".to_string(), "B".to_string()]);
        assert!(!a.load(Ordering::SeqCst) && !b.load(Ordering::SeqCst));
        assert_eq!(runs.abort_all(), 2);
        assert!(a.load(Ordering::SeqCst) && b.load(Ordering::SeqCst));
        runs.release("A");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs.paths(), vec!["B".to_string()]);
        assert_eq!(runs.abort_all(), 1);
        runs.release("B");
        assert!(runs.is_empty());
    }

    #[test]
    fn clock_and_group_reason() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(12.4), "0:12");
        assert_eq!(clock(754.0), "12:34");
        assert_eq!(clock(5025.0), "1:23:45");
        assert_eq!(
            group_reason("地址返回 403，可能需要鉴权（原始报错：Server returned 403）"),
            "地址返回 403，可能需要鉴权"
        );
        assert_eq!(size_label(0), "未生成");
        assert_eq!(size_label(1536), "2KB");
        assert_eq!(size_label(2 * 1024 * 1024), "2.0MB");
    }

    #[test]
    fn process_skips_when_products_complete() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("片名.strm");
        std::fs::write(&src, "http://127.0.0.1/x\n").unwrap();
        let target = build_target(&src);
        let mut cfg = test_cfg();
        cfg.scrape.write_poster = true;
        // 所有产物齐全（nfo 关闭，海报/背景/缩略图关闭，只需海报文件被算进）
        cfg.scrape.write_nfo = false;
        cfg.scrape.write_fanart = false;
        cfg.scrape.thumb.enabled = false;
        std::fs::write(&target.poster, vec![0u8; 1024]).unwrap();
        let res = process(&cfg, &target, 0.0, None, false).unwrap();
        assert!(res.ok);
        assert_eq!(res.reason, "产物已存在，跳过");
        assert_eq!(res.title, "片名");
        // force 打开后会继续走探测，本地没 ffprobe/网络时失败而不是跳过
        let forced = process(&cfg, &target, 0.0, None, true);
        assert!(forced.is_err());
    }

    #[test]
    fn process_bad_strm_reports_clear_reason() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("a.strm");
        std::fs::write(&src, "no link here\n").unwrap();
        let target = build_target(&src);
        let mut cfg = test_cfg();
        cfg.scrape.write_poster = true;
        match process(&cfg, &target, 0.0, None, false) {
            Err(ProcessError::Failed(reason)) => {
                assert_eq!(reason, "strm 文件里没有可用的播放地址");
            }
            other => panic!("expected bad strm failure, got {other:?}"),
        }
    }

    #[test]
    fn runner_scan_selection_and_ready_skip() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("media");
        std::fs::create_dir_all(&root).unwrap();
        let a = root.join("A.strm");
        std::fs::write(&a, "no link here\n").unwrap();
        let b = root.join("B.matroska"); // 非默认扩展名
        std::fs::write(&b, "x").unwrap();
        let store = Arc::new(StateStore::open_in_memory().unwrap());
        let mut cfg = test_cfg();
        cfg.scan.roots = vec![root.to_string_lossy().to_string()];
        cfg.scan.concurrency = 2;
        cfg.scrape.write_poster = true;
        let runner = Runner::new(Arc::new(cfg), Arc::clone(&store));
        // 只扫描勾选：B 不是普通媒体文件扩展名但勾选模式不校验扩展名
        let a_str = a.to_string_lossy().to_string();
        let started = runner.start(false, Some(vec![a_str.clone()]), false, true);
        assert!(started);
        // 等这一轮结束
        for _ in 0..200 {
            if !runner.busy() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!runner.busy());
        let item = store.get(&a_str).unwrap().unwrap();
        assert_eq!(item.status, "failed");
        assert!(item.reason.contains("strm 文件里没有可用的播放地址"), "{}", item.reason);
        assert_eq!(item.attempts, 1);
        let snap = runner.snapshot();
        assert_eq!(snap["state"], "idle");
        assert_eq!(snap["mode"], "selection");
        assert_eq!(snap["processed"], 1);
        assert_eq!(snap["failed"], 1);
    }
}
