//! 手动选帧：规划候选帧、按需抓帧并缓存、用指定的一帧重出图。
//!
//! 对应 Python `scraper/picker.py`。网页上的做法是把整条时间轴切成十几个
//! 候选位置，浏览器用少量并发直接请求，谁先抓到谁先显示，不用等服务端批量
//! 跑完。候选缩略图走快速通道（只做关键帧跳转、短超时、失败留空可重试），
//! 主帧仍走精确定位；抓过的帧按「文件 + 修改时间 + 时间点 + 宽度」缓存，
//! 缩放预览和原图分开存，来回拖动不会重复打网络。

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::{crop_imm, resize, FilterType};
use image::{ExtendedColorType, RgbImage};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};

use crate::config::SharedConfig;
use crate::frames::{self, FrameFailure};
use crate::logs::{log_debug, log_info};
use crate::media::{artifacts, Target};
use crate::probe::{self, MediaInfo, ProbeFailure};
use crate::worker::clock;

// 候选帧落在片长 3%–92% 之间，避开片头厂标和片尾字幕
pub const START_RATIO: f64 = 0.03;
pub const END_RATIO: f64 = 0.92;
// 预览缓存：超过这个时长没被访问就清掉，同时限制总量（约 80MB 上限）
pub const CACHE_TTL: f64 = 6.0 * 3600.0;
pub const CACHE_MAX_FILES: usize = 400;
// 同时跑几个 ffmpeg；太多会把上行带宽打满，反而全都变慢
pub const MAX_PARALLEL: usize = 4;
// 候选缩略图最多同时占几路：永远留一个槽给主帧，拖进度条时不会被排队挤死
pub const THUMB_PARALLEL: usize = 3;
// 候选缩略图只做关键帧快速跳转，拿不到就留空让用户点重试，别再退化成
// 从头解码定位（网络源上这一步动辄几十秒，是「选帧界面卡住」的主因）
pub const FAST_TIMEOUT: i64 = 12;
// 探测结果缓存 10 分钟：来回开关选帧面板不该每次都重新 ffprobe 网络源
pub const PROBE_TTL: f64 = 600.0;
// 缓存文件被认为有效的最小字节数（纯色画面的缩略图可能很小）
pub const MIN_PREVIEW_BYTES: u64 = 256;

/// 手动选帧可能出现的四类错误，分别对应 400 / 504 / 429 / 499。
#[derive(Debug, Clone)]
pub enum PickerError {
    /// ffprobe / 读取 strm 失败（HTTP 400）
    Probe(String),
    /// 抓帧失败（HTTP 504）
    Frame(String),
    /// 客户端取消 / 被更新的请求接管（HTTP 499）
    Aborted(String),
    /// 全局链接闸门排队满或超时（HTTP 429）
    Deferred(String),
}

impl std::fmt::Display for PickerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Probe(m) | Self::Frame(m) | Self::Aborted(m) | Self::Deferred(m) => {
                write!(f, "{m}")
            }
        }
    }
}

fn map_failure(err: FrameFailure) -> PickerError {
    match err {
        FrameFailure::Error(e) => PickerError::Frame(e.0),
        FrameFailure::Aborted(e) => PickerError::Aborted(e.0),
        FrameFailure::Deferred(e) => PickerError::Deferred(e.0),
    }
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 与 Python `round(x, ndigits)` 对齐：按实际二进制值四舍六入五成双。
fn py_round(value: f64, digits: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{:.*}", digits, value)
        .parse::<f64>()
        .unwrap_or(value)
}

fn sha1_hex20(text: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(text.as_bytes());
    let out = hasher.finalize();
    let mut hex = String::with_capacity(40);
    for byte in out {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex.truncate(20);
    hex
}

fn file_mtime(path: &Path) -> f64 {
    match std::fs::metadata(path) {
        Ok(meta) => meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| py_round(d.as_secs_f64(), 3))
            .unwrap_or(0.0),
        Err(_) => 0.0,
    }
}

fn fresh(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.len() >= MIN_PREVIEW_BYTES,
        Err(_) => false,
    }
}

