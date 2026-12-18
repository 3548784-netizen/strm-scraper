//! 直链台账、请求闸门与失败重试策略（对应 Python `scraper/links.py`）。
//!
//! * 直链台账：strm 首次 / 内容变化时解析一次，直链粘住复用；
//! * 请求闸门：FIFO 排队 + 令牌桶 + 全局/同域并发上限 + 最小间隔，
//!   撞到限流信号自动降到单路并冷却，连续成功再逐级回升；
//! * 失败分类：throttle / permanent / transient，指数退避 + 抖动；
//! * host_map 改道：只改真实请求地址，strm、台账与界面地址不变。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use once_cell::sync::Lazy;
use rand::Rng;
use regex::Regex;
use serde_json::{json, Value};

use crate::config::Config;
use crate::logs::{log_debug, log_info, log_warn};
use crate::state::{LinkRecord, StateStore};
use crate::throttle;

pub const NET_SCHEMES: [&str; 4] = ["http://", "https://", "rtsp://", "ftp://"];

/// 判定「链接本身废了」的信号：重试多少次都不会好。
const PERMANENT: &[&str] = &[
    "not found",
    "unauthorized",
    "地址要求鉴权",
    "没有可用的播放地址",
    "编码无法识别",
    "没有视频轨道",
    "不是有效视频",
    "下载不完整",
    "不支持的协议",
    "域名解析失败",
    "找不到 ffprobe",
    "未安装或不可执行",
    "无法解析",
    "读取 strm 失败",
];

static STATUS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:返回|returned|error|status(?:\s*code)?)[\s:：]*\b(401|404)\b")
        .expect("status regex")
});

#[derive(Debug, Clone)]
pub struct LinkDeferred(pub String);

impl std::fmt::Display for LinkDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 等待槽位期间收到暂停 / 取消 / 客户端断开。
#[derive(Debug, Clone)]
pub struct LinkAborted(pub String);

impl std::fmt::Display for LinkAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone)]
pub struct LinkError(pub String);

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for LinkError {}

// ----------------------------------------------------------------------
// 参数快照
// ----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Settings {
    pub enabled: bool,
    pub max_inflight: i64,
    pub per_host_inflight: i64,
    pub rate_per_minute: f64,
    pub burst: i64,
    pub min_gap_ms: i64,
    pub queue_max: i64,
    pub acquire_timeout: f64,
    pub bypass_hosts: Vec<String>,
    pub host_map: BTreeMap<String, String>,
    pub cooldown_seconds: f64,
    pub degrade_gap_ms: i64,
    pub recover_every: i64,
    pub link_ttl_minutes: i64,
    pub sticky: bool,
    pub refresh_url: String,
    pub refresh_token: String,
    pub refresh_on_error: bool,
    pub verify_budget_per_minute: i64,
    pub batch_size: i64,
    pub batch_interval_ms: i64,
    pub retry_base_seconds: f64,
    pub retry_max_seconds: f64,
    pub retry_jitter: f64,
    pub retry_max_attempts: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_inflight: 2,
            per_host_inflight: 2,
            rate_per_minute: 60.0,
            burst: 2,
            min_gap_ms: 300,
            queue_max: 2000,
            acquire_timeout: 180.0,
            bypass_hosts: vec![
                "127.0.0.1".to_string(),
                "localhost".to_string(),
                "::1".to_string(),
            ],
            host_map: BTreeMap::new(),
            cooldown_seconds: 60.0,
            degrade_gap_ms: 800,
            recover_every: 8,
            link_ttl_minutes: 360,
            sticky: true,
            refresh_url: String::new(),
            refresh_token: String::new(),
            refresh_on_error: true,
            verify_budget_per_minute: 6,
            batch_size: 20,
            batch_interval_ms: 0,
            retry_base_seconds: 30.0,
            retry_max_seconds: 1800.0,
            retry_jitter: 0.30,
            retry_max_attempts: 5,
        }
    }
}

