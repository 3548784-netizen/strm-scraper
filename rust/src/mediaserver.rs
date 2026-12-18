//! 媒体服务器联动：Emby 与 Jellyfin 共用一套实现。
//!
//! 与 Python 版 `scraper/mediaserver.py` 行为对齐：
//!
//! 1. **鉴权**：`Authorization: MediaBrowser Token="..."`、`X-Emby-Token`、
//!    `?api_key=` 三种写法依次尝试，成功后记住能用的那种；失效时清掉重新轮询。
//! 2. **刷新参数**：`POST /Items/{id}/Refresh` 同时写 body 与 query，且绝不带
//!    `ReplaceAllImages` / `ImageRefreshMode=FullRefresh`（会删掉刚刮好的图）。
//! 3. **路径映射**：容器内路径与媒体服务器看到的路径经常不同，用 `path_map`
//!    做前缀替换，统一成正斜杠再比较。
//! 4. **目录变更通知**：补完文件夹封面用 `/Library/Media/Updated` 让服务器重扫
//!    这一层（文件夹条目不对应任何 strm 视频条目，按条目刷新刷不到）。

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::{ServerConfig, SharedConfig};
use crate::logs::{log_debug, log_error, log_info, log_warn};

pub const PAGE_SIZE: usize = 500;
/// 零散刷新时全库索引的短时复用窗口（秒）。
pub const INDEX_REUSE_TTL: f64 = 30.0;
/// 路径条数不超过这个值时，才允许复用索引。
pub const INDEX_REUSE_MAX: usize = 8;
/// 批量刷新的并发上限。
pub const REFRESH_WORKERS: usize = 6;
/// 三种鉴权写法，按成功率排序。
pub const AUTH_STYLES: [&str; 3] = ["media_browser", "x_emby", "query"];

/// 接口调用失败，消息里带可读原因。
#[derive(Debug, Clone)]
pub struct MediaServerError(pub String);

impl fmt::Display for MediaServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MediaServerError {}

#[derive(Debug, Clone, Default)]
pub struct ServerInfo {
    pub ok: bool,
    pub kind: String,
    pub name: String,
    pub version: String,
    pub detail: String,
}

impl ServerInfo {
    pub fn as_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "kind": self.kind,
            "name": self.name,
            "version": self.version,
            "detail": self.detail,
        })
    }
}

/// 索引里的一条视频条目。
#[derive(Debug, Clone, PartialEq)]
pub struct IndexEntry {
    pub id: String,
    pub has_image: bool,
}

/// 统一成正斜杠：Windows 反斜杠也能和服务端路径对上。
pub fn norm_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// 去掉 `.strm` 后缀：有的版本记录的条目路径不带它。
pub fn strip_strm(path: &str) -> String {
    let text = norm_path(path);
    if text.to_lowercase().ends_with(".strm") && text.len() >= 5 {
        text[..text.len() - 5].to_string()
    } else {
        text
    }
}

/// `urllib.parse.quote_plus`：字母数字与 `_.-~` 原样，空格变 `+`，其余 `%XX`。
fn quote_plus(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        let ch = byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | '~') {
            out.push(ch);
        } else if ch == ' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// `Path(remote).name`：正斜杠与反斜杠都当分隔符。
fn remote_name(remote: &str) -> String {
    let text = norm_path(remote);
    text.rsplit('/').next().unwrap_or(&text).to_string()
}

enum RequestFailure {
    /// 401/403：换下一种鉴权写法
    AuthFailed(String),
    /// 其它错误：直接向上抛
    Fatal(String),
}

fn error_chain_text(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(item) = current {
        parts.push(item.to_string());
        current = item.source();
    }
    parts.join(": ")
}

fn root_cause(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut current = err.source();
    while let Some(item) = current {
        let next = item.to_string();
        if !next.trim().is_empty() {
            text = next;
        }
        current = item.source();
    }
    text
}

pub struct MediaServerClient {
    pub url: String,
    pub api_key: String,
    pub timeout: i64,
    pub path_map: BTreeMap<String, String>,
    pub insecure: bool,
    kind: Mutex<String>,
    auth_style: Mutex<Option<String>>,
    http: reqwest::blocking::Client,
    index_cache: Mutex<Option<(Instant, HashMap<String, IndexEntry>)>>,
}