/// 访问过的帧把时间戳刷新，避免一晚上被反复重抓。
fn touch(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn save_jpeg(img: &RgbImage, output: &Path, quality: i64) -> Result<(), String> {
    let file = File::create(output).map_err(|e| e.to_string())?;
    let mut writer = std::io::BufWriter::new(file);
    let mut enc = JpegEncoder::new_with_quality(&mut writer, quality.clamp(1, 100) as u8);
    enc.encode(
        img.as_raw(),
        img.width(),
        img.height(),
        ExtendedColorType::Rgb8,
    )
    .map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    Ok(())
}

// ---------- 来源并发闸 ----------

/// 同一来源同时最多几路 ffmpeg；连续失败就自动降到单路串行。
///
/// 本地文件 / 宽松的源保持 3 路小并发，12 张候选帧齐头并进；私有直链这类
/// 按「瞬时连接数」掐人的源，第一批 403 之后立刻降到 1 路并留一点间隔，
/// 后面排队和重试的请求才不会继续把整批都撞掉。冷却过后连续成功再回升。
pub struct SourceGate {
    max: i64,
    start: Instant,
    inner: Mutex<GateInner>,
    cv: Condvar,
}

#[derive(Default)]
struct GateInner {
    inflight: HashMap<String, i64>,
    limit: HashMap<String, i64>,
    until: HashMap<String, f64>,
    next: HashMap<String, f64>,
    fails: HashMap<String, Vec<f64>>,
    ok_run: HashMap<String, i64>,
}

impl SourceGate {
    pub const FAIL_WINDOW: f64 = 12.0;
    pub const FAIL_TRIGGER: usize = 2;
    pub const COOLDOWN: f64 = 60.0;
    pub const RECOVER_EVERY: i64 = 8;
    pub const RETRY_GAP: f64 = 0.35;

    pub fn new(max_parallel: i64) -> Self {
        Self {
            max: max_parallel.max(1),
            start: Instant::now(),
            inner: Mutex::new(GateInner::default()),
            cv: Condvar::new(),
        }
    }

    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// 与 Python `urlsplit(url)` 的 `netloc or scheme or "local"` 对齐。
    pub fn host(url: &str) -> String {
        let mut scheme = String::new();
        let mut rest = url;
        if let Some(idx) = url.find(':') {
            let head = &url[..idx];
            let valid = !head.is_empty()
                && head.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
                && head
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
            if valid {
                scheme = head.to_ascii_lowercase();
                rest = &url[idx + 1..];
            }
        }
        if let Some(after) = rest.strip_prefix("//") {
            let end = after
                .find(|c| c == '/' || c == '?' || c == '#')
                .unwrap_or(after.len());
            let netloc = &after[..end];
            if !netloc.is_empty() {
                return netloc.to_string();
            }
        }
        if !scheme.is_empty() {
            scheme
        } else {
            "local".to_string()
        }
    }

    pub fn acquire(&self, key: &str, abort: Option<&AtomicBool>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if abort.map(|f| f.load(Ordering::SeqCst)).unwrap_or(false) {
                return false;
            }
            let now = self.now();
            let limit = *inner.limit.get(key).unwrap_or(&self.max);
            let gap = inner.next.get(key).copied().unwrap_or(0.0) - now;
            if gap <= 0.0 && *inner.inflight.get(key).unwrap_or(&0) < limit {
                *inner.inflight.entry(key.to_string()).or_insert(0) += 1;
                if limit <= 1 {
                    inner.next.insert(key.to_string(), now + Self::RETRY_GAP);
                }
                return true;
            }
            let wait = if gap > 0.0 {
                gap.clamp(0.02, 0.2)
            } else {
                0.2
            };
            let (guard, _) = self
                .cv
                .wait_timeout(inner, Duration::from_secs_f64(wait))
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    /// `ok=None` 表示客户端取消，只是归还槽位，不计入成败统计。
    pub fn release(&self, key: &str, ok: Option<bool>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cur = inner.inflight.get(key).copied().unwrap_or(0);
        inner.inflight.insert(key.to_string(), (cur - 1).max(0));
        let now = self.now();
        match ok {
            Some(true) => {
                inner.fails.insert(key.to_string(), Vec::new());
                let until = inner.until.get(key).copied().unwrap_or(0.0);
                if now < until {
                    inner.ok_run.insert(key.to_string(), 0);
                } else {
                    let mut run = inner.ok_run.get(key).copied().unwrap_or(0) + 1;
                    if run >= Self::RECOVER_EVERY {
                        run = 0;
                        let current = *inner.limit.get(key).unwrap_or(&self.max);
                        if current < self.max {
                            inner.limit.insert(key.to_string(), current + 1);
                            log_info(
                                "picker",
                                &format!("选帧：{key} 恢复稳定，并发回升到 {} 路", current + 1),
                            );
                        }
                    }
                    inner.ok_run.insert(key.to_string(), run);
                }
            }
            Some(false) => {
                inner.ok_run.insert(key.to_string(), 0);
                let mut recent: Vec<f64> = inner
                    .fails
                    .get(key)
                    .map(|list| {
                        list.iter()
                            .copied()
                            .filter(|t| now - *t < Self::FAIL_WINDOW)
                            .collect()
                    })
                    .unwrap_or_default();
                recent.push(now);
                inner.fails.insert(key.to_string(), recent.clone());
                let current = *inner.limit.get(key).unwrap_or(&self.max);
                if recent.len() >= Self::FAIL_TRIGGER && current > 1 {
                    inner.limit.insert(key.to_string(), 1);
                    inner.until.insert(key.to_string(), now + Self::COOLDOWN);
                    inner.next.insert(key.to_string(), now + Self::RETRY_GAP);
                    log_info(
                        "picker",
                        &format!("选帧：{key} 连续抓帧失败，改单路串行避开源站风控"),
                    );
                }
            }
            None => {}
        }
        self.cv.notify_all();
    }

    pub fn limit(&self, key: &str) -> i64 {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *inner.limit.get(key).unwrap_or(&self.max)
    }
}

// ---------- 并发槽位 ----------

struct Semaphore {
    slots: Mutex<usize>,
    cv: Condvar,
}

struct SemGuard<'a>(&'a Semaphore);

impl Semaphore {
    fn new(n: usize) -> Self {
        Self {
            slots: Mutex::new(n),
            cv: Condvar::new(),
        }
    }

    fn acquire(&self) -> SemGuard<'_> {
        let mut left = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        while *left == 0 {
            left = self.cv.wait(left).unwrap_or_else(|e| e.into_inner());
        }
        *left -= 1;
        SemGuard(self)
    }

    fn release(&self) {
        let mut left = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        *left += 1;
        self.cv.notify_one();
    }
}