impl Settings {
    pub fn from_config(cfg: &Config) -> Self {
        let raw = &cfg.links;
        let bypass: Vec<String> = raw
            .bypass_hosts
            .iter()
            .map(|h| h.trim().to_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        let mut raw_map = BTreeMap::new();
        for (k, v) in &raw.host_map {
            let src = k.trim().to_lowercase();
            let dst = v.trim().to_string();
            if !src.is_empty() && !dst.is_empty() && !src.contains("://") {
                raw_map.insert(src, dst);
            }
        }
        let mut s = Self {
            enabled: raw.enabled,
            max_inflight: raw.max_inflight,
            per_host_inflight: raw.per_host_inflight,
            rate_per_minute: raw.rate_per_minute,
            burst: raw.burst,
            min_gap_ms: raw.min_gap_ms,
            queue_max: raw.queue_max,
            acquire_timeout: raw.acquire_timeout,
            bypass_hosts: bypass,
            host_map: raw_map,
            cooldown_seconds: raw.cooldown_seconds,
            degrade_gap_ms: raw.degrade_gap_ms,
            recover_every: raw.recover_every,
            link_ttl_minutes: raw.link_ttl_minutes,
            sticky: raw.sticky,
            refresh_url: raw.refresh_url.clone(),
            refresh_token: raw.refresh_token.clone(),
            refresh_on_error: raw.refresh_on_error,
            verify_budget_per_minute: raw.verify_budget_per_minute,
            batch_size: raw.batch_size,
            batch_interval_ms: raw.batch_interval_ms,
            retry_base_seconds: raw.retry_base_seconds,
            retry_max_seconds: raw.retry_max_seconds,
            retry_jitter: raw.retry_jitter,
            retry_max_attempts: raw.retry_max_attempts,
        };
        s.clamp();
        s
    }

    /// 把明显不合法的值收回来，配置写错也不能把闸门变成无限制。
    pub fn clamp(&mut self) {
        self.max_inflight = self.max_inflight.clamp(1, 64);
        self.per_host_inflight = self.per_host_inflight.clamp(1, 64);
        self.per_host_inflight = self.per_host_inflight.min(self.max_inflight);
        self.rate_per_minute = self.rate_per_minute.clamp(0.1, 100000.0);
        self.burst = self.burst.clamp(1, 64);
        self.min_gap_ms = self.min_gap_ms.clamp(0, 60000);
        self.queue_max = self.queue_max.max(0);
        self.acquire_timeout = self.acquire_timeout.max(1.0);
        self.cooldown_seconds = self.cooldown_seconds.max(0.0);
        self.degrade_gap_ms = self.degrade_gap_ms.clamp(0, 60000);
        self.recover_every = self.recover_every.max(1);
        self.link_ttl_minutes = self.link_ttl_minutes.max(1);
        self.verify_budget_per_minute = self.verify_budget_per_minute.max(0);
        self.batch_size = self.batch_size.clamp(1, 10000);
        self.batch_interval_ms = self.batch_interval_ms.clamp(0, 60000);
        self.retry_base_seconds = self.retry_base_seconds.max(1.0);
        self.retry_max_seconds = self.retry_max_seconds.max(self.retry_base_seconds);
        self.retry_jitter = self.retry_jitter.clamp(0.0, 0.9);
        self.retry_max_attempts = self.retry_max_attempts.clamp(0, 100);
    }

    /// 给网页 `/api/links` 看的参数（不含刷新钩子的令牌）。
    pub fn public(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "max_inflight": self.max_inflight,
            "per_host_inflight": self.per_host_inflight,
            "rate_per_minute": self.rate_per_minute,
            "burst": self.burst,
            "min_gap_ms": self.min_gap_ms,
            "queue_max": self.queue_max,
            "acquire_timeout": self.acquire_timeout,
            "cooldown_seconds": self.cooldown_seconds,
            "degrade_gap_ms": self.degrade_gap_ms,
            "recover_every": self.recover_every,
            "link_ttl_minutes": self.link_ttl_minutes,
            "sticky": self.sticky,
            "refresh_url": self.refresh_url,
            "refresh_on_error": self.refresh_on_error,
            "verify_budget_per_minute": self.verify_budget_per_minute,
            "batch_size": self.batch_size,
            "batch_interval_ms": self.batch_interval_ms,
            "retry_base_seconds": self.retry_base_seconds,
            "retry_max_seconds": self.retry_max_seconds,
            "retry_jitter": self.retry_jitter,
            "retry_max_attempts": self.retry_max_attempts,
            "bypass_hosts": self.bypass_hosts,
            "host_map": self.host_map,
        })
    }
}

// ----------------------------------------------------------------------
// 地址识别与改道
// ----------------------------------------------------------------------

pub fn is_network(source: &str) -> bool {
    let low = source.to_lowercase();
    NET_SCHEMES.iter().any(|s| low.starts_with(s))
}

/// 取 host:port；本地文件返回 `local`。
pub fn host_of(source: &str) -> String {
    if !is_network(source) {
        return "local".to_string();
    }
    let Some(rest) = source.split_once("://").map(|(_, r)| r) else {
        return "remote".to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() {
        "remote".to_string()
    } else {
        authority.to_lowercase()
    }
}

/// 从 `host[:port]` 取主机名，兼容 `[::1]:8080`。
pub fn bare_host(host: &str) -> String {
    let after_user = host.rsplit('@').next().unwrap_or(host);
    if let Some(rest) = after_user.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return rest[..end].to_lowercase();
        }
    }
    match after_user.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            h.to_lowercase()
        }
        _ => after_user.to_lowercase(),
    }
}

fn bypassed(host: &str, s: &Settings) -> bool {
    let bare = bare_host(host);
    s.bypass_hosts.iter().any(|h| h == &bare || h == host)
}

/// 把 URL 拆成（scheme, authority, path, query, fragment）。query/fragment 不含分隔符。
fn split_url(url: &str) -> Option<(&str, &str, &str, Option<&str>, Option<&str>)> {
    let (scheme, rest) = url.split_once("://")?;
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let mut tail = &rest[auth_end..];
    let mut fragment = None;
    if let Some(i) = tail.find('#') {
        fragment = Some(&tail[i + 1..]);
        tail = &tail[..i];
    }
    let mut query = None;
    if let Some(i) = tail.find('?') {
        query = Some(&tail[i + 1..]);
        tail = &tail[..i];
    }
    Some((scheme, authority, tail, query, fragment))
}

fn authority_has_port(authority: &str) -> Option<bool> {
    let after_user = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = after_user.strip_prefix('[') {
        let end = rest.find(']')?;
        let tail = &rest[end + 1..];
        if tail.is_empty() {
            return Some(false);
        }
        return Some(tail.starts_with(':') && tail.len() > 1);
    }
    let parts: Vec<&str> = after_user.split(':').collect();
    match parts.len() {
        1 => Some(false),
        2 => {
            let port = parts[1];
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                None
            } else {
                Some(true)
            }
        }
        _ => None,
    }
}

