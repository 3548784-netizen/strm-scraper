//! 网页控制台（阶段一）：登录鉴权、账号、健康检查、状态与任务列表。
//!
//! 路由、状态码与错误体与 Python/FastAPI 版保持一致：
//! 业务错误统一 `{"detail": "..."}`，未登录访问 `/api/*` 返回
//! `401 {"ok": false, "message": "登录已过期，请重新登录", "need_login": true}`，
//! 页面请求 303 到 `/login?next=...`。

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, Query, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::{
    validate_password, validate_username, AuthStore, LoginThrottle, COOKIE_NAME,
};
use crate::config::{Config, ServerConfig, SharedConfig, DEFAULT_CONFIG_PATH};
use crate::folderart;
use crate::links;
use crate::logs::{
    last_id as log_last_id, log_error, log_info, log_warn, ring_tail, setup_logging, tail_file,
    LogFiles,
};
use crate::media::{
    artifacts, build_target, dir_has_folder_art, is_media_file, signature, wanted_extensions,
    IGNORED_NAMES,
};
use crate::mediaserver::ServerPool;
use crate::nfo;
use crate::picker::{self, FrameAborts, FramePicker, PickerError};
use crate::scheduler::{SchedError, Scheduler};
use crate::state::{dir_label, parent_dir, DirGroup, Item, ItemsQuery, StateStore};
use crate::thumbs::ThumbCache;
use crate::worker::Runner;

pub const PUBLIC_PATHS: [&str; 5] = [
    "/login",
    "/api/login",
    "/api/auth-info",
    "/api/health",
    "/favicon.ico",
];

const NO_CACHE: &str = "no-cache, must-revalidate";

/// 可选的对端地址：服务没挂 ConnectInfo 时（如单测）返回 None。
pub struct Peer(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for Peer {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0);
        Ok(Peer(addr))
    }
}

/// 登录态解析结果，中间件塞进请求扩展里。
#[derive(Debug, Clone)]
pub struct CurrentUser(pub String);

/// 手动「补图」（/api/servers/refresh）的后台进度。
#[derive(Debug, Clone, Default)]
pub struct ManualRefresh {
    pub running: bool,
    pub done: usize,
    pub total: usize,
    pub message: String,
}

#[derive(Clone)]
pub struct AppState {
    pub cfg: SharedConfig,
    pub store: Arc<StateStore>,
    pub auth: Arc<AuthStore>,
    pub throttle: Arc<LoginThrottle>,
    pub log_files: Arc<LogFiles>,
    pub static_dir: PathBuf,
    pub version: String,
    pub runner: Arc<Runner>,
    pub picker: Arc<FramePicker>,
    pub frame_aborts: Arc<FrameAborts>,
    pub thumbs: Arc<ThumbCache>,
    pub servers: Arc<ServerPool>,
    pub manual_refresh: Arc<Mutex<ManualRefresh>>,
    pub scheduler: Arc<Scheduler>,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "detail": self.message }))).into_response()
    }
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn json_ok(value: Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

/// FastAPI `HTTPException` 的默认错误体。
fn detail(status: u16, message: impl Into<String>) -> Response {
    ApiError::new(status, message).into_response()
}

fn redirect(location: &str) -> Response {
    let mut res = StatusCode::SEE_OTHER.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        res.headers_mut().insert(LOCATION, v);
    }
    res
}

fn html_page(state: &AppState, name: &str, missing_message: &str) -> Response {
    let page = state.static_dir.join(name);
    match std::fs::read(&page) {
        Ok(bytes) => {
            let mut res = bytes.into_response();
            res.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            res.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static(NO_CACHE));
            res
        }
        Err(_) => detail(500, missing_message),
    }
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for header in headers.get_all(COOKIE) {
        let Ok(text) = header.to_str() else { continue };
        for part in text.split(';') {
            let item = part.trim();
            let Some((key, value)) = item.split_once('=') else {
                continue;
            };
            if key.trim() == name {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

fn set_session_cookie(mut res: Response, token: &str, hours: u32) -> Response {
    let max_age = hours as u64 * 3600;
    let value = format!("{COOKIE_NAME}={token}; HttpOnly; Max-Age={max_age}; Path=/; SameSite=lax");
    if let Ok(v) = HeaderValue::from_str(&value) {
        res.headers_mut().append(SET_COOKIE, v);
    }
    res
}

fn clear_session_cookie(mut res: Response) -> Response {
    let value = format!(
        "{COOKIE_NAME}=\"\"; Max-Age=0; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT"
    );
    if let Ok(v) = HeaderValue::from_str(&value) {
        res.headers_mut().append(SET_COOKIE, v);
    }
    res
}

/// 取客户端 IP，作为登录限流的 key。
/// `trust_proxy` 为真时取 `X-Forwarded-For` 的最后一跳，否则用 TCP 来源。
pub fn client_ip(headers: &HeaderMap, peer: Option<SocketAddr>, trust_proxy: bool) -> String {
    if trust_proxy {
        if let Some(text) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            let hops: Vec<&str> = text
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if let Some(last) = hops.last() {
                return (*last).to_string();
            }
        }
        if let Some(real) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
            let real = real.trim();
            if !real.is_empty() {
                return real.to_string();
            }
        }
    }
    peer.map(|p| p.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// `urllib.parse.quote` 默认行为（safe='/'）。
fn percent_quote(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        let ch = byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | '~' | '/') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn parse_json_map(body: &Bytes) -> Result<Map<String, Value>, ApiError> {
    if body.is_empty() {
        return Err(ApiError::new(422, "请求体不是合法的 JSON"));
    }
    let value: Value =
        serde_json::from_slice(body).map_err(|_| ApiError::new(422, "请求体不是合法的 JSON"))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(ApiError::new(422, "请求体应该是 JSON 对象")),
    }
}

/// 模拟 Python 的 `str(x or "")`（只处理常见 JSON 标量）。
fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(o)) if o.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

// ---------- 登录守卫 ----------

pub async fn require_login(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    if !state.cfg.load().web.auth.enabled {
        return next.run(request).await;
    }
    let path = request.uri().path().to_string();
    if PUBLIC_PATHS.contains(&path.as_str()) || path.starts_with("/static/") {
        return next.run(request).await;
    }
    let token = cookie_value(request.headers(), COOKIE_NAME);
    if let Some(user) = state.auth.read(token.as_deref()) {
        request.extensions_mut().insert(CurrentUser(user));
        return next.run(request).await;
    }
    if path.starts_with("/api/") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "ok": false,
                "message": "登录已过期，请重新登录",
                "need_login": true,
            })),
        )
            .into_response();
    }
    let query = request.uri().query().unwrap_or("");
    let target = if query.is_empty() {
        path
    } else {
        format!("{path}?{query}")
    };
    redirect(&format!("/login?next={}", percent_quote(&target)))
}

// ---------- 页面 ----------

async fn login_page(State(state): State<AppState>) -> Response {
    if !state.cfg.load().web.auth.enabled {
        return redirect("/");
    }
    html_page(&state, "login.html", "登录页文件缺失")
}

async fn index(State(state): State<AppState>) -> Response {
    html_page(&state, "index.html", "前端文件缺失")
}

// ---------- 登录页与账号 ----------

async fn auth_info(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = if state.cfg.load().web.auth.enabled {
        let token = cookie_value(&headers, COOKIE_NAME);
        state.auth.read(token.as_deref())
    } else {
        None
    };
    json_ok(json!({
        "enabled": state.cfg.load().web.auth.enabled,
        "default_password": state.auth.default_password(),
        "logged_in": user.is_some(),
        "username": user.unwrap_or_default(),
    }))
}

async fn api_login(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.cfg.load().web.auth.enabled {
        return detail(400, "当前没有启用登录");
    }
    let wait = state.throttle.blocked_global();
    if wait > 0 {
        return detail(429, format!("登录尝试过于频繁，请 {wait} 秒后再试"));
    }
    let ip = client_ip(
        &headers,
        peer.0,
        state.cfg.load().web.auth.trust_proxy,
    );
    let wait = state.throttle.blocked(&ip);
    if wait > 0 {
        return detail(429, format!("尝试次数过多，请 {wait} 秒后再试"));
    }
    let payload = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let username = py_str_or_empty(payload.get("username")).trim().to_string();
    let password = py_str_or_empty(payload.get("password"));
    if !state.auth.verify(&username, &password) {
        let count = state.throttle.fail(&ip);
        state.throttle.fail_global();
        log_warn(
            "web",
            &format!(
                "登录失败：{}（来源 {}，连续 {} 次）",
                if username.is_empty() { "(空)" } else { &username },
                ip,
                count
            ),
        );
        return detail(401, "用户名或密码不正确");
    }
    state.throttle.reset(&ip);
    log_info(
        "web",
        &format!("登录成功：{}（来源 {}）", state.auth.username(), ip),
    );
    let token = state.auth.issue(None);
    let response = json_ok(json!({
        "ok": true,
        "username": state.auth.username(),
        "default_password": state.auth.default_password(),
    }));
    set_session_cookie(response, &token, state.auth.session_hours())
}

async fn api_logout() -> Response {
    let response = json_ok(json!({"ok": true, "message": "已退出登录"}));
    clear_session_cookie(response)
}

async fn account(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
) -> Response {
    let token = cookie_value(&headers, COOKIE_NAME);
    let user = state
        .auth
        .read(token.as_deref())
        .unwrap_or_else(|| state.auth.username());
    let ip = client_ip(
        &headers,
        peer.0,
        state.cfg.load().web.auth.trust_proxy,
    );
    json_ok(json!({
        "username": state.auth.username(),
        "logged_in_as": user,
        "auth_enabled": state.cfg.load().web.auth.enabled,
        "default_password": state.auth.default_password(),
        "session_hours": state.auth.session_hours(),
        "file": if state.cfg.load().web.auth.enabled { state.auth.path().display().to_string() } else { String::new() },
        "client_ip": ip,
    }))
}

async fn update_account(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.cfg.load().web.auth.enabled {
        return detail(400, "当前没有启用登录，无需修改账号");
    }
    let payload = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let current = py_str_or_empty(payload.get("current_password"));
    let new_user = py_str_or_empty(payload.get("username")).trim().to_string();
    let new_pass = py_str_or_empty(payload.get("new_password"));

    let wait = state.throttle.blocked_global();
    if wait > 0 {
        return detail(429, format!("登录尝试过于频繁，请 {wait} 秒后再试"));
    }
    let ip = client_ip(
        &headers,
        peer.0,
        state.cfg.load().web.auth.trust_proxy,
    );
    let wait = state.throttle.blocked(&ip);
    if wait > 0 {
        return detail(429, format!("尝试次数过多，请 {wait} 秒后再试"));
    }
    let current_username = state.auth.username();
    if !state.auth.verify(&current_username, &current) {
        state.throttle.fail(&ip);
        state.throttle.fail_global();
        log_warn(
            "web",
            &format!("修改账号失败：当前密码不正确（来源 {}）", ip),
        );
        return detail(400, "当前密码不正确");
    }
    if new_user.is_empty() && new_pass.is_empty() {
        return detail(400, "没有需要修改的内容");
    }

    let mut validated_user = new_user.clone();
    if !new_user.is_empty() {
        match validate_username(&new_user) {
            Ok(value) => validated_user = value,
            Err(exc) => return detail(400, exc),
        }
    }
    if !new_pass.is_empty() {
        let owner = if validated_user.is_empty() {
            current_username.clone()
        } else {
            validated_user.clone()
        };
        if let Err(exc) = validate_password(&new_pass, &owner) {
            return detail(400, exc);
        }
    }
    if !validated_user.is_empty() && validated_user == current_username && new_pass.is_empty() {
        return detail(400, "用户名没有变化");
    }
    if !new_pass.is_empty() && new_pass == current {
        return detail(400, "新密码不能和当前密码相同");
    }

    if let Err(exc) = state.auth.update(
        if validated_user.is_empty() {
            None
        } else {
            Some(validated_user.as_str())
        },
        if new_pass.is_empty() {
            None
        } else {
            Some(new_pass.as_str())
        },
    ) {
        return detail(500, format!("保存账号失败：{exc}"));
    }
    state.throttle.reset(&ip);

    let mut parts: Vec<String> = Vec::new();
    if !validated_user.is_empty() {
        parts.push(format!("用户名改为 {validated_user}"));
    }
    if !new_pass.is_empty() {
        parts.push("密码已更新".to_string());
    }
    let message = format!("{}。其他设备上的登录已失效", parts.join("，"));
    let token = state.auth.issue(None);
    let response = json_ok(json!({
        "ok": true,
        "message": message,
        "username": state.auth.username(),
        "default_password": state.auth.default_password(),
    }));
    set_session_cookie(response, &token, state.auth.session_hours())
}

// ---------- 状态 ----------

async fn status(State(state): State<AppState>) -> Response {
    let cfg = state.cfg.load();
    let mut snapshot = state.runner.snapshot();
    let pool = Arc::clone(&state.servers);
    let servers = tokio::task::spawn_blocking(move || pool.snapshot())
        .await
        .unwrap_or_default();
    let refresh = {
        let g = state
            .manual_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        json!({"running": g.running, "done": g.done, "total": g.total, "message": g.message})
    };
    let now = now_ts();
    let thumb = if cfg.scrape.thumb.enabled {
        json!([cfg.scrape.thumb.width, cfg.scrape.thumb.height])
    } else {
        Value::Null
    };
    let log_file = state
        .log_files
        .main
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let schedule = state.scheduler.status();
    if let Some(obj) = snapshot.as_object_mut() {
        obj.insert("servers".into(), json!(servers));
        obj.insert("roots".into(), json!(cfg.scan.roots));
        obj.insert("overwrite".into(), json!(cfg.scrape.overwrite));
        obj.insert("autostart".into(), json!(state.scheduler.autostart()));
        obj.insert("mode_config".into(), json!(cfg.scan.mode));
        obj.insert("interval".into(), json!(cfg.scan.interval_minutes));
        obj.insert("timestamp".into(), json!(now as i64));
        obj.insert(
            "images".into(),
            json!({
                "poster": [cfg.scrape.poster.width, cfg.scrape.poster.height],
                "fanart": [cfg.scrape.fanart.width, cfg.scrape.fanart.height],
                "thumb": thumb,
            }),
        );
        obj.insert("log_file".into(), json!(log_file));
        obj.insert("refresh".into(), refresh);
        obj.insert("schedule".into(), schedule);
        obj.insert("single".into(), state.runner.single_snapshot());
        obj.insert("version".into(), json!(state.version));
    }
    json_ok(snapshot)
}

/// 任务控制与链接状态（阶段二）。
fn parse_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "t" | "y"
    )
}

async fn task_start(State(state): State<AppState>, query: Query<std::collections::HashMap<String, String>>) -> Response {
    let full = query.get("full").map(|v| parse_truthy(v)).unwrap_or(false);
    if state.runner.busy() {
        if state.runner.snapshot().get("paused").and_then(|v| v.as_bool()).unwrap_or(false) {
            return (
                StatusCode::CONFLICT,
                Json(json!({"ok": false, "message": "任务已暂停，点「继续任务」接着跑"})),
            )
                .into_response();
        }
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "message": "任务正在运行，先暂停或取消"})),
        )
            .into_response();
    }
    let started = state.runner.start(full, None, false, true);
    let message = if full { "已开始全量重刮" } else { "已开始刮削（增量）" };
    json_ok(json!({
        "ok": started,
        "message": if started { message } else { "任务已在运行" },
    }))
}

async fn task_pause(State(state): State<AppState>) -> Response {
    // 批量任务和单条任务各有一套在跑登记：批量由 Runner 状态机管，
    // 单条不进状态机（不等队列），所以这里两边都要停。
    let paused = state.runner.pause();
    let stopped = state.runner.abort_singles();
    if paused || stopped > 0 {
        let message = if paused && stopped > 0 {
            format!("已暂停；另有 {stopped} 个单条任务已中断并退回待处理")
        } else if stopped > 0 {
            format!("已中断 {stopped} 个单条任务，已退回待处理")
        } else {
            "已暂停，进行中的任务已中断并退回待处理".to_string()
        };
        return json_ok(json!({"ok": true, "message": message}));
    }
    (
        StatusCode::CONFLICT,
        Json(json!({"ok": false, "message": "当前没有可暂停的任务"})),
    )
        .into_response()
}

async fn task_resume(State(state): State<AppState>) -> Response {
    if state.runner.resume() {
        return json_ok(json!({"ok": true, "message": "已继续执行"}));
    }
    (
        StatusCode::CONFLICT,
        Json(json!({"ok": false, "message": "任务没有处于暂停状态"})),
    )
        .into_response()
}

async fn task_cancel(State(state): State<AppState>) -> Response {
    let cancelled = state.runner.cancel();
    let stopped = state.runner.abort_singles();
    if cancelled || stopped > 0 {
        let message = if cancelled && stopped > 0 {
            format!("已取消；另有 {stopped} 个单条任务已中断并退回待处理")
        } else if stopped > 0 {
            format!("已中断 {stopped} 个单条任务，已退回待处理")
        } else {
            "已取消，进行中的结果作废并退回待处理".to_string()
        };
        return json_ok(json!({"ok": true, "message": message}));
    }
    (
        StatusCode::CONFLICT,
        Json(json!({"ok": false, "message": "当前没有正在运行的任务"})),
    )
        .into_response()
}

async fn scan_route(
    State(state): State<AppState>,
    query: Query<std::collections::HashMap<String, String>>,
) -> Response {
    task_start(State(state), query).await
}

async fn stop_route(State(state): State<AppState>) -> Response {
    task_cancel(State(state)).await
}