impl Drop for SemGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

// ---------- 取景框 ----------

/// 把取景框规整成 0–1 的 (x, y, w, h)，越界或不合法就退回整帧。
pub fn norm_crop(crop: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let (x, y, w, h) = crop;
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
        return (0.0, 0.0, 1.0, 1.0);
    }
    let w = w.clamp(0.02, 1.0);
    let h = h.clamp(0.02, 1.0);
    let x = x.clamp(0.0, 1.0 - w);
    let y = y.clamp(0.0, 1.0 - h);
    (x, y, w, h)
}

pub fn crop_label(crop: (f64, f64, f64, f64)) -> String {
    let (x, y, w, h) = norm_crop(crop);
    format!(
        "{:.0}%×{:.0}% @ {:.0}%/{:.0}%",
        w * 100.0,
        h * 100.0,
        x * 100.0,
        y * 100.0
    )
}

fn validate_crop(vals: [f64; 4]) -> Result<(f64, f64, f64, f64), String> {
    let (x, y, w, h) = (vals[0], vals[1], vals[2], vals[3]);
    if !(0.0 <= x && x < 1.0
        && 0.0 <= y
        && y < 1.0
        && 0.02 <= w
        && w <= 1.0
        && 0.02 <= h
        && h <= 1.0)
    {
        return Err("取景框超出画面范围".to_string());
    }
    Ok((x, y, w.min(1.0 - x), h.min(1.0 - y)))
}

/// 解析查询参数里的 `"x,y,w,h"`；空串表示整帧。
pub fn parse_crop_str(raw: &str) -> Result<Option<(f64, f64, f64, f64)>, String> {
    if raw.is_empty() {
        return Ok(None);
    }
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 4 {
        return Err("取景框格式不对，应为 x,y,w,h".to_string());
    }
    let mut vals = [0.0f64; 4];
    for (index, part) in parts.iter().enumerate() {
        vals[index] = part
            .trim()
            .parse::<f64>()
            .map_err(|_| "取景框数值不合法".to_string())?;
    }
    validate_crop(vals).map(Some)
}

/// 解析 JSON 里的 `crop` 字段：数组或 `"x,y,w,h"` 字符串；空值表示整帧。
pub fn parse_crop_value(raw: Option<&Value>) -> Result<Option<(f64, f64, f64, f64)>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => parse_crop_str(text),
        Some(Value::Array(items)) => {
            if items.is_empty() {
                return Ok(None);
            }
            if items.len() != 4 {
                return Err("取景框格式不对，应为 x,y,w,h".to_string());
            }
            let mut vals = [0.0f64; 4];
            for (index, item) in items.iter().enumerate() {
                let value = match item {
                    Value::Number(n) => n.as_f64().ok_or_else(|| "取景框数值不合法".to_string())?,
                    Value::String(s) => s
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| "取景框数值不合法".to_string())?,
                    Value::Bool(b) => {
                        if *b {
                            1.0
                        } else {
                            0.0
                        }
                    }
                    _ => return Err("取景框数值不合法".to_string()),
                };
                vals[index] = value;
            }
            validate_crop(vals).map(Some)
        }
        Some(Value::Bool(_)) | Some(Value::Number(_)) => {
            // Python 里 `0` / `False` 是假值，等价于不传
            let falsy = match raw {
                Some(Value::Bool(b)) => !*b,
                Some(Value::Number(n)) => n.as_f64().map(|v| v == 0.0).unwrap_or(false),
                _ => false,
            };
            if falsy {
                Ok(None)
            } else {
                Err("取景框格式不对，应为 x,y,w,h".to_string())
            }
        }
        Some(Value::Object(_)) => Err("取景框格式不对，应为 x,y,w,h".to_string()),
    }
}

// ---------- 手动选帧器 ----------