impl MediaServerClient {
    pub fn new(
        url: &str,
        api_key: &str,
        kind: &str,
        timeout: i64,
        path_map: BTreeMap<String, String>,
        insecure: bool,
    ) -> Result<Self, MediaServerError> {
        if url.is_empty() {
            return Err(MediaServerError("未配置服务器地址".to_string()));
        }
        if api_key.is_empty() {
            return Err(MediaServerError("未配置 API 密钥".to_string()));
        }
        let kind = if kind == "jellyfin" || kind == "emby" {
            kind.to_string()
        } else {
            "auto".to_string()
        };
        let secs = timeout.max(1) as u64;
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(secs))
            .danger_accept_invalid_certs(insecure)
            .build()
            .map_err(|exc| MediaServerError(format!("初始化 HTTP 客户端失败：{exc}")))?;
        Ok(Self {
            url: url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            timeout,
            path_map,
            insecure,
            kind: Mutex::new(kind),
            auth_style: Mutex::new(None),
            http,
            index_cache: Mutex::new(None),
        })
    }

    fn lock_kind(&self) -> std::sync::MutexGuard<'_, String> {
        self.kind.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_auth(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.auth_style.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_index(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<(Instant, HashMap<String, IndexEntry>)>> {
        self.index_cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn auth_style(&self) -> Option<String> {
        self.lock_auth().clone()
    }

    pub fn kind_now(&self) -> String {
        self.lock_kind().clone()
    }

    // ------------------------------------------------------------------
    // 底层请求
    // ------------------------------------------------------------------

    fn transport_failure(&self, path: &str, err: reqwest::Error) -> RequestFailure {
        if err.is_timeout() {
            return RequestFailure::Fatal(format!("请求 {path} 超时（{}s）", self.timeout));
        }
        let chain = error_chain_text(&err);
        let reason = root_cause(&err);
        if chain.to_lowercase().contains("certificate") {
            return RequestFailure::Fatal(format!(
                "SSL 证书校验失败：{reason}（自签名证书可把 servers[].insecure 设为 true）"
            ));
        }
        RequestFailure::Fatal(format!("连不上 {}：{reason}", self.url))
    }

    fn do_request(
        &self,
        style: &str,
        path: &str,
        method: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Vec<u8>), RequestFailure> {
        let mut url = format!("{}{}", self.url, path);
        let mut headers: Vec<(String, String)> = vec![("Accept".into(), "application/json".into())];
        match style {
            "media_browser" => headers.push((
                "Authorization".into(),
                format!("MediaBrowser Token=\"{}\"", self.api_key),
            )),
            "x_emby" => headers.push(("X-Emby-Token".into(), self.api_key.clone())),
            _ => {
                let joiner = if url.contains('?') { '&' } else { '?' };
                url = format!("{url}{joiner}api_key={}", quote_plus(&self.api_key));
            }
        }
        let mut payload: Option<Vec<u8>> = None;
        if let Some(value) = body {
            match serde_json::to_vec(value) {
                Ok(bytes) => {
                    headers.push(("Content-Type".into(), "application/json".into()));
                    payload = Some(bytes);
                }
                Err(exc) => {
                    return Err(RequestFailure::Fatal(format!("序列化请求体失败：{exc}")));
                }
            }
        }
        let parsed_method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| RequestFailure::Fatal(format!("不支持的请求方法：{method}")))?;
        let mut builder = self.http.request(parsed_method, &url);
        for (key, value) in &headers {
            builder = builder.header(key.as_str(), value.as_str());
        }
        if let Some(bytes) = payload {
            builder = builder.body(bytes);
        }
        let response = match builder.send() {
            Ok(resp) => resp,
            Err(err) => return Err(self.transport_failure(path, err)),
        };
        let status = response.status().as_u16();
        let raw = response.bytes().map(|b| b.to_vec()).unwrap_or_default();
        if status == 401 || status == 403 {
            let payload = truncate_chars(&String::from_utf8_lossy(&raw), 200);
            return Err(RequestFailure::AuthFailed(if payload.is_empty() {
                status.to_string()
            } else {
                payload
            }));
        }
        if !(200..300).contains(&status) {
            let payload = truncate_chars(&String::from_utf8_lossy(&raw), 200);
            return Err(RequestFailure::Fatal(format!(
                "{method} {path} 返回 {status}：{payload}"
            )));
        }
        Ok((status, raw))
    }

    /// 按可用鉴权方式发请求，返回解析后的 JSON（可能为 None）。
    fn request(
        &self,
        path: &str,
        method: &str,
        body: Option<&Value>,
    ) -> Result<Option<Value>, MediaServerError> {
        let remembered = self.lock_auth().clone();
        let styles: Vec<&str> = match remembered.as_deref() {
            Some(style) => vec![style],
            None => AUTH_STYLES.to_vec(),
        };
        let mut last_error = String::new();
        for style in styles {
            let outcome = self.do_request(style, path, method, body);
            let raw = match outcome {
                Ok((_status, raw)) => raw,
                Err(RequestFailure::AuthFailed(reason)) => {
                    last_error = reason;
                    log_debug(
                        "mediaserver",
                        &format!(
                            "鉴权方式 {style} 被拒绝（{}），换下一种",
                            truncate_chars(&last_error, 60)
                        ),
                    );
                    {
                        let mut g = self.lock_auth();
                        if g.as_deref() == Some(style) {
                            *g = None;
                        }
                    }
                    continue;
                }
                Err(RequestFailure::Fatal(message)) => return Err(MediaServerError(message)),
            };
            {
                let mut g = self.lock_auth();
                if g.as_deref() != Some(style) {
                    *g = Some(style.to_string());
                    log_info("mediaserver", &format!("媒体服务器鉴权通过，使用方式：{style}"));
                }
            }
            if raw.is_empty() {
                return Ok(None);
            }
            return Ok(serde_json::from_slice::<Value>(&raw).ok());
        }
        Err(MediaServerError(format!(
            "鉴权失败：{} 拒绝了 API 密钥（三种认证头都试过）。检查密钥是否有效、是否有该库的访问权限。服务端返回：{}",
            self.url,
            truncate_chars(&last_error, 120)
        )))
    }

    // ------------------------------------------------------------------
    // 基本信息
    // ------------------------------------------------------------------

    /// 自动识别是 Emby 还是 Jellyfin（公开接口不需要密钥）。
    pub fn detect_kind(&self) -> String {
        {
            let current = self.lock_kind();
            if *current == "jellyfin" || *current == "emby" {
                return current.clone();
            }
        }
        let url = format!("{}/System/Info/Public", self.url);
        let secs = self.timeout.clamp(1, 10) as u64;
        // 识别不了（连不上 / 非 JSON）就当 Jellyfin，接口是一样的
        let fetched: Option<String> = self
            .http
            .get(&url)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(secs))
            .send()
            .ok()
            .and_then(|resp| resp.bytes().ok())
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .map(|payload| {
                payload
                    .get("ProductName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            });
        let detected = match fetched {
            Some(product) if product.to_lowercase().contains("jellyfin") => "jellyfin",
            Some(_) => "emby",
            None => "jellyfin",
        };
        *self.lock_kind() = detected.to_string();
        detected.to_string()
    }

    /// 取服务器名和版本，并做一次连通性验证。
    pub fn info(&self) -> ServerInfo {
        let data = match self.request("/System/Info", "GET", None) {
            Ok(Some(value)) => value,
            Ok(None) => Value::Object(Default::default()),
            Err(exc) => {
                return ServerInfo {
                    ok: false,
                    kind: self.detect_kind(),
                    detail: exc.0,
                    ..Default::default()
                };
            }
        };
        let pick = |keys: &[&str], fallback: &str| -> String {
            for key in keys {
                if let Some(value) = data.get(*key) {
                    if let Some(text) = value.as_str() {
                        if !text.is_empty() {
                            return text.to_string();
                        }
                    }
                }
            }
            fallback.to_string()
        };
        let name = pick(&["ServerName", "Name"], "未命名");
        let version = pick(&["Version"], "未知");
        let kind = self.detect_kind();
        ServerInfo {
            ok: true,
            kind,
            name: name.clone(),
            version: version.clone(),
            detail: format!("{name} / {version}"),
        }
    }

    pub fn test(&self) -> Result<String, MediaServerError> {
        let info = self.info();
        if !info.ok {
            return Err(MediaServerError(info.detail));
        }
        Ok(format!("{}（{}）", info.detail, info.kind))
    }

    // ------------------------------------------------------------------
    // 路径与条目
    // ------------------------------------------------------------------

    /// 容器内路径 → 媒体服务器视角的路径。
    pub fn map_path(&self, local_path: &str) -> String {
        let local = norm_path(local_path);
        for (local_prefix, remote_prefix) in &self.path_map {
            let prefix = norm_path(local_prefix);
            let prefix = prefix.trim_end_matches('/');
            if local == prefix || local.starts_with(&format!("{prefix}/")) {
                let remote = norm_path(remote_prefix);
                return format!("{}{}", remote.trim_end_matches('/'), &local[prefix.len()..]);
            }
        }
        local
    }

    /// 拉取全部视频条目，返回 path → {id, has_image}。
    pub fn path_index(
        &self,
        with_images: bool,
        max_age: f64,
    ) -> Result<HashMap<String, IndexEntry>, MediaServerError> {
        if !with_images && max_age > 0.0 {
            let guard = self.lock_index();
            if let Some((ts, cache)) = guard.as_ref() {
                if ts.elapsed().as_secs_f64() < max_age {
                    return Ok(cache.clone());
                }
            }
        }

        let fields = if with_images { "Path,ImageTags" } else { "Path" };
        let mut index: HashMap<String, IndexEntry> = HashMap::new();
        let mut start = 0usize;
        loop {
            let query = format!(
                "Recursive=true&IncludeItemTypes={}&Fields={}&EnableImages=false&Limit={}&StartIndex={}",
                quote_plus("Movie,Episode,Video,MusicVideo"),
                quote_plus(fields),
                PAGE_SIZE,
                start
            );
            let data = self
                .request(&format!("/Items?{query}"), "GET", None)?
                .unwrap_or_else(|| Value::Object(Default::default()));
            let items: Vec<Value> = data
                .get("Items")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let count = items.len();
            for item in items {
                let path = item.get("Path").and_then(|v| v.as_str()).unwrap_or("");
                if path.is_empty() {
                    continue;
                }
                let id = match item.get("Id") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Number(n)) => n.to_string(),
                    Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
                    _ => String::new(),
                };
                let has_image = item
                    .get("ImageTags")
                    .and_then(|v| v.get("Primary"))
                    .map(|v| match v {
                        Value::Null => false,
                        Value::Bool(b) => *b,
                        Value::String(s) => !s.is_empty(),
                        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
                        _ => true,
                    })
                    .unwrap_or(false);
                let entry = IndexEntry { id, has_image };
                index.insert(norm_path(path), entry.clone());
                index.entry(strip_strm(path)).or_insert(entry);
            }
            if count < PAGE_SIZE {
                break;
            }
            start += PAGE_SIZE;
        }
        log_info(
            "mediaserver",
            &format!("媒体服务器索引完成，共 {} 个视频条目", index.len()),
        );
        if !with_images {
            *self.lock_index() = Some((Instant::now(), index.clone()));
        }
        Ok(index)
    }

    /// 让条目重新检查一遍图片：只要求「重新校验」，绝不带替换所有图像。
    pub fn refresh_item(&self, item_id: &str) -> Result<(), MediaServerError> {
        let query = "MetadataRefreshMode=Default&ImageRefreshMode=Default&ReplaceAllMetadata=false&ReplaceAllImages=false";
        let body = json!({
            "MetadataRefreshMode": "Default",
            "ImageRefreshMode": "Default",
            "ReplaceAllMetadata": false,
            "ReplaceAllImages": false,
        });
        self.request(
            &format!("/Items/{item_id}/Refresh?{query}"),
            "POST",
            Some(&body),
        )?;
        Ok(())
    }

    /// 触发一次全库扫描。
    pub fn scan_library(&self) -> Result<(), MediaServerError> {
        self.request("/Library/Refresh", "POST", None)?;
        *self.lock_index() = None;
        Ok(())
    }

    /// 告诉服务器「这些目录的内容变了」，让它重新读这一层的图片。
    pub fn notify_dirs(&self, local_dirs: &[String]) -> Result<usize, MediaServerError> {
        if local_dirs.is_empty() {
            return Ok(0);
        }
        let updates: Vec<Value> = local_dirs
            .iter()
            .map(|dir| json!({"Path": self.map_path(dir), "UpdateType": "Created"}))
            .collect();
        let count = updates.len();
        self.request(
            "/Library/Media/Updated",
            "POST",
            Some(&json!({ "Updates": updates })),
        )?;
        Ok(count)
    }

    // ------------------------------------------------------------------
    // 批量操作
    // ------------------------------------------------------------------

    /// 按本地路径批量刷新图片（并发上限 `REFRESH_WORKERS`，同一条目只刷一次）。
    pub fn refresh_paths(&self, local_paths: &[String], pause: f64) -> Result<Value, MediaServerError> {
        if local_paths.is_empty() {
            return Ok(json!({"matched": 0, "refreshed": 0, "missing": [], "failed": []}));
        }
        let reuse = if local_paths.len() <= INDEX_REUSE_MAX {
            INDEX_REUSE_TTL
        } else {
            0.0
        };
        let index = self.path_index(false, reuse)?;
        let mut matched = 0usize;
        let mut missing: Vec<String> = Vec::new();
        let mut by_id: HashMap<String, Vec<String>> = HashMap::new();
        let mut ids: Vec<String> = Vec::new();
        for local_path in local_paths {
            let remote = self.map_path(local_path);
            let entry = index
                .get(&remote)
                .or_else(|| index.get(&strip_strm(&remote)));
            let Some(entry) = entry else {
                missing.push(remote);
                continue;
            };
            matched += 1;
            if !by_id.contains_key(&entry.id) {
                ids.push(entry.id.clone());
            }
            by_id.entry(entry.id.clone()).or_default().push(remote);
        }

        let mut refreshed = 0usize;
        let mut failed: Vec<String> = Vec::new();
        if !ids.is_empty() {
            let workers = REFRESH_WORKERS.min(ids.len());
            let next_index = AtomicUsize::new(0);
            let pause_gate: Mutex<Option<Instant>> = Mutex::new(None);
            let results: Vec<Mutex<Option<Result<(), String>>>> =
                ids.iter().map(|_| Mutex::new(None)).collect();
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        let i = next_index.fetch_add(1, Ordering::SeqCst);
                        if i >= ids.len() {
                            break;
                        }
                        if pause > 0.0 {
                            let wait = {
                                let mut gate = pause_gate.lock().unwrap_or_else(|e| e.into_inner());
                                let now = Instant::now();
                                let base = match *gate {
                                    Some(at) if at > now => at,
                                    _ => now,
                                };
                                let wait = base.saturating_duration_since(now);
                                *gate = Some(base + Duration::from_secs_f64(pause));
                                wait
                            };
                            if !wait.is_zero() {
                                std::thread::sleep(wait);
                            }
                        }
                        let res = self
                            .refresh_item(&ids[i])
                            .map_err(|exc| exc.0);
                        *results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                    });
                }
            });
            for (i, item_id) in ids.iter().enumerate() {
                let outcome = results[i]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .unwrap_or_else(|| Err("刷新未执行".to_string()));
                let remotes = &by_id[item_id];
                match outcome {
                    Ok(()) => refreshed += remotes.len(),
                    Err(message) => {
                        for remote in remotes {
                            failed.push(format!("{}: {}", remote_name(remote), message));
                        }
                        log_warn("mediaserver", &format!("刷新失败：{message}"));
                    }
                }
            }
            if ids.len() > INDEX_REUSE_MAX {
                log_info(
                    "mediaserver",
                    &format!(
                        "批量刷新：{matched} 条路径 → {} 个条目，并发 {workers}",
                        ids.len()
                    ),
                );
            }
        }

        if !missing.is_empty() {
            log_warn(
                "mediaserver",
                &format!(
                    "{} 个文件在媒体服务器里找不到对应条目。通常是 path_map 没配：容器里看到的是 {}，而服务端记录的是另一种前缀",
                    missing.len(),
                    missing[0]
                ),
            );
            if let Some(sample) = index.keys().next() {
                log_info(
                    "mediaserver",
                    &format!(
                        "对照：映射后应为 {}，而服务端实际记录形如 {sample}",
                        missing[0]
                    ),
                );
            }
        }
        let missing: Vec<String> = missing.into_iter().take(50).collect();
        let failed: Vec<String> = failed.into_iter().take(20).collect();
        Ok(json!({
            "matched": matched,
            "refreshed": refreshed,
            "missing": missing,
            "failed": failed,
        }))
    }

    /// 检查这些文件在媒体服务器里到底有没有图，用于刷新后自检。
    pub fn audit_images(&self, local_paths: &[String]) -> Result<Value, MediaServerError> {
        if local_paths.is_empty() {
            return Ok(json!({"checked": 0, "without_image": [], "unknown": []}));
        }
        let index = self.path_index(true, 0.0)?;
        let mut checked = 0usize;
        let mut without: Vec<String> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        for local_path in local_paths {
            let remote = self.map_path(local_path);
            let entry = index
                .get(&remote)
                .or_else(|| index.get(&strip_strm(&remote)));
            let Some(entry) = entry else {
                unknown.push(remote);
                continue;
            };
            checked += 1;
            if !entry.has_image {
                without.push(remote);
            }
        }
        let without: Vec<String> = without.into_iter().take(50).collect();
        let unknown: Vec<String> = unknown.into_iter().take(50).collect();
        Ok(json!({
            "checked": checked,
            "without_image": without,
            "unknown": unknown,
        }))
    }
}