async fn retry_failed(State(state): State<AppState>) -> Response {
    if state.runner.busy() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "message": "任务正在运行中"})),
        )
            .into_response();
    }
    let count = match state.store.reset(&["failed".to_string()]) {
        Ok(n) => n,
        Err(exc) => return detail(500, format!("重置失败项失败：{exc}")),
    };
    log_info("web", &format!("手动重试：重置 {count} 个失败项"));
    json_ok(json!({
        "ok": true,
        "message": format!("已重置 {count} 个失败项，等待下次扫描"),
    }))
}

async fn redo(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };
    let target = map
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if target.is_empty() {
        return detail(400, "缺少 path 参数");
    }
    if state.runner.busy() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "message": "任务正在运行中"})),
        )
            .into_response();
    }
    if let Err(exc) = state.store.reset_one(&target) {
        return detail(500, format!("重置任务失败：{exc}"));
    }
    log_info("web", &format!("手动重刮：{target}"));
    state.runner.start(false, None, false, true);
    json_ok(json!({"ok": true, "message": "已加入队列"}))
}

async fn links_info(State(state): State<AppState>) -> Response {
    let mut out = links::status();
    let pending = state
        .store
        .count(Some("pending"), "", "", "")
        .unwrap_or(0);
    let stats = state.store.stats().unwrap_or_default();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert(
            "queue".into(),
            json!({
                "pending": pending,
                "retry_waiting": stats.retry_waiting,
                "retry_due": stats.retry_due,
            }),
        );
    }
    json_ok(out)
}

/// 台账明细里把带签名的直链打码，只留协议、主机和末尾几位。
fn mask_url(url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    let Some(pos) = url.find("://") else {
        return "***".to_string();
    };
    let scheme = &url[..pos];
    if scheme.is_empty() {
        return "***".to_string();
    }
    let rest = &url[pos + 3..];
    let end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let netloc = rest[..end]
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(&rest[..end]);
    let chars: Vec<char> = url.chars().collect();
    let tail: String = if chars.len() > 12 {
        chars[chars.len() - 6..].iter().collect()
    } else {
        String::new()
    };
    format!("{scheme}://{netloc}/…{tail}")
}

async fn links_list(
    State(state): State<AppState>,
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let params = match query {
        Ok(Query(p)) => p,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let limit = match params.get("limit") {
        None => 50,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) if (1..=500).contains(&v) => v,
            _ => return detail(422, "limit 需在 1 到 500 之间"),
        },
    };
    let state_filter = params.get("state").cloned().unwrap_or_default();
    let rows = match state.store.link_list(limit, &state_filter) {
        Ok(rows) => rows,
        Err(exc) => return detail(500, format!("读取直链台账失败：{exc}")),
    };
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let mut value = serde_json::to_value(&row).unwrap_or_else(|_| json!({}));
            if let Some(obj) = value.as_object_mut() {
                obj.insert("url".into(), json!(mask_url(&row.url)));
            }
            value
        })
        .collect();
    let total = items.len();
    json_ok(json!({"ok": true, "items": items, "total": total}))
}

async fn links_retry(State(state): State<AppState>, body: Bytes) -> Response {
    let data = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    if py_truthy(data.get("all")) {
        let count = match state.store.reset(&["failed".to_string()]) {
            Ok(n) => n,
            Err(exc) => return detail(500, format!("放回失败任务失败：{exc}")),
        };
        return json_ok(json!({
            "ok": true,
            "requeued": count,
            "message": format!("已放回 {count} 个失败任务，仍按网盘节奏排队执行"),
        }));
    }
    let paths: Vec<String> = match data.get("paths") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| py_str_or_empty(Some(v)))
            .filter(|p| !p.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    if paths.is_empty() {
        return detail(400, "要给 paths 或 all=true");
    }
    let count = match state.store.reset_many(&paths, None) {
        Ok(n) => n,
        Err(exc) => return detail(500, format!("放回任务失败：{exc}")),
    };
    json_ok(json!({
        "ok": true,
        "requeued": count,
        "message": format!("已放回 {count} 个任务，仍按网盘节奏排队执行"),
    }))
}

async fn links_refresh(State(_state): State<AppState>, body: Bytes) -> Response {
    let data = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let path = py_str_or_empty(data.get("path"));
    if path.is_empty() {
        return detail(400, "缺少 path");
    }
    let result = links::refresh(Path::new(&path));
    if !py_truthy(result.get("ok")) {
        let reason = result
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let code = match reason {
            "missing" => 404,
            "budget" => 429,
            "disabled" => 503,
            _ => 400,
        };
        let message = result
            .get("message")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("刷新失败");
        let mut res = detail(code, message);
        if reason == "budget" {
            res.headers_mut()
                .insert("retry-after", HeaderValue::from_static("5"));
        }
        return res;
    }
    let url = result
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let message = result
        .get("message")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("已刷新");
    json_ok(json!({
        "ok": true,
        "path": path,
        "url": mask_url(url),
        "changed": py_truthy(result.get("changed")),
        "state": result.get("state").cloned().unwrap_or(Value::Null),
        "message": message,
    }))
}

// ---------- 手动选帧 ----------

/// 只允许操作扫描目录里面的路径，挡住 ../ 之类的越界。
fn within_roots(cfg: &Config, raw: &str) -> Result<PathBuf, ApiError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(ApiError::new(400, "缺少路径参数"));
    }
    let path = Path::new(text);
    if !path.is_absolute() {
        return Err(ApiError::new(400, "路径必须是绝对路径"));
    }
    let target = abs_path_string(text);
    let key = norm_path_key(&target);
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let inside = existing_roots(cfg).iter().any(|root| {
        key == *root
            || key
                .strip_prefix(root.as_str())
                .map(|rest| rest.starts_with(sep))
                .unwrap_or(false)
    });
    if !inside {
        return Err(ApiError::new(403, "该路径不在扫描目录内，已拒绝"));
    }
    Ok(PathBuf::from(target))
}

fn pickable(cfg: &Config, raw: &str) -> Result<PathBuf, ApiError> {
    let source = within_roots(cfg, raw)?;
    if !source.is_file() {
        return Err(ApiError::new(404, "文件不存在"));
    }
    Ok(source)
}

fn picker_error_response(err: PickerError) -> Response {
    match err {
        PickerError::Probe(message) => detail(400, message),
        PickerError::Frame(message) => detail(504, message),
        PickerError::Deferred(message) => {
            let mut res = detail(429, message);
            res.headers_mut()
                .insert("retry-after", HeaderValue::from_static("3"));
            res
        }
        PickerError::Aborted(_) => StatusCode::from_u16(499)
            .map(|code| code.into_response())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

/// 查询串里的布尔值（对齐 FastAPI/pydantic 的宽松解析）。
fn parse_query_bool(raw: &str) -> Result<bool, ()> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "t" | "y" => Ok(true),
        "0" | "false" | "no" | "off" | "f" | "n" | "" => Ok(false),
        _ => Err(()),
    }
}

/// 客户端断开或新请求接管时，handler 被丢弃的瞬间把取消信号置位。
struct CancelOnDrop {
    abort: Arc<AtomicBool>,
    registry: Option<(Arc<FrameAborts>, String)>,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.abort.store(true, Ordering::SeqCst);
        if let Some((registry, key)) = &self.registry {
            registry.release(key, &self.abort);
        }
    }
}

async fn frames_plan(
    State(state): State<AppState>,
    query: Result<Query<std::collections::HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Query(params) = match query {
        Ok(q) => q,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let path = params.get("path").cloned().unwrap_or_default();
    let count: i64 = match params.get("count") {
        None => 12,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) => value,
            Err(_) => return detail(422, "count 需在 4 到 24 之间"),
        },
    };
    if !(4..=24).contains(&count) {
        return detail(422, "count 需在 4 到 24 之间");
    }
    let source = match pickable(&state.cfg.load(), &path) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    let target = build_target(&source);
    let path_str = source.to_string_lossy().to_string();
    let item = match state.store.get(&path_str) {
        Ok(item) => item,
        Err(exc) => return detail(500, format!("读取任务状态失败：{exc}")),
    };
    let mut data = match state.picker.plan(&target, count) {
        Ok(data) => data,
        Err(err) => {
            return match err {
                PickerError::Probe(message) | PickerError::Frame(message) => {
                    detail(400, format!("读不到视频信息：{message}"))
                }
                other => picker_error_response(other),
            }
        }
    };
    let status = item
        .as_ref()
        .map(|i| i.status.clone())
        .unwrap_or_else(|| "new".to_string());
    let title = item.as_ref().map(|i| i.title.clone()).unwrap_or_default();
    let frame_at = item.as_ref().map(|i| round_to(i.frame_at, 2)).unwrap_or(0.0);
    if let Some(obj) = data.as_object_mut() {
        obj.insert("status".into(), json!(status));
        obj.insert("title".into(), json!(title));
        obj.insert("frame_at".into(), json!(frame_at));
        obj.insert("artifacts".into(), json!(artifacts(&target)));
        obj.insert(
            "ratios".into(),
            json!({
                "poster": [state.cfg.load().scrape.poster.width, state.cfg.load().scrape.poster.height],
                "fanart": [state.cfg.load().scrape.fanart.width, state.cfg.load().scrape.fanart.height],
                "thumb": [state.cfg.load().scrape.thumb.width, state.cfg.load().scrape.thumb.height],
            }),
        );
    }
    json_ok(data)
}

async fn frames_frame(
    State(state): State<AppState>,
    query: Result<Query<std::collections::HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Query(params) = match query {
        Ok(q) => q,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let path = match params.get("path") {
        Some(value) => value.clone(),
        None => return detail(422, "缺少 path 参数"),
    };
    let seconds: f64 = match params.get("t") {
        None => 0.0,
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(value) if value.is_finite() => value,
            _ => return detail(422, "t 需大于等于 0"),
        },
    };
    if seconds < 0.0 {
        return detail(422, "t 需大于等于 0");
    }
    let width: i64 = match params.get("width") {
        None => 0,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) => value,
            Err(_) => return detail(422, "width 需在 0 到 1920 之间"),
        },
    };
    if !(0..=1920).contains(&width) {
        return detail(422, "width 需在 0 到 1920 之间");
    }
    let fast = match params.get("fast") {
        None => false,
        Some(raw) => match parse_query_bool(raw) {
            Ok(value) => value,
            Err(_) => return detail(422, "fast 需为布尔值"),
        },
    };
    let sid = params.get("sid").cloned().unwrap_or_default();
    let crop_raw = params.get("crop").cloned().unwrap_or_default();

    let source = match pickable(&state.cfg.load(), &path) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    let box_crop = match picker::parse_crop_str(&crop_raw) {
        Ok(value) => value,
        Err(message) => return detail(400, message),
    };

    // 只有主帧参与「后来者接管」；缩略图 / 裁切预览各抓各的，互不打断
    let key = if !fast && box_crop.is_none() {
        format!("{}|{}", source.display(), sid)
    } else {
        String::new()
    };
    let abort: Arc<AtomicBool> = if key.is_empty() {
        Arc::new(AtomicBool::new(false))
    } else {
        state.frame_aborts.take(&key)
    };
    let guard = CancelOnDrop {
        abort: Arc::clone(&abort),
        registry: if key.is_empty() {
            None
        } else {
            Some((Arc::clone(&state.frame_aborts), key.clone()))
        },
    };

    let picker = Arc::clone(&state.picker);
    let src = source.clone();
    let work_abort = Arc::clone(&abort);
    let joined = tokio::task::spawn_blocking(move || match box_crop {
        Some(box_) => picker.cropped(&src, seconds, box_, width, Some(work_abort.as_ref())),
        None => picker.frame(&src, seconds, width, fast, Some(work_abort.as_ref())),
    })
    .await;
    drop(guard);

    let image = match joined {
        Ok(Ok(path)) => path,
        Ok(Err(err)) => return picker_error_response(err),
        Err(exc) => return detail(500, format!("抓帧失败：{exc}")),
    };
    match std::fs::read(&image) {
        Ok(bytes) => {
            let mut res = bytes.into_response();
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            res.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=1800"),
            );
            res
        }
        Err(_) => detail(500, "读取帧文件失败"),
    }
}

async fn frames_apply(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let raw_path = py_str_or_empty(map.get("path"));
    let source = match pickable(&state.cfg.load(), &raw_path) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    let seconds = match map.get("seconds") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(f64::NAN),
        Some(Value::Bool(flag)) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        _ => f64::NAN,
    };
    if !seconds.is_finite() || seconds < 0.0 {
        return detail(400, "时间点不合法");
    }

    let kinds: Vec<String> = match map.get("kinds") {
        None | Some(Value::Null) => vec!["poster".to_string(), "fanart".to_string()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|k| matches!(*k, "poster" | "fanart" | "thumb"))
            .map(|k| k.to_string())
            .collect(),
        _ => Vec::new(),
    };
    if kinds.is_empty() {
        return detail(400, "至少选一种图片（海报 / 背景图 / 缩略图）");
    }

    let crop = match picker::parse_crop_value(map.get("crop")) {
        Ok(value) => value,
        Err(message) => return detail(400, message),
    };
    let crop_for = match map.get("crop_for") {
        None | Some(Value::Null) => "all".to_string(),
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(other) => {
            let text = py_str_or_empty(Some(other));
            if text.is_empty() {
                "all".to_string()
            } else {
                text
            }
        }
    };
    let crop_for = if matches!(crop_for.as_str(), "poster" | "fanart" | "all") {
        crop_for
    } else {
        "all".to_string()
    };

    let target = build_target(&source);
    let path_str = source.to_string_lossy().to_string();
    let item = match state.store.get(&path_str) {
        Ok(item) => item,
        Err(exc) => return detail(500, format!("读取任务状态失败：{exc}")),
    };
    if item.is_none() {
        let (size, mtime) = signature(&source);
        if let Err(exc) = state.store.ensure(&[(path_str.clone(), size as i64, mtime)]) {
            return detail(500, format!("写入任务记录失败：{exc}"));
        }
    }

    let picker = Arc::clone(&state.picker);
    let target_for = target.clone();
    let kinds_for = kinds.clone();
    let crop_for_work = crop_for.clone();
    let made = match tokio::task::spawn_blocking(move || {
        picker.apply(&target_for, seconds, &kinds_for, crop, &crop_for_work)
    })
    .await
    {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => return picker_error_response(err),
        Err(exc) => return detail(500, format!("生成失败：{exc}")),
    };

    let title = match item.as_ref().map(|i| i.title.as_str()) {
        Some(existing) if !existing.is_empty() => existing.to_string(),
        _ => nfo::display_title(&target.stem()),
    };
    let duration = made
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let label = made
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if let Err(exc) = state
        .store
        .mark_ok(&path_str, &title, duration, None, None)
    {
        return detail(500, format!("更新任务状态失败：{exc}"));
    }
    if let Err(exc) = state.store.set_frame_at(&path_str, seconds) {
        return detail(500, format!("保存手选帧位置失败：{exc}"));
    }
    let (size, mtime) = signature(&source);
    let _ = state.store.touch_signature(&path_str, size as i64, mtime);

    // 媒体服务器刷新比较慢，丢后台去做，别让按钮一直转圈
    let refreshed = map
        .get("refresh")
        .map(|v| py_truthy(Some(v)))
        .unwrap_or(true)
        && !state.servers.servers().is_empty();
    if refreshed {
        let pool = Arc::clone(&state.servers);
        let path_for = path_str.clone();
        let _ = std::thread::Builder::new()
            .name("ws-pick-refresh".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    pool.refresh(&[path_for]);
                }));
                if outcome.is_err() {
                    log_warn("web", "选帧后刷新媒体服务器失败");
                }
            });
    }

    let file_name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    log_info("web", &format!("手动选帧完成：{file_name} → {label}"));
    let names: Vec<&str> = kinds
        .iter()
        .map(|k| match k.as_str() {
            "poster" => "海报",
            "fanart" => "背景图",
            _ => "缩略图",
        })
        .collect();
    let scope = if crop.is_some() {
        match crop_for.as_str() {
            "poster" => "（海报按取景框裁切）",
            "fanart" => "（背景图按取景框裁切）",
            _ => "（按取景框裁切）",
        }
    } else {
        ""
    };
    let message = format!(
        "已用 {label} 这一帧生成{}{}{}",
        names.join("、"),
        scope,
        if refreshed {
            "，正在通知媒体服务器刷新"
        } else {
            ""
        }
    );
    json_ok(json!({
        "ok": true,
        "message": message,
        "seconds": made.get("seconds").cloned().unwrap_or(Value::Null),
        "label": label,
        "artifacts": made.get("artifacts").cloned().unwrap_or(Value::Null),
    }))
}

async fn frames_auto(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let raw_path = py_str_or_empty(map.get("path"));
    let source = match pickable(&state.cfg.load(), &raw_path) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    let path_str = source.to_string_lossy().to_string();
    if let Err(exc) = state.store.set_frame_at(&path_str, 0.0) {
        return detail(500, format!("保存手选帧位置失败：{exc}"));
    }
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    log_info("web", &format!("已恢复自动选帧：{name}"));
    json_ok(json!({
        "ok": true,
        "message": "已取消手选，下次重刮会按采样自动挑帧（现有图片不变）",
    }))
}

// ---------- 图片与缩略图 ----------

const IMAGE_CACHE_CONTROL: &str = "private, max-age=86400";
const ART_IMAGE_EXTS: [&str; 4] = [".jpg", ".jpeg", ".png", ".webp"];

/// 读取查询串里的 `w`（缩略图宽度），范围 0..=512。
fn parse_thumb_width(params: &std::collections::HashMap<String, String>) -> Result<u32, ApiError> {
    match params.get("w") {
        None => Ok(0),
        Some(raw) => {
            let text = raw.trim();
            let invalid = ApiError::new(422, "w 需在 0 到 512 之间");
            let Ok(value) = text.parse::<i64>() else {
                return Err(invalid);
            };
            if !(0..=512).contains(&value) {
                return Err(invalid);
            }
            Ok(value as u32)
        }
    }
}