/// 同一文件、同一标签页的新主帧请求接管旧的抓帧任务。
pub struct FrameAborts {
    inner: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl Default for FrameAborts {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameAborts {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// 登记一个新请求；同 key 的旧请求会被立刻 set 取消。
    pub fn take(&self, key: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = map.insert(key.to_string(), flag.clone()) {
            previous.store(true, Ordering::SeqCst);
        }
        flag
    }

    pub fn release(&self, key: &str, flag: &Arc<AtomicBool>) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let same = map
            .get(key)
            .map(|current| Arc::ptr_eq(current, flag))
            .unwrap_or(false);
        if same {
            map.remove(key);
        }
    }
}

/// 候选帧 + 抓帧缓存 + 指定帧出图。线程安全，多个请求可以同时进来。
pub struct FramePicker {
    cfg: SharedConfig,
    cache_dir: PathBuf,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    slots: Semaphore,
    thumb_slots: Semaphore,
    gate: SourceGate,
    probes: Mutex<HashMap<String, (f64, MediaInfo)>>,
    writes: AtomicU64,
}

impl FramePicker {
    pub fn new(cfg: impl Into<SharedConfig>, cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cfg: cfg.into(),
            cache_dir: cache_dir.into(),
            locks: Mutex::new(HashMap::new()),
            slots: Semaphore::new(MAX_PARALLEL),
            thumb_slots: Semaphore::new(THUMB_PARALLEL),
            gate: SourceGate::new(3),
            probes: Mutex::new(HashMap::new()),
            writes: AtomicU64::new(0),
        }
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    // ---------- 对外接口 ----------

    /// 读时长并给出候选时间点，网页打开选帧面板时调一次。
    pub fn plan(&self, target: &Target, count: i64) -> Result<Value, PickerError> {
        let source = &target.source;
        let info = self.probe_info(source)?;
        let duration = info.duration.max(0.0);
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        log_debug("picker", &format!("选帧面板：{name} 时长 {duration:.1}s"));
        let url = probe::resolve_source(source).map_err(|e| PickerError::Probe(e.0))?;
        Ok(json!({
            "path": source.display().to_string(),
            "url": url,
            "duration": py_round(duration, 2),
            "size": info.size,
            "width": info.width(),
            "height": info.height(),
            "candidates": self.candidates(duration, count),
        }))
    }

    /// 抓指定时间点的一帧，返回缓存文件路径。
    ///
    /// `fast` 是候选缩略图专用通道：只做关键帧跳转、超时更短、失败不退化成
    /// 从头解码定位；用户真正选中的主帧仍走精确定位。`abort` 被 set（客户端
    /// 关掉请求）时立刻杀掉 ffmpeg。
    pub fn frame(
        &self,
        source: &Path,
        seconds: f64,
        width: i64,
        fast: bool,
        abort: Option<&AtomicBool>,
    ) -> Result<PathBuf, PickerError> {
        let seconds = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            0.0
        };
        let out = self.cache_path(source, seconds, width);
        if fresh(&out) {
            touch(&out);
            return Ok(out);
        }

        let name = file_name_of(&out);
        let lock = self.lock_for(&name);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if fresh(&out) {
            return Ok(out);
        }
        // 同一秒的原图已经在缓存里（往往是刚打开面板抓的主帧）：
        // 直接缩放一份，别为了 260px 的小图再打一次网络
        if width > 0 && self.reuse_full(source, seconds, &out, width) {
            self.sweep();
            return Ok(out);
        }