/// 从配置对象建客户端。
pub fn build_client(server: &ServerConfig) -> Result<MediaServerClient, MediaServerError> {
    MediaServerClient::new(
        &server.url,
        &server.api_key,
        &server.r#type,
        server.timeout,
        server.path_map.clone(),
        server.insecure,
    )
}

/// 管理配置里的多台 Emby / Jellyfin；连通状态缓存 60 秒。
pub struct ServerPool {
    cfg: SharedConfig,
    cache_seconds: f64,
    clients: Mutex<HashMap<String, Arc<MediaServerClient>>>,
    status: Mutex<HashMap<String, (f64, ServerInfo)>>,
}

impl ServerPool {
    pub fn new(cfg: impl Into<SharedConfig>) -> Arc<Self> {
        Self::with_cache(cfg, 60.0)
    }

    pub fn with_cache(cfg: impl Into<SharedConfig>, cache_seconds: f64) -> Arc<Self> {
        Arc::new(Self {
            cfg: cfg.into(),
            cache_seconds,
            clients: Mutex::new(HashMap::new()),
            status: Mutex::new(HashMap::new()),
        })
    }

    pub fn servers(&self) -> Vec<ServerConfig> {
        self.cfg
            .load()
            .servers
            .iter()
            .filter(|server| server.enabled)
            .cloned()
            .collect()
    }