fn image_response(served: &Path, media_type: &'static str) -> Response {
    match std::fs::read(served) {
        Ok(bytes) => {
            let mut res = bytes.into_response();
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static(media_type));
            res.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static(IMAGE_CACHE_CONTROL));
            res
        }
        Err(_) => detail(500, "读取图片失败"),
    }
}

/// `/api/files/image?path=&kind=poster&w=0`：按 strm 推产物路径并返回图片。
///
/// 列表里只用几十像素，传 `w` 时改发服务端压好的小图；不传 `w` 就是原图
/// （预览弹窗和选帧用）。
async fn files_image(
    State(state): State<AppState>,
    query: Result<Query<std::collections::HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Query(params) = match query {
        Ok(q) => q,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let path = match params.get("path") {
        Some(value) => value.clone(),
        None => return detail(422, "缺少 path 参数"),
    };
    let kind = params
        .get("kind")
        .map(|s| s.as_str())
        .unwrap_or("poster");
    let width = match parse_thumb_width(&params) {
        Ok(value) => value,
        Err(err) => return err.into_response(),
    };
    let source = match within_roots(&state.cfg.load(), &path) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    let target = build_target(&source);
    let picked = match kind {
        "poster" => target.poster,
        "fanart" => target.fanart,
        "thumb" => target.thumb,
        _ => return detail(404, "图片还没生成"),
    };
    if !picked.is_file() {
        return detail(404, "图片还没生成");
    }
    let served = if width > 0 {
        state.thumbs.get(&picked, width)
    } else {
        picked
    };
    image_response(&served, "image/jpeg")
}

fn image_mime(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        // Python mimetypes 对 jpg/jpeg 给 image/jpeg，认不出的也兜底成 image/jpeg
        _ => "image/jpeg",
    }
}

/// `/api/files/art-image?path=&w=0`：媒体库内的任意一张图片（候选封面缩略图）。
async fn files_art_image(
    State(state): State<AppState>,
    query: Result<Query<std::collections::HashMap<String, String>>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Query(params) = match query {
        Ok(q) => q,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let path = match params.get("path") {
        Some(value) => value.clone(),
        None => return detail(422, "缺少 path 参数"),
    };
    let width = match parse_thumb_width(&params) {
        Ok(value) => value,
        Err(err) => return err.into_response(),
    };
    let source = match within_roots(&state.cfg.load(), &path) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    let lower = source
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let is_art = ART_IMAGE_EXTS.iter().any(|ext| lower.ends_with(ext));
    if !is_art || !source.is_file() {
        return detail(404, "图片不存在");
    }
    let served = if width > 0 {
        state.thumbs.get(&source, width)
    } else {
        source
    };
    let media = image_mime(&served);
    image_response(&served, media)
}

// ---------- 文件夹封面 ----------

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

/// 和 Python `_within_roots` 一样：先 resolve 再判是否落在扫描根里。
fn resolved_within_roots(cfg: &Config, raw: &str) -> Result<PathBuf, ApiError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(ApiError::new(400, "缺少路径参数"));
    }
    let path = Path::new(text);
    if !path.is_absolute() {
        return Err(ApiError::new(400, "路径必须是绝对路径"));
    }
    let target = match std::fs::canonicalize(path) {
        Ok(resolved) => PathBuf::from(strip_verbatim(&resolved.to_string_lossy())),
        Err(_) => PathBuf::from(abs_path_string(text)),
    };
    let key = norm_path_key(&target.to_string_lossy());
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let inside = folderart::resolved_roots(cfg).iter().any(|root| {
        let root_key = norm_path_key(&root.to_string_lossy());
        key == root_key
            || key
                .strip_prefix(root_key.as_str())
                .map(|rest| rest.starts_with(sep))
                .unwrap_or(false)
    });
    if !inside {
        return Err(ApiError::new(403, "该路径不在扫描目录内，已拒绝"));
    }
    Ok(target)
}

fn candidates_json(items: &[folderart::Candidate]) -> Vec<Value> {
    items
        .iter()
        .map(|it| {
            json!({
                "path": it.path.to_string_lossy().to_string(),
                "name": it.name,
                "folder": it.folder.to_string_lossy().to_string(),
                "rel": it.rel,
                "depth": it.depth,
                "kind": it.kind,
                "size": it.size,
            })
        })
        .collect()
}

async fn files_folder_poster(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let collect = |key: &str| -> Vec<String> {
        match map.get(key) {
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| py_str_or_empty(Some(v)).trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => Vec::new(),
        }
    };
    let raw_dirs = collect("dirs");
    let raw_files = collect("paths");
    let force = py_truthy(map.get("force"));
    if raw_dirs.is_empty() && raw_files.is_empty() {
        return detail(400, "先勾选文件夹");
    }
    let roots = folderart::resolved_roots(&state.cfg.load());
    if roots.is_empty() {
        return detail(400, "扫描目录都不存在，检查 volume 挂载");
    }
    let wanted = crate::media::wanted_extensions(&state.cfg.load().scan.extensions);
    let mut bases: Vec<PathBuf> = Vec::new();
    let mut rejected = 0usize;
    for raw in &raw_dirs {
        match resolved_within_roots(&state.cfg.load(), raw) {
            Ok(folder) if folder.is_dir() => bases.push(folder),
            _ => rejected += 1,
        }
    }
    for raw in &raw_files {
        match resolved_within_roots(&state.cfg.load(), raw) {
            Ok(source) => {
                if let Some(parent) = source.parent() {
                    bases.push(parent.to_path_buf());
                }
            }
            Err(_) => rejected += 1,
        }
    }
    if bases.is_empty() {
        return detail(400, "选中的路径都不在媒体库目录里");
    }

    let root_keys: Vec<String> = roots.iter().map(|r| folderart::path_key(r)).collect();
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let mut targets: Vec<(PathBuf, folderart::TreeStat)> = Vec::new();
    let mut seen_target: HashSet<String> = HashSet::new();
    let mut tree_cache: HashMap<PathBuf, HashMap<PathBuf, folderart::TreeStat>> = HashMap::new();
    for base in &bases {
        let chain = folderart::chain_to_root(base, &roots);
        let top = chain.last().cloned().unwrap_or_else(|| base.clone());
        if !tree_cache.contains_key(&top) {
            let stats = folderart::tree_stats(&top, &wanted, 4000);
            tree_cache.insert(top.clone(), stats);
        }
        let stats = &tree_cache[&top];
        let chain_keys: HashSet<String> = chain.iter().map(|p| folderart::path_key(p)).collect();
        let base_key = folderart::path_key(base);
        let base_prefix = format!("{base_key}{sep}");
        for (folder, st) in stats {
            let folder_key = folderart::path_key(folder);
            let in_scope = folder_key == base_key
                || chain_keys.contains(&folder_key)
                || folder_key.starts_with(&base_prefix);
            if !in_scope {
                continue;
            }
            let needs = st.total > 0 && st.own == 0 && !root_keys.contains(&folder_key);
            if needs && seen_target.insert(folder_key) {
                targets.push((folder.clone(), *st));
            }
        }
    }
    targets.sort_by_key(|(path, _)| folderart::path_key(path));

    let pins = match state.store.folder_art_map() {
        Ok(map) => map,
        Err(exc) => return detail(500, format!("读取指定封面失败：{exc}")),
    };
    let mut created: Vec<String> = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    let mut no_src: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut written = 0usize;
    let mut pinned_used = 0usize;
    let mut dropped = 0usize;
    let mut pruned = 0usize;
    let mut touched: Vec<String> = Vec::new(); // 盘上文件变过的层：写了新的，或者删了旧的
    for (folder, _st) in &targets {
        let folder_str = folder.to_string_lossy().to_string();
        let pinned = pins.get(&norm_path_key(&folder_str)).cloned().unwrap_or_default();
        let src: Option<PathBuf> = if pinned.is_empty() {
            None
        } else {
            let candidate = PathBuf::from(&pinned);
            if candidate.is_file() {
                Some(candidate)
            } else {
                log_info(
                    "web",
                    &format!("这一层指定的封面已不存在，退回自动挑：{pinned}"),
                );
                None
            }
        };
        if src.is_some() {
            pinned_used += 1;
        }
        let res = folderart::write_folder_art(folder, force, src.as_deref());
        let gone = res.removed + res.pruned;
        dropped += res.removed;
        pruned += res.pruned;
        if res.skipped {
            kept.push(folder_str.clone());
            if gone > 0 {
                // 只清理没重画的层：图没变，但删掉的文件可能正被客户端
                // 当缓存路径用着，一样得让它重扫，否则那里就是裂图
                touched.push(folder_str);
            }
        } else if res.no_source {
            no_src.push(folder_str);
        } else if res.failed {
            failed.push(folder_str);
        } else {
            created.push(folder_str.clone());
            touched.push(folder_str);
            written += res.written;
        }
    }

    if targets.is_empty() {
        return json_ok(json!({
            "ok": true,
            "created": [],
            "kept": [],
            "noSource": [],
            "files": 0,
            "message": "选中的范围里没有需要文件夹封面的层（直接放视频的那层用视频名海报，不补）",
        }));
    }

    // 写完立刻告诉 Emby / Jellyfin：这些目录的图片变了。补的是 folder.jpg，
    // 对应的是「文件夹条目」，按 strm 路径匹配不到任何视频条目，必须单独通知。
    let mut notified = 0usize;
    if !touched.is_empty() && !state.servers.servers().is_empty() {
        notified = touched.len();
        let pool = Arc::clone(&state.servers);
        let dirs = touched.clone();
        let _ = std::thread::Builder::new()
            .name("ws-notify-dirs".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    pool.notify_dirs(&dirs);
                }));
                if outcome.is_err() {
                    log_error("web", "通知媒体服务器重扫目录失败");
                }
            });
    }

    let mut parts: Vec<String> = Vec::new();
    if !created.is_empty() {
        parts.push(format!(
            "已补 {} 个文件夹的封面和背景图（{} 个文件）",
            created.len(),
            written
        ));
        if pinned_used > 0 {
            parts.push(format!("其中 {pinned_used} 个用的是你指定的图"));
        }
    }
    if dropped > 0 {
        parts.push(format!("清掉 {dropped} 个旧版 NFO"));
    }
    if pruned > 0 {
        parts.push(format!("清掉 {pruned} 个多余的图片副本"));
    }
    if !kept.is_empty() {
        parts.push(format!("{} 个已就绪跳过", kept.len()));
    }
    if !no_src.is_empty() {
        parts.push(format!("{} 个没找到可用海报（先刮削再补）", no_src.len()));
    }
    if !failed.is_empty() {
        parts.push(format!("{} 个写入失败", failed.len()));
    }
    if rejected > 0 {
        parts.push(format!("{rejected} 个路径不在媒体库里"));
    }
    let mut message = parts.join("，");
    message.push_str(if notified > 0 {
        "；已通知媒体服务器重扫这些目录"
    } else {
        "；Emby / Jellyfin 里刷新元数据后生效"
    });
    let ok = !created.is_empty() || (no_src.is_empty() && failed.is_empty());
    json_ok(json!({
        "ok": ok,
        "created": created,
        "kept": kept,
        "noSource": no_src,
        "failed": failed,
        "files": written,
        "pinned": pinned_used,
        "notified": notified,
        "message": message,
    }))
}

async fn files_art_candidates(
    State(state): State<AppState>,
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let Query(params) = match query {
        Ok(q) => q,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let path = match params.get("path") {
        Some(value) => value.clone(),
        None => return detail(422, "缺少 path 参数"),
    };
    let folder = match resolved_within_roots(&state.cfg.load(), &path) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    if !folder.is_dir() {
        return detail(404, "文件夹不存在");
    }
    let items = folderart::poster_candidates(&folder, 120, 200);
    let folder_str = folder.to_string_lossy().to_string();
    let pinned = match state.store.get_folder_art(&norm_path_key(&folder_str)) {
        Ok(value) => value,
        Err(exc) => return detail(500, format!("读取指定封面失败：{exc}")),
    };
    let mut current = if !pinned.is_empty() && Path::new(&pinned).is_file() {
        pinned.clone()
    } else {
        String::new()
    };
    if current.is_empty() {
        current = folderart::current_art_source(&folder, &items);
    }
    if current.is_empty() {
        if let Some(auto) = folderart::first_poster(&folder) {
            current = auto.to_string_lossy().to_string();
        }
    }
    let message = if items.is_empty() {
        "这个文件夹里还没刮出可用的海报"
    } else {
        ""
    };
    json_ok(json!({
        "ok": true,
        "dir": folder_str,
        "pinned": pinned,
        "current": current,
        "items": candidates_json(&items),
        "message": message,
    }))
}

/// 把「这一层的图变了」告诉媒体服务器，返回通知结果与一句可直接拼的文案。
async fn notify_one_dir(state: &AppState, folder: &str) -> (usize, &'static str) {
    if state.servers.servers().is_empty() {
        return (0, "配了 Emby / Jellyfin 的话，那边刷新元数据后生效");
    }
    let pool = Arc::clone(&state.servers);
    let target = folder.to_string();
    let outcome = tokio::task::spawn_blocking(move || pool.notify_dirs(&[target])).await;
    let results = match outcome {
        Ok(results) => results,
        Err(_) => {
            log_error(
                "web",
                &format!("通知媒体服务器重扫目录失败：{folder}"),
            );
            return (0, "但通知媒体服务器失败（原因看日志），那边要手动刷新一次");
        }
    };
    let ok = results
        .iter()
        .filter(|r| r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    if ok == 0 {
        return (0, "但通知媒体服务器失败（原因看日志），那边要手动刷新一次");
    }
    (ok, "并已通知媒体服务器重扫这一层")
}

async fn files_art_pin(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let raw_dir = py_str_or_empty(map.get("dir"));
    let folder = match resolved_within_roots(&state.cfg.load(), &raw_dir) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    if !folder.is_dir() {
        return detail(404, "文件夹不存在");
    }
    let folder_str = folder.to_string_lossy().to_string();
    let key = norm_path_key(&folder_str);
    let raw = py_str_or_empty(map.get("source")).trim().to_string();

    if raw.is_empty() {
        if let Err(exc) = state.store.set_folder_art(&key, "") {
            return detail(500, format!("保存指定封面失败：{exc}"));
        }
        let res = folderart::write_folder_art(&folder, true, None);
        if res.no_source {
            return json_ok(json!({
                "ok": true,
                "cleared": true,
                "pinned": "",
                "files": 0,
                "notified": 0,
                "message": "已恢复自动挑选；这一层暂时找不到可用海报，下次点「开始文件夹海报修复」时会重新挑",
            }));
        }
        let (notified, note_text) = notify_one_dir(&state, &folder_str).await;
        return json_ok(json!({
            "ok": true,
            "cleared": true,
            "pinned": "",
            "files": res.written,
            "notified": notified,
            "message": format!(
                "已恢复自动挑选，并按自动挑的那张重画了这一层（{} 个文件），{note_text}",
                res.written
            ),
        }));
    }

    let source = match resolved_within_roots(&state.cfg.load(), &raw) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    let suffix = source
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    if !folderart::ART_IMAGE_EXTS.contains(&suffix.as_str()) || !source.is_file() {
        return detail(400, "这不是一张可用的图片");
    }
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let folder_key = folderart::path_key(&folder);
    let src_key = folderart::path_key(&source);
    if !src_key.starts_with(&format!("{folder_key}{sep}")) {
        return detail(403, "只能选这个文件夹里的图片");
    }
    let res = folderart::write_folder_art(&folder, true, Some(&source));
    if res.no_source {
        return detail(400, "这张图读不了（文件损坏或格式不支持），换一张试试");
    }
    if res.failed {
        return detail(500, "写入失败：这个目录可能没有写权限");
    }
    let src_str = source.to_string_lossy().to_string();
    if let Err(exc) = state.store.set_folder_art(&key, &src_str) {
        return detail(500, format!("保存指定封面失败：{exc}"));
    }
    let src_name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let (notified, note_text) = notify_one_dir(&state, &folder_str).await;
    json_ok(json!({
        "ok": true,
        "pinned": src_str,
        "files": res.written,
        "notified": notified,
        "message": format!(
            "已把「{src_name}」设为这一层的封面和背景图（{} 个文件），{note_text}",
            res.written
        ),
    }))
}

// ---------- 媒体服务器 ----------

/// 把阻塞的网络调用挪到线程池，别堵住网页运行时。
async fn run_blocking<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f).await.map_err(|exc| exc.to_string())
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "未知异常".to_string()
    }
}

async fn servers_list(State(state): State<AppState>) -> Response {
    let pool = Arc::clone(&state.servers);
    match run_blocking(move || pool.snapshot()).await {
        Ok(rows) => json_ok(json!({ "servers": rows })),
        Err(exc) => detail(500, format!("读取媒体服务器状态失败：{exc}")),
    }
}