        let url = probe::resolve_source(source).map_err(|e| PickerError::Probe(e.0))?;
        // 全局槽位之外再按来源限一道：被源站掐过之后自动降到单路串行
        let key = SourceGate::host(&url);
        if !self.gate.acquire(&key, abort) {
            return Err(PickerError::Aborted("请求已取消".to_string()));
        }
        let _ = std::fs::create_dir_all(&self.cache_dir);
        // 后缀必须是 .jpg，ffmpeg 靠它选编码器；.part 只是防止读到半截文件
        let tmp = out.with_extension("part.jpg");
        let timeout = if fast {
            FAST_TIMEOUT
        } else {
            self.cfg.load().scan.timeout.clamp(15, 60)
        };
        let result = if fast {
            self.run_fast(&url, seconds, &tmp, width, timeout, abort)
        } else {
            self.run_full(&url, seconds, &tmp, width, timeout, abort)
        };
        let cancelled = matches!(
            result,
            Err(PickerError::Aborted(_)) | Err(PickerError::Deferred(_))
        );
        let ok = matches!(result, Ok(true));
        self.gate
            .release(&key, if cancelled { None } else { Some(ok) });
        match result {
            Ok(true) => {}
            Ok(false) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(PickerError::Frame(format!(
                    "{} 这一帧抓不下来：链接可能已失效，或这个位置无法解码（换一个时间点再试）",
                    clock(seconds)
                )));
            }
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(err);
            }
        }
        if let Err(exc) = std::fs::rename(&tmp, &out) {
            let _ = std::fs::remove_file(&tmp);
            return Err(PickerError::Frame(format!("写入帧缓存失败：{exc}")));
        }
        self.sweep();
        Ok(out)
    }

    /// 用选中的那一帧重新生成海报 / 背景图 / 缩略图。
    ///
    /// `crop` 是用户在网页上拖出来的取景框，按「相对整帧的比例」给
    /// (x, y, w, h)；`crop_for` 说明这个框作用于谁：`poster` 只裁海报、
    /// `fanart` 只裁背景图/缩略图、`all` 一起裁。
    pub fn apply(
        &self,
        target: &Target,
        seconds: f64,
        kinds: &[String],
        crop: Option<(f64, f64, f64, f64)>,
        crop_for: &str,
    ) -> Result<Value, PickerError> {
        let cfg_arc = self.cfg.load();
        let cfg = &cfg_arc.scrape;
        let frame = self.frame(&target.source, seconds, 0, false, None)?;
        let cropped = match crop {
            Some(box_) => Some(self.cropped_file(&frame, box_)?),
            None => None,
        };
        let source_for = |kind: &str| -> PathBuf {
            match &cropped {
                None => frame.clone(),
                Some(cut) => match crop_for {
                    "all" => cut.clone(),
                    "poster" => {
                        if kind == "poster" {
                            cut.clone()
                        } else {
                            frame.clone()
                        }
                    }
                    // fanart：背景图和缩略图都是横版，跟着一起裁
                    _ => {
                        if kind == "poster" {
                            frame.clone()
                        } else {
                            cut.clone()
                        }
                    }
                },
            }
        };

        if kinds.iter().any(|k| k == "poster") {
            frames::make_poster(
                &source_for("poster"),
                &target.poster,
                cfg.poster.width,
                cfg.poster.height,
                &cfg.poster.mode,
                cfg.jpeg_quality,
            )
            .map_err(map_failure)?;
        }
        if kinds.iter().any(|k| k == "fanart") {
            frames::make_fanart(
                &source_for("fanart"),
                &target.fanart,
                cfg.fanart.width,
                cfg.fanart.height,
                cfg.jpeg_quality,
            )
            .map_err(map_failure)?;
        }
        if kinds.iter().any(|k| k == "thumb") {
            frames::make_thumb(
                &source_for("thumb"),
                &target.thumb,
                cfg.thumb.width,
                cfg.thumb.height,
                cfg.jpeg_quality,
            )
            .map_err(map_failure)?;
        }

        let name = target
            .source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        log_info(
            "picker",
            &format!(
                "手动选帧：{name} 使用 {}（{}{}）",
                clock(seconds),
                kinds.join("、"),
                match crop {
                    Some(box_) => format!("，取景 {}", crop_label(box_)),
                    None => String::new(),
                }
            ),
        );
        let duration = self.duration(&target.source)?;
        Ok(json!({
            "path": target.source.display().to_string(),
            "seconds": py_round(seconds, 2),
            "label": clock(seconds),
            "kinds": kinds,
            "artifacts": artifacts(target),
            "duration": py_round(duration, 2),
        }))
    }

    /// 按取景框裁一版预览图（网页上拖框时实时看效果）。
    pub fn cropped(
        &self,
        source: &Path,
        seconds: f64,
        crop: (f64, f64, f64, f64),
        width: i64,
        abort: Option<&AtomicBool>,
    ) -> Result<PathBuf, PickerError> {
        let frame = self.frame(source, seconds, width, false, abort)?;
        self.cropped_file(&frame, crop)
    }

    pub fn duration(&self, source: &Path) -> Result<f64, PickerError> {
        Ok(self.probe_info(source)?.duration.max(0.0))
    }

    // ---------- 内部 ----------

    fn candidates(&self, duration: f64, count: i64) -> Value {
        let count = count.clamp(1, 24);
        if duration <= 0.0 {
            // 读不到时长（少见的直播流 / 特殊封装）：退回固定时间点
            let fixed = [
                5.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1200.0, 1800.0, 2400.0, 3000.0,
                3600.0,
            ];
            let picks: Vec<Value> = fixed
                .iter()
                .take(count as usize)
                .map(|t| json!({"t": t, "label": clock(*t)}))
                .collect();
            return Value::Array(picks);
        }

        let ratios: Vec<f64> = if count == 1 {
            vec![(START_RATIO + END_RATIO) / 2.0]
        } else {
            let span = END_RATIO - START_RATIO;
            (0..count)
                .map(|index| START_RATIO + span * index as f64 / (count - 1) as f64)
                .collect()
        };

        // 很短的片子（预告片、短片）铺不满 12 个点：把落点压回片内再去重，
        // 免得出现超过片长的位置和一堆重复的 0:00
        let limit = (duration - 0.5).max(0.0);
        let mut picks: Vec<(f64, String)> = Vec::new();
        for ratio in ratios {
            let seconds = py_round((duration * ratio).min(limit), 2);
            if let Some((last, _)) = picks.last() {
                if (*last - seconds).abs() < 0.05 {
                    continue;
                }
            }
            picks.push((seconds, clock(seconds)));
        }
        Value::Array(
            picks
                .into_iter()
                .map(|(t, label)| json!({"t": t, "label": label}))
                .collect(),
        )
    }

    /// ffprobe 结果缓存 10 分钟（key 含文件修改时间，改过 strm 会失效）。
    fn probe_info(&self, source: &Path) -> Result<MediaInfo, PickerError> {
        let key = format!("{}|{}", source.display(), file_mtime(source));
        {
            let cache = self.probes.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ts, info)) = cache.get(&key) {
                if now_ts() - *ts < PROBE_TTL {
                    return Ok(info.clone());
                }
            }
        }
        let url = probe::resolve_source(source).map_err(|e| PickerError::Probe(e.0))?;
        // 网盘处在退避期时，探测会先在全局闸门里排队。选帧面板不能一直挂着，
        // 给这次探测一个排队上限；超时就报错，前端会提示稍后再试。
        let cfg_snapshot = self.cfg.load();
        let wait_limit = (cfg_snapshot.scan.probe_timeout as f64 + 8.0).max(8.0);
        let wait_abort = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let abort_flag = Arc::clone(&wait_abort);
        let stop_flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs_f64(wait_limit);
            while !stop_flag.load(Ordering::SeqCst) {
                if Instant::now() >= deadline {
                    abort_flag.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let result = probe::probe(
            &url,
            cfg_snapshot.scan.probe_timeout,
            Some(wait_abort.as_ref()),
        );
        stop.store(true, Ordering::SeqCst);
        let info = match result {
            Ok(info) => info,
            Err(ProbeFailure::Error(e)) => return Err(PickerError::Probe(e.0)),
            Err(ProbeFailure::Aborted(e)) => return Err(PickerError::Probe(e.0)),
            Err(ProbeFailure::Deferred(e)) => return Err(PickerError::Deferred(e.0)),
        };
        let mut cache = self.probes.lock().unwrap_or_else(|e| e.into_inner());
        cache.insert(key, (now_ts(), info.clone()));
        Ok(info)
    }

    fn cache_path(&self, source: &Path, seconds: f64, width: i64) -> PathBuf {
        let key = format!(
            "{}|{}|{:.2}|{}",
            source.display(),
            file_mtime(source),
            seconds,
            width
        );
        self.cache_dir.join(format!("{}.jpg", sha1_hex20(&key)))
    }

    fn lock_for(&self, name: &str) -> Arc<Mutex<()>> {
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn run_fast(
        &self,
        url: &str,
        seconds: f64,
        tmp: &Path,
        width: i64,
        timeout: i64,
        abort: Option<&AtomicBool>,
    ) -> Result<bool, PickerError> {
        // 先拿缩略图配额、再拿全局配额：这样最多 3 张缩略图能进 ffmpeg，
        // 第 4 个槽永远留给主帧。顺序反过来会让 4 个槽全被缩略图占满。
        let _thumb = self.thumb_slots.acquire();
        let _slot = self.slots.acquire();
        frames::capture(url, seconds, tmp, timeout, true, width, None, abort).map_err(map_failure)
    }

    fn run_full(
        &self,
        url: &str,
        seconds: f64,
        tmp: &Path,
        width: i64,
        timeout: i64,
        abort: Option<&AtomicBool>,
    ) -> Result<bool, PickerError> {
        let _slot = self.slots.acquire();
        frames::capture_at(url, seconds, tmp, timeout, width, abort).map_err(map_failure)
    }

    /// 把同秒已缓存的原图缩成小图，省掉一次 ffmpeg。
    fn reuse_full(&self, source: &Path, seconds: f64, out: &Path, width: i64) -> bool {
        let full = self.cache_path(source, seconds, 0);
        if !fresh(&full) {
            return false;
        }
        let saved = (|| -> Result<(), String> {
            let img = image::open(&full)
                .map_err(|e| e.to_string())?
                .to_rgb8();
            let (iw, ih) = (img.width() as f64, img.height() as f64);
            if iw <= 0.0 || ih <= 0.0 {
                return Err("空图".to_string());
            }
            let height = py_round(ih * width as f64 / iw, 0).max(2.0) as u32;
            let resized = resize(&img, width.max(1) as u32, height, FilterType::Lanczos3);
            save_jpeg(&resized, out, 85)
        })();
        if saved.is_err() {
            let _ = std::fs::remove_file(out);
            return false;
        }
        touch(&full);
        let ok = fresh(out);
        if !ok {
            let _ = std::fs::remove_file(out);
        }
        ok
    }

    /// 把缓存的整帧按取景框裁下来并缓存，同一框只算一次。
    fn cropped_file(
        &self,
        frame: &Path,
        crop: (f64, f64, f64, f64),
    ) -> Result<PathBuf, PickerError> {
        let (x, y, w, h) = norm_crop(crop);
        let frame_name = file_name_of(frame);
        let digest = sha1_hex20(&format!(
            "{frame_name}|{x:.4}|{y:.4}|{w:.4}|{h:.4}"
        ));
        let parent = frame.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let out = parent.join(format!("c_{digest}.jpg"));
        if fresh(&out) {
            touch(&out);
            return Ok(out);
        }
        let out_name = file_name_of(&out);
        let lock = self.lock_for(&out_name);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if fresh(&out) {
            return Ok(out);
        }
        let img = image::open(frame)
            .map_err(|e| PickerError::Frame(format!("读取帧失败：{e}")))?
            .to_rgb8();
        let (iw, ih) = (img.width() as i64, img.height() as i64);
        let left = ((x * iw as f64).round_ties_even() as i64).clamp(0, (iw - 2).max(0));
        let top = ((y * ih as f64).round_ties_even() as i64).clamp(0, (ih - 2).max(0));
        let right = iw.min(left + ((w * iw as f64).round_ties_even().max(2.0) as i64));
        let bottom = ih.min(top + ((h * ih as f64).round_ties_even().max(2.0) as i64));
        let cut = crop_imm(
            &img,
            left as u32,
            top as u32,
            (right - left).max(1) as u32,
            (bottom - top).max(1) as u32,
        )
        .to_image();
        save_jpeg(&cut, &out, 95).map_err(PickerError::Frame)?;
        self.sweep();
        Ok(out)
    }

    /// 每写 25 张扫一次：清掉过期和超量的，别把 /config 塞满。
    fn sweep(&self) {
        let writes = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
        if writes % 25 != 0 {
            return;
        }
        let entries = match std::fs::read_dir(&self.cache_dir) {
            Ok(dir) => dir,
            Err(_) => return,
        };
        let mut files: Vec<(f64, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if !name.ends_with(".jpg") || !path.is_file() {
                continue;
            }
            let mtime = file_mtime(&path);
            files.push((mtime, path));
        }
        files.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let now = now_ts();
        let total = files.len();
        for (index, (mtime, path)) in files.iter().enumerate() {
            let stale = now - mtime > CACHE_TTL;
            let overflow = total - index > CACHE_MAX_FILES;
            if stale || overflow {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn clock_formats_seconds() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(12.4), "0:12");
        assert_eq!(clock(754.0), "12:34");
        assert_eq!(clock(5025.0), "1:23:45");
    }

    #[test]
    fn sha1_cache_key_matches_python() {
        // Python: hashlib.sha1(b"C:\\media\\a.strm|1700000000.123|12.34|260").hexdigest()[:20]
        let text = format!("{}|{}|{:.2}|{}", r"C:\media\a.strm", 1700000000.123, 12.34, 260);
        assert_eq!(sha1_hex20(&text), "5a7864a79dde1bdc2876");
        assert_eq!(
            sha1_hex20("frame.jpg|0.1000|0.2000|0.5000|0.6000"),
            "553eee8da2bc598d9b57"
        );
    }

    #[test]
    fn candidates_follow_python_rules() {
        let cfg = Arc::new(Config::default());
        let picker = FramePicker::new(cfg, std::env::temp_dir());
        // 120 秒、12 个点：03% → 92% 均匀铺开，四舍六入五成双
        let list = picker.candidates(120.0, 12);
        let items = list.as_array().unwrap();
        assert_eq!(items.len(), 12);
        assert_eq!(items[0]["t"], json!(3.6));
        assert_eq!(items[0]["label"], json!("0:04"));
        assert_eq!(items[11]["t"], json!(110.4));
        // 单点取区间中点
        let one = picker.candidates(100.0, 1);
        assert_eq!(one.as_array().unwrap()[0]["t"], json!(47.5));
        // 短片落点压回片内并去重
        let short = picker.candidates(2.0, 12);
        let picked: Vec<f64> = short
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["t"].as_f64().unwrap())
            .collect();
        assert_eq!(
            picked,
            vec![0.06, 0.22, 0.38, 0.55, 0.71, 0.87, 1.03, 1.19, 1.35, 1.5]
        );
        // 读不到时长：固定时间点
        let fixed = picker.candidates(0.0, 4);
        assert_eq!(fixed.as_array().unwrap().len(), 4);
        assert_eq!(fixed.as_array().unwrap()[0]["t"], json!(5.0));
        assert_eq!(fixed.as_array().unwrap()[3]["t"], json!(120.0));
        // count 超界会被夹取
        assert_eq!(picker.candidates(100.0, 50).as_array().unwrap().len(), 24);
        assert_eq!(picker.candidates(100.0, 0).as_array().unwrap().len(), 1);
    }

    #[test]
    fn crop_parsing_and_labels() {
        assert!(parse_crop_str("").unwrap().is_none());
        let crop = parse_crop_str("0.1,0.2,0.5,0.6").unwrap().unwrap();
        assert_eq!(crop, (0.1, 0.2, 0.5, 0.6));
        assert_eq!(parse_crop_str("1,2,3").unwrap_err(), "取景框格式不对，应为 x,y,w,h");
        assert_eq!(parse_crop_str("a,2,3,4").unwrap_err(), "取景框数值不合法");
        assert_eq!(parse_crop_str("1.0,0,0.5,0.6").unwrap_err(), "取景框超出画面范围");
        assert_eq!(parse_crop_str("0,0,0.01,0.5").unwrap_err(), "取景框超出画面范围");
        // 超出右边界时收窄
        let clipped = parse_crop_str("0.8,0.2,0.5,0.4").unwrap().unwrap();
        assert_eq!((clipped.0, clipped.1, clipped.3), (0.8, 0.2, 0.4));
        assert!((clipped.2 - 0.2).abs() < 1e-9);
        assert_eq!(crop_label((0.1, 0.2, 0.5, 0.6)), "50%×60% @ 10%/20%");
        assert_eq!(norm_crop((0.95, 0.5, 0.2, 0.6)), (0.8, 0.4, 0.2, 0.6));
        // JSON 形态
        assert!(parse_crop_value(None).unwrap().is_none());
        assert!(parse_crop_value(Some(&json!(null))).unwrap().is_none());
        assert!(parse_crop_value(Some(&json!([]))).unwrap().is_none());
        assert!(parse_crop_value(Some(&json!([0.1, 0.2, 0.5, 0.6]))).unwrap().is_some());
        assert_eq!(
            parse_crop_value(Some(&json!([0.1, 0.2, 0.5]))).unwrap_err(),
            "取景框格式不对，应为 x,y,w,h"
        );
        assert_eq!(
            parse_crop_value(Some(&json!({"x": 0.1}))).unwrap_err(),
            "取景框格式不对，应为 x,y,w,h"
        );
    }

    #[test]
    fn source_gate_host_and_downgrade() {
        assert_eq!(SourceGate::host("https://cdn.example.com:8443/a/b.mp4"), "cdn.example.com:8443");
        assert_eq!(SourceGate::host("http://127.0.0.1:9/x.mp4"), "127.0.0.1:9");
        assert_eq!(SourceGate::host("file:///tmp/a.mp4"), "file");
        assert_eq!(SourceGate::host(r"C:\media\a.strm"), "c");
        assert_eq!(SourceGate::host("a.strm"), "local");

        let gate = SourceGate::new(3);
        assert_eq!(gate.limit("h"), 3);
        assert!(gate.acquire("h", None));
        assert_eq!(gate.limit("h"), 3);
        gate.release("h", Some(false));
        assert_eq!(gate.limit("h"), 3);
        assert!(gate.acquire("h", None));
        gate.release("h", Some(false));
        // 窗口内连续两次失败 → 降到单路
        assert_eq!(gate.limit("h"), 1);
        assert!(gate.acquire("h", None));
        gate.release("h", Some(false));
        assert_eq!(gate.limit("h"), 1);
        // 取消不计入成败
        let cancel = AtomicBool::new(true);
        assert!(!gate.acquire("h", Some(&cancel)));
    }

    #[test]
    fn frame_cache_crop_and_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(Config::default());
        let cache = dir.path().join("framecache");
        let picker = FramePicker::new(cfg, &cache);
        std::fs::create_dir_all(&cache).unwrap();

        // 造一张 400×200 的整帧
        let mut img = RgbImage::new(400, 200);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([(x % 256) as u8, (y % 256) as u8, 128]);
        }
        let full = cache.join("full.jpg");
        save_jpeg(&img, &full, 92).unwrap();

        // 裁左半边：缓存文件按 sha1 命名，再裁一次直接命中
        let cut = picker.cropped_file(&full, (0.0, 0.0, 0.5, 1.0)).unwrap();
        assert!(cut.is_file());
        assert!(cut.file_name().unwrap().to_string_lossy().starts_with("c_"));
        let meta = image::open(&cut).unwrap();
        assert_eq!((meta.width(), meta.height()), (200, 200));
        assert_eq!(picker.cropped_file(&full, (0.0, 0.0, 0.5, 1.0)).unwrap(), cut);

        // 原图 → 260px 小图，复用缩放
        let small = cache.join("small.jpg");
        assert!(picker.reuse_full(dir.path(), 0.0, &small, 260) == false); // 没有对应缓存原图
        let full_for_key = picker.cache_path(dir.path(), 12.34, 0);
        std::fs::copy(&full, &full_for_key).unwrap();
        assert!(picker.reuse_full(dir.path(), 12.34, &small, 260));
        let meta = image::open(&small).unwrap();
        assert_eq!(meta.width(), 260);
        assert_eq!(meta.height(), 130);

        // 越界取景框先按 norm_crop 规整到画面内
        let edge = picker.cropped_file(&full, (0.9, 0.9, 0.5, 0.5)).unwrap();
        let meta = image::open(&edge).unwrap();
        assert_eq!((meta.width(), meta.height()), (200, 100));
    }

    #[test]
    fn frame_aborts_registry_preempts_previous() {
        let registry = FrameAborts::new();
        let first = registry.take("a|sid");
        assert!(!first.load(Ordering::SeqCst));
        let second = registry.take("a|sid");
        assert!(first.load(Ordering::SeqCst));
        assert!(!second.load(Ordering::SeqCst));
        // 旧请求释放不该摘掉新请求
        registry.release("a|sid", &first);
        let third = registry.take("a|sid");
        assert!(second.load(Ordering::SeqCst));
        assert!(!third.load(Ordering::SeqCst));
        registry.release("a|sid", &third);
        let fourth = registry.take("a|sid");
        assert!(!fourth.load(Ordering::SeqCst));
    }
}