    pub fn reset_cache(&self) {
        self.clients.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.status.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn client(&self, server: &ServerConfig) -> Result<Arc<MediaServerClient>, MediaServerError> {
        let key = format!(
            "{}|{}|{}",
            server.name,
            server.url,
            truncate_chars(&server.api_key, 6)
        );
        {
            let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = clients.get(&key) {
                return Ok(Arc::clone(existing));
            }
        }
        let client = Arc::new(build_client(server)?);
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let entry = clients
            .entry(key)
            .or_insert_with(|| Arc::clone(&client));
        Ok(Arc::clone(entry))
    }

    pub fn test(&self, server: &ServerConfig, force: bool) -> ServerInfo {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        if !force {
            let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ts, info)) = status.get(&server.name) {
                if now - ts < self.cache_seconds {
                    return info.clone();
                }
            }
        }
        let info = match self.client(server) {
            Ok(client) => client.info(),
            Err(exc) => ServerInfo {
                ok: false,
                kind: server.r#type.clone(),
                detail: exc.0,
                ..Default::default()
            },
        };
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(server.name.clone(), (now, info.clone()));
        info
    }

    pub fn test_all(&self, force: bool) -> Vec<Value> {
        let mut results: Vec<Value> = Vec::new();
        for server in self.servers() {
            let info = self.test(&server, force);
            if info.ok {
                log_info(
                    "mediaserver",
                    &format!(
                        "媒体服务器 {} 连接正常：{}（{}）",
                        server.name, info.detail, info.kind
                    ),
                );
            } else {
                log_error(
                    "mediaserver",
                    &format!("媒体服务器 {} 连接失败：{}", server.name, info.detail),
                );
            }
            let kind = if info.kind.is_empty() {
                server.r#type.clone()
            } else {
                info.kind.clone()
            };
            results.push(json!({
                "name": server.name,
                "server_name": info.name,
                "type": kind,
                "url": server.url,
                "ok": info.ok,
                "kind": info.kind,
                "version": info.version,
                "detail": info.detail,
            }));
        }
        results
    }

    /// 给状态接口用的精简信息（带缓存的连通状态）。
    pub fn snapshot(&self) -> Vec<Value> {
        let mut rows: Vec<Value> = Vec::new();
        for server in self.servers() {
            let info = self.test(&server, false);
            let kind = if info.kind.is_empty() {
                server.r#type.clone()
            } else {
                info.kind.clone()
            };
            rows.push(json!({
                "name": server.name,
                "type": kind,
                "url": server.url,
                "ok": info.ok,
                "version": info.version,
                "detail": info.detail,
                "refresh_after": server.refresh_after,
                "path_map": server.path_map,
            }));
        }
        rows
    }

    /// 所有服务器刷新一批路径的图片，并按需回查结果。
    pub fn refresh(&self, local_paths: &[String]) -> Vec<Value> {
        let mut results: Vec<Value> = Vec::new();
        for server in self.servers() {
            if !server.refresh_after {
                continue;
            }
            let client = match self.client(&server) {
                Ok(client) => client,
                Err(exc) => {
                    log_error(
                        "mediaserver",
                        &format!("媒体服务器 {} 刷新失败：{}", server.name, exc),
                    );
                    results.push(json!({"name": server.name, "ok": false, "message": exc.0}));
                    continue;
                }
            };
            let result = match client.refresh_paths(local_paths, 0.0) {
                Ok(result) => result,
                Err(exc) => {
                    log_error(
                        "mediaserver",
                        &format!("媒体服务器 {} 刷新失败：{}", server.name, exc),
                    );
                    results.push(json!({"name": server.name, "ok": false, "message": exc.0}));
                    continue;
                }
            };
            let matched = result["matched"].as_u64().unwrap_or(0);
            let refreshed = result["refreshed"].as_u64().unwrap_or(0);
            let message = format!(
                "匹配 {matched} 条，已刷新 {refreshed} 条（提交 {} 条）",
                local_paths.len()
            );
            log_info(
                "mediaserver",
                &format!("媒体服务器 {}：{message}", server.name),
            );

            let mut verified = Value::Null;
            if server.verify_after && refreshed > 0 {
                let wait = (1.0 + refreshed as f64 * 0.05).min(5.0);
                std::thread::sleep(Duration::from_secs_f64(wait));
                match client.audit_images(local_paths) {
                    Ok(value) => verified = value,
                    Err(exc) => {
                        log_warn(
                            "mediaserver",
                            &format!("{} 回查失败：{}", server.name, exc),
                        );
                    }
                }
                if verified.is_object() {
                    let missing: Vec<String> = verified["without_image"]
                        .as_array()
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default();
                    if !missing.is_empty() {
                        let sample: Vec<String> = missing
                            .iter()
                            .take(3)
                            .map(|p| remote_name(p))
                            .collect();
                        log_warn(
                            "mediaserver",
                            &format!(
                                "{} 回查：{} 条仍无海报。若是刚刮完，稍等几分钟让它建索引；持续如此请看日志里的文件名：{}",
                                server.name,
                                missing.len(),
                                sample.join(", ")
                            ),
                        );
                    } else {
                        log_info(
                            "mediaserver",
                            &format!(
                                "{} 回查：{} 条全部已有海报",
                                server.name,
                                verified["checked"].as_u64().unwrap_or(0)
                            ),
                        );
                    }
                }
            }

            if server.scan_after {
                match client.scan_library() {
                    Ok(()) => log_info(
                        "mediaserver",
                        &format!("媒体服务器 {}：已触发媒体库扫描", server.name),
                    ),
                    Err(exc) => {
                        log_warn(
                            "mediaserver",
                            &format!("{} 触发扫描失败：{}", server.name, exc),
                        );
                    }
                }
            }

            results.push(json!({
                "name": server.name,
                "ok": true,
                "message": message,
                "matched": matched,
                "refreshed": refreshed,
                "missing": result["missing"],
                "failed": result["failed"],
                "verify": verified,
            }));
        }
        results
    }

    pub fn scan_all(&self) -> Vec<Value> {
        let mut results: Vec<Value> = Vec::new();
        for server in self.servers() {
            match self.client(&server) {
                Ok(client) => match client.scan_library() {
                    Ok(()) => {
                        log_info(
                            "mediaserver",
                            &format!("媒体服务器 {}：已触发媒体库扫描", server.name),
                        );
                        results.push(json!({
                            "name": server.name,
                            "ok": true,
                            "message": "已触发媒体库扫描",
                        }));
                    }
                    Err(exc) => {
                        log_error(
                            "mediaserver",
                            &format!("媒体服务器 {} 扫描失败：{}", server.name, exc),
                        );
                        results.push(json!({
                            "name": server.name,
                            "ok": false,
                            "message": exc.0,
                        }));
                    }
                },
                Err(exc) => {
                    log_error(
                        "mediaserver",
                        &format!("媒体服务器 {} 扫描失败：{}", server.name, exc),
                    );
                    results.push(json!({
                        "name": server.name,
                        "ok": false,
                        "message": exc.0,
                    }));
                }
            }
        }
        results
    }

    /// 补完文件夹封面后通知所有服务器重扫这些目录。
    pub fn notify_dirs(&self, local_dirs: &[String]) -> Vec<Value> {
        let mut results: Vec<Value> = Vec::new();
        for server in self.servers() {
            let outcome = self
                .client(&server)
                .and_then(|client| client.notify_dirs(local_dirs));
            match outcome {
                Ok(count) => {
                    log_info(
                        "mediaserver",
                        &format!("媒体服务器 {}：已提交 {count} 个目录的重扫请求", server.name),
                    );
                    results.push(json!({
                        "name": server.name,
                        "ok": true,
                        "count": count,
                        "message": format!("已提交 {count} 个目录重扫"),
                    }));
                }
                Err(exc) => {
                    log_warn(
                        "mediaserver",
                        &format!("媒体服务器 {} 通知目录变更失败：{}", server.name, exc),
                    );
                    results.push(json!({
                        "name": server.name,
                        "ok": false,
                        "message": exc.0,
                    }));
                }
            }
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    struct FakeServer {
        url: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        seen: Arc<Mutex<Vec<SeenRequest>>>,
    }

    #[derive(Debug, Clone)]
    struct SeenRequest {
        method: String,
        target: String,
        auth: String,
        body: String,
    }

    impl FakeServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&SeenRequest) -> (u16, String) + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(AtomicBool::new(false));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let stop_for = Arc::clone(&stop);
            let seen_for = Arc::clone(&seen);
            let handler = Arc::new(handler);
            let handle = std::thread::spawn(move || {
                while !stop_for.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let handler = Arc::clone(&handler);
                            let seen = Arc::clone(&seen_for);
                            std::thread::spawn(move || {
                                let mut buf = Vec::new();
                                let mut chunk = [0u8; 4096];
                                loop {
                                    let n = match stream.read(&mut chunk) {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => n,
                                    };
                                    buf.extend_from_slice(&chunk[..n]);
                                    if let Some(pos) = find_header_end(&buf) {
                                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                                        let length = head
                                            .lines()
                                            .find_map(|line| {
                                                let lower = line.to_lowercase();
                                                lower.strip_prefix("content-length:").map(|v| {
                                                    v.trim().parse::<usize>().unwrap_or(0)
                                                })
                                            })
                                            .unwrap_or(0);
                                        while buf.len() < pos + 4 + length {
                                            match stream.read(&mut chunk) {
                                                Ok(0) | Err(_) => break,
                                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                            }
                                        }
                                        let body =
                                            String::from_utf8_lossy(&buf[pos + 4..]).to_string();
                                        let mut lines = head.lines();
                                        let first = lines.next().unwrap_or("");
                                        let mut parts = first.split_whitespace();
                                        let method = parts.next().unwrap_or("").to_string();
                                        let target = parts.next().unwrap_or("").to_string();
                                        let mut auth = String::new();
                                        for line in lines {
                                            if let Some((k, v)) = line.split_once(':') {
                                                if k.trim().eq_ignore_ascii_case("authorization")
                                                    || k.trim().eq_ignore_ascii_case("x-emby-token")
                                                {
                                                    auth = format!("{}: {}", k.trim(), v.trim());
                                                }
                                            }
                                        }
                                        let req = SeenRequest {
                                            method,
                                            target,
                                            auth,
                                            body,
                                        };
                                        seen.lock().unwrap().push(req.clone());
                                        let (status, payload) = handler(&req);
                                        let reason = match status {
                                            200 => "OK",
                                            204 => "No Content",
                                            401 => "Unauthorized",
                                            403 => "Forbidden",
                                            500 => "Internal Server Error",
                                            _ => "Status",
                                        };
                                        let response = format!(
                                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                            payload.len()
                                        );
                                        let _ = stream.write_all(response.as_bytes());
                                        let _ = stream.flush();
                                        break;
                                    }
                                }
                            });
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url: format!("http://127.0.0.1:{port}"),
                stop,
                handle: Some(handle),
                seen,
            }
        }

        fn seen(&self) -> Vec<SeenRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    fn client_for(url: &str) -> MediaServerClient {
        MediaServerClient::new(url, "test-key", "emby", 5, BTreeMap::new(), false).unwrap()
    }

    #[test]
    fn new_validates_and_normalizes() {
        let err = MediaServerClient::new("", "k", "emby", 5, BTreeMap::new(), false)
            .err()
            .unwrap();
        assert_eq!(err.0, "未配置服务器地址");
        let err = MediaServerClient::new("http://x", "", "emby", 5, BTreeMap::new(), false)
            .err()
            .unwrap();
        assert_eq!(err.0, "未配置 API 密钥");
        let client =
            MediaServerClient::new("http://x/", "k", "weird", 5, BTreeMap::new(), false).unwrap();
        assert_eq!(client.url, "http://x");
        assert_eq!(client.kind_now(), "auto");
    }

    #[test]
    fn map_path_and_strip_strm() {
        let mut map = BTreeMap::new();
        map.insert("D:/media".to_string(), "/mnt/media".to_string());
        let client = MediaServerClient::new("http://x", "k", "emby", 5, map, false).unwrap();
        assert_eq!(client.map_path("D:/media/电影/甲.strm"), "/mnt/media/电影/甲.strm");
        assert_eq!(client.map_path("D:\\media\\电影\\甲.strm"), "/mnt/media/电影/甲.strm");
        assert_eq!(client.map_path("E:/other/a.strm"), "E:/other/a.strm");
        assert_eq!(strip_strm("/mnt/media/a.STRM"), "/mnt/media/a");
        assert_eq!(strip_strm("/mnt/media/a.mkv"), "/mnt/media/a.mkv");
    }

    #[test]
    fn auth_falls_back_through_styles_and_remembers() {
        let server = FakeServer::start(|req| {
            let ok = req.target.starts_with("/System/Info") || req.target.contains("/Items");
            if ok && req.auth.starts_with("authorization: MediaBrowser Token=\"test-key\"") {
                (200, r#"{"ServerName":"假Emby","Version":"4.8.0"}"#.to_string())
            } else {
                (401, r#"{"error":"denied"}"#.to_string())
            }
        });
        let client = client_for(&server.url);
        let info = client.info();
        assert!(info.ok, "{}", info.detail);
        assert_eq!(info.name, "假Emby");
        assert_eq!(info.version, "4.8.0");
        assert_eq!(info.detail, "假Emby / 4.8.0");
        assert_eq!(client.auth_style().as_deref(), Some("media_browser"));
        // 记住后不再尝试被拒的写法
        let before = server.seen().len();
        let info2 = client.info();
        assert!(info2.ok);
        assert_eq!(server.seen().len(), before + 1);
    }

    #[test]
    fn all_auth_styles_rejected_reports_clear_message() {
        let server = FakeServer::start(|_req| (401, r#"{"error":"bad key"}"#.to_string()));
        let client = client_for(&server.url);
        let info = client.info();
        assert!(!info.ok);
        assert!(
            info.detail.starts_with("鉴权失败：") && info.detail.contains("三种认证头都试过"),
            "{}",
            info.detail
        );
        let seen = server.seen();
        assert_eq!(seen.len(), 3);
        assert!(seen[1].auth.starts_with("x-emby-token"));
        assert!(seen[2].target.contains("api_key=test-key"));
    }

    #[test]
    fn detect_kind_reads_public_info() {
        let server = FakeServer::start(|req| {
            if req.target == "/System/Info/Public" {
                (200, r#"{"ProductName":"Jellyfin Server"}"#.to_string())
            } else {
                (200, r#"{"ServerName":"J","Version":"10.9"}"#.to_string())
            }
        });
        let client = MediaServerClient::new(&server.url, "k", "auto", 5, BTreeMap::new(), false)
            .unwrap();
        assert_eq!(client.detect_kind(), "jellyfin");
        assert!(server.seen()[0].auth.is_empty());
        let server2 = FakeServer::start(|req| {
            if req.target == "/System/Info/Public" {
                (200, r#"{"ProductName":"Emby Server"}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        });
        let client2 = MediaServerClient::new(&server2.url, "k", "auto", 5, BTreeMap::new(), false)
            .unwrap();
        assert_eq!(client2.detect_kind(), "emby");
        // auto 识别失败退 jellyfin
        let dead = "http://127.0.0.1:1";
        let client3 = MediaServerClient::new(dead, "k", "auto", 1, BTreeMap::new(), false).unwrap();
        assert_eq!(client3.detect_kind(), "jellyfin");
    }

    #[test]
    fn refresh_payload_never_replaces_images_and_dedups_items() {
        let server = FakeServer::start(|req| {
            if req.target.starts_with("/Items?") {
                (
                    200,
                    r#"{"Items":[{"Id":"id1","Path":"/media/a.strm"},{"Id":"id1","Path":"/media/a"},{"Id":"id2","Path":"/media/b.mkv"}]}"#
                        .to_string(),
                )
            } else if req.target.starts_with("/Items/id1/Refresh") {
                (204, String::new())
            } else if req.target.starts_with("/Items/id2/Refresh") {
                (500, r#"{"error":"boom"}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        });
        let client = client_for(&server.url);
        let paths = vec![
            "/media/a.strm".to_string(),
            "/media/a".to_string(),
            "/media/b.mkv".to_string(),
            "/media/missing.strm".to_string(),
        ];
        let result = client.refresh_paths(&paths, 0.0).unwrap();
        assert_eq!(result["matched"], 3);
        assert_eq!(result["refreshed"], 2);
        assert_eq!(
            result["missing"].as_array().unwrap(),
            &vec![json!("/media/missing.strm")]
        );
        let failed = result["failed"].as_array().unwrap();
        assert_eq!(failed.len(), 1);
        assert!(failed[0].as_str().unwrap().starts_with("b.mkv: "), "{failed:?}");
        let seen = server.seen();
        let refreshes: Vec<&SeenRequest> = seen
            .iter()
            .filter(|r| r.method == "POST" && r.target.contains("/Refresh"))
            .collect();
        // id1 被两条路径命中只刷一次；id2 刷一次
        assert_eq!(refreshes.len(), 2, "{refreshes:?}");
        let req = refreshes
            .iter()
            .find(|r| r.target.starts_with("/Items/id1/Refresh"))
            .unwrap();
        assert!(req.target.contains("MetadataRefreshMode=Default"));
        assert!(req.target.contains("ImageRefreshMode=Default"));
        assert!(req.target.contains("ReplaceAllMetadata=false"));
        assert!(req.target.contains("ReplaceAllImages=false"));
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["ReplaceAllImages"], false);
        assert_eq!(body["ReplaceAllMetadata"], false);
        assert_eq!(body["ImageRefreshMode"], "Default");
        assert_eq!(body["MetadataRefreshMode"], "Default");
        let index_req = seen
            .iter()
            .find(|r| r.target.starts_with("/Items?"))
            .unwrap();
        assert!(index_req
            .target
            .contains("IncludeItemTypes=Movie%2CEpisode%2CVideo%2CMusicVideo"));
        assert!(index_req.target.contains("Fields=Path&"));
        assert!(index_req.target.contains("EnableImages=false"));
    }

    #[test]
    fn path_index_paginates_and_caches() {
        let mut first_items: Vec<String> = Vec::new();
        for i in 0..PAGE_SIZE {
            first_items.push(format!(
                r#"{{"Id":"id{i}","Path":"/media/f{i}.strm","ImageTags":{{"Primary":"tag"}}}}"#
            ));
        }
        let page1 = format!(r#"{{"Items":[{}]}}"#, first_items.join(","));
        let page2 = r#"{"Items":[{"Id":"last","Path":"/media/last.mkv"}]}"#.to_string();
        let server = FakeServer::start(move |req| {
            if req.target.contains("StartIndex=0") {
                // 不查图片状态时服务端只回 Path 字段
                if req.target.contains("Path%2CImageTags") {
                    (200, page1.clone())
                } else {
                    (200, page1.replace(r#","ImageTags":{"Primary":"tag"}"#, ""))
                }
            } else {
                (200, page2.clone())
            }
        });
        let client = client_for(&server.url);
        let index = client.path_index(false, 0.0).unwrap();
        // 每个 .strm 条目同时按原路径与去掉后缀两种键登记
        assert_eq!(index.len(), PAGE_SIZE * 2 + 1);
        assert_eq!(index["/media/f0.strm"].id, "id0");
        assert!(!index["/media/f0.strm"].has_image);
        let sample = index["/media/last.mkv"].clone();
        assert_eq!(sample.id, "last");
        // 缓存命中不再发请求
        let before = server.seen().len();
        let cached = client.path_index(false, 30.0).unwrap();
        assert_eq!(cached.len(), index.len());
        assert_eq!(server.seen().len(), before);
        // 要看图片状态时永远拉新鲜数据
        let with_images = client.path_index(true, 30.0).unwrap();
        assert!(with_images["/media/f0.strm"].has_image);
        assert!(server.seen().len() > before);
        let last_req = server.seen().last().cloned().unwrap();
        assert!(last_req.target.contains("Fields=Path%2CImageTags"));
    }

    #[test]
    fn notify_dirs_maps_paths_and_skips_empty() {
        let server = FakeServer::start(|_req| (204, String::new()));
        let mut map = BTreeMap::new();
        map.insert("D:/media".to_string(), "/mnt/media".to_string());
        let client = MediaServerClient::new(&server.url, "k", "emby", 5, map, false).unwrap();
        assert_eq!(client.notify_dirs(&[]).unwrap(), 0);
        assert!(server.seen().is_empty());
        let count = client
            .notify_dirs(&["D:/media/电影/甲".to_string(), "D:/media/电影/乙".to_string()])
            .unwrap();
        assert_eq!(count, 2);
        let seen = server.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, "POST");
        assert_eq!(seen[0].target, "/Library/Media/Updated");
        let body: Value = serde_json::from_str(&seen[0].body).unwrap();
        let updates = body["Updates"].as_array().unwrap();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0]["Path"], "/mnt/media/电影/甲");
        assert_eq!(updates[0]["UpdateType"], "Created");
        // 扫描库
        client.scan_library().unwrap();
        assert_eq!(server.seen().last().unwrap().target, "/Library/Refresh");
    }

    #[test]
    fn audit_images_reports_missing_and_unknown() {
        let server = FakeServer::start(|req| {
            if req.target.starts_with("/Items?") {
                (
                    200,
                    r#"{"Items":[{"Id":"1","Path":"/m/a.strm","ImageTags":{"Primary":"p"}},{"Id":"2","Path":"/m/b.strm"}]}"#
                        .to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        });
        let client = client_for(&server.url);
        let result = client
            .audit_images(&[
                "/m/a.strm".to_string(),
                "/m/b".to_string(),
                "/m/c.strm".to_string(),
            ])
            .unwrap();
        assert_eq!(result["checked"], 2);
        assert_eq!(result["without_image"], json!(["/m/b"]));
        assert_eq!(result["unknown"], json!(["/m/c.strm"]));
    }

    fn cfg_with_servers(servers: Vec<ServerConfig>) -> Arc<Config> {
        let mut cfg = Config::default();
        cfg.servers = servers;
        Arc::new(cfg)
    }

    #[test]
    fn pool_snapshot_caches_status_and_reports_fields() {
        let server = FakeServer::start(|req| {
            if req.target == "/System/Info" {
                (200, r#"{"ServerName":"假Emby","Version":"4.8.0"}"#.to_string())
            } else if req.target == "/System/Info/Public" {
                (200, r#"{"ProductName":"Emby Server"}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        });
        let cfg = cfg_with_servers(vec![
            ServerConfig {
                name: "main".into(),
                r#type: "emby".into(),
                enabled: true,
                url: server.url.clone(),
                api_key: "k".into(),
                path_map: [("D:/m".to_string(), "/m".to_string())].into_iter().collect(),
                ..Default::default()
            },
            ServerConfig {
                name: "off".into(),
                enabled: false,
                url: "http://127.0.0.1:1".into(),
                api_key: "k".into(),
                ..Default::default()
            },
        ]);
        let pool = ServerPool::new(cfg);
        assert_eq!(pool.servers().len(), 1);
        let rows = pool.snapshot();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "main");
        assert_eq!(rows[0]["type"], "emby");
        assert_eq!(rows[0]["ok"], true);
        assert_eq!(rows[0]["version"], "4.8.0");
        assert_eq!(rows[0]["detail"], "假Emby / 4.8.0");
        assert_eq!(rows[0]["refresh_after"], true);
        assert_eq!(rows[0]["path_map"]["D:/m"], "/m");
        // 缓存 60 秒内不重复请求
        let before = server.seen().len();
        let _ = pool.snapshot();
        assert_eq!(server.seen().len(), before);
        // force 测试绕过缓存并带完整字段
        let results = pool.test_all(true);
        assert_eq!(results[0]["server_name"], "假Emby");
        assert_eq!(results[0]["kind"], "emby");
        assert_eq!(results[0]["url"], server.url);
        assert_eq!(results[0]["ok"], true);
        assert!(server.seen().len() > before);
    }

    #[test]
    fn pool_test_failure_uses_server_type_and_detail() {
        let cfg = cfg_with_servers(vec![ServerConfig {
            name: "bad".into(),
            r#type: "jellyfin".into(),
            enabled: true,
            url: "".into(),
            api_key: "".into(),
            ..Default::default()
        }]);
        let pool = ServerPool::new(cfg);
        let results = pool.test_all(true);
        assert_eq!(results[0]["ok"], false);
        assert_eq!(results[0]["type"], "jellyfin");
        assert_eq!(results[0]["detail"], "未配置服务器地址");
        // 没有启用中的服务器时为空
        let empty = ServerPool::new(cfg_with_servers(vec![]));
        assert!(empty.snapshot().is_empty());
        assert!(empty.notify_dirs(&["/x".to_string()]).is_empty());
    }

    #[test]
    fn pool_refresh_notifies_and_scans() {
        let server = FakeServer::start(|req| {
            if req.target.starts_with("/Items?") {
                (
                    200,
                    r#"{"Items":[{"Id":"1","Path":"/m/a.strm","ImageTags":{}}]}"#.to_string(),
                )
            } else if req.target.starts_with("/Items/1/Refresh") {
                (204, String::new())
            } else {
                (204, String::new())
            }
        });
        let cfg = cfg_with_servers(vec![ServerConfig {
            name: "main".into(),
            r#type: "emby".into(),
            enabled: true,
            url: server.url.clone(),
            api_key: "k".into(),
            verify_after: true,
            scan_after: true,
            ..Default::default()
        }]);
        let pool = ServerPool::new(cfg);
        let results = pool.refresh(&["/m/a.strm".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["matched"], 1);
        assert_eq!(results[0]["refreshed"], 1);
        assert_eq!(results[0]["message"], "匹配 1 条，已刷新 1 条（提交 1 条）");
        // 回查：条目没有 Primary 图
        assert_eq!(results[0]["verify"]["checked"], 1);
        assert_eq!(
            results[0]["verify"]["without_image"],
            json!(["/m/a.strm"])
        );
        let seen = server.seen();
        assert!(seen.iter().any(|r| r.target == "/Library/Refresh"));
        assert!(seen
            .iter()
            .any(|r| r.target.starts_with("/Items?") && r.target.contains("ImageTags")));
        // 通知目录
        let notes = pool.notify_dirs(&["/m/甲".to_string()]);
        assert_eq!(notes[0]["ok"], true);
        assert_eq!(notes[0]["count"], 1);
        // 扫描
        let scans = pool.scan_all();
        assert_eq!(scans[0]["ok"], true);
        assert_eq!(scans[0]["message"], "已触发媒体库扫描");
    }
}