async fn servers_test(State(state): State<AppState>) -> Response {
    if state.servers.servers().is_empty() {
        return json_ok(json!({
            "ok": false,
            "message": "没有启用中的媒体服务器，检查配置 servers 段",
        }));
    }
    let pool = Arc::clone(&state.servers);
    let results = match run_blocking(move || pool.test_all(true)).await {
        Ok(rows) => rows,
        Err(exc) => return detail(500, format!("测试媒体服务器失败：{exc}")),
    };
    let ok_count = results
        .iter()
        .filter(|item| item.get("ok").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    json_ok(json!({
        "ok": ok_count == results.len(),
        "message": format!("{ok_count}/{} 台连接正常", results.len()),
        "servers": results,
    }))
}

async fn servers_scan(State(state): State<AppState>) -> Response {
    if state.servers.servers().is_empty() {
        return json_ok(json!({"ok": false, "message": "没有启用中的媒体服务器"}));
    }
    let pool = Arc::clone(&state.servers);
    let results = match run_blocking(move || pool.scan_all()).await {
        Ok(rows) => rows,
        Err(exc) => return detail(500, format!("触发媒体库扫描失败：{exc}")),
    };
    json_ok(json!({
        "ok": true,
        "message": "已触发媒体库扫描",
        "servers": results,
    }))
}

async fn servers_refresh(
    State(state): State<AppState>,
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let params = match query {
        Ok(Query(params)) => params,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let limit: i64 = match params.get("limit") {
        None => 1000,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if (1..=5000).contains(&value) => value,
            _ => return detail(422, "查询参数格式不对"),
        },
    };
    if state.servers.servers().is_empty() {
        return json_ok(json!({"ok": false, "message": "没有启用中的媒体服务器"}));
    }
    {
        let g = state
            .manual_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if g.running {
            return (
                StatusCode::CONFLICT,
                Json(json!({"ok": false, "message": "上一轮补图还在进行"})),
            )
                .into_response();
        }
    }
    let paths = match state
        .store
        .paths(&["ok".to_string(), "skipped".to_string()], limit)
    {
        Ok(paths) => paths,
        Err(exc) => return detail(500, format!("读取刮削记录失败：{exc}")),
    };
    if paths.is_empty() {
        return json_ok(json!({"ok": false, "message": "还没有刮削记录，先跑一轮刮削"}));
    }
    let total_files = paths.len();
    {
        let mut g = state
            .manual_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        g.running = true;
        g.done = 0;
        g.total = total_files;
        g.message = "正在提交刷新请求".to_string();
    }
    log_info(
        "web",
        &format!("手动补图：共 {total_files} 个文件，开始提交刷新"),
    );

    let pool = Arc::clone(&state.servers);
    let manual = Arc::clone(&state.manual_refresh);
    let _ = std::thread::Builder::new()
        .name("ws-refresh".into())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let results = pool.refresh(&paths);
                let total: usize = results
                    .iter()
                    .map(|item| {
                        item.get("refreshed")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as usize
                    })
                    .sum();
                // 再补一刀：把文件所在目录也标脏。只刷视频条目刷不到「文件夹
                // 条目」，批量补过文件夹封面之后，那一层的 folder.jpg 不会被
                // 重读，界面上就一直是裂图。
                let mut parents: Vec<String> = paths
                    .iter()
                    .map(|p| parent_dir(p))
                    .filter(|p| !p.is_empty())
                    .collect();
                parents.sort();
                parents.dedup();
                parents.truncate(300);
                if !parents.is_empty() {
                    pool.notify_dirs(&parents);
                }
                let mut g = manual.lock().unwrap_or_else(|e| e.into_inner());
                g.done = g.total;
                g.message = format!("已提交 {total} 条刷新请求");
            }));
            if let Err(payload) = outcome {
                let message = panic_message(payload);
                log_error("web", &format!("补图失败：{message}"));
                let mut g = manual.lock().unwrap_or_else(|e| e.into_inner());
                g.message = format!("失败：{message}");
            }
            let mut g = manual.lock().unwrap_or_else(|e| e.into_inner());
            g.running = false;
        });
    json_ok(json!({
        "ok": true,
        "message": format!("已开始补图，共 {total_files} 个文件，进度看日志"),
    }))
}

// ---------- 自动化任务与实时监听 ----------

fn human_delta(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 60 {
        format!("{s} 秒")
    } else if s < 3600 {
        format!("{} 分钟", s / 60)
    } else if s < 86400 {
        format!("{} 小时 {} 分", s / 3600, (s % 3600) / 60)
    } else {
        format!("{} 天 {} 小时", s / 86400, (s % 86400) / 3600)
    }
}

/// 时间戳 → 「10-29 18:40（3 小时 12 分后）」，给自动化卡片用。
fn when_text(ts: Option<f64>) -> String {
    let Some(ts) = ts else {
        return "—".to_string();
    };
    if ts == 0.0 || !ts.is_finite() {
        return "—".to_string();
    }
    let stamp = match chrono::DateTime::from_timestamp(ts as i64, 0) {
        Some(dt) => dt
            .with_timezone(&chrono::Local)
            .format("%m-%d %H:%M")
            .to_string(),
        None => return "—".to_string(),
    };
    let delta = ts - now_ts();
    if delta <= -60.0 {
        format!("{stamp}（{}前）", human_delta(-delta))
    } else if delta <= 0.0 {
        format!("{stamp}（马上）")
    } else {
        format!("{stamp}（{}后）", human_delta(delta))
    }
}

/// 自动化页统一响应：任务列表 + 可监控根目录 + 调度器状态。
fn automation_payload(state: &AppState, message: &str) -> Value {
    let mut status = state.scheduler.status();
    let next_run = status
        .get("next_run")
        .and_then(|v| v.as_f64());
    if let Some(obj) = status.as_object_mut() {
        obj.insert("next_text".into(), json!(when_text(next_run)));
    }
    json!({
        "ok": true,
        "message": message,
        "tasks": state.scheduler.tasks(),
        "roots": state.cfg.load().scan.roots,
        "status": status,
        "autostart": state.scheduler.autostart(),
    })
}

async fn automation_list(State(state): State<AppState>) -> Response {
    json_ok(automation_payload(&state, ""))
}

async fn automation_browse(
    State(state): State<AppState>,
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let params = match query {
        Ok(Query(params)) => params,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let roots = folderart::resolved_roots(&state.cfg.load());
    if roots.is_empty() {
        return json_ok(json!({
            "ok": false,
            "roots": [],
            "path": "",
            "parent": Value::Null,
            "dirs": [],
            "message": "扫描目录都不存在，检查 docker volume 挂载",
        }));
    }
    let raw = params.get("path").map(|s| s.as_str()).unwrap_or("");
    let current = if !raw.trim().is_empty() {
        match resolved_within_roots(&state.cfg.load(), raw) {
            Ok(path) => path,
            Err(err) => return err.into_response(),
        }
    } else {
        roots[0].clone()
    };
    if !current.is_dir() {
        return detail(404, "目录不存在");
    }
    let mut entries: Vec<(String, String)> = Vec::new();
    let read = std::fs::read_dir(&current);
    let rd = match read {
        Ok(rd) => rd,
        Err(exc) => return detail(500, format!("读取目录失败：{exc}")),
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if !is_dir {
            continue;
        }
        if name.starts_with('.') || folderart::SKIP_DIR_NAMES.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path().to_string_lossy().to_string();
        entries.push((name, path));
    }
    entries.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let dirs: Vec<Value> = entries
        .into_iter()
        .take(500)
        .map(|(name, path)| json!({"name": name, "path": path}))
        .collect();
    let mut parent: Option<String> = None;
    for root in &roots {
        if current == *root {
            break;
        }
        if current.starts_with(root) {
            parent = current
                .parent()
                .map(|p| p.to_string_lossy().to_string());
            break;
        }
    }
    let in_root = roots.iter().any(|root| *root == current);
    let root_texts: Vec<String> = roots
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    json_ok(json!({
        "ok": true,
        "roots": root_texts,
        "path": current.to_string_lossy(),
        "parent": parent,
        "dirs": dirs,
        "inRoot": in_root,
    }))
}

async fn automation_save(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    match state.scheduler.save(&map, None) {
        Ok(task) => {
            let verb = if py_truthy(map.get("id")) {
                "已保存"
            } else {
                "已新建"
            };
            let name = task.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let interval = task
                .get("interval_minutes")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let message = format!("{verb}「{name}」，{interval} 分钟一轮");
            json_ok(automation_payload(&state, &message))
        }
        Err(SchedError::NotFound(msg)) => detail(404, msg),
        Err(SchedError::Invalid(msg)) => detail(400, msg),
    }
}

async fn automation_delete(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let id = py_str_or_empty(map.get("id")).trim().to_string();
    if id.is_empty() {
        return detail(400, "缺少任务 id");
    }
    if !state.scheduler.remove(&id) {
        return detail(404, "这条任务已经不在列表里了");
    }
    json_ok(automation_payload(&state, "任务已删除"))
}

async fn automation_toggle(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let id = py_str_or_empty(map.get("id")).trim().to_string();
    if id.is_empty() {
        return detail(400, "缺少任务 id");
    }
    let enabled = map
        .get("enabled")
        .map(|v| py_truthy(Some(v)))
        .unwrap_or(true);
    match state.scheduler.set_enabled(&id, enabled) {
        Ok(task) => {
            let name = task.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let on = task
                .get("enabled")
                .map(|v| py_truthy(Some(v)))
                .unwrap_or(enabled);
            let message = format!("「{name}」已{}", if on { "启用" } else { "停用" });
            json_ok(automation_payload(&state, &message))
        }
        Err(SchedError::NotFound(msg)) | Err(SchedError::Invalid(msg)) => detail(404, msg),
    }
}

async fn automation_run(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let id = py_str_or_empty(map.get("id")).trim().to_string();
    if id.is_empty() {
        return detail(400, "缺少任务 id");
    }
    match state.scheduler.run_now(&id, "网页手动") {
        Ok(result) => {
            let message = result
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut out = automation_payload(&state, &message);
            if let Some(obj) = out.as_object_mut() {
                obj.insert(
                    "started".into(),
                    json!(result.get("started").map(|v| py_truthy(Some(v))).unwrap_or(false)),
                );
                obj.insert(
                    "ok".into(),
                    json!(result.get("ok").map(|v| py_truthy(Some(v))).unwrap_or(false)),
                );
            }
            json_ok(out)
        }
        Err(SchedError::NotFound(msg)) | Err(SchedError::Invalid(msg)) => detail(404, msg),
    }
}

async fn automation_autostart(State(state): State<AppState>, body: Bytes) -> Response {
    let map = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let enabled = map
        .get("enabled")
        .map(|v| py_truthy(Some(v)))
        .unwrap_or(false);
    let note = match state.scheduler.set_autostart(enabled) {
        Ok(_) => "容器启动后会先跑一轮整库".to_string(),
        Err(exc) => format!("本次运行已生效，但写配置文件失败：{exc}"),
    };
    log_info(
        "web",
        &format!(
            "开关「容器启动后先跑一轮」：{}",
            if enabled { "开" } else { "关" }
        ),
    );
    json_ok(automation_payload(&state, &note))
}

// ---------- 配置与设置 ----------

/// `GET /api/config` 的密钥打码：长度大于 12 留前 6 后 4，否则只说已配置。
fn mask_api_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() > 12 {
        let head: String = chars[..6].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}…{tail}")
    } else if chars.is_empty() {
        String::new()
    } else {
        "已配置".to_string()
    }
}

fn json_truthy(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(v) => py_truthy(Some(v)),
        None => default,
    }
}

fn as_int_range(value: &Value, low: i64, high: i64, label: &str) -> Result<i64, ApiError> {
    let number: Option<i64> = match value {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    let Some(number) = number else {
        return Err(ApiError::new(400, format!("{label}要填整数")));
    };
    if number < low || number > high {
        return Err(ApiError::new(
            400,
            format!("{label}需在 {low}–{high} 之间"),
        ));
    }
    Ok(number)
}

/// 给前端的服务器配置：密钥不回传明文，只告诉有没有配过。
fn server_public(server: &ServerConfig) -> Value {
    json!({
        "name": server.name,
        "type": server.r#type,
        "enabled": server.enabled,
        "url": server.url,
        "api_key": "",
        "has_key": !server.api_key.is_empty(),
        "timeout": server.timeout,
        "path_map": server.path_map,
        "refresh_after": server.refresh_after,
        "verify_after": server.verify_after,
        "scan_after": server.scan_after,
        "insecure": server.insecure,
    })
}

async fn show_config(State(state): State<AppState>) -> Response {
    let cfg = state.cfg.load();
    let mut data = serde_json::to_value(cfg.as_ref()).unwrap_or_else(|_| json!({}));
    if let Some(obj) = data.as_object_mut() {
        obj.insert(
            "source".into(),
            match cfg.source.as_ref() {
                Some(path) => json!(path.to_string_lossy()),
                None => Value::Null,
            },
        );
        obj.insert("migration_notes".into(), json!(cfg.migration_notes));
    }
    if let Some(servers) = data.get_mut("servers").and_then(|v| v.as_array_mut()) {
        for server in servers {
            if let Some(obj) = server.as_object_mut() {
                let key = obj
                    .get("api_key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                obj.insert("api_key".into(), json!(mask_api_key(&key)));
            }
        }
    }
    // 直链刷新钩子的令牌也是密钥，别顺着配置接口漏到浏览器
    if let Some(token) = data.pointer_mut("/links/refresh_token") {
        let configured = token
            .as_str()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if configured {
            *token = json!("已配置");
        }
    }
    json_ok(data)
}

fn settings_payload(state: &AppState, cfg: &Config) -> Value {
    let config_file = cfg
        .source
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| DEFAULT_CONFIG_PATH.to_string());
    let config_exists = cfg
        .source
        .as_ref()
        .map(|p| p.is_file())
        .unwrap_or(false);
    let mut host_map = Map::new();
    for (k, v) in &cfg.links.host_map {
        host_map.insert(k.clone(), json!(v));
    }
    json!({
        "ok": true,
        "config_file": config_file,
        "config_exists": config_exists,
        "scan": {
            "roots": cfg.scan.roots,
            "recursive": cfg.scan.recursive,
            "concurrency": cfg.scan.concurrency,
            "timeout": cfg.scan.timeout,
            "probe_timeout": cfg.scan.probe_timeout,
            "mode": cfg.scan.mode,
            "autostart": cfg.scan.autostart,
            "interval_minutes": cfg.scan.interval_minutes,
            "schedule_mode": cfg.scan.schedule_mode,
        },
        "scrape": {
            "frames": cfg.scrape.frames,
            "poster_mode": cfg.scrape.poster.mode,
            "overwrite": cfg.scrape.overwrite,
            "jpeg_quality": cfg.scrape.jpeg_quality,
            "write_nfo": cfg.scrape.write_nfo,
            "write_poster": cfg.scrape.write_poster,
            "write_fanart": cfg.scrape.write_fanart,
            "thumb": cfg.scrape.thumb.enabled,
            "images": cfg.image_summary(),
        },
        "links": {
            "enabled": cfg.links.enabled,
            "max_inflight": cfg.links.max_inflight,
            "per_host_inflight": cfg.links.per_host_inflight,
            "rate_per_minute": cfg.links.rate_per_minute,
            "min_gap_ms": cfg.links.min_gap_ms,
            "batch_size": cfg.links.batch_size,
            "retry_base_seconds": cfg.links.retry_base_seconds,
            "retry_max_attempts": cfg.links.retry_max_attempts,
            "link_ttl_minutes": cfg.links.link_ttl_minutes,
            "host_map": host_map,
        },
        "servers": cfg.servers.iter().map(server_public).collect::<Vec<_>>(),
        "account": {
            "username": state.auth.username(),
            "auth_enabled": cfg.web.auth.enabled,
            "session_hours": state.auth.session_hours(),
            "default_password": state.auth.default_password(),
        },
    })
}

async fn show_settings(State(state): State<AppState>) -> Response {
    let cfg = state.cfg.load();
    json_ok(settings_payload(&state, &cfg))
}

fn normalize_abs_path(text: &str) -> String {
    let mut out = PathBuf::new();
    for comp in Path::new(text).components() {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        text.to_string()
    } else {
        out.to_string_lossy().to_string()
    }
}

/// 把提交的服务器列表整理成配置里的结构；留空的密钥沿用旧值。
fn parse_settings_servers(
    raw_servers: &[Value],
    old_servers: &[ServerConfig],
) -> Result<Vec<ServerConfig>, ApiError> {
    let mut fresh: Vec<ServerConfig> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, item) in raw_servers.iter().enumerate() {
        let Some(item) = item.as_object() else {
            continue;
        };
        let raw_kind = py_str_or_empty(item.get("type")).trim().to_lowercase();
        let kind = match raw_kind.as_str() {
            "jellyfin" | "emby" | "auto" => raw_kind,
            _ => "auto".to_string(),
        };
        let mut name = py_str_or_empty(item.get("name")).trim().to_string();
        if name.is_empty() {
            name = format!("{kind}-{}", index + 1);
        }
        if seen.contains(&name) {
            name = format!("{name}-{}", index + 1);
        }
        seen.insert(name.clone());

        let url = py_str_or_empty(item.get("url"))
            .trim()
            .trim_end_matches('/')
            .to_string();
        let mut key = py_str_or_empty(item.get("api_key")).trim().to_string();
        if key.is_empty() {
            if let Some(old) = old_servers.iter().find(|s| s.name == name) {
                key = old.api_key.clone(); // 留空表示沿用原来的密钥
            }
        }
        let enabled = json_truthy(item.get("enabled"), false);
        if enabled && (url.is_empty() || key.is_empty()) {
            return Err(ApiError::new(
                400,
                format!("「{name}」已启用，地址和 API 密钥都要填"),
            ));
        }
        if !url.is_empty() {
            let low = url.to_lowercase();
            if !(low.starts_with("http://") || low.starts_with("https://")) {
                return Err(ApiError::new(
                    400,
                    format!("「{name}」的地址要以 http:// 或 https:// 开头"),
                ));
            }
        }
        let mut path_map = std::collections::BTreeMap::new();
        match item.get("path_map") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (k, v) in map {
                    let src = k.trim().to_string();
                    if src.is_empty() {
                        continue;
                    }
                    path_map.insert(src, py_str_or_empty(Some(v)).trim().to_string());
                }
            }
            Some(Value::String(s)) if s.is_empty() => {}
            Some(Value::Array(a)) if a.is_empty() => {}
            _ => {
                return Err(ApiError::new(
                    400,
                    format!("「{name}」的路径映射格式不对"),
                ));
            }
        }
        let timeout_value = match item.get("timeout") {
            Some(v) if py_truthy(Some(v)) => v.clone(),
            _ => json!(30),
        };
        let timeout = as_int_range(&timeout_value, 5, 300, &format!("「{name}」的超时"))?;
        fresh.push(ServerConfig {
            name,
            r#type: kind,
            enabled,
            url,
            api_key: key,
            timeout,
            path_map,
            refresh_after: json_truthy(item.get("refresh_after"), true),
            verify_after: json_truthy(item.get("verify_after"), true),
            scan_after: json_truthy(item.get("scan_after"), false),
            insecure: json_truthy(item.get("insecure"), false),
        });
    }
    Ok(fresh)
}