fn authority_port(authority: &str) -> Option<&str> {
    let after_user = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = after_user.strip_prefix('[') {
        let end = rest.find(']')?;
        let tail = &rest[end + 1..];
        return tail.strip_prefix(':').filter(|p| !p.is_empty());
    }
    let (_, port) = after_user.rsplit_once(':')?;
    if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
        Some(port)
    } else {
        None
    }
}

/// 按 `links.host_map` 把公网地址换成本机可达的地址。
pub fn map_host(url: &str, settings: Option<&Settings>) -> String {
    let fallback;
    let s = match settings {
        Some(s) => s,
        None => {
            fallback = SETTINGS.read().map(|g| g.clone()).unwrap_or_default();
            &fallback
        }
    };
    if s.host_map.is_empty() || !is_network(url) {
        return url.to_string();
    }
    let Some((scheme, authority, path, query, fragment)) = split_url(url) else {
        return url.to_string();
    };
    let netloc = authority.to_lowercase();
    if netloc.is_empty() {
        return url.to_string();
    }
    let hostport = netloc.rsplit('@').next().unwrap_or(&netloc).to_string();
    let target = s
        .host_map
        .get(&hostport)
        .or_else(|| s.host_map.get(&bare_host(&hostport)))
        .cloned();
    let Some(target) = target else {
        return url.to_string();
    };
    let (dest_scheme, dest, prefix): (String, String, String) = if target.contains("://") {
        let Some((sch, auth, p, _, _)) = split_url(&target) else {
            return url.to_string();
        };
        (sch.to_string(), auth.to_string(), p.trim_end_matches('/').to_string())
    } else {
        ("http".to_string(), target.trim().to_string(), String::new())
    };
    let dest = dest.trim_end_matches('/').to_string();
    if dest.is_empty() {
        return url.to_string();
    }
    let has_port = match authority_has_port(&dest) {
        Some(v) => v,
        None => return url.to_string(),
    };
    let mut dest = dest;
    if !has_port {
        if let Some(port) = authority_port(authority) {
            dest = format!("{dest}:{port}");
        }
    }
    let new_path = if prefix.is_empty() {
        path.to_string()
    } else {
        format!("{prefix}{path}")
    };
    let mut out = format!("{dest_scheme}://{dest}{new_path}");
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    let _ = scheme; // scheme 只用于原始结构，目标写法决定最终协议
    out
}

// ----------------------------------------------------------------------
// 全局请求闸门
// ----------------------------------------------------------------------

struct GateState {
    s: Settings,
    queue: VecDeque<u64>,
    next_id: u64,
    inflight: i64,
    per_host: HashMap<String, i64>,
    tokens: f64,
    refill_at: Instant,
    next_allowed: Instant,
    degrade_until: Option<Instant>,
    adaptive: i64,
    ok_run: i64,
    peak: i64,
    granted: i64,
    deferred: i64,
    throttle_hits: i64,
    stop: bool,
}

pub struct RequestGate {
    state: Mutex<GateState>,
    cond: Condvar,
}

struct Lease {
    ok: Option<bool>,
    error: String,
}

/// 一次真实请求的凭证；退出作用域时自动归还槽位。
pub struct LeaseGuard {
    gate: &'static RequestGate,
    host: Option<String>,
    ticket: Option<Lease>,
}

impl LeaseGuard {
    pub fn note(&mut self, ok: bool, error: &str) {
        if let Some(t) = self.ticket.as_mut() {
            t.ok = Some(ok);
            t.error = error.to_string();
        }
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            self.gate.release(&host, self.ticket.take());
        }
    }
}

