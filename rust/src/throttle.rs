//! 源站限流保护：撞到 403 / 429 / 503 / 504 就歇一会儿再继续。
//!
//! 网盘（115 之类的）是按**瞬时并发连接**掐人的，一旦被掐，之前那种
//! 「失败了立刻换下一个文件继续撞」的做法会把账号越推越深。这里维护一个
//! 全局退避点：抓帧 / 探测发现限流信号就记一笔，后面的任务先等到期再发。
//!
//! 退避时长按连续命中次数递增（5s → 15s → 45s → 135s → 300s 封顶），
//! 中间成功了就逐步衰减回零，所以偶发一次只歇几秒，真被风控才会明显降速。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use regex::Regex;

use crate::logs::{log_info, log_warn};

pub const BASE_DELAY: f64 = 5.0;
pub const FACTOR: f64 = 3.0;
pub const MAX_DELAY: f64 = 300.0;
pub const LOUD_AFTER: u32 = 2;
pub const DECAY_EVERY: u32 = 5;

/// ffmpeg / ffprobe 报错里出现这些就当作限流信号。只认明确的状态码/短语，
/// 超时和 404 都不算——那些是链接本身的问题，退避也救不回来。
const PHRASES: &[&str] = &[
    "forbidden",
    "access denied",
    "too many requests",
    "service unavailable",
    "gateway timeout",
    "gateway time-out",
    // ffmpeg 对 5xx 只输出一句笼统的 "Server returned 5XX Server Error reply"，
    // 拿不到具体是 500 还是 503，所以整段 5xx 都按限流处理（多歇几秒，不亏）
    "5xx",
    "server returned 5",
];

/// 只有这四个状态码算「被限流」：403 是私有直链 / 转直链服务按瞬时并发掐人时
/// 的典型回应，429 / 503 / 504 是标准限流。
const LIMIT_CODES: &[&str] = &["403", "429", "503", "504"];

static URL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)[a-z][a-z0-9+.\-]*://\S+").expect("url regex"));
static SEMANTIC_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:返回|returned|error|status(?:\s*code)?)[\s:：]*\b([1-5]\d\d)\b")
        .expect("semantic regex")
});
static CODE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[1-5]\d\d").expect("code regex"));