/// 把设置页提交的内容逐项校验后写进 draft；任何一项不合法都整单拒绝，
/// 返回 400，调用方不会替换正在使用的配置。
fn apply_settings(
    draft: &mut Config,
    current: &Config,
    data: &Map<String, Value>,
) -> Result<(), ApiError> {
    let scan = data
        .get("scan")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let scrape = data
        .get("scrape")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    // ---- 扫描 ----
    if let Some(raw_roots) = scan.get("roots") {
        let items: Vec<String> = match raw_roots {
            Value::String(text) => text.lines().map(|s| s.to_string()).collect(),
            Value::Array(values) => values
                .iter()
                .map(|v| py_str_or_empty(Some(v)))
                .collect(),
            _ => Vec::new(),
        };
        let mut cleaned: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for item in items {
            let text = item.trim().to_string();
            if text.is_empty() {
                continue;
            }
            if !Path::new(&text).is_absolute() {
                return Err(ApiError::new(
                    400,
                    format!("媒体库目录要写容器内的绝对路径：{text}"),
                ));
            }
            let normalized = normalize_abs_path(&text);
            if seen.insert(normalized.clone()) {
                cleaned.push(normalized);
            }
        }
        if cleaned.is_empty() {
            return Err(ApiError::new(400, "至少要保留一个媒体库目录"));
        }
        draft.scan.roots = cleaned;
    }
    if let Some(v) = scan.get("recursive") {
        draft.scan.recursive = py_truthy(Some(v));
    }
    if let Some(v) = scan.get("autostart") {
        draft.scan.autostart = py_truthy(Some(v));
    }
    if let Some(v) = scan.get("schedule_mode") {
        let mode = py_str_or_empty(Some(v)).to_lowercase();
        if mode != "incremental" && mode != "full" {
            return Err(ApiError::new(400, "定时执行方式只能是 incremental / full"));
        }
        draft.scan.schedule_mode = mode;
    }
    if let Some(v) = scan.get("mode") {
        let mode = py_str_or_empty(Some(v)).to_lowercase();
        if !matches!(mode.as_str(), "auto" | "full" | "incremental" | "manual") {
            return Err(ApiError::new(
                400,
                "扫描模式只能是 auto / full / incremental / manual",
            ));
        }
        draft.scan.mode = mode;
    }
    for (key, low, high, label) in [
        ("concurrency", 1, 16, "并发数"),
        ("timeout", 30, 3600, "单个任务超时"),
        ("probe_timeout", 5, 600, "探测超时"),
        ("interval_minutes", 0, 10080, "定时间隔"),
    ] {
        if let Some(v) = scan.get(key) {
            let number = as_int_range(v, low, high, label)?;
            match key {
                "concurrency" => draft.scan.concurrency = number,
                "timeout" => draft.scan.timeout = number,
                "probe_timeout" => draft.scan.probe_timeout = number,
                "interval_minutes" => draft.scan.interval_minutes = number,
                _ => {}
            }
        }
    }

    // ---- 刮削 ----
    if let Some(v) = scrape.get("frames") {
        draft.scrape.frames = as_int_range(v, 1, 10, "采样帧数")?;
    }
    if let Some(v) = scrape.get("poster_mode") {
        let mode = py_str_or_empty(Some(v)).to_lowercase();
        if !matches!(mode.as_str(), "crop" | "blur" | "gradient") {
            return Err(ApiError::new(400, "海报模式只能是 crop / blur / gradient"));
        }
        draft.scrape.poster.mode = mode;
        // 手动选过就不再被「旧默认值迁移」覆盖
        draft.scrape.poster.mode_explicit = true;
    }
    if let Some(v) = scrape.get("overwrite") {
        let overwrite = py_str_or_empty(Some(v)).to_lowercase();
        if overwrite != "missing" && overwrite != "always" {
            return Err(ApiError::new(400, "覆盖策略只能是 missing / always"));
        }
        draft.scrape.overwrite = overwrite;
    }
    if let Some(v) = scrape.get("jpeg_quality") {
        draft.scrape.jpeg_quality = as_int_range(v, 60, 100, "JPEG 质量")?;
    }
    for (key, target) in [
        ("write_nfo", 0usize),
        ("write_poster", 1usize),
        ("write_fanart", 2usize),
    ] {
        if let Some(v) = scrape.get(key) {
            let flag = py_truthy(Some(v));
            match target {
                0 => draft.scrape.write_nfo = flag,
                1 => draft.scrape.write_poster = flag,
                2 => draft.scrape.write_fanart = flag,
                _ => {}
            }
        }
    }
    if let Some(v) = scrape.get("thumb") {
        draft.scrape.thumb.enabled = py_truthy(Some(v));
        draft.scrape.thumb.enabled_explicit = true;
    }

    // ---- 媒体服务器 ----
    if let Some(raw_servers) = data.get("servers") {
        if !raw_servers.is_null() {
            let Value::Array(items) = raw_servers else {
                return Err(ApiError::new(400, "servers 应该是列表"));
            };
            draft.servers = parse_settings_servers(items, &current.servers)?;
        }
    }

    // ---- 115 连接节奏 ----
    if let Some(Value::Object(raw_links)) = data.get("links") {
        if let Some(v) = raw_links.get("enabled") {
            draft.links.enabled = py_truthy(Some(v));
        }
        for (key, low, high, label) in [
            ("max_inflight", 1, 64, "网盘全局并发"),
            ("per_host_inflight", 1, 64, "单域名并发"),
            ("min_gap_ms", 0, 60000, "请求最小间隔"),
            ("batch_size", 1, 10000, "单轮在途任务数"),
            ("retry_max_attempts", 0, 100, "最大重试次数"),
            ("link_ttl_minutes", 1, 100000, "直链有效期"),
        ] {
            if let Some(v) = raw_links.get(key) {
                let number = as_int_range(v, low, high, label)?;
                match key {
                    "max_inflight" => draft.links.max_inflight = number,
                    "per_host_inflight" => draft.links.per_host_inflight = number,
                    "min_gap_ms" => draft.links.min_gap_ms = number,
                    "batch_size" => draft.links.batch_size = number,
                    "retry_max_attempts" => draft.links.retry_max_attempts = number,
                    "link_ttl_minutes" => draft.links.link_ttl_minutes = number,
                    _ => {}
                }
            }
        }
        if let Some(v) = raw_links.get("rate_per_minute") {
            draft.links.rate_per_minute =
                as_int_range(v, 1, 100000, "每分钟请求数")? as f64;
        }
        if let Some(v) = raw_links.get("retry_base_seconds") {
            draft.links.retry_base_seconds =
                as_int_range(v, 1, 86400, "重试基准间隔")? as f64;
        }
        if let Some(raw_map) = raw_links.get("host_map") {
            match raw_map {
                Value::Object(map) => {
                    let mut cleaned = std::collections::BTreeMap::new();
                    for (k, v) in map {
                        let src = k.trim().to_lowercase();
                        let dst = py_str_or_empty(Some(v)).trim().to_string();
                        if !src.is_empty() && !dst.is_empty() && !src.contains("://") {
                            cleaned.insert(src, dst);
                        }
                    }
                    draft.links.host_map = cleaned;
                }
                Value::Null => draft.links.host_map.clear(),
                Value::String(s) if s.is_empty() => draft.links.host_map.clear(),
                Value::Array(a) if a.is_empty() => draft.links.host_map.clear(),
                _ => {}
            }
        }
    }

    Ok(())
}

async fn save_settings(State(state): State<AppState>, body: Bytes) -> Response {
    let data = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let current = state.cfg.load();
    let mut draft = (*current).clone();
    let prev_poster_mode = draft.scrape.poster.mode.clone();
    if let Err(err) = apply_settings(&mut draft, &current, &data) {
        return err.into_response();
    }
    let notes = draft.validate();

    // 先写文件（成功后 draft.source 指向落盘路径），再把新配置换进共享句柄；
    // 写文件失败也照样生效，只是在返回文案里说明。
    let save_result = draft.save(None);
    state.cfg.replace(draft.clone());

    // 参数改完立刻作用于运行中的各组件，不用重启
    links::configure(&draft, Some(Arc::clone(&state.store)));
    state.servers.reset_cache();
    state.scheduler.reconfigure(true);

    let mut message = match save_result {
        Ok(target) => {
            log_info(
                "web",
                &format!("设置已保存并生效：{}", target.display()),
            );
            "设置已保存并立即生效".to_string()
        }
        Err(exc) => {
            log_error("web", &format!("设置写回文件失败：{exc}"));
            format!("设置已在本次运行生效，但写文件失败：{exc}")
        }
    };
    if draft.scrape.poster.mode != prev_poster_mode {
        message.push_str(&format!(
            "；海报模式已改成 {}，已生成的海报不会自动重画——到「文件管理」勾上要换的目录点「开始重刮」",
            draft.scrape.poster.mode
        ));
    }

    let mut result = settings_payload(&state, &draft);
    if let Some(obj) = result.as_object_mut() {
        obj.insert("schedule".into(), state.scheduler.status());
        obj.insert("message".into(), json!(message));
        obj.insert("notes".into(), json!(notes));
    }
    json_ok(result)
}

// ---------- 日志页 ----------

/// `GET /api/logs?limit=&level=&q=&since=`：内存环形缓冲尾部。
async fn logs_ring(
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let params = match query {
        Ok(Query(p)) => p,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let limit = match params.get("limit") {
        None => 200,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) if (1..=1000).contains(&v) => v as usize,
            _ => return detail(422, "limit 需在 1 到 1000 之间"),
        },
    };
    let since = match params.get("since") {
        None => 0u64,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) if v >= 0 => v as u64,
            _ => return detail(422, "since 需大于等于 0"),
        },
    };
    let level = params.get("level").cloned().unwrap_or_else(|| "DEBUG".to_string());
    let keyword = params.get("q").cloned().unwrap_or_default();
    let entries = ring_tail(limit, &level, &keyword, since);
    json_ok(json!({"logs": entries, "last_id": log_last_id()}))
}

/// `GET /api/logs/file?limit=`：读日志文件末尾，内存缓冲被刷掉之后还能查。
async fn log_file_tail(
    State(state): State<AppState>,
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let params = match query {
        Ok(Query(p)) => p,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let limit = match params.get("limit") {
        None => 300,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) if (1..=2000).contains(&v) => v as usize,
            _ => return detail(422, "limit 需在 1 到 2000 之间"),
        },
    };
    let path_text = state
        .log_files
        .main
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let lines = tail_file(state.log_files.main.as_deref(), limit);
    json_ok(json!({"path": path_text, "lines": lines}))
}

fn content_disposition(filename: &str) -> String {
    let ascii: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_control() && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if ascii == filename {
        format!("attachment; filename=\"{filename}\"")
    } else {
        format!(
            "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
            percent_quote(filename)
        )
    }
}

/// `GET /api/logs/download?which=main|errors`：下载日志文件。
async fn logs_download(
    State(state): State<AppState>,
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let params = match query {
        Ok(Query(p)) => p,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let which = params.get("which").map(|s| s.as_str()).unwrap_or("main");
    let path = if which == "errors" {
        state.log_files.errors.clone()
    } else {
        state.log_files.main.clone()
    };
    let Some(path) = path else {
        return detail(404, "日志文件不存在（可能 log.dir 未配置或还没写）");
    };
    if !path.is_file() {
        return detail(404, "日志文件不存在（可能 log.dir 未配置或还没写）");
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return detail(404, "日志文件不存在（可能 log.dir 未配置或还没写）"),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "log.txt".to_string());
    let mut res = bytes.into_response();
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&content_disposition(&name)) {
        res.headers_mut().insert(CONTENT_DISPOSITION, value);
    }
    res
}

// ---------- 文件管理：目录列表 / 展开 / 删除产物 ----------

const FOLDER_ART_SET: [&str; 3] = ["folder.jpg", "poster.jpg", "cover.jpg"];
const DIR_SUMMARY_LIMIT: i64 = 5000;

fn skip_dir_name(name: &str) -> bool {
    name.starts_with('.') || folderart::SKIP_DIR_NAMES.contains(&name)
}

fn meta_mtime(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round_ties_even() / 10.0
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round_ties_even() / 1000.0
}

fn clean_abs_path(raw: &str) -> String {
    match std::fs::canonicalize(raw) {
        Ok(resolved) => strip_verbatim(&resolved.to_string_lossy()),
        Err(_) => abs_path_string(raw),
    }
}

/// 数一遍目录（含子目录）里的 strm，算出刮过几个、有没有文件夹封面。
fn dir_summary(directory: &Path, wanted: &HashSet<String>) -> Value {
    let mut total = 0i64;
    let mut scraped = 0i64;
    let mut poster = 0i64;
    let mut own = 0i64;
    let mut art = 0i64;
    let mut subs_n = 0i64;
    let mut stack: Vec<PathBuf> = vec![directory.to_path_buf()];
    while !stack.is_empty() && total < DIR_SUMMARY_LIMIT {
        let current = stack.pop().unwrap();
        let mut names: HashSet<String> = HashSet::new();
        let mut subs: Vec<PathBuf> = Vec::new();
        let rd = match std::fs::read_dir(&current) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_dir = match entry.file_type() {
                Ok(t) => t.is_dir(),
                Err(_) => continue,
            };
            if is_dir {
                if !skip_dir_name(&name) {
                    subs.push(entry.path());
                }
            } else {
                names.insert(name.to_lowercase());
            }
        }
        let is_top = current == directory;
        stack.extend(subs.iter().cloned());

        let mut here = 0i64;
        for name in &names {
            if IGNORED_NAMES.contains(&name.as_str()) || !is_media_file(name, wanted) {
                continue;
            }
            here += 1;
            total += 1;
            let stem = name.rsplit_once('.').map(|(a, _)| a).unwrap_or(name.as_str());
            let poster_name = format!("{stem}-poster.jpg");
            if names.contains(&poster_name) {
                poster += 1;
            }
            if names.contains(&format!("{stem}.nfo"))
                || names.contains(&poster_name)
                || names.contains(&format!("{stem}-fanart.jpg"))
            {
                scraped += 1;
            }
            if total >= DIR_SUMMARY_LIMIT {
                break;
            }
        }
        if is_top {
            own = here;
            art = if names
                .iter()
                .any(|n| FOLDER_ART_SET.contains(&n.as_str()))
            {
                1
            } else {
                0
            };
            subs_n = subs.len() as i64;
        }
    }
    json!({
        "count": total,
        "scraped": scraped,
        "poster": poster,
        "own": own,
        "art": art,
        "subs": subs_n,
    })
}

#[derive(Clone)]
struct FileListEntry {
    path: String,
    name: String,
    is_dir: bool,
    size: i64,
    mtime: f64,
}

fn compare_file_entries(a: &FileListEntry, b: &FileListEntry, sort: &str) -> std::cmp::Ordering {
    match sort {
        "size" => a
            .size
            .cmp(&b.size)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        "added" => a
            .mtime
            .total_cmp(&b.mtime)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    }
}