impl RequestGate {
    pub fn new(s: Settings) -> Self {
        let tokens = s.burst as f64;
        Self {
            state: Mutex::new(GateState {
                s,
                queue: VecDeque::new(),
                next_id: 1,
                inflight: 0,
                per_host: HashMap::new(),
                tokens,
                refill_at: Instant::now(),
                next_allowed: Instant::now(),
                degrade_until: None,
                adaptive: 0,
                ok_run: 0,
                peak: 0,
                granted: 0,
                deferred: 0,
                throttle_hits: 0,
                stop: false,
            }),
            cond: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn reconfigure(&self, settings: Settings) {
        let mut g = self.lock();
        g.tokens = g.tokens.min(settings.burst as f64);
        if g.adaptive != 0 {
            g.adaptive = g.adaptive.min(settings.max_inflight);
        }
        g.s = settings;
        self.cond.notify_all();
    }

    fn refill(g: &mut GateState, now: Instant) {
        let rate = g.s.rate_per_minute / 60.0;
        let elapsed = now.saturating_duration_since(g.refill_at).as_secs_f64();
        g.refill_at = now;
        g.tokens = (g.tokens + elapsed * rate).min(g.s.burst as f64);
    }

    fn gap(g: &GateState, now: Instant) -> f64 {
        let mut gap = g.s.min_gap_ms as f64 / 1000.0;
        if let Some(until) = g.degrade_until {
            if now < until {
                gap = gap.max(g.s.degrade_gap_ms as f64 / 1000.0);
            }
        }
        gap
    }

    fn limit(g: &GateState) -> i64 {
        if g.adaptive != 0 {
            g.adaptive.max(1).min(g.s.max_inflight)
        } else {
            g.s.max_inflight
        }
    }

    fn can_start(g: &mut GateState, host: &str, now: Instant) -> bool {
        let remain = throttle::GUARD.status()["remaining"].as_f64().unwrap_or(0.0);
        if remain > 0.0 {
            return false;
        }
        if now < g.next_allowed {
            return false;
        }
        if g.inflight >= Self::limit(g) {
            return false;
        }
        let per_host = g.s.per_host_inflight.min(Self::limit(g));
        if *g.per_host.get(host).unwrap_or(&0) >= per_host {
            return false;
        }
        g.tokens >= 1.0
    }

    fn consume(g: &mut GateState, host: &str, now: Instant) {
        g.tokens -= 1.0;
        let gap = Self::gap(g, now);
        g.next_allowed = now + Duration::from_secs_f64(gap);
        g.inflight += 1;
        *g.per_host.entry(host.to_string()).or_insert(0) += 1;
        g.peak = g.peak.max(g.inflight);
        g.granted += 1;
    }

    /// 领一张票；拿不到就阻塞排队，异常时请求根本没发出去。
    pub fn acquire(
        &self,
        host: &str,
        abort: Option<&AtomicBool>,
    ) -> Result<(), LinkQueueError> {
        let mut g = self.lock();
        if !g.s.enabled {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs_f64(g.s.acquire_timeout);
        if g.s.queue_max > 0 && g.queue.len() as i64 >= g.s.queue_max {
            g.deferred += 1;
            return Err(LinkQueueError::Deferred(LinkDeferred(
                "请求队列已满，任务稍后自动重排".to_string(),
            )));
        }
        let id = g.next_id;
        g.next_id += 1;
        g.queue.push_back(id);
        loop {
            let now = Instant::now();
            let aborted = abort.map(|f| f.load(Ordering::SeqCst)).unwrap_or(false);
            if g.stop || aborted {
                g.queue.retain(|x| *x != id);
                g.deferred += 1;
                self.cond.notify_all();
                return Err(LinkQueueError::Aborted(LinkAborted(
                    "等待网盘连接时任务已暂停".to_string(),
                )));
            }
            if now >= deadline {
                g.queue.retain(|x| *x != id);
                g.deferred += 1;
                let timeout = g.s.acquire_timeout;
                self.cond.notify_all();
                return Err(LinkQueueError::Deferred(LinkDeferred(format!(
                    "排队 {timeout:.0} 秒仍未拿到网盘连接槽位"
                ))));
            }
            Self::refill(&mut g, now);
            let head = g.queue.front().copied() == Some(id);
            if head && Self::can_start(&mut g, host, now) {
                Self::consume(&mut g, host, now);
                g.queue.pop_front();
                self.cond.notify_all();
                return Ok(());
            }
            let wait = Duration::from_millis(100).min(deadline.saturating_duration_since(now));
            let (guard, _) = self
                .cond
                .wait_timeout(g, if wait > Duration::from_millis(10) { wait } else { Duration::from_millis(10) })
                .unwrap_or_else(|e| e.into_inner());
            g = guard;
        }
    }

    fn release(&self, host: &str, lease: Option<Lease>) {
        let mut g = self.lock();
        g.inflight = (g.inflight - 1).max(0);
        let count = g.per_host.entry(host.to_string()).or_insert(0);
        *count = (*count - 1).max(0);
        let now = Instant::now();
        if let Some(lease) = lease {
            if let Some(ok) = lease.ok {
                Self::observe(&mut g, ok, &lease.error, now);
            }
        }
        self.cond.notify_all();
    }

    fn observe(g: &mut GateState, ok: bool, error: &str, now: Instant) {
        if !ok {
            let hit = throttle::detect(error);
            if !hit.is_empty() {
                g.throttle_hits += 1;
                g.ok_run = 0;
                let was = g.adaptive;
                g.adaptive = 1;
                g.degrade_until = Some(now + Duration::from_secs_f64(g.s.cooldown_seconds));
                let gap = Self::gap(g, now);
                let target = now + Duration::from_secs_f64(gap);
                if target > g.next_allowed {
                    g.next_allowed = target;
                }
                if was != 1 {
                    log_warn(
                        "links",
                        &format!(
                            "网盘返回限流信号（{}），全局并发降到 1 路，冷却 {:.0} 秒",
                            hit, g.s.cooldown_seconds
                        ),
                    );
                }
            }
            return;
        }
        g.ok_run += 1;
        if g.adaptive != 0 && now >= g.degrade_until.unwrap_or(now) {
            if g.ok_run >= g.s.recover_every {
                g.ok_run = 0;
                g.adaptive = (g.adaptive + 1).min(g.s.max_inflight);
                if g.adaptive >= g.s.max_inflight {
                    g.adaptive = 0;
                    log_info(
                        "links",
                        &format!("网盘连接恢复正常，并发回到 {} 路", g.s.max_inflight),
                    );
                } else {
                    log_info(
                        "links",
                        &format!("网盘连接稳定，并发回升到 {} 路", g.adaptive),
                    );
                }
            }
        }
    }

    pub fn reset(&self) {
        let mut g = self.lock();
        g.degrade_until = None;
        g.adaptive = 0;
        g.ok_run = 0;
        self.cond.notify_all();
    }

    pub fn stop(&self) {
        let mut g = self.lock();
        g.stop = true;
        self.cond.notify_all();
    }

    pub fn status(&self) -> Value {
        let g = self.lock();
        let now = Instant::now();
        let degraded = g
            .degrade_until
            .map(|u| now < u && g.adaptive != 0)
            .unwrap_or(false);
        let cooldown = g
            .degrade_until
            .map(|u| u.saturating_duration_since(now).as_secs_f64())
            .unwrap_or(0.0);
        json!({
            "enabled": g.s.enabled,
            "inflight": g.inflight,
            "waiting": g.queue.len(),
            "peak": g.peak,
            "max_inflight": g.s.max_inflight,
            "active_limit": Self::limit(&g),
            "adaptive": g.adaptive,
            "per_host_inflight": g.s.per_host_inflight,
            "per_host": g.per_host,
            "rate_per_minute": g.s.rate_per_minute,
            "tokens": (g.tokens * 100.0).round_ties_even() / 100.0,
            "degraded": degraded,
            "cooldown_remaining": (cooldown * 10.0).round_ties_even() / 10.0,
            "guard": throttle::GUARD.status(),
            "granted": g.granted,
            "deferred": g.deferred,
            "throttle_hits": g.throttle_hits,
        })
    }

    /// 一次网盘请求的上下文；白名单 / 本地文件直接放行不占额度。
    pub fn lease(
        &'static self,
        source: &str,
        abort: Option<&AtomicBool>,
    ) -> Result<LeaseGuard, LinkQueueError> {
        let host = host_of(source);
        let (enabled, bypass) = {
            let g = self.lock();
            (g.s.enabled, bypassed(&host, &g.s))
        };
        if !enabled || !is_network(source) || bypass {
            return Ok(LeaseGuard {
                gate: self,
                host: None,
                ticket: None,
            });
        }
        self.acquire(&host, abort)?;
        Ok(LeaseGuard {
            gate: self,
            host: Some(host.clone()),
            ticket: Some(Lease {
                ok: None,
                error: String::new(),
            }),
        })
    }
}

#[derive(Debug)]
pub enum LinkQueueError {
    Deferred(LinkDeferred),
    Aborted(LinkAborted),
}

impl std::fmt::Display for LinkQueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Deferred(e) => write!(f, "{}", e.0),
            Self::Aborted(e) => write!(f, "{}", e.0),
        }
    }
}

