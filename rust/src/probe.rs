//! 视频探测：把 strm 解析成真实地址，再用 ffprobe 拿媒体信息。
//!
//! 与 Python `scraper/probe.py` 对齐：命令参数、错误归因文案、可中断轮询、
//! 网络请求走全局闸门领票、解析 ffprobe JSON。

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

use crate::links::{self, LinkDeferred};
use crate::throttle;

pub const PROBE_SIZE: &str = "5M";
pub const ANALYZE_DURATION: &str = "5M";


#[derive(Debug, Clone)]
pub struct ProbeError(pub String);

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ProbeError {}

#[derive(Debug, Clone)]
pub struct ProbeAborted(pub String);

impl std::fmt::Display for ProbeAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 探测失败的三类结果：普通失败、被暂停/取消、没发出请求。
#[derive(Debug)]
pub enum ProbeFailure {
    Error(ProbeError),
    Aborted(ProbeAborted),
    Deferred(LinkDeferred),
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Error(e) => write!(f, "{}", e.0),
            Self::Aborted(e) => write!(f, "{}", e.0),
            Self::Deferred(e) => write!(f, "{}", e.0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    pub codec: String,
    pub width: i64,
    pub height: i64,
    pub fps: f64,
    pub bitrate: i64,
    pub channels: i64,
    pub sampling_rate: i64,
    pub language: String,
}

impl Default for StreamInfo {
    fn default() -> Self {
        Self {
            codec: String::new(),
            width: 0,
            height: 0,
            fps: 0.0,
            bitrate: 0,
            channels: 0,
            sampling_rate: 0,
            language: "und".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaInfo {
    pub source: String,
    pub duration: f64,
    pub size: i64,
    pub bitrate: i64,
    pub container: String,
    pub video: Option<StreamInfo>,
    pub audio: Vec<StreamInfo>,
}

impl MediaInfo {
    pub fn width(&self) -> i64 {
        self.video.as_ref().map(|v| v.width).unwrap_or(0)
    }

    pub fn height(&self) -> i64 {
        self.video.as_ref().map(|v| v.height).unwrap_or(0)
    }
}

/// 找 ffmpeg/ffprobe：环境变量 → PATH → 常见目录。
pub fn find_binary(name: &str) -> Result<String, ProbeError> {
    let env_key = format!("WS_{}_PATH", name.to_uppercase());
    if let Ok(explicit) = std::env::var(&env_key) {
        if !explicit.trim().is_empty() && Path::new(&explicit).is_file() {
            return Ok(explicit);
        }
    }
    let is_win = cfg!(windows);
    let exe = if is_win {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    if let Ok(path_var) = std::env::var("PATH") {
        for directory in std::env::split_paths(&path_var) {
            let candidate = directory.join(&exe);
            if candidate.is_file() {
                return Ok(candidate.to_string_lossy().to_string());
            }
            if is_win {
                let plain = directory.join(name);
                if plain.is_file() {
                    return Ok(plain.to_string_lossy().to_string());
                }
            }
        }
    }
    for base in ["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
        let candidate = Path::new(base).join(name);
        if candidate.is_file() {
            return Ok(candidate.to_string_lossy().to_string());
        }
    }
    Err(ProbeError(format!(
        "找不到 {name}，请确认容器内已安装 ffmpeg，或用 WS_{}_PATH 指定路径",
        name.to_uppercase()
    )))
}

fn is_strm(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase() == "strm")
        .unwrap_or(false)
}

/// 取一个媒体文件的播放地址：配了台账走台账，否则直接读文件。
pub fn resolve_source(path: &Path) -> Result<String, ProbeError> {
    if links::configured() {
        return links::resolve_source(path).map_err(|e| ProbeError(e.0));
    }
    resolve_source_file(path)
}

/// 直接从磁盘解析，不查台账。
pub fn resolve_source_file(path: &Path) -> Result<String, ProbeError> {
    if !is_strm(path) {
        return Ok(path.to_string_lossy().to_string());
    }
    links::read_strm_file(path).map_err(ProbeError)
}

/// 只取 strm 里的地址，读不到就抛错。
pub fn read_strm_url(path: &Path) -> Result<String, ProbeError> {
    resolve_source(path)
}

fn snippet(stderr: &str, limit: usize) -> String {
    let plain = throttle::strip_urls(stderr)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if plain.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = plain.chars().collect();
    if chars.len() <= limit {
        plain
    } else {
        let tail: String = chars[chars.len() - limit..].iter().collect();
        format!("…{tail}")
    }
}

fn with_note(reason: &str, stderr: &str) -> String {
    let note = snippet(stderr, 120);
    if note.is_empty() || reason.to_lowercase().contains(&note.to_lowercase()) {
        return reason.to_string();
    }
    format!("{reason}（原始报错：{note}）")
}

fn host_of_url(url: &str) -> String {
    static HOST_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?i)^[a-z]+://([^/:]+)").expect("host regex"));
    HOST_RE
        .captures(url)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

/// 把 ffprobe 的报错翻译成人能看懂的原因。
pub fn classify_error(stderr: &str, url: &str) -> String {
    let text = throttle::strip_urls(stderr).to_lowercase();
    let code = throttle::http_status(&text);
    let host = host_of_url(url);
    let who = if host.is_empty() { "源站" } else { host.as_str() };

    let reason = if text.contains("connection refused") {
        format!("连接被拒绝：{who} 上没有服务在监听，检查地址或内网穿透")
    } else if code == "429" || text.contains("too many requests") {
        format!("地址返回 429：{host} 认为请求过于频繁，已自动退避")
    } else if code == "503" || text.contains("service unavailable") {
        format!("地址返回 503：{host} 可能正在限流，已自动退避")
    } else if code == "504" || text.contains("gateway time") {
        format!("地址返回 504：{host} 网关超时，通常是并发太高被限流，已自动退避")
    } else if text.contains("timed out") || text.contains("timeout") {
        format!("连接超时：{who} 响应太慢或不可达")
    } else if text.contains("name or service not known")
        || text.contains("getaddrinfo")
        || text.contains("temporary failure in name resolution")
        || text.contains("failed to resolve")
    {
        format!("域名解析失败：{host}")
    } else if code == "404" || text.contains("not found") {
        "地址返回 404，文件可能已被删除或移动".to_string()
    } else if code == "403" || text.contains("forbidden") {
        "地址返回 403，可能需要鉴权或链接已过期".to_string()
    } else if code == "401" || text.contains("unauthorized") {
        "地址要求鉴权，检查网盘或中转服务的登录状态".to_string()
    } else if text.contains("stream ends prematurely") {
        format!(
            "收到的不是视频：{who} 返回的内容在中途就结束，\
             多半是被中转 / 网关的提示页（访问认证、错误页、登录页）顶替了"
        )
    } else if text.contains("i/o error") || text.contains("input/output error") {
        format!("读取中断（I/O error）：{who} 传到一半断了，检查中转服务或链接是否失效")
    } else if text.contains("invalid data") || text.contains("moov atom") {
        "文件结构异常，可能下载不完整或不是有效视频".to_string()
    } else if text.contains("protocol not found") {
        "不支持的协议，检查 strm 里的地址格式".to_string()
    } else if text.contains("server returned 5") || text.contains("5xx") {
        format!("服务端 5xx：{host} 多半是并发被限流，已自动退避后重试")
    } else {
        let trimmed = stderr.trim();
        let tail = trimmed.lines().last().unwrap_or("未知错误");
        let short = snippet(tail, 120);
        format!("探测失败：{}", if short.is_empty() { "未知错误".to_string() } else { short })
    };
    with_note(&reason, stderr)
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// 对本地文件或网络地址做一次探测。网络请求统一走全局闸门。
pub fn probe(
    source: &str,
    timeout: i64,
    abort: Option<&AtomicBool>,
) -> Result<MediaInfo, ProbeFailure> {
    let ffprobe = find_binary("ffprobe").map_err(ProbeFailure::Error)?;
    let timeout = if timeout <= 0 { 20 } else { timeout };
    let rw_timeout = (timeout as i64) * 1_000_000;
    let mut cmd = Command::new(&ffprobe);
    cmd.args([
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-probesize",
        PROBE_SIZE,
        "-analyzeduration",
        ANALYZE_DURATION,
        "-rw_timeout",
        &rw_timeout.to_string(),
        source,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    let lease = match links::lease(source, abort) {
        Ok(guard) => guard,
        Err(links::LinkQueueError::Aborted(e)) => {
            return Err(ProbeFailure::Aborted(ProbeAborted(e.0)))
        }
        Err(links::LinkQueueError::Deferred(e)) => return Err(ProbeFailure::Deferred(e)),
    };
    let mut ticket = lease;

    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(_) => {
            ticket.note(false, "ffprobe 未安装或不可执行");
            return Err(ProbeFailure::Error(ProbeError(
                "ffprobe 未安装或不可执行".to_string(),
            )));
        }
    };
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + Duration::from_secs((timeout + 10).max(1) as u64);
    let mut aborted = false;
    let mut timed_out = false;
    let mut status: Option<i32> = None;
    loop {
        if abort.map(|f| f.load(Ordering::SeqCst)).unwrap_or(false) {
            aborted = true;
            kill_child(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(st)) => {
                status = st.code();
                break;
            }
            Ok(None) => {}
            Err(_) => break,
        }
        if Instant::now() >= deadline {
            timed_out = true;
            kill_child(&mut child);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = out_handle.join().unwrap_or_default();
    let err = err_handle.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&err).to_string();
    if aborted {
        return Err(ProbeFailure::Aborted(ProbeAborted(
            "探测阶段任务已暂停".to_string(),
        )));
    }
    if timed_out {
        ticket.note(false, "timeout");
        return Err(ProbeFailure::Error(ProbeError(format!(
            "探测超时（{timeout} 秒），网络地址可能已失效"
        ))));
    }
    if status.unwrap_or(-1) != 0 {
        throttle::GUARD.report(&stderr);
        ticket.note(false, &stderr);
        return Err(ProbeFailure::Error(ProbeError(classify_error(
            &stderr, source,
        ))));
    }
    match parse_info(&out, source) {
        Ok(info) => {
            ticket.note(true, "");
            Ok(info)
        }
        Err(exc) => {
            ticket.note(false, &exc.0);
            Err(ProbeFailure::Error(exc))
        }
    }
}

/// 把 ffprobe 的 JSON 输出解析成 MediaInfo，解析不出视频就报错。
pub fn parse_info(stdout: &[u8], source: &str) -> Result<MediaInfo, ProbeError> {
    let text = String::from_utf8_lossy(stdout);
    let text = if text.trim().is_empty() { "{}" } else { text.as_ref() };
    let data: Value = serde_json::from_str(text).map_err(|_| ProbeError("ffprobe 输出无法解析".to_string()))?;
    let fmt = data.get("format").cloned().unwrap_or(Value::Null);
    let mut info = MediaInfo {
        source: source.to_string(),
        ..MediaInfo::default()
    };
    info.container = fmt
        .get("format_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("")
        .to_string();
    info.duration = to_float(fmt.get("duration"));
    info.size = to_int(fmt.get("size"));
    info.bitrate = to_int(fmt.get("bit_rate"));

    if let Some(streams) = data.get("streams").and_then(|v| v.as_array()) {
        for stream in streams {
            let kind = stream.get("codec_type").and_then(|v| v.as_str()).unwrap_or("");
            let lang = stream
                .get("tags")
                .and_then(|t| t.get("language"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("und")
                .to_string();
            if kind == "video" && is_real_video(stream) {
                if info.video.is_none() {
                    info.video = Some(StreamInfo {
                        codec: stream
                            .get("codec_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        width: to_int(stream.get("width")),
                        height: to_int(stream.get("height")),
                        fps: parse_fps(stream),
                        bitrate: to_int(stream.get("bit_rate")),
                        language: lang,
                        ..StreamInfo::default()
                    });
                }
            } else if kind == "audio" {
                info.audio.push(StreamInfo {
                    codec: stream
                        .get("codec_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    bitrate: to_int(stream.get("bit_rate")),
                    channels: to_int(stream.get("channels")),
                    sampling_rate: to_int(stream.get("sample_rate")),
                    language: lang,
                    ..StreamInfo::default()
                });
            }
        }
    }
    if info.video.is_none() {
        return Err(ProbeError("这个地址里没有视频轨道，可能不是视频文件".to_string()));
    }
    if info.size <= 0 && info.bitrate > 0 && info.duration > 0.0 {
        info.size = (info.bitrate as f64 / 8.0 * info.duration) as i64;
    }
    Ok(info)
}

fn is_real_video(stream: &Value) -> bool {
    let attached = stream
        .get("disposition")
        .and_then(|d| d.get("attached_pic"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if attached != 0 {
        return false;
    }
    to_int(stream.get("width")) > 0 && to_int(stream.get("height")) > 0
}

fn parse_fps(stream: &Value) -> f64 {
    for key in ["avg_frame_rate", "r_frame_rate"] {
        let raw = match stream.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        if raw.contains('/') {
            let mut parts = raw.splitn(2, '/');
            let num = parts.next().unwrap_or("");
            let den = parts.next().unwrap_or("");
            if let (Ok(n), Ok(d)) = (num.parse::<f64>(), den.parse::<f64>()) {
                if d != 0.0 {
                    let v = n / d;
                    return (v * 1000.0).round_ties_even() / 1000.0;
                }
            }
        } else if !raw.is_empty() {
            if let Ok(v) = raw.parse::<f64>() {
                return (v * 1000.0).round_ties_even() / 1000.0;
            }
        }
    }
    0.0
}

fn to_int(value: Option<&Value>) -> i64 {
    let Some(v) = value else { return 0 };
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return i;
            }
            let f = n.as_f64().unwrap_or(0.0);
            if f.is_finite() {
                f as i64
            } else {
                0
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if let Ok(f) = t.parse::<f64>() {
                if f.is_finite() {
                    return f as i64;
                }
            }
            0
        }
        _ => 0,
    }
}

fn to_float(value: Option<&Value>) -> f64 {
    let Some(v) = value else { return 0.0 };
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_ffprobe_json_like_python() {
        let data = json!({
            "format": {"format_name": "mov,mp4,m4a", "duration": "123.456", "size": "1000", "bit_rate": "800"},
            "streams": [
                {"codec_type": "audio", "codec_name": "aac", "channels": 2, "sample_rate": "48000",
                 "bit_rate": "128000", "tags": {"language": "jpn"}},
                {"codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080,
                 "avg_frame_rate": "24000/1001", "bit_rate": "3500000", "tags": {"language": "und"}},
                {"codec_type": "video", "codec_name": "mjpeg", "width": 600, "height": 600,
                 "disposition": {"attached_pic": 1}}
            ]
        });
        let info = parse_info(data.to_string().as_bytes(), "http://x/y").unwrap();
        assert_eq!(info.container, "mov");
        assert_eq!(info.duration, 123.456);
        assert_eq!(info.video.as_ref().unwrap().width, 1920);
        assert_eq!(info.video.as_ref().unwrap().fps, 23.976);
        assert_eq!(info.audio.len(), 1);
        assert_eq!(info.audio[0].language, "jpn");
        assert_eq!(info.video.as_ref().unwrap().language, "und");
    }

    #[test]
    fn no_video_raises_and_size_estimated() {
        let data = json!({"format": {"duration": "10", "bit_rate": "800"},
            "streams": [{"codec_type": "audio", "codec_name": "aac"}]});
        let err = parse_info(data.to_string().as_bytes(), "x").unwrap_err();
        assert_eq!(err.0, "这个地址里没有视频轨道，可能不是视频文件");

        let data = json!({"format": {"duration": "10", "bit_rate": "800"},
            "streams": [{"codec_type": "video", "codec_name": "h264", "width": 100, "height": 100}]});
        let info = parse_info(data.to_string().as_bytes(), "x").unwrap();
        assert_eq!(info.size, 1000);
    }

    #[test]
    fn classify_error_texts() {
        assert_eq!(
            classify_error("Connection refused", "http://1.2.3.4/x"),
            "连接被拒绝：1.2.3.4 上没有服务在监听，检查地址或内网穿透（原始报错：Connection refused）"
        );
        assert_eq!(
            classify_error("Server returned 403 Forbidden", "https://h.example/a"),
            "地址返回 403，可能需要鉴权或链接已过期（原始报错：Server returned 403 Forbidden）"
        );
        assert_eq!(
            classify_error("HTTP error 404 Not Found", "https://h/a"),
            "地址返回 404，文件可能已被删除或移动（原始报错：HTTP error 404 Not Found）"
        );
        assert_eq!(
            classify_error("Server returned 503 Service Unavailable", "https://h/a"),
            "地址返回 503：h 可能正在限流，已自动退避（原始报错：Server returned 503 Service Unavailable）"
        );
        assert!(classify_error("Server returned 403 Forbidden https://h/movie.404.mp4", "https://h/a")
            .contains("地址返回 403"));
    }

    #[test]
    fn strm_resolution_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.strm");
        std::fs::write(&p, "\u{feff}\n  https://example.com/movie.mp4  \nignored\n").unwrap();
        assert_eq!(resolve_source_file(&p).unwrap(), "https://example.com/movie.mp4");
        let bad = dir.path().join("b.strm");
        std::fs::write(&bad, "no link here").unwrap();
        assert_eq!(resolve_source_file(&bad).unwrap_err().0, "strm 文件里没有可用的播放地址");
        let local = dir.path().join("c.mp4");
        assert_eq!(resolve_source_file(&local).unwrap(), local.to_string_lossy());
    }
}