/// `GET /api/files?path=&q=&limit=&sort=&order=`：文件管理里的目录浏览。
async fn files_list(
    State(state): State<AppState>,
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let params = match query {
        Ok(Query(p)) => p,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let limit = match params.get("limit") {
        None => 500usize,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) if (1..=2000).contains(&v) => v as usize,
            _ => return detail(422, "limit 需在 1 到 2000 之间"),
        },
    };
    let cfg = state.cfg.load();
    let roots = folderart::resolved_roots(&cfg);
    if roots.is_empty() {
        return json_ok(json!({
            "ok": false,
            "path": "",
            "parent": Value::Null,
            "roots": [],
            "breadcrumb": [],
            "dirs": [],
            "files": [],
            "truncated": false,
            "message": "扫描目录都不存在，检查 docker volume 挂载",
        }));
    }
    let raw_path = params.get("path").map(|s| s.as_str()).unwrap_or("");
    let current = if !raw_path.trim().is_empty() {
        match resolved_within_roots(&cfg, raw_path) {
            Ok(p) => p,
            Err(err) => return err.into_response(),
        }
    } else {
        roots[0].clone()
    };
    if !current.is_dir() {
        return detail(404, "目录不存在");
    }
    let current_text = current.to_string_lossy().to_string();

    // 面包屑：从命中的扫描根往下拼
    let mut breadcrumb: Vec<Value> = Vec::new();
    let mut parent: Option<String> = None;
    for root in &roots {
        if let Ok(rel) = current.strip_prefix(root) {
            let root_text = root.to_string_lossy().to_string();
            let root_name = root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| root_text.clone());
            breadcrumb.push(json!({"name": root_name, "path": root_text}));
            let mut cursor = root.clone();
            for part in rel.components() {
                cursor = cursor.join(part.as_os_str());
                breadcrumb.push(json!({
                    "name": part.as_os_str().to_string_lossy(),
                    "path": cursor.to_string_lossy(),
                }));
            }
            break;
        }
    }
    if !breadcrumb.is_empty() && breadcrumb.len() > 1 {
        parent = current.parent().map(|p| p.to_string_lossy().to_string());
    }

    let wanted = wanted_extensions(&cfg.scan.extensions);
    let root_keys: Vec<String> = roots
        .iter()
        .map(|r| norm_path_key(&r.to_string_lossy()))
        .collect();
    let keyword = params
        .get("q")
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    let sort = params.get("sort").cloned().unwrap_or_else(|| "added".to_string());
    let order = params.get("order").cloned().unwrap_or_else(|| "desc".to_string());
    let pins = state.store.folder_art_map().unwrap_or_default();

    let rd = match std::fs::read_dir(&current) {
        Ok(rd) => rd,
        Err(exc) => return detail(500, format!("读取目录失败：{exc}")),
    };
    let mut infos: Vec<FileListEntry> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = match entry.file_type() {
            Ok(t) => t.is_dir(),
            Err(_) => continue,
        };
        if is_dir && skip_dir_name(&name) {
            continue;
        }
        if !is_dir
            && (IGNORED_NAMES.contains(&name.to_lowercase().as_str())
                || !is_media_file(&name, &wanted))
        {
            continue;
        }
        if !keyword.is_empty() && !name.to_lowercase().contains(&keyword) {
            continue;
        }
        let path = entry.path().to_string_lossy().to_string();
        let (size, mtime) = match entry.metadata() {
            Ok(meta) => (meta.len() as i64, round1(meta_mtime(&meta))),
            Err(_) => (0, 0.0),
        };
        infos.push(FileListEntry {
            path,
            name,
            is_dir,
            size,
            mtime,
        });
    }

    let descending = order.to_lowercase() == "desc";
    let mut dirs_json: Vec<Value> = Vec::new();
    let mut file_rows: Vec<FileListEntry> = Vec::new();
    let mut truncated = false;
    for group in [true, false] {
        let mut part: Vec<FileListEntry> = infos
            .iter()
            .filter(|i| i.is_dir == group)
            .cloned()
            .collect();
        part.sort_by(|a, b| {
            let ord = compare_file_entries(a, b, &sort);
            if descending {
                ord.reverse()
            } else {
                ord
            }
        });
        if group {
            for info in part {
                let summary = dir_summary(Path::new(&info.path), &wanted);
                let pin = pins
                    .get(&norm_path_key(&info.path))
                    .cloned()
                    .unwrap_or_default();
                let depth = dir_depth(&root_keys, &info.path);
                dirs_json.push(json!({
                    "name": info.name,
                    "path": info.path,
                    "count": summary["count"],
                    "scraped": summary["scraped"],
                    "poster": summary["poster"],
                    "own": summary["own"],
                    "art": summary["art"],
                    "subs": summary["subs"],
                    "depth": depth,
                    "pinned": if pin.is_empty() { 0 } else { 1 },
                    "pin_name": if pin.is_empty() { String::new() } else { basename(&pin) },
                    "mtime": info.mtime,
                }));
            }
            continue;
        }
        for info in part {
            if file_rows.len() >= limit {
                truncated = true;
                break;
            }
            file_rows.push(info);
        }
    }

    let paths: Vec<String> = file_rows.iter().map(|r| r.path.clone()).collect();
    let status_map = state.store.get_many(&paths).unwrap_or_default();
    let file_depth = dir_depth(&root_keys, &current_text);
    let file_art = dir_has_folder_art(&current);
    let file_pin = pins
        .get(&norm_path_key(&current_text))
        .cloned()
        .unwrap_or_default();
    let files_json: Vec<Value> = file_rows
        .iter()
        .map(|row| {
            let item = status_map.get(&row.path);
            let arts = artifacts(&build_target(Path::new(&row.path)));
            json!({
                "path": row.path,
                "name": row.name,
                "size": row.size,
                "mtime": row.mtime,
                "status": item.map(|i| i.status.clone()).unwrap_or_else(|| "new".to_string()),
                "reason": item.map(|i| i.reason.clone()).unwrap_or_default(),
                "title": item.map(|i| i.title.clone()).unwrap_or_default(),
                "duration": item.map(|i| round_to(i.duration, 1)).unwrap_or(0.0),
                "frame_at": item.map(|i| round_to(i.frame_at, 2)).unwrap_or(0.0),
                "dir_depth": file_depth,
                "folder_art": file_art,
                "folder_pin": if file_pin.is_empty() { 0 } else { 1 },
                "pin_name": if file_pin.is_empty() { String::new() } else { basename(&file_pin) },
                "artifacts": arts,
            })
        })
        .collect();

    json_ok(json!({
        "ok": true,
        "path": current_text,
        "parent": parent,
        "roots": roots.iter().map(|r| r.to_string_lossy().to_string()).collect::<Vec<_>>(),
        "breadcrumb": breadcrumb,
        "dirs": dirs_json,
        "files": files_json,
        "truncated": truncated,
    }))
}

fn payload_string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| py_str_or_empty(Some(v)).trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// `POST /api/files/expand`：把一个目录展开成里面的 strm 路径列表。
async fn files_expand(State(state): State<AppState>, body: Bytes) -> Response {
    let data = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let raw_dirs = payload_string_list(data.get("dirs"));
    if raw_dirs.is_empty() {
        return detail(400, "没有选中目录");
    }
    let recursive = json_truthy(data.get("recursive"), true);
    let limit: usize = match data.get("limit") {
        Some(v) if py_truthy(Some(v)) => {
            let n = match v {
                Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                Value::Bool(_) => Some(1),
                _ => None,
            };
            match n {
                Some(n) if n > 0 => n as usize,
                _ => 5000,
            }
        }
        _ => 5000,
    };
    let cfg = state.cfg.load();
    let wanted = wanted_extensions(&cfg.scan.extensions);
    let mut per: Vec<(String, Vec<String>)> = Vec::new();
    let mut per_index: HashMap<String, usize> = HashMap::new();
    let mut total = 0usize;
    let mut truncated = false;
    let mut errors: Vec<String> = Vec::new();

    for raw in &raw_dirs {
        let directory = match resolved_within_roots(&cfg, raw) {
            Ok(dir) => dir,
            Err(err) => {
                errors.push(format!("{raw}：{}", err.message));
                continue;
            }
        };
        if !directory.is_dir() {
            errors.push(format!("{raw}：不是目录"));
            continue;
        }
        let mut found: Vec<String> = Vec::new();
        if recursive {
            let mut stack: Vec<PathBuf> = vec![directory.clone()];
            while !stack.is_empty() && found.len() < limit {
                let current = stack.pop().unwrap();
                let rd = match std::fs::read_dir(&current) {
                    Ok(rd) => rd,
                    Err(_) => continue,
                };
                for entry in rd.flatten() {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().to_string();
                    if path.is_dir() {
                        if !skip_dir_name(&name) {
                            stack.push(path);
                        }
                        continue;
                    }
                    if !IGNORED_NAMES.contains(&name.to_lowercase().as_str())
                        && is_media_file(&name, &wanted)
                    {
                        found.push(path.to_string_lossy().to_string());
                    }
                }
                if found.len() >= limit {
                    truncated = true;
                    break;
                }
            }
        } else {
            let rd = match std::fs::read_dir(&directory) {
                Ok(rd) => rd,
                Err(exc) => {
                    errors.push(format!("{raw}：读取失败 {exc}"));
                    continue;
                }
            };
            for entry in rd.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if path.is_file()
                    && !IGNORED_NAMES.contains(&name.to_lowercase().as_str())
                    && is_media_file(&name, &wanted)
                {
                    found.push(path.to_string_lossy().to_string());
                }
            }
        }
        found.sort();
        total += found.len();
        match per_index.get(raw) {
            Some(&idx) => per[idx].1 = found,
            None => {
                per_index.insert(raw.clone(), per.len());
                per.push((raw.clone(), found));
            }
        }
    }

    let mut per_map = Map::new();
    let mut paths: Vec<String> = Vec::new();
    for (key, list) in &per {
        per_map.insert(key.clone(), json!(list));
        paths.extend(list.iter().cloned());
    }
    let message = if errors.is_empty() {
        format!("展开 {} 个目录，共 {total} 个 strm", per.len())
    } else {
        errors.join("；")
    };
    json_ok(json!({
        "ok": errors.is_empty() || total > 0,
        "per": per_map,
        "paths": paths,
        "count": total,
        "truncated": truncated,
        "message": message,
    }))
}

fn artifact_slot<'a>(target: &'a crate::media::Target, kind: &str) -> Option<&'a PathBuf> {
    match kind {
        "poster" => Some(&target.poster),
        "fanart" => Some(&target.fanart),
        "thumb" => Some(&target.thumb),
        "nfo" => Some(&target.nfo),
        _ => None,
    }
}

/// `POST /api/files/delete`：删除勾选文件的指定产物，并重置对应任务记录。
async fn files_delete(State(state): State<AppState>, body: Bytes) -> Response {
    let data = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let paths = payload_string_list(data.get("paths"));
    let kinds: Vec<String> = match data.get("what") {
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|k| matches!(*k, "poster" | "fanart" | "thumb" | "nfo"))
            .map(|k| k.to_string())
            .collect(),
        Some(Value::String(s)) if !s.is_empty() => Vec::new(),
        Some(v) if py_truthy(Some(v)) => Vec::new(),
        _ => ["poster", "fanart", "thumb", "nfo"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    };
    let reset = json_truthy(data.get("reset"), true);
    if paths.is_empty() {
        return detail(400, "没有选中文件");
    }
    if kinds.is_empty() {
        return detail(400, "没有选中要删除的产物类型");
    }
    let cfg = state.cfg.load();
    let mut removed = 0i64;
    let mut touched = 0i64;
    let mut errors: Vec<String> = Vec::new();
    let mut reset_paths: Vec<String> = Vec::new();
    for raw in &paths {
        let source = match resolved_within_roots(&cfg, raw) {
            Ok(p) => p,
            Err(err) => {
                errors.push(format!("{raw}：{}", err.message));
                continue;
            }
        };
        let target = build_target(&source);
        for kind in &kinds {
            let Some(path) = artifact_slot(&target, kind) else {
                continue;
            };
            if path.is_file() {
                match std::fs::remove_file(path) {
                    Ok(()) => removed += 1,
                    Err(exc) => {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        errors.push(format!("{name}：{exc}"));
                    }
                }
            }
        }
        if reset {
            reset_paths.push(source.to_string_lossy().to_string());
            touched += 1;
        }
    }
    if !reset_paths.is_empty() {
        let _ = state.store.reset_many(&reset_paths, None);
    }
    log_info(
        "web",
        &format!("文件管理：删除 {removed} 个产物，重置 {touched} 条记录"),
    );
    let mut message = format!("已删除 {removed} 个产物文件");
    if reset && touched > 0 {
        message.push_str(&format!("，{touched} 条记录已重置，下次开始任务会重新生成"));
    }
    if removed == 0 && errors.is_empty() {
        message = "选中的文件本来就没有这些产物".to_string();
    }
    json_ok(json!({
        "ok": errors.is_empty(),
        "message": message,
        "removed": removed,
        "reset": touched,
        "errors": errors.iter().take(5).collect::<Vec<_>>(),
    }))
}

/// `POST /api/files/scrape`：刮削勾选的文件。
///
/// 单个文件默认立即执行（不受批量队列影响）；勾选多个时交给后台队列统一
/// 处理。已经刮过且产物齐全的直接跳过，`force: true` 则覆盖重刮。
async fn files_scrape(State(state): State<AppState>, body: Bytes) -> Response {
    let data = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let paths = payload_string_list(data.get("paths"));
    let immediate = py_truthy(data.get("now"));
    let force = py_truthy(data.get("force"));
    if paths.is_empty() {
        return detail(400, "没有选中文件");
    }
    let cfg = state.cfg.load();
    let mut rejected = 0usize;
    let mut sources: Vec<PathBuf> = Vec::new();
    for raw in &paths {
        match resolved_within_roots(&cfg, raw) {
            Ok(p) => sources.push(p),
            Err(_) => rejected += 1,
        }
    }
    let mut rows: Vec<(String, i64, f64)> = Vec::new();
    let mut ready: Vec<String> = Vec::new();
    let mut queued: Vec<String> = Vec::new();
    for source in &sources {
        let meta = match std::fs::metadata(source) {
            Ok(m) => m,
            Err(_) => {
                rejected += 1;
                continue;
            }
        };
        if !meta.is_file() {
            rejected += 1;
            continue;
        }
        let text = source.to_string_lossy().to_string();
        let size = meta.len() as i64;
        let mtime = round3(meta_mtime(&meta));
        rows.push((text.clone(), size, mtime));
        let complete = if force {
            false
        } else {
            let target = build_target(source);
            let (done, _) = crate::media::product_state(
                &target,
                cfg.scrape.write_nfo,
                cfg.scrape.write_poster,
                cfg.scrape.write_fanart,
                cfg.scrape.thumb.enabled,
            );
            done
        };
        if complete {
            ready.push(text);
        } else {
            queued.push(text);
        }
    }
    let ready_set: HashSet<String> = ready.iter().cloned().collect();
    let known = state.store.get_many(&rows.iter().map(|r| r.0.clone()).collect::<Vec<_>>())
        .unwrap_or_default();
    let fresh_rows: Vec<(String, i64, f64)> = rows
        .iter()
        .filter(|r| ready_set.contains(&r.0) && !known.contains_key(&r.0))
        .cloned()
        .collect();
    let _ = state.store.ensure(&fresh_rows);
    let skip_paths: Vec<String> = ready
        .iter()
        .filter(|p| match known.get(*p) {
            None => true,
            Some(item) => item.status != "ok" && item.status != "skipped",
        })
        .cloned()
        .collect();
    let _ = state.store.mark_skipped_many(&skip_paths, "产物齐全，跳过");
    let _ = state.store.reset_many(&queued, None);

    let tail = if !ready.is_empty() {
        format!("，{} 个产物已齐全跳过", ready.len())
    } else {
        String::new()
    };
    if queued.is_empty() {
        if ready.is_empty() && rejected > 0 {
            return json_ok(json!({
                "ok": false,
                "started": false,
                "skipped": 0,
                "message": format!(
                    "选中的 {rejected} 个文件不在媒体库目录里（或已经被移动/删除），刷新列表再看"
                ),
            }));
        }
        return json_ok(json!({
            "ok": true,
            "started": false,
            "skipped": ready.len(),
            "message": format!(
                "选中的 {} 个文件产物都齐了，不用重刮（要覆盖旧图就点「开始重刮」）",
                ready.len()
            ),
        }));
    }

    if immediate || queued.len() == 1 {
        let started = state.runner.spawn_single(&queued, force);
        if started.is_empty() {
            return json_ok(json!({
                "ok": false,
                "started": false,
                "skipped": ready.len(),
                "message": "这个文件正在执行中，等它跑完",
            }));
        }
        let head = if force { "已开始重刮" } else { "已开始单独刮削" };
        return json_ok(json!({
            "ok": true,
            "started": true,
            "single": true,
            "skipped": ready.len(),
            "message": format!("{head} {} 个文件{tail}", started.len()),
        }));
    }

    if state.runner.busy() {
        let snap = state.runner.snapshot();
        let joined = state.runner.add_scope(&queued);
        let paused = snap.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
        let mode = snap.get("mode").and_then(|v| v.as_str()).unwrap_or("");
        let tip = if paused {
            "任务已暂停，点「继续任务」后处理"
        } else if joined || mode == "full" || mode == "incremental" {
            "当前任务会顺带处理"
        } else {
            "本轮正在收尾，等它停下再点「开始任务」"
        };
        return json_ok(json!({
            "ok": true,
            "started": false,
            "skipped": ready.len(),
            "message": format!("已加入队列 {} 个，{tip}{tail}", queued.len()),
        }));
    }
    state.runner.start(false, Some(queued.clone()), force, true);
    let head = if force {
        "已开始重刮选中的"
    } else {
        "已开始刮削选中的"
    };
    json_ok(json!({
        "ok": true,
        "started": true,
        "skipped": ready.len(),
        "message": format!("{head} {} 个文件{tail}", queued.len()),
    }))
}

// ---------- 任务列表：按文件夹分组 / 目录树 / 删除 ----------

#[derive(Clone)]
struct TreeGroup {
    path: String,
    name: String,
    total: i64,
    pending: i64,
    running: i64,
    ok: i64,
    skipped: i64,
    failed: i64,
    updated: f64,
    added: f64,
    done: i64,
    pct: i64,
    rel: String,
    depth: i64,
    folder_art: bool,
    pinned: i64,
    pin_name: String,
}

impl TreeGroup {
    fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "name": self.name,
            "total": self.total,
            "pending": self.pending,
            "running": self.running,
            "ok": self.ok,
            "skipped": self.skipped,
            "failed": self.failed,
            "updated": self.updated,
            "added": self.added,
            "done": self.done,
            "pct": self.pct,
            "rel": self.rel,
            "depth": self.depth,
            "folder_art": self.folder_art,
            "pinned": self.pinned,
            "pin_name": self.pin_name,
        })
    }
}

fn rel_under(root: &str, path: &str) -> Option<String> {
    if path == root {
        return None;
    }
    let key_path = norm_path_key(path);
    let key_root = norm_path_key(root);
    for sep in ['\\', '/'] {
        let prefix = format!("{key_root}{sep}");
        if key_path.starts_with(&prefix) && path.len() > key_root.len() + 1 {
            return Some(path[key_root.len() + 1..].to_string());
        }
    }
    None
}