// ----------------------------------------------------------------------
// 直链台账
// ----------------------------------------------------------------------

fn round3(v: f64) -> f64 {
    (v * 1000.0).round_ties_even() / 1000.0
}

/// Python 浮点转字符串：整数值带 `.0`，和台账旧签名保持一致。
fn py_float(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

pub fn signature_of(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(st) => {
            let mtime = st
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            format!("{}:{}", st.len(), py_float(round3(mtime)))
        }
        Err(_) => "0:0".to_string(),
    }
}

/// 读 strm 文件取第一行 http/https/rtsp/ftp 地址。错误文本与 Python 版一致。
pub fn read_strm_file(path: &Path) -> Result<String, String> {
    if path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase() != "strm")
        .unwrap_or(true)
    {
        return Ok(path.to_string_lossy().to_string());
    }
    let bytes = std::fs::read(path).map_err(|exc| format!("读取 strm 失败：{exc}"))?;
    let (text, ok) = decode_strm(&bytes);
    if !ok {
        return Err("strm 文件编码无法识别".to_string());
    }
    for line in text.lines() {
        let line = line.trim();
        let low = line.to_lowercase();
        if low.starts_with("http://")
            || low.starts_with("https://")
            || low.starts_with("rtsp://")
            || low.starts_with("ftp://")
        {
            return Ok(line.to_string());
        }
    }
    Err("strm 文件里没有可用的播放地址".to_string())
}

fn decode_strm(bytes: &[u8]) -> (String, bool) {
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if let Ok(s) = std::str::from_utf8(stripped) {
        return (s.to_string(), true);
    }
    // GBK：用 encoding_rs 严格解码
    let (decoded, _, had_errors) = encoding_rs::GBK.decode(bytes);
    if !had_errors {
        return (decoded.into_owned(), true);
    }
    // latin-1 永远能解出来，和 Python 最后兜底一致
    let s: String = bytes.iter().map(|b| *b as char).collect();
    (s, true)
}

pub struct RefreshResult {
    pub value: Value,
}

pub struct LinkRegistry {
    store: Arc<StateStore>,
    s: Mutex<Settings>,
    budget: Mutex<(f64, Instant, i64, i64)>, // tokens, at, refreshes, denied
}

impl LinkRegistry {
    pub fn new(store: Arc<StateStore>, settings: Settings) -> Self {
        let tokens = settings.verify_budget_per_minute as f64;
        Self {
            store,
            s: Mutex::new(settings),
            budget: Mutex::new((tokens, Instant::now(), 0, 0)),
        }
    }

    pub fn reconfigure(&self, settings: Settings) {
        if let Ok(mut g) = self.s.lock() {
            *g = settings;
        }
    }

    fn settings(&self) -> Settings {
        self.s.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn resolve(&self, path: &Path) -> Result<String, String> {
        let key = path.to_string_lossy().to_string();
        if path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase() != "strm")
            .unwrap_or(true)
        {
            return Ok(key);
        }
        let s = self.settings();
        let signature = signature_of(path);
        let row = self.store.link_get(&key).ok().flatten();
        if let Some(row) = &row {
            if !row.url.is_empty() && row.signature == signature {
                if s.sticky && (row.state == "fresh" || row.state == "stale") {
                    return Ok(row.url.clone());
                }
                if s.sticky && row.state == "invalid" {
                    let fresh = self.maybe_refresh(&key, row, &signature, &s);
                    if !fresh.is_empty() {
                        return Ok(fresh);
                    }
                    return Ok(row.url.clone());
                }
            }
        }
        let url = read_strm_file(path)?;
        let same_file = match &row {
            Some(r) => r.signature == signature,
            None => false,
        };
        if same_file && row.as_ref().map(|r| r.url == url).unwrap_or(false) {
            return Ok(url);
        }
        let ttl = s.link_ttl_minutes as f64 * 60.0;
        if same_file {
            let _ = self
                .store
                .link_touch(&key, &url, &host_of(&url), &signature, ttl);
        } else {
            let _ = self
                .store
                .link_upsert(&key, &url, &host_of(&url), &signature, ttl);
        }
        Ok(url)
    }