/// 把报错文本里的 URL 整段抹掉，避免路径里的数字参与状态码判定。
pub fn strip_urls(text: &str) -> String {
    URL_RE.replace_all(text, " ").into_owned()
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// 取报错文本里明确的 HTTP 状态码；取不到返回空串。
///
/// 判定前先剥掉 URL，只认「返回/returned/error/status + 码」或独立成词的
/// 三位数，`movie.429.mp4` 这种不会误伤。Python 用环视排除 `\w` 与 `.`，
/// Rust regex 不支持环视，这里改成匹配后检查前后字符。
pub fn http_status(text: &str) -> String {
    if let Some(caps) = SEMANTIC_RE.captures(text) {
        if let Some(m) = caps.get(1) {
            return m.as_str().to_string();
        }
    }
    for m in CODE_RE.find_iter(text) {
        let before = text[..m.start()].chars().next_back();
        let after = text[m.end()..].chars().next();
        let bad_before = before.map(|c| is_word_char(c) || c == '.').unwrap_or(false);
        let bad_after = after.map(|c| is_word_char(c) || c == '.').unwrap_or(false);
        if !bad_before && !bad_after {
            return m.as_str().to_string();
        }
    }
    String::new()
}

/// 从报错文本里认出限流信号，认不出返回空串。
pub fn detect(text: &str) -> String {
    let plain = strip_urls(text).to_lowercase();
    let code = http_status(&plain);
    if LIMIT_CODES.contains(&code.as_str()) {
        return code;
    }
    for token in PHRASES {
        if plain.contains(token) {
            return (*token).to_string();
        }
    }
    String::new()
}

#[derive(Debug)]
struct Inner {
    streak: u32,
    pause_until: Option<Instant>,
    hits: u64,
    success_run: u32,
    total_paused: f64,
}

/// 全局退避点。线程安全，抓帧线程和探测线程共用同一个实例。
pub struct Throttle {
    inner: Mutex<Inner>,
}

impl Default for Throttle {
    fn default() -> Self {
        Self::new()
    }
}

impl Throttle {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                streak: 0,
                pause_until: None,
                hits: 0,
                success_run: 0,
                total_paused: 0.0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 报错文本里有限流信号就记一笔并开始退避，返回是否命中。
    pub fn report(&self, text: &str) -> bool {
        let token = detect(text);
        if token.is_empty() {
            return false;
        }
        let (delay, streak);
        {
            let mut g = self.lock();
            g.streak += 1;
            delay = MAX_DELAY.min(BASE_DELAY * FACTOR.powi(g.streak as i32 - 1));
            let until = Instant::now() + Duration::from_secs_f64(delay);
            g.pause_until = Some(match g.pause_until {
                Some(old) if old > until => old,
                _ => until,
            });
            g.hits += 1;
            g.success_run = 0;
            g.total_paused += delay;
            streak = g.streak;
        }
        if streak >= LOUD_AFTER {
            log_warn(
                "throttle",
                &format!(
                    "源站限流（命中 {}），暂停抓帧 {} 秒（连续第 {} 次）",
                    token, delay as i64, streak
                ),
            );
        } else {
            log_info(
                "throttle",
                &format!("源站限流（命中 {}），暂停抓帧 {} 秒", token, delay as i64),
            );
        }
        true
    }

    /// 一次成功。连续成功若干次才衰减一档。
    ///
    /// 不逐次衰减：被限流时失败和成功会交替出现，逐次衰减会让连续命中数
    /// 在 1~2 之间来回跳，退避永远升不上去。
    pub fn ok(&self) {
        let mut g = self.lock();
        g.success_run += 1;
        if g.success_run < DECAY_EVERY || g.streak == 0 {
            return;
        }
        g.success_run = 0;
        g.streak -= 1;
    }

    /// 退避中就在这里睡，返回 false 表示等待期间被暂停 / 取消了。
    pub async fn wait(&self, abort: Option<&AtomicBool>) -> bool {
        loop {
            let remain = {
                let g = self.lock();
                match g.pause_until {
                    Some(until) => until.saturating_duration_since(Instant::now()),
                    None => Duration::ZERO,
                }
            };
            if remain.is_zero() {
                return true;
            }
            if let Some(flag) = abort {
                if flag.load(Ordering::SeqCst) {
                    return false;
                }
            }
            // 分段睡，能让「暂停 / 取消」在 0.2 秒内生效
            tokio::time::sleep(remain.min(Duration::from_millis(200))).await;
        }
    }

    /// 阻塞版退避等待（在线程池 / spawn_blocking 里用）。
    pub fn wait_blocking(&self, abort: Option<&AtomicBool>) -> bool {
        loop {
            let remain = {
                let g = self.lock();
                match g.pause_until {
                    Some(until) => until.saturating_duration_since(Instant::now()),
                    None => Duration::ZERO,
                }
            };
            if remain.is_zero() {
                return true;
            }
            if let Some(flag) = abort {
                if flag.load(Ordering::SeqCst) {
                    return false;
                }
            }
            std::thread::sleep(remain.min(Duration::from_millis(200)));
        }
    }

    pub fn reset(&self) {
        let mut g = self.lock();
        g.streak = 0;
        g.success_run = 0;
        g.pause_until = None;
    }

    pub fn status(&self) -> serde_json::Value {
        let g = self.lock();
        let remain = match g.pause_until {
            Some(until) => until.saturating_duration_since(Instant::now()).as_secs_f64(),
            None => 0.0,
        };
        serde_json::json!({
            "active": remain > 0.0,
            "remaining": (remain * 10.0).round_ties_even() / 10.0,
            "streak": g.streak,
            "hits": g.hits,
        })
    }
}

/// 全进程共用一个
pub static GUARD: Lazy<Throttle> = Lazy::new(Throttle::new);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_urls_before_code_matching() {
        let text = "ffmpeg error opening https://cdn.example.com/movie.429.mp4: 404 Not Found";
        assert_eq!(strip_urls(text), "ffmpeg error opening   404 Not Found");
        assert_eq!(http_status(&strip_urls(text).to_lowercase()), "404");
        assert_eq!(detect(text), "");
    }

    #[test]
    fn detects_limit_codes_and_phrases() {
        assert_eq!(detect("Server returned 403 Forbidden"), "403");
        assert_eq!(detect("HTTP error 429"), "429");
        assert_eq!(detect("返回 503：Service Unavailable"), "503");
        assert_eq!(detect("returned 504 Gateway Timeout"), "504");
        assert_eq!(detect("Server returned 5XX Server Error reply"), "5xx");
        assert_eq!(detect("Access Denied for user"), "access denied");
        // 404 不算限流
        assert_eq!(detect("HTTP error 404 Not Found"), "");
    }

    #[test]
    fn backoff_grows_and_caps() {
        let t = Throttle::new();
        let expected = [5, 15, 45, 135, 300, 300];
        for want in expected {
            assert!(t.report("HTTP error 429"));
            let st = t.status();
            let streak = st["streak"].as_u64().unwrap() as u32;
            let delay = MAX_DELAY.min(BASE_DELAY * FACTOR.powi(streak as i32 - 1));
            assert_eq!(delay, want as f64);
        }
        assert_eq!(t.status()["hits"], 6);
        assert_eq!(t.status()["active"], true);
    }

    #[test]
    fn success_decays_only_after_five_in_a_row() {
        let t = Throttle::new();
        t.report("HTTP error 429");
        t.report("HTTP error 429");
        assert_eq!(t.status()["streak"], 2);
        for _ in 0..4 {
            t.ok();
        }
        assert_eq!(t.status()["streak"], 2);
        t.ok();
        assert_eq!(t.status()["streak"], 1);

        t.reset();
        let st = t.status();
        assert_eq!(st["streak"], 0);
        assert_eq!(st["active"], false);
    }
}