fn decorate_groups(cfg: &Config, store: &StateStore, groups: Vec<DirGroup>) -> Vec<TreeGroup> {
    let mut roots: Vec<String> = cfg.scan.roots.iter().map(|r| clean_abs_path(r)).collect();
    roots.sort_by(|a, b| b.len().cmp(&a.len()));
    let root_paths = folderart::resolved_roots(cfg);
    let root_keys: Vec<String> = root_paths
        .iter()
        .map(|p| norm_path_key(&p.to_string_lossy()))
        .collect();
    let pins = store.folder_art_map().unwrap_or_default();
    groups
        .into_iter()
        .map(|g| {
            let mut rel = String::new();
            for root in &roots {
                if g.path == *root {
                    break;
                }
                if let Some(found) = rel_under(root, &g.path) {
                    if !found.is_empty() {
                        rel = found;
                        break;
                    }
                }
            }
            let depth = dir_depth(&root_keys, &g.path);
            let folder_art = if depth >= 2 {
                dir_has_folder_art(Path::new(&g.path))
            } else {
                true
            };
            let pin = pins
                .get(&norm_path_key(&g.path))
                .cloned()
                .unwrap_or_default();
            TreeGroup {
                rel,
                depth,
                folder_art,
                pinned: if pin.is_empty() { 0 } else { 1 },
                pin_name: if pin.is_empty() {
                    String::new()
                } else {
                    basename(&pin)
                },
                path: g.path,
                name: g.name,
                total: g.total,
                pending: g.pending,
                running: g.running,
                ok: g.ok,
                skipped: g.skipped,
                failed: g.failed,
                updated: g.updated,
                added: g.added,
                done: g.done,
                pct: g.pct,
            }
        })
        .collect()
}

fn owner_root(path: &str, rel: &str) -> String {
    if rel.is_empty() {
        return path.to_string();
    }
    if path.len() <= rel.len() {
        return String::new();
    }
    let cut = path.len() - rel.len() - 1;
    if cut > 0 {
        path[..cut].to_string()
    } else {
        String::new()
    }
}

fn under_root(path: &str, root: &str) -> bool {
    if root.is_empty() {
        return true;
    }
    let got = norm_path_key(path);
    let want = norm_path_key(root);
    if got == want {
        return true;
    }
    let sep = if cfg!(windows) { '\\' } else { '/' };
    got.starts_with(&format!("{want}{sep}")) || got.starts_with(&format!("{want}/"))
}

fn libs_of(cfg: &Config, groups: &[TreeGroup]) -> Vec<Value> {
    struct Lib {
        path: String,
        name: String,
        dirs: i64,
        total: i64,
        ok: i64,
        skipped: i64,
        failed: i64,
        pending: i64,
        running: i64,
        done: i64,
        pct: i64,
    }
    let root_paths = folderart::resolved_roots(cfg);
    let mut order_keys: HashMap<String, usize> = HashMap::new();
    let mut libs: Vec<Lib> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (i, root) in root_paths.iter().enumerate() {
        let path = root.to_string_lossy().to_string();
        let key = norm_path_key(&path);
        if !index.contains_key(&key) {
            index.insert(key.clone(), libs.len());
            order_keys.insert(key, i);
            libs.push(Lib {
                name: dir_label(&path),
                path,
                dirs: 0,
                total: 0,
                ok: 0,
                skipped: 0,
                failed: 0,
                pending: 0,
                running: 0,
                done: 0,
                pct: 0,
            });
        }
    }
    for group in groups {
        let owner = owner_root(&group.path, &group.rel);
        let key = norm_path_key(&owner);
        let idx = match index.get(&key) {
            Some(&i) => i,
            None => {
                index.insert(key.clone(), libs.len());
                libs.push(Lib {
                    path: owner.clone(),
                    name: dir_label(&owner),
                    dirs: 0,
                    total: 0,
                    ok: 0,
                    skipped: 0,
                    failed: 0,
                    pending: 0,
                    running: 0,
                    done: 0,
                    pct: 0,
                });
                libs.len() - 1
            }
        };
        let lib = &mut libs[idx];
        lib.total += group.total;
        lib.ok += group.ok;
        lib.skipped += group.skipped;
        lib.failed += group.failed;
        lib.pending += group.pending;
        lib.running += group.running;
        lib.dirs += 1;
    }
    for lib in &mut libs {
        lib.done = lib.ok + lib.skipped;
        lib.pct = if lib.total != 0 {
            (100.0 * lib.done as f64 / lib.total as f64).round_ties_even() as i64
        } else {
            0
        };
    }
    libs.sort_by_key(|lib| {
        order_keys
            .get(&norm_path_key(&lib.path))
            .cloned()
            .unwrap_or(1_000_000)
    });
    libs.iter()
        .map(|lib| {
            json!({
                "path": lib.path,
                "name": lib.name,
                "dirs": lib.dirs,
                "total": lib.total,
                "ok": lib.ok,
                "skipped": lib.skipped,
                "failed": lib.failed,
                "pending": lib.pending,
                "running": lib.running,
                "done": lib.done,
                "pct": lib.pct,
            })
        })
        .collect()
}

#[derive(Clone)]
struct TreeNode {
    path: String,
    name: String,
    kind: String,
    has_items: bool,
    depth: i64,
    children: Vec<String>,
    dirs: i64,
    total: i64,
    ok: i64,
    skipped: i64,
    failed: i64,
    pending: i64,
    running: i64,
    done: i64,
    pct: i64,
    added: f64,
    updated: f64,
    folder_art: bool,
    pinned: i64,
    pin_name: String,
}

impl TreeNode {
    fn new(path: &str) -> Self {
        Self {
            path: path.to_string(),
            name: dir_label(path),
            kind: "dir".to_string(),
            has_items: false,
            depth: 0,
            children: Vec::new(),
            dirs: 0,
            total: 0,
            ok: 0,
            skipped: 0,
            failed: 0,
            pending: 0,
            running: 0,
            done: 0,
            pct: 0,
            added: 0.0,
            updated: 0.0,
            folder_art: true,
            pinned: 0,
            pin_name: String::new(),
        }
    }
}

fn ensure_tree_node(
    nodes: &mut Vec<TreeNode>,
    index: &mut HashMap<String, usize>,
    path: &str,
) -> usize {
    if let Some(&idx) = index.get(path) {
        return idx;
    }
    let idx = nodes.len();
    nodes.push(TreeNode::new(path));
    index.insert(path.to_string(), idx);
    idx
}

fn compare_tree_nodes(a: &TreeNode, b: &TreeNode, sort: &str) -> std::cmp::Ordering {
    match sort {
        "name" => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        "added" => a
            .added
            .total_cmp(&b.added)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        "updated" => a
            .updated
            .total_cmp(&b.updated)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        _ => (-a.running, -a.failed, -a.pending)
            .cmp(&(-b.running, -b.failed, -b.pending))
            .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase())),
    }
}

fn rollup_tree(
    idx: usize,
    nodes: &mut Vec<TreeNode>,
    index: &HashMap<String, usize>,
    root_keys: &[String],
) {
    let children = nodes[idx].children.clone();
    for key in children {
        if let Some(&ci) = index.get(&key) {
            rollup_tree(ci, nodes, index, root_keys);
            let child = nodes[ci].clone();
            let node = &mut nodes[idx];
            node.total += child.total;
            node.ok += child.ok;
            node.skipped += child.skipped;
            node.failed += child.failed;
            node.pending += child.pending;
            node.running += child.running;
            node.added = node.added.max(child.added);
            node.updated = node.updated.max(child.updated);
            node.dirs += child.dirs;
        }
    }
    let node = &mut nodes[idx];
    if node.has_items {
        node.dirs += 1;
    }
    node.done = node.ok + node.skipped;
    node.pct = if node.total != 0 {
        (100.0 * node.done as f64 / node.total as f64).round_ties_even() as i64
    } else {
        0
    };
    node.depth = dir_depth(root_keys, &node.path);
    if !node.has_items && node.depth >= 1 {
        node.folder_art = dir_has_folder_art(Path::new(&node.path));
    }
}

fn tree_node_json(
    idx: usize,
    nodes: &[TreeNode],
    index: &HashMap<String, usize>,
    sort: &str,
    desc: bool,
    parent: &str,
) -> Value {
    let node = &nodes[idx];
    let mut kids: Vec<&TreeNode> = node
        .children
        .iter()
        .filter_map(|key| index.get(key).map(|&ci| &nodes[ci]))
        .collect();
    kids.sort_by(|a, b| {
        let ord = compare_tree_nodes(a, b, sort);
        if desc {
            ord.reverse()
        } else {
            ord
        }
    });
    let children: Vec<Value> = kids
        .iter()
        .map(|kid| {
            let ci = index.get(&kid.path).cloned().unwrap_or(0);
            tree_node_json(ci, nodes, index, sort, desc, &node.path)
        })
        .collect();
    json!({
        "path": node.path,
        "name": node.name,
        "parent": parent,
        "kind": node.kind,
        "hasItems": node.has_items,
        "depth": node.depth,
        "children": children,
        "dirs": node.dirs,
        "total": node.total,
        "ok": node.ok,
        "skipped": node.skipped,
        "failed": node.failed,
        "pending": node.pending,
        "running": node.running,
        "done": node.done,
        "pct": node.pct,
        "added": node.added,
        "updated": node.updated,
        "folder_art": node.folder_art,
        "pinned": node.pinned,
        "pin_name": node.pin_name,
    })
}

fn build_tree(groups: &[TreeGroup], sort: &str, order: &str, root_keys: &[String]) -> Vec<Value> {
    let mut nodes: Vec<TreeNode> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut parent_of: HashMap<String, String> = HashMap::new();
    let os_sep = if cfg!(windows) { '\\' } else { '/' };

    for group in groups {
        let path = &group.path;
        let rel = &group.rel;
        let mut chain: Vec<String> = Vec::new();
        if !rel.is_empty() {
            let cut = path.len() as i64 - rel.len() as i64 - 1;
            let prefix: String = if cut > 0 {
                path[..cut as usize].to_string()
            } else {
                String::new()
            };
            let sep = if cut >= 0 && (cut as usize) < path.len() {
                path.as_bytes()[cut as usize] as char
            } else {
                os_sep
            };
            if !prefix.is_empty() {
                chain.push(prefix.clone());
                let mut cur = prefix;
                let normalized = rel
                    .replace('\\', &sep.to_string())
                    .replace('/', &sep.to_string());
                for part in normalized.split(sep) {
                    if part.is_empty() {
                        continue;
                    }
                    cur = format!("{cur}{sep}{part}");
                    chain.push(cur.clone());
                }
            }
        }
        if chain.is_empty() {
            chain = vec![path.clone()];
        }
        for (pos, node_path) in chain.iter().enumerate() {
            ensure_tree_node(&mut nodes, &mut index, node_path);
            if pos == 0 {
                continue;
            }
            let key = &chain[pos - 1];
            if !parent_of.contains_key(node_path) {
                parent_of.insert(node_path.clone(), key.clone());
                let key_idx = index[key];
                nodes[key_idx].children.push(node_path.clone());
            }
        }
        let leaf_idx = index[path];
        let leaf = &mut nodes[leaf_idx];
        leaf.kind = if chain.len() == 1 {
            "root".to_string()
        } else {
            "leaf".to_string()
        };
        leaf.has_items = true;
        leaf.folder_art = group.folder_art;
        leaf.pinned = group.pinned;
        leaf.pin_name = group.pin_name.clone();
        leaf.total += group.total;
        leaf.ok += group.ok;
        leaf.skipped += group.skipped;
        leaf.failed += group.failed;
        leaf.pending += group.pending;
        leaf.running += group.running;
        leaf.added = leaf.added.max(group.added);
        leaf.updated = leaf.updated.max(group.updated);
    }

    let desc = order == "desc" && matches!(sort, "name" | "added" | "updated");
    let top_keys: Vec<String> = nodes
        .iter()
        .map(|n| n.path.clone())
        .filter(|p| !parent_of.contains_key(p))
        .collect();
    for key in &top_keys {
        let idx = index[key];
        rollup_tree(idx, &mut nodes, &index, root_keys);
    }
    let mut tops: Vec<&TreeNode> = top_keys
        .iter()
        .filter_map(|k| index.get(k).map(|&i| &nodes[i]))
        .collect();
    tops.sort_by(|a, b| {
        let ord = compare_tree_nodes(a, b, sort);
        if desc {
            ord.reverse()
        } else {
            ord
        }
    });
    tops.iter()
        .map(|node| {
            let idx = index.get(&node.path).cloned().unwrap_or(0);
            tree_node_json(idx, &nodes, &index, sort, desc, "")
        })
        .collect()
}

/// `GET /api/items/groups`：任务列表「按文件夹」平铺视图。
async fn items_groups(
    State(state): State<AppState>,
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let params = match query {
        Ok(Query(p)) => p,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let limit = match params.get("limit") {
        None => 400i64,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) if (1..=2000).contains(&v) => v,
            _ => return detail(422, "limit 需在 1 到 2000 之间"),
        },
    };
    let status_filter = params.get("status").cloned().unwrap_or_else(|| "all".to_string());
    let keyword = params.get("q").cloned().unwrap_or_default();
    let sort = params.get("sort").cloned().unwrap_or_else(|| "added".to_string());
    let order = params.get("order").cloned().unwrap_or_else(|| "desc".to_string());
    let raw_groups = match state
        .store
        .dir_groups(Some(&status_filter), &keyword, limit, &sort, &order)
    {
        Ok(g) => g,
        Err(exc) => return detail(500, format!("读取文件夹分组失败：{exc}")),
    };
    let cfg = state.cfg.load();
    let groups = decorate_groups(&cfg, &state.store, raw_groups);
    let total = groups.len();
    let out: Vec<Value> = groups.iter().map(|g| g.to_json()).collect();
    let counts = state.store.stats().unwrap_or_default();
    json_ok(json!({
        "groups": out,
        "total": total,
        "truncated": total as i64 >= limit,
        "counts": counts,
    }))
}

/// `GET /api/items/tree`：任务列表「按文件夹」目录树视图。
async fn items_tree(
    State(state): State<AppState>,
    query: Result<
        Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let params = match query {
        Ok(Query(p)) => p,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let limit = match params.get("limit") {
        None => 400i64,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) if (1..=2000).contains(&v) => v,
            _ => return detail(422, "limit 需在 1 到 2000 之间"),
        },
    };
    let status_filter = params.get("status").cloned().unwrap_or_else(|| "all".to_string());
    let keyword = params.get("q").cloned().unwrap_or_default();
    let sort = params.get("sort").cloned().unwrap_or_else(|| "added".to_string());
    let order = params.get("order").cloned().unwrap_or_else(|| "desc".to_string());
    let root_param = params.get("root").cloned().unwrap_or_default();
    let raw_groups = match state
        .store
        .dir_groups(Some(&status_filter), &keyword, 2000, &sort, &order)
    {
        Ok(g) => g,
        Err(exc) => return detail(500, format!("读取文件夹分组失败：{exc}")),
    };
    let cfg = state.cfg.load();
    let groups = decorate_groups(&cfg, &state.store, raw_groups);
    let libs = libs_of(&cfg, &groups);
    let mut root = if !root_param.is_empty() {
        let want = norm_path_key(&root_param);
        libs.iter()
            .filter_map(|lib| lib.get("path").and_then(|v| v.as_str()))
            .find(|p| norm_path_key(p) == want)
            .map(|p| p.to_string())
            .unwrap_or(root_param.clone())
    } else {
        libs.first()
            .and_then(|lib| lib.get("path").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string()
    };
    if root.is_empty() {
        root = String::new();
    }
    let mut kept: Vec<TreeGroup> = if root.is_empty() {
        groups
    } else {
        groups
            .into_iter()
            .filter(|g| under_root(&g.path, &root))
            .collect()
    };
    if kept.len() > limit as usize {
        kept.truncate(limit as usize);
    }
    let total = kept.len();
    let root_paths = folderart::resolved_roots(&cfg);
    let root_keys: Vec<String> = root_paths
        .iter()
        .map(|p| norm_path_key(&p.to_string_lossy()))
        .collect();
    let nodes = build_tree(&kept, &sort, &order, &root_keys);
    let counts = state.store.stats().unwrap_or_default();
    json_ok(json!({
        "nodes": nodes,
        "root": root,
        "libs": libs,
        "total": total,
        "truncated": total >= limit as usize,
        "counts": counts,
    }))
}