    /// 一次真实请求的结果回写台账。
    pub fn note(&self, path: &Path, ok: bool, error: &str) {
        if path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase() != "strm")
            .unwrap_or(true)
        {
            return;
        }
        let key = path.to_string_lossy().to_string();
        let s = self.settings();
        let state = if ok {
            "fresh"
        } else if !throttle::detect(error).is_empty() {
            "stale"
        } else if is_permanent(error) {
            "invalid"
        } else {
            "stale"
        };
        if let Err(exc) = self.store.link_mark(
            &key,
            state,
            error,
            s.link_ttl_minutes as f64 * 60.0,
            ok,
        ) {
            log_debug("links", &format!("直链台账回写失败：{key}（{exc}）"));
        }
    }

    fn take_budget(&self, auto: bool) -> bool {
        let s = self.settings();
        if auto && !s.refresh_on_error {
            return false;
        }
        if s.verify_budget_per_minute <= 0 {
            return false;
        }
        let mut g = self.budget.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let rate = s.verify_budget_per_minute as f64 / 60.0;
        let elapsed = now.saturating_duration_since(g.1).as_secs_f64();
        g.0 = (g.0 + elapsed * rate).min(s.verify_budget_per_minute as f64);
        g.1 = now;
        if g.0 < 1.0 {
            g.3 += 1;
            return false;
        }
        g.0 -= 1.0;
        g.2 += 1;
        true
    }

    fn hook(&self, key: &str, row: &LinkRecord, s: &Settings) -> String {
        let url = s
            .refresh_url
            .replace("{path}", &quote_text(key, true))
            .replace("{url}", &quote_text(&row.url, false));
        let client = match reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
        {
            Ok(c) => c,
            Err(_) => return String::new(),
        };
        let mut req = client
            .get(&url)
            .header("Accept", "application/json, text/plain");
        if !s.refresh_token.is_empty() {
            req = req.header("Authorization", format!("Bearer {}", s.refresh_token));
        }
        let body = match req.send().and_then(|r| r.text()) {
            Ok(t) => t.chars().take(65536).collect::<String>(),
            Err(exc) => {
                log_info("links", &format!("直链刷新失败（保留原连接）：{key}（{exc}）"));
                return String::new();
            }
        };
        let fresh = parse_refresh(body.trim());
        if fresh.is_empty() {
            log_info(
                "links",
                &format!("直链刷新失败（保留原连接）：{key}（刷新钩子没有返回可用的 URL）"),
            );
            return String::new();
        }
        fresh
    }

    fn maybe_refresh(
        &self,
        key: &str,
        row: &LinkRecord,
        signature: &str,
        s: &Settings,
    ) -> String {
        if s.refresh_url.is_empty() || !self.take_budget(true) {
            return String::new();
        }
        let fresh = self.hook(key, row, s);
        if fresh.is_empty() {
            return String::new();
        }
        let _ = self.store.link_upsert(
            key,
            &fresh,
            &host_of(&fresh),
            signature,
            s.link_ttl_minutes as f64 * 60.0,
        );
        log_info("links", &format!("直链已刷新：{key}"));
        fresh
    }

    /// 网页上手动刷新一条直链，返回结构化结果。
    pub fn refresh(&self, key: &str) -> Value {
        let s = self.settings();
        let row = match self.store.link_get(key) {
            Ok(Some(r)) => r,
            _ => {
                return json!({"ok": false, "reason": "missing",
                              "message": "台账里没有这条 strm"})
            }
        };
        let path = Path::new(key);
        if path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase() != "strm")
            .unwrap_or(true)
        {
            return json!({"ok": false, "reason": "unsupported",
                          "message": "只有 .strm 文件需要维护直链"});
        }
        let signature = signature_of(path);
        if s.refresh_url.is_empty() {
            let fresh = match read_strm_file(path) {
                Ok(u) => u,
                Err(exc) => {
                    return json!({"ok": false, "reason": "unreadable",
                                  "message": if exc.is_empty() { "读取 strm 失败".to_string() } else { exc }});
                }
            };
            if !fresh.is_empty() && fresh != row.url {
                let _ = self.store.link_upsert(
                    key,
                    &fresh,
                    &host_of(&fresh),
                    &signature,
                    s.link_ttl_minutes as f64 * 60.0,
                );
                log_info("links", &format!("直链已按 strm 更新：{key}"));
                return json!({"ok": true, "changed": true, "url": fresh,
                              "message": "strm 内容已变化，台账已按文件更新"});
            }
            let state = if row.state.is_empty() { "fresh" } else { row.state.as_str() };
            return json!({"ok": true, "changed": false, "url": row.url, "state": state,
                          "message": "strm 内容与台账一致，未改动（没有刷新钩子，无法验证链接是否仍然可用）"});
        }
        if !self.take_budget(false) {
            return json!({"ok": false, "reason": "budget",
                          "message": format!("刷新过于频繁（每分钟最多 {} 次），请稍后再试",
                                             s.verify_budget_per_minute)});
        }
        let fresh = self.hook(key, &row, &s);
        if fresh.is_empty() {
            return json!({"ok": false, "reason": "hook",
                          "message": "刷新钩子没有返回可用的地址，台账保持不变"});
        }
        let _ = self.store.link_upsert(
            key,
            &fresh,
            &host_of(&fresh),
            &signature,
            s.link_ttl_minutes as f64 * 60.0,
        );
        log_info("links", &format!("直链已刷新：{key}"));
        json!({"ok": true, "changed": fresh != row.url, "url": fresh,
               "message": "已通过刷新钩子更新直链"})
    }

    pub fn stats(&self) -> Value {
        let s = self.settings();
        let base = self.store.link_stats().unwrap_or_default();
        let budget = self.budget.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = serde_json::to_value(base).unwrap_or_else(|_| json!({}));
        if let Some(obj) = out.as_object_mut() {
            obj.insert("sticky".into(), json!(s.sticky));
            obj.insert("refresh_hook".into(), json!(!s.refresh_url.is_empty()));
            obj.insert("refresh_budget".into(), json!(s.verify_budget_per_minute));
            obj.insert("refreshes".into(), json!(budget.2));
            obj.insert("budget_denied".into(), json!(budget.3));
        }
        out
    }
}