/// `POST /api/items/delete`：任务列表勾选后删除记录，`purge=true` 顺带删产物。
async fn items_delete(State(state): State<AppState>, body: Bytes) -> Response {
    let data = match parse_json_map(&body) {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let mut paths = payload_string_list(data.get("paths"));
    let dirs = payload_string_list(data.get("dirs"));
    let recursive = json_truthy(data.get("recursive"), true);
    let purge = py_truthy(data.get("purge"));
    for raw in &dirs {
        if let Ok(found) = state.store.paths_in(raw, recursive) {
            paths.extend(found);
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let unique: Vec<String> = paths
        .into_iter()
        .filter(|p| !p.is_empty() && seen.insert(p.clone()))
        .collect();
    if unique.is_empty() {
        return detail(400, "没有选中任务");
    }
    let items = state.store.get_many(&unique).unwrap_or_default();
    let running: HashSet<String> = items
        .iter()
        .filter(|(_, it)| it.status == "running")
        .map(|(p, _)| p.clone())
        .collect();
    let removable: Vec<String> = unique
        .iter()
        .filter(|p| !running.contains(*p))
        .cloned()
        .collect();
    let skipped = running.len() as i64;
    let mut purged = 0i64;
    let mut errors: Vec<String> = Vec::new();
    if purge && !removable.is_empty() {
        let cfg = state.cfg.load();
        for raw in &removable {
            let inside = match resolved_within_roots(&cfg, raw) {
                Ok(p) => p,
                Err(_) => continue, // 扫描目录改过了，只删记录，不碰磁盘
            };
            let target = build_target(&inside);
            for kind in ["poster", "fanart", "thumb", "nfo"] {
                let Some(path) = artifact_slot(&target, kind) else {
                    continue;
                };
                if path.is_file() {
                    match std::fs::remove_file(path) {
                        Ok(()) => purged += 1,
                        Err(exc) => {
                            let name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default();
                            errors.push(format!("{name}：{exc}"));
                        }
                    }
                }
            }
        }
    }
    let removed = match state.store.delete(&removable) {
        Ok(n) => n,
        Err(exc) => return detail(500, format!("删除任务失败：{exc}")),
    };
    log_info(
        "web",
        &format!("任务列表：移除 {removed} 条记录，删除 {purged} 个产物，跳过 {skipped} 条处理中"),
    );
    if removed == 0 && skipped == 0 {
        if purged > 0 {
            return json_ok(json!({
                "ok": errors.is_empty(),
                "removed": 0,
                "purged": purged,
                "skipped": 0,
                "message": format!("这些任务不在列表里了，已删掉 {purged} 个产物文件"),
                "errors": errors.iter().take(5).collect::<Vec<_>>(),
            }));
        }
        return json_ok(json!({
            "ok": false,
            "removed": 0,
            "purged": 0,
            "skipped": 0,
            "message": "这些任务已经不在列表里了，刷新看看",
        }));
    }
    let mut message = format!("已从任务列表移除 {removed} 条");
    if purge {
        message.push_str(&format!("，删除 {purged} 个产物文件"));
    }
    if skipped > 0 {
        message.push_str(&format!("，{skipped} 条正在处理已跳过"));
    }
    json_ok(json!({
        "ok": errors.is_empty(),
        "message": message,
        "removed": removed,
        "purged": purged,
        "skipped": skipped,
        "errors": errors.iter().take(5).collect::<Vec<_>>(),
    }))
}

// ---------- 任务列表 ----------

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ItemsParams {
    #[serde(rename = "status")]
    status_filter: Option<String>,
    #[serde(rename = "q")]
    keyword: String,
    #[serde(rename = "dir")]
    dir_path: String,
    page: Option<i64>,
    size: Option<i64>,
    sort: Option<String>,
    order: Option<String>,
    root: String,
}

fn round_to(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round_ties_even() / factor
}

fn strip_verbatim(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

fn abs_path_string(path: &str) -> String {
    let raw = Path::new(path);
    match std::path::absolute(raw) {
        Ok(abs) => strip_verbatim(&abs.to_string_lossy()),
        Err(_) => strip_verbatim(path),
    }
}

fn norm_path_key(path: &str) -> String {
    let abs = abs_path_string(path);
    if cfg!(windows) {
        abs.replace('/', "\\").to_lowercase()
    } else {
        abs
    }
}

fn existing_roots(cfg: &Config) -> Vec<String> {
    cfg.scan
        .roots
        .iter()
        .filter(|r| Path::new(r).is_dir())
        .map(|r| norm_path_key(r))
        .collect()
}

/// 目录在扫描根下第几层（直接放在根里 = 1）；不在任何根下返回 0。
fn dir_depth(roots: &[String], folder: &str) -> i64 {
    let key = norm_path_key(folder);
    let mut best = 0i64;
    for root in roots {
        if key == *root {
            continue;
        }
        let mut tail: Option<&str> = None;
        for sep in ['/', '\\'] {
            let prefix = format!("{root}{sep}");
            if let Some(rest) = key.strip_prefix(&prefix) {
                tail = Some(rest);
                break;
            }
        }
        if let Some(tail) = tail {
            let n = tail.split(['/', '\\']).filter(|s| !s.is_empty()).count() as i64;
            best = best.max(n);
        }
    }
    best
}

fn basename(path: &str) -> String {
    let cut = path
        .rfind('/')
        .map(|i| i as isize)
        .unwrap_or(-1)
        .max(path.rfind('\\').map(|i| i as isize).unwrap_or(-1));
    if cut >= 0 {
        path[(cut + 1) as usize..].to_string()
    } else {
        path.to_string()
    }
}

fn item_to_json(
    item: &Item,
    roots: &[String],
    pins: &std::collections::HashMap<String, String>,
    art_cache: &mut std::collections::HashMap<String, bool>,
) -> Value {
    let folder = parent_dir(&item.path);
    let depth = dir_depth(roots, &folder);
    let pin = pins
        .get(&norm_path_key(&folder))
        .cloned()
        .unwrap_or_default();
    let folder_art = if depth >= 2 {
        let key = norm_path_key(&folder);
        *art_cache
            .entry(key)
            .or_insert_with(|| dir_has_folder_art(Path::new(&folder)))
    } else {
        true
    };
    let arts = artifacts(&build_target(Path::new(&item.path)));
    json!({
        "path": item.path,
        "name": item.name(),
        "size": item.size,
        "status": item.status,
        "reason": item.reason,
        "title": item.title,
        "duration": round_to(item.duration, 1),
        "attempts": item.attempts,
        "updated": item.updated as i64,
        "added": item.added as i64,
        "frame_at": round_to(item.frame_at, 2),
        "dir_depth": depth,
        "folder_art": folder_art,
        "folder_pin": if pin.is_empty() { 0 } else { 1 },
        "pin_name": if pin.is_empty() { String::new() } else { basename(&pin) },
        "artifacts": arts,
    })
}

async fn items(
    State(state): State<AppState>,
    params: Result<Query<ItemsParams>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Query(params) = match params {
        Ok(p) => p,
        Err(_) => return detail(422, "查询参数格式不对"),
    };
    let page = params.page.unwrap_or(1);
    let size = params.size.unwrap_or(30);
    if page < 1 {
        return detail(422, "page 需大于等于 1");
    }
    if !(1..=200).contains(&size) {
        return detail(422, "size 需在 1 到 200 之间");
    }
    let status_filter = params.status_filter.unwrap_or_else(|| "all".to_string());
    let sort = params.sort.unwrap_or_else(|| "added".to_string());
    let order = params.order.unwrap_or_else(|| "desc".to_string());

    let query = ItemsQuery {
        status: Some(status_filter.clone()),
        keyword: params.keyword.clone(),
        dir_path: params.dir_path.clone(),
        root: params.root.clone(),
        limit: size,
        offset: (page - 1) * size,
        sort: sort.clone(),
        order: order.clone(),
    };
    let rows = match state.store.items(&query) {
        Ok(rows) => rows,
        Err(exc) => return detail(500, format!("读取任务列表失败：{exc}")),
    };
    let total = match state.store.count(
        Some(status_filter.as_str()),
        &params.keyword,
        &params.dir_path,
        &params.root,
    ) {
        Ok(n) => n,
        Err(exc) => return detail(500, format!("读取任务列表失败：{exc}")),
    };
    let pins = match state.store.folder_art_map() {
        Ok(map) => map,
        Err(_) => std::collections::HashMap::new(),
    };
    let roots = existing_roots(&state.cfg.load());
    let mut art_cache = std::collections::HashMap::new();
    let out: Vec<Value> = rows
        .iter()
        .map(|item| item_to_json(item, &roots, &pins, &mut art_cache))
        .collect();
    json_ok(json!({
        "page": page,
        "size": size,
        "total": total,
        "dir": params.dir_path,
        "items": out,
    }))
}

async fn health(State(state): State<AppState>) -> Response {
    json_ok(json!({
        "ok": true,
        "version": state.version,
        "servers": state.cfg.load().enabled_servers().len(),
    }))
}

/// 需要登录的路由。
fn protected_routes() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/api/logout", post(api_logout))
        .route("/api/account", get(account).post(update_account))
        .route("/api/status", get(status))
        .route("/api/items", get(items))
        .route("/api/items/groups", get(items_groups))
        .route("/api/items/tree", get(items_tree))
        .route("/api/items/delete", post(items_delete))
        .route("/api/task/start", post(task_start))
        .route("/api/task/pause", post(task_pause))
        .route("/api/task/resume", post(task_resume))
        .route("/api/task/cancel", post(task_cancel))
        .route("/api/scan", post(scan_route))
        .route("/api/stop", post(stop_route))
        .route("/api/retry-failed", post(retry_failed))
        .route("/api/redo", post(redo))
        .route("/api/links", get(links_info))
        .route("/api/links/list", get(links_list))
        .route("/api/links/retry", post(links_retry))
        .route("/api/links/refresh", post(links_refresh))
        .route("/api/logs", get(logs_ring))
        .route("/api/logs/file", get(log_file_tail))
        .route("/api/logs/download", get(logs_download))
        .route("/api/files", get(files_list))
        .route("/api/files/expand", post(files_expand))
        .route("/api/files/delete", post(files_delete))
        .route("/api/files/scrape", post(files_scrape))
        .route("/api/frames/plan", get(frames_plan))
        .route("/api/frames/frame", get(frames_frame))
        .route("/api/frames/apply", post(frames_apply))
        .route("/api/frames/auto", post(frames_auto))
        .route("/api/files/image", get(files_image))
        .route("/api/files/art-image", get(files_art_image))
        .route("/api/files/folder-poster", post(files_folder_poster))
        .route("/api/files/art-candidates", get(files_art_candidates))
        .route("/api/files/art-pin", post(files_art_pin))
        .route("/api/servers", get(servers_list))
        .route("/api/servers/test", post(servers_test))
        .route("/api/servers/scan", post(servers_scan))
        .route("/api/servers/refresh", post(servers_refresh))
        .route("/api/config", get(show_config))
        .route("/api/settings", get(show_settings).post(save_settings))
        .route("/api/automation", get(automation_list))
        .route("/api/automation/browse", get(automation_browse))
        .route("/api/automation/save", post(automation_save))
        .route("/api/automation/delete", post(automation_delete))
        .route("/api/automation/toggle", post(automation_toggle))
        .route("/api/automation/run", post(automation_run))
        .route("/api/automation/autostart", post(automation_autostart))
}

/// 公开路由（登录页、登录接口、健康检查）。
fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/login", get(login_page))
        .route("/api/auth-info", get(auth_info))
        .route("/api/login", post(api_login))
        .route("/api/health", get(health))
}

pub fn build_app(state: AppState) -> Router {
    let auth_layer = middleware::from_fn_with_state(state.clone(), require_login);
    Router::new()
        .merge(public_routes())
        .merge(protected_routes())
        .layer(auth_layer)
        .with_state(state)
}

/// 找出与二进制同级或上级的 `static/` 目录。
pub fn find_static_dir() -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(env_dir) = std::env::var("WS_STATIC_DIR") {
        if !env_dir.trim().is_empty() {
            candidates.push(PathBuf::from(env_dir));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("static"));
        if let Some(parent) = cwd.parent() {
            candidates.push(parent.join("static"));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("static"));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("static"));
            }
            if let Some(grand) = dir.parent().and_then(|p| p.parent()) {
                candidates.push(grand.join("static"));
            }
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    candidates.push(manifest.join("static"));
    if let Some(parent) = manifest.parent() {
        candidates.push(parent.join("static"));
    }
    for candidate in &candidates {
        if candidate.join("index.html").is_file() {
            return candidate.clone();
        }
    }
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("static"))
}

/// 启动时会用到的日志初始化（与 main 共用，测试可单独调用）。
pub fn init_web_logging(cfg: &Config, level: &str) -> LogFiles {
    let dir = if cfg.log.dir.trim().is_empty() {
        None
    } else {
        Some(Path::new(cfg.log.dir.as_str()))
    };
    setup_logging(
        level,
        dir,
        &cfg.log.file,
        cfg.log.max_mb,
        cfg.log.backups,
        cfg.log.console,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_quote_matches_urllib_default() {
        assert_eq!(percent_quote("/a b?x=1&y=中"), "/a%20b%3Fx%3D1%26y%3D%E4%B8%AD");
        assert_eq!(percent_quote("/api/items?dir=/m&page=2"), "/api/items%3Fdir%3D/m%26page%3D2");
    }

    #[test]
    fn mask_url_and_content_disposition_match_python() {
        assert_eq!(mask_url(""), "");
        assert_eq!(mask_url("no-scheme-here"), "***");
        assert_eq!(mask_url("://x"), "***");
        assert_eq!(mask_url("http://a/b"), "http://a/…");
        assert_eq!(
            mask_url("http://127.0.0.1:9/top.mp4"),
            "http://127.0.0.1:9/…op.mp4"
        );
        assert_eq!(
            mask_url("https://user:pass@example.com:8443/path/top.mp4?sign=abcdef123456"),
            "https://example.com:8443/…123456"
        );
        assert_eq!(
            content_disposition("strm-scraper.log"),
            "attachment; filename=\"strm-scraper.log\""
        );
        let cd = content_disposition("日志.log");
        assert!(
            cd.starts_with("attachment; filename=\"__.log\"; filename*=UTF-8''"),
            "{cd}"
        );
        assert!(cd.ends_with("%E6%97%A5%E5%BF%97.log"), "{cd}");
    }

    #[test]
    fn client_ip_respects_trust_proxy() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("1.1.1.1, 2.2.2.2"));
        headers.insert("x-real-ip", HeaderValue::from_static("3.3.3.3"));
        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert_eq!(client_ip(&headers, Some(peer), false), "127.0.0.1");
        assert_eq!(client_ip(&headers, Some(peer), true), "2.2.2.2");
        let empty = HeaderMap::new();
        assert_eq!(client_ip(&empty, Some(peer), true), "127.0.0.1");
        assert_eq!(client_ip(&empty, None, false), "unknown");
    }

    #[test]
    fn cookie_parsing_is_tolerant() {
        let mut headers = HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_static("foo=1; ws_session=v1.abc.def; bar=2"),
        );
        assert_eq!(
            cookie_value(&headers, COOKIE_NAME).as_deref(),
            Some("v1.abc.def")
        );
        assert_eq!(cookie_value(&headers, "missing"), None);
    }

    #[test]
    fn depth_and_basename_helpers() {
        let roots = if cfg!(windows) {
            vec![r"c:\media".to_string()]
        } else {
            vec!["/media".to_string()]
        };
        let sep = if cfg!(windows) { "\\" } else { "/" };
        let root = &roots[0];
        assert_eq!(dir_depth(&roots, &format!("{root}{sep}a")), 1);
        assert_eq!(dir_depth(&roots, &format!("{root}{sep}a{sep}b")), 2);
        assert_eq!(dir_depth(&roots, root), 0);
        assert_eq!(basename("/a/b/c.jpg"), "c.jpg");
        assert_eq!(basename("c.jpg"), "c.jpg");
    }

    #[test]
    fn py_str_matches_common_values() {
        assert_eq!(py_str_or_empty(None), "");
        assert_eq!(py_str_or_empty(Some(&Value::Null)), "");
        assert_eq!(py_str_or_empty(Some(&json!(" x "))), " x ");
        assert_eq!(py_str_or_empty(Some(&json!(12))), "12");
        assert_eq!(py_str_or_empty(Some(&json!(true))), "True");
    }

    #[test]
    fn mask_api_key_matches_python() {
        assert_eq!(mask_api_key(""), "");
        assert_eq!(mask_api_key("shortkey"), "已配置");
        assert_eq!(mask_api_key("123456789012"), "已配置");
        assert_eq!(mask_api_key("1234567890123"), "123456…0123");
        assert_eq!(mask_api_key("abcdef1234567890secret"), "abcdef…cret");
        // 按字符数而不是字节数判断长度
        assert_eq!(mask_api_key("密钥一二三四五六七八九十甲乙"), "密钥一二三四…九十甲乙");
    }

    #[test]
    fn as_int_range_errors_match_python() {
        let err = as_int_range(&json!("x"), 1, 16, "并发数").unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.message, "并发数要填整数");
        let err = as_int_range(&json!(0), 1, 16, "并发数").unwrap_err();
        assert_eq!(err.message, "并发数需在 1–16 之间");
        assert_eq!(as_int_range(&json!(" 4 "), 1, 16, "并发数").unwrap(), 4);
        assert_eq!(as_int_range(&json!(3.9), 1, 16, "并发数").unwrap(), 3);
        assert_eq!(as_int_range(&json!(true), 0, 5, "x").unwrap(), 1);
        assert!(as_int_range(&json!(null), 0, 5, "x").is_err());
    }

    #[test]
    fn apply_settings_is_partial_and_reuses_server_keys() {
        let mut current = Config::default();
        current.scan.roots = vec!["/a".into()];
        current.scan.concurrency = 3;
        current.servers = vec![ServerConfig {
            name: "main".into(),
            enabled: true,
            url: "http://127.0.0.1:1".into(),
            api_key: "secret-key".into(),
            ..Default::default()
        }];
        let mut draft = current.clone();
        let data: Map<String, Value> = json!({
            "scan": {"concurrency": 6},
            "servers": [
                {"name": "main", "type": "emby", "enabled": true,
                 "url": "http://127.0.0.1:1/", "api_key": "", "path_map": {" /m ": "/srv"}},
                {"name": "new", "enabled": false}
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        apply_settings(&mut draft, &current, &data).unwrap();
        assert_eq!(draft.scan.concurrency, 6);
        assert_eq!(draft.servers.len(), 2);
        assert_eq!(draft.servers[0].api_key, "secret-key");
        assert_eq!(draft.servers[0].url, "http://127.0.0.1:1");
        assert_eq!(draft.servers[0].path_map.get(" /m "), None);
        assert_eq!(draft.servers[0].path_map.get("/m"), Some(&"/srv".to_string()));
        assert_eq!(draft.servers[1].name, "new");
        assert_eq!(draft.servers[1].timeout, 30);
        assert!(draft.servers[1].refresh_after);
        assert!(draft.servers[1].verify_after);
        assert!(!draft.servers[1].scan_after);

        let bad = json!({"scan": {"concurrency": 2}, "scrape": {"poster_mode": "x"}})
            .as_object()
            .unwrap()
            .clone();
        let err = apply_settings(&mut draft, &current, &bad).unwrap_err();
        assert_eq!(err.message, "海报模式只能是 crop / blur / gradient");
    }
}