/// `urllib.parse.quote`：safe_slash=true 对应默认 safe='/'，false 对应 safe=''。
fn quote_text(text: &str, safe_slash: bool) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        let ch = *byte as char;
        let safe = ch.is_ascii_alphanumeric()
            || matches!(ch, '_' | '.' | '-' | '~')
            || (safe_slash && ch == '/');
        if safe {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn parse_refresh(body: &str) -> String {
    if body.is_empty() {
        return String::new();
    }
    let candidate = if body.starts_with('{') {
        match serde_json::from_str::<Value>(body) {
            Ok(v) => {
                let url = v.get("url").and_then(|x| x.as_str()).unwrap_or("");
                let play = v.get("play_url").and_then(|x| x.as_str()).unwrap_or("");
                let pick = if !url.is_empty() { url } else { play };
                pick.trim().to_string()
            }
            Err(_) => return String::new(),
        }
    } else {
        body.lines().next().unwrap_or("").trim().to_string()
    };
    if is_network(&candidate) {
        candidate
    } else {
        String::new()
    }
}

// ----------------------------------------------------------------------
// 失败分类与退避
// ----------------------------------------------------------------------

pub fn is_permanent(text: &str) -> bool {
    let low = throttle::strip_urls(text).to_lowercase();
    if PERMANENT.iter().any(|token| low.contains(token)) {
        return true;
    }
    STATUS_RE.is_match(&low)
}

/// `throttle` / `permanent` / `transient`
pub fn classify(reason: &str) -> &'static str {
    if reason.is_empty() {
        return "transient";
    }
    if !throttle::detect(reason).is_empty() {
        return "throttle";
    }
    if is_permanent(reason) {
        return "permanent";
    }
    "transient"
}

/// 指数退避 + 抖动，返回秒；0 表示不再自动重试。
pub fn retry_delay(attempt: i64, kind: &str, settings: Option<&Settings>) -> f64 {
    let fallback;
    let s = match settings {
        Some(s) => s,
        None => {
            fallback = SETTINGS.read().map(|g| g.clone()).unwrap_or_default();
            &fallback
        }
    };
    if kind == "permanent" {
        return 0.0;
    }
    let base = s.retry_base_seconds * if kind == "throttle" { 3.0 } else { 1.0 };
    let exp = (attempt.max(1) - 1) as i32;
    let delay = s.retry_max_seconds.min(base * 2f64.powi(exp));
    let jitter = 1.0 + rand::thread_rng().gen_range(-s.retry_jitter..s.retry_jitter);
    let mut value = delay * jitter;
    if value > s.retry_max_seconds {
        value = s.retry_max_seconds * (1.0 - rand::thread_rng().gen::<f64>() * s.retry_jitter);
    }
    let rounded = (value.max(1.0) * 100.0).round_ties_even() / 100.0;
    rounded
}

pub fn retry_max_attempts() -> i64 {
    SETTINGS.read().map(|s| s.retry_max_attempts).unwrap_or(5)
}

// ----------------------------------------------------------------------
// 全局单例与装配
// ----------------------------------------------------------------------

pub static SETTINGS: Lazy<RwLock<Settings>> = Lazy::new(|| RwLock::new(Settings::default()));
pub static GATE: Lazy<RequestGate> = Lazy::new(|| RequestGate::new(Settings::default()));
static REGISTRY: Lazy<Mutex<Option<Arc<LinkRegistry>>>> = Lazy::new(|| Mutex::new(None));

/// 启动时（以及网页保存设置后）调用，热更新参数并挂上台账。
pub fn configure(cfg: &Config, store: Option<Arc<StateStore>>) {
    let s = Settings::from_config(cfg);
    if let Ok(mut g) = SETTINGS.write() {
        *g = s.clone();
    }
    GATE.reconfigure(s.clone());
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    match store {
        Some(store) => {
            let reuse = reg
                .as_ref()
                .map(|r| Arc::ptr_eq(&r.store, &store))
                .unwrap_or(false);
            if reuse {
                if let Some(r) = reg.as_ref() {
                    r.reconfigure(s);
                }
            } else {
                *reg = Some(Arc::new(LinkRegistry::new(store, s)));
            }
        }
        None => {
            if let Some(r) = reg.as_ref() {
                r.reconfigure(s);
            }
        }
    }
}

pub fn configured() -> bool {
    REGISTRY
        .lock()
        .map(|g| g.is_some())
        .unwrap_or(false)
}

/// 一次网盘请求的上下文。
pub fn lease(
    source: &str,
    abort: Option<&AtomicBool>,
) -> Result<LeaseGuard, LinkQueueError> {
    GATE.lease(source, abort)
}

/// strm → 播放地址（已按 `host_map` 改道）。
pub fn resolve_source(path: &Path) -> Result<String, LinkError> {
    let reg = REGISTRY.lock().ok().and_then(|g| g.clone());
    let url = match reg {
        Some(reg) => reg.resolve(path).map_err(LinkError)?,
        None => read_strm_file(path).map_err(LinkError)?,
    };
    Ok(map_host(&url, None))
}

pub fn note_result(path: &Path, ok: bool, error: &str) {
    let reg = REGISTRY.lock().ok().and_then(|g| g.clone());
    if let Some(reg) = reg {
        reg.note(path, ok, error);
    }
}

/// 手动刷新一条直链（网页接口用），台账没装配时给明确结果。
pub fn refresh(path: &Path) -> Value {
    let reg = REGISTRY.lock().ok().and_then(|g| g.clone());
    match reg {
        Some(reg) => reg.refresh(&path.to_string_lossy()),
        None => json!({"ok": false, "reason": "disabled",
                       "message": "直链台账未启用"}),
    }
}

pub fn status() -> Value {
    let registry = REGISTRY
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|r| r.stats())
        .unwrap_or_else(|| json!({"total": 0}));
    let config = SETTINGS
        .read()
        .map(|s| s.public())
        .unwrap_or_else(|_| json!({}));
    json!({
        "gate": GATE.status(),
        "registry": registry,
        "config": config,
    })
}

// 给测试与内部使用的辅助
pub fn registry_settings() -> Settings {
    SETTINGS.read().map(|s| s.clone()).unwrap_or_default()
}

pub fn reset_gate() {
    GATE.reset();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_network_detection() {
        assert!(is_network("http://a/b"));
        assert!(is_network("HTTPS://A/b"));
        assert!(!is_network("/media/a.strm"));
        assert_eq!(host_of("http://Example.com:8080/x"), "example.com:8080");
        assert_eq!(host_of("/media/a"), "local");
        assert_eq!(bare_host("[::1]:8080"), "::1");
        assert_eq!(bare_host("127.0.0.1:80"), "127.0.0.1");
        assert_eq!(bare_host("user@Host:90"), "host");
    }

    #[test]
    fn host_map_rewrites_like_python() {
        let mut table = BTreeMap::new();
        table.insert("tunnel.example.com".to_string(), "192.168.5.20:41034".to_string());
        table.insert("cdn.example.com:8443".to_string(), "https://10.0.0.9:9443/litepan".to_string());
        let s = Settings {
            host_map: table,
            ..Settings::default()
        };
        assert_eq!(
            map_host("https://tunnel.example.com/a/b.mp4?x=1#f", Some(&s)),
            "http://192.168.5.20:41034/a/b.mp4?x=1#f"
        );
        assert_eq!(
            map_host("https://cdn.example.com:8443/a/b.mp4", Some(&s)),
            "https://10.0.0.9:9443/litepan/a/b.mp4"
        );
        assert_eq!(
            map_host("https://other.example.com/x", Some(&s)),
            "https://other.example.com/x"
        );
        assert_eq!(map_host("/local/file.mp4", Some(&s)), "/local/file.mp4");
    }

    #[test]
    fn retry_classification_matches_python() {
        assert_eq!(classify("地址返回 403，可能需要鉴权或链接已过期"), "throttle");
        assert_eq!(classify("地址返回 404，文件可能已被删除或移动"), "permanent");
        assert_eq!(classify("连接超时：源站 响应太慢或不可达"), "transient");
        assert_eq!(classify(""), "transient");
        assert_eq!(
            classify("收到的不是视频：源站 返回的内容在中途就结束，多半是被中转 / 网关的提示页顶替了"),
            "transient"
        );
        assert_eq!(classify("读取 strm 失败：No such file"), "permanent");
        assert!(is_permanent("http://host/movie.404.mp4 timed out") == false);
        assert!(is_permanent("Server returned 404 Not Found"));
    }

    #[test]
    fn retry_delay_caps_and_jitters() {
        let s = Settings {
            retry_base_seconds: 30.0,
            retry_max_seconds: 200.0,
            retry_jitter: 0.3,
            ..Settings::default()
        };
        assert_eq!(retry_delay(1, "permanent", Some(&s)), 0.0);
        let d1 = retry_delay(1, "transient", Some(&s));
        assert!((21.0..=39.0).contains(&d1), "{d1}");
        let d3 = retry_delay(3, "transient", Some(&s));
        assert!(d3 >= 1.0 && d3 <= 200.0, "{d3}");
        let dt = retry_delay(1, "throttle", Some(&s));
        assert!((63.0..=117.0).contains(&dt), "{dt}");
    }

    #[test]
    fn refresh_parsing_forms() {
        assert_eq!(parse_refresh(r#"{"url":"https://a/b"}"#), "https://a/b");
        assert_eq!(parse_refresh(r#"{"play_url":"http://a/b"}"#), "http://a/b");
        assert_eq!(parse_refresh("https://x/y\nsecond"), "https://x/y");
        assert_eq!(parse_refresh("/local/x"), "");
        assert_eq!(parse_refresh("{bad"), "");
    }

    #[test]
    fn classify_skips_url_numbers() {
        assert_eq!(
            classify("Server returned 403 Forbidden https://h/movie.404.mp4"),
            "throttle"
        );
        assert_eq!(classify("https://h/404.mp4 地址返回 404 文件可能已被删除"), "permanent");
    }
}
