//! 配置加载：config.yaml + 环境变量覆盖。
//!
//! 环境变量统一加 `WS_` 前缀，嵌套字段用双下划线连接，例如：
//! `WS_SCAN__CONCURRENCY=4`、`WS_WEB__PORT=9000`、
//! `WS_SERVERS__0__URL=http://192.168.1.10:8096`。
//! 值的类型按 YAML 规则推断（true/false/数字/列表用逗号分隔）。
//!
//! 与 Python 版的兼容点：
//! - 默认值、字段顺序、`validate()` 的校正规则与中文提示逐条一致；
//! - 旧的默认值迁移（timeout 240→30 / probe_timeout 20→8 / frames 5→2 /
//!   thumb.enabled false→true / extensions [".strm"]→全格式）会在加载时原地
//!   写回 yaml，只改对应行，保留注释；
//! - `save()` 写出完整生效配置（注释不保留），字段顺序固定。

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Deserializer, Serialize};
use serde_yaml::Value;

use crate::logs::{log_info, log_warn};
use crate::media::SUPPORTED_EXTENSIONS;
use crate::specs;

pub const DEFAULT_CONFIG_PATH: &str = "/config/config.yaml";

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ConfigError {}

impl From<std::io::Error> for ConfigError {
    fn from(err: std::io::Error) -> Self {
        ConfigError(err.to_string())
    }
}

pub type ConfigResult<T> = Result<T, ConfigError>;

/// 进程内共享的当前配置：Runner / Scheduler / Watcher / Picker / ServerPool
/// 以及网页接口都拿着同一个句柄，网页「设置」保存后整份替换，下一次读取
/// 就是新配置，不用重启进程。
#[derive(Clone)]
pub struct SharedConfig {
    inner: Arc<RwLock<Arc<Config>>>,
}

impl SharedConfig {
    pub fn new(cfg: Config) -> Self {
        Self::from_arc(Arc::new(cfg))
    }

    pub fn from_arc(cfg: Arc<Config>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(cfg)),
        }
    }

    pub fn load(&self) -> Arc<Config> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn replace(&self, cfg: Config) -> Arc<Config> {
        let cfg = Arc::new(cfg);
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) = Arc::clone(&cfg);
        cfg
    }
}

impl From<Config> for SharedConfig {
    fn from(cfg: Config) -> Self {
        Self::new(cfg)
    }
}

impl From<Arc<Config>> for SharedConfig {
    fn from(cfg: Arc<Config>) -> Self {
        Self::from_arc(cfg)
    }
}

fn default_roots() -> Vec<String> {
    vec!["/media".to_string()]
}

pub fn default_extensions() -> Vec<String> {
    SUPPORTED_EXTENSIONS.iter().map(|s| s.to_string()).collect()
}

fn default_frame_positions() -> Vec<f64> {
    vec![0.15, 0.30, 0.45, 0.60, 0.75]
}

fn default_bypass_hosts() -> Vec<String> {
    vec!["127.0.0.1".into(), "localhost".into(), "::1".into()]
}

// ----------------------------------------------------------------------
// 反序列化辅助：接受单值或列表、servers 接受单条或列表
// ----------------------------------------------------------------------

fn one_or_many_string<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(s) => Ok(vec![s]),
        OneOrMany::Many(v) => Ok(v),
    }
}

fn one_or_many_f64<'de, D>(deserializer: D) -> Result<Vec<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(f64),
        Many(Vec<f64>),
    }
    match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(x) => Ok(vec![x]),
        OneOrMany::Many(v) => Ok(v),
    }
}

fn de_servers<'de, D>(deserializer: D) -> Result<Vec<ServerConfig>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let items: Vec<Value> = match value {
        Value::Null => Vec::new(),
        Value::Sequence(seq) => seq,
        other => vec![other],
    };
    let mut servers = Vec::new();
    for item in items {
        match item {
            Value::Mapping(map) => {
                let server: ServerConfig = serde_yaml::from_value(Value::Mapping(map))
                    .map_err(serde::de::Error::custom)?;
                servers.push(server);
            }
            other => {
                log_warn(
                    "config",
                    &format!("servers 里有一项不是字典，已忽略：{other:?}"),
                );
            }
        }
    }
    Ok(servers)
}

// ----------------------------------------------------------------------
// 配置结构
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ScanConfig {
    #[serde(deserialize_with = "one_or_many_string")]
    pub roots: Vec<String>,
    pub recursive: bool,
    #[serde(deserialize_with = "one_or_many_string")]
    pub extensions: Vec<String>,
    /// auto / full / incremental / manual
    pub mode: String,
    pub autostart: bool,
    pub interval_minutes: i64,
    /// incremental / full
    pub schedule_mode: String,
    pub concurrency: i64,
    pub timeout: i64,
    pub probe_timeout: i64,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            roots: default_roots(),
            recursive: true,
            extensions: default_extensions(),
            mode: "manual".into(),
            autostart: false,
            interval_minutes: 0,
            schedule_mode: "incremental".into(),
            concurrency: 3,
            timeout: 30,
            probe_timeout: 8,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PosterConfig {
    pub width: i64,
    pub height: i64,
    pub mode: String,
    /// 用户在网页里主动选过海报模式
    pub mode_explicit: bool,
}

impl Default for PosterConfig {
    fn default() -> Self {
        Self {
            width: 1000,
            height: 1500,
            mode: "crop".into(),
            mode_explicit: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FanartConfig {
    pub width: i64,
    pub height: i64,
}

impl Default for FanartConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ThumbConfig {
    pub enabled: bool,
    pub width: i64,
    pub height: i64,
    pub enabled_explicit: bool,
}

impl Default for ThumbConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            width: 1000,
            height: 562,
            enabled_explicit: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ScrapeConfig {
    pub frames: i64,
    #[serde(deserialize_with = "one_or_many_f64")]
    pub frame_positions: Vec<f64>,
    pub min_width: i64,
    pub poster: PosterConfig,
    pub fanart: FanartConfig,
    pub thumb: ThumbConfig,
    pub write_nfo: bool,
    pub write_poster: bool,
    pub write_fanart: bool,
    pub overwrite: String,
    pub jpeg_quality: i64,
}

impl Default for ScrapeConfig {
    fn default() -> Self {
        Self {
            frames: 2,
            frame_positions: default_frame_positions(),
            min_width: 320,
            poster: PosterConfig::default(),
            fanart: FanartConfig::default(),
            thumb: ThumbConfig::default(),
            write_nfo: true,
            write_poster: true,
            write_fanart: true,
            overwrite: "missing".into(),
            jpeg_quality: 92,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LinksConfig {
    pub enabled: bool,
    pub max_inflight: i64,
    pub per_host_inflight: i64,
    pub rate_per_minute: f64,
    pub burst: i64,
    pub min_gap_ms: i64,
    pub queue_max: i64,
    pub acquire_timeout: f64,
    #[serde(deserialize_with = "one_or_many_string")]
    pub bypass_hosts: Vec<String>,
    /// 公网地址 → 内网地址：strm 里写的是穿透域名，服务其实就在本机时用它改道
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

impl Default for LinksConfig {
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
            bypass_hosts: default_bypass_hosts(),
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ServerConfig {
    pub name: String,
    /// jellyfin / emby / auto（自动识别）
    pub r#type: String,
    pub enabled: bool,
    pub url: String,
    pub api_key: String,
    pub timeout: i64,
    /// 容器内路径 → 媒体服务器看到的路径
    pub path_map: BTreeMap<String, String>,
    pub refresh_after: bool,
    pub verify_after: bool,
    pub scan_after: bool,
    pub insecure: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            r#type: "auto".into(),
            enabled: false,
            url: String::new(),
            api_key: String::new(),
            timeout: 30,
            path_map: BTreeMap::new(),
            refresh_after: true,
            verify_after: true,
            scan_after: false,
            insecure: false,
        }
    }
}

impl ServerConfig {
    pub fn label(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        let kind = if self.r#type.is_empty() { "server" } else { &self.r#type };
        let url = if self.url.is_empty() { "未配置" } else { &self.url };
        format!("{kind}-{url}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AuthConfig {
    pub enabled: bool,
    pub session_hours: u32,
    pub file: String,
    pub trust_proxy: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            session_hours: 168,
            file: "/config/auth.json".into(),
            trust_proxy: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WebConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub auth: AuthConfig,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            host: "0.0.0.0".into(),
            port: 6666,
            auth: AuthConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StorageConfig {
    pub state_db: String,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            state_db: "/config/state.db".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LogConfig {
    pub level: String,
    pub dir: String,
    pub file: String,
    pub max_mb: f64,
    pub backups: usize,
    pub console: bool,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "INFO".into(),
            dir: "/config/logs".into(),
            file: "strm-scraper.log".into(),
            max_mb: 5.0,
            backups: 5,
            console: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub scan: ScanConfig,
    pub scrape: ScrapeConfig,
    pub links: LinksConfig,
    #[serde(deserialize_with = "de_servers")]
    pub servers: Vec<ServerConfig>,
    pub web: WebConfig,
    pub storage: StorageConfig,
    pub log: LogConfig,
    /// 实际加载的配置文件路径，网页「设置」保存时写回这里；不参与 yaml 持久化
    #[serde(skip)]
    pub source: Option<PathBuf>,
    /// 加载时把旧默认值迁成新默认值产生的说明
    #[serde(skip)]
    pub migration_notes: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scan: ScanConfig::default(),
            scrape: ScrapeConfig::default(),
            links: LinksConfig::default(),
            servers: Vec::new(),
            web: WebConfig::default(),
            storage: StorageConfig::default(),
            log: LogConfig::default(),
            source: None,
            migration_notes: Vec::new(),
        }
    }
}

// ----------------------------------------------------------------------
// 加载
// ----------------------------------------------------------------------

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Sequence(seq)) => !seq.is_empty(),
        Some(Value::Mapping(map)) => !map.is_empty(),
        _ => false,
    }
}

fn as_mapping_mut(value: &mut Value) -> Option<&mut serde_yaml::Mapping> {
    match value {
        Value::Mapping(m) => Some(m),
        _ => None,
    }
}

fn get_i64(value: &Value) -> Option<i64> {
    value.as_i64()
}

/// 把环境变量字符串转成合适的 YAML 类型。
pub fn coerce(raw: &str) -> Value {
    let low = raw.trim().to_lowercase();
    if matches!(low.as_str(), "true" | "yes" | "on") {
        return Value::Bool(true);
    }
    if matches!(low.as_str(), "false" | "no" | "off") {
        return Value::Bool(false);
    }
    if matches!(low.as_str(), "" | "null" | "none") {
        return Value::Null;
    }
    if let Ok(i) = raw.trim().parse::<i64>() {
        return Value::Number(i.into());
    }
    if let Ok(f) = raw.trim().parse::<f64>() {
        if !f.is_nan() && !f.is_infinite() {
            return Value::Number(serde_yaml::Number::from(f));
        }
    }
    if raw.contains(',') {
        let items: Vec<Value> = raw
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_string()))
            .collect();
        return Value::Sequence(items);
    }
    Value::String(raw.to_string())
}

fn apply_one_env(raw: &mut Value, path: &[String], value: Value) {
    if path.len() == 1 {
        match raw {
            Value::Mapping(map) => {
                map.insert(Value::String(path[0].clone()), value);
            }
            Value::Sequence(seq) => {
                if let Ok(index) = path[0].parse::<usize>() {
                    while seq.len() <= index {
                        seq.push(Value::Mapping(serde_yaml::Mapping::new()));
                    }
                    seq[index] = value;
                }
            }
            _ => {}
        }
        return;
    }
    let part = &path[0];
    match raw {
        Value::Mapping(map) => {
            let key = Value::String(part.clone());
            let needs_init = !matches!(map.get(&key), Some(Value::Mapping(_)));
            if needs_init {
                map.insert(key.clone(), Value::Mapping(serde_yaml::Mapping::new()));
            }
            if let Some(entry) = map.get_mut(&key) {
                apply_one_env(entry, &path[1..], value);
            }
        }
        Value::Sequence(seq) => {
            if let Ok(index) = part.parse::<usize>() {
                while seq.len() <= index {
                    seq.push(Value::Mapping(serde_yaml::Mapping::new()));
                }
                if !matches!(seq[index], Value::Mapping(_)) {
                    seq[index] = Value::Mapping(serde_yaml::Mapping::new());
                }
                apply_one_env(&mut seq[index], &path[1..], value);
            }
        }
        _ => {}
    }
}

/// 把 `WS_A__B=v` 形式的环境变量写进配置。
pub fn apply_env(cfg: &mut Value, prefix: &str) {
    let mut keys: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k.starts_with(prefix))
        .collect();
    keys.sort();
    for (key, value) in keys {
        let rest = &key[prefix.len()..];
        let path: Vec<String> = rest.to_lowercase().split("__").map(|s| s.to_string()).collect();
        if path.is_empty() || path.iter().all(|p| p.is_empty()) {
            continue;
        }
        apply_one_env(cfg, &path, coerce(&value));
    }
}

fn deep_merge(base: &mut Value, override_value: Value) {
    match (base, override_value) {
        (Value::Mapping(base_map), Value::Mapping(over_map)) => {
            for (key, value) in over_map {
                match base_map.get_mut(&key) {
                    Some(existing) if matches!(existing, Value::Mapping(_)) && matches!(value, Value::Mapping(_)) => {
                        deep_merge(existing, value);
                    }
                    _ => {
                        base_map.insert(key, value);
                    }
                }
            }
        }
        (base_slot, other) => *base_slot = other,
    }
}

/// 旧版默认值迁移：只认旧默认值本身，返回（给用户看的说明, 需要写回文件的改动）。
fn migrate_stale_defaults(raw: &mut serde_yaml::Mapping) -> (Vec<String>, Vec<(String, String, Value, Value)>) {
    let mut notes: Vec<String> = Vec::new();
    let mut changed: Vec<(String, String, Value, Value)> = Vec::new();

    if let Some(scan) = raw.get_mut(Value::String("scan".into())).and_then(as_mapping_mut) {
        let k = Value::String("timeout".into());
        if scan.get(&k).and_then(get_i64) == Some(240) {
            scan.insert(k.clone(), Value::Number(30.into()));
            changed.push(("scan".into(), "timeout".into(), Value::Number(240.into()), Value::Number(30.into())));
            notes.push("抓帧超时从 240 秒收到 30 秒（这是单个时间点抓一帧的超时）：网盘源超过 30 秒基本就是被限流或链接废了，再等只会拖住整个队列".into());
        }
        let k = Value::String("probe_timeout".into());
        if scan.get(&k).and_then(get_i64) == Some(20) {
            scan.insert(k.clone(), Value::Number(8.into()));
            changed.push(("scan".into(), "probe_timeout".into(), Value::Number(20.into()), Value::Number(8.into())));
            notes.push("探测超时从 20 秒收到 8 秒，失效链接能更快放掉".into());
        }
    }

    if let Some(scrape) = raw.get_mut(Value::String("scrape".into())).and_then(as_mapping_mut) {
        let k = Value::String("frames".into());
        if scrape.get(&k).and_then(get_i64) == Some(5) {
            scrape.insert(k.clone(), Value::Number(2.into()));
            changed.push(("scrape".into(), "frames".into(), Value::Number(5.into()), Value::Number(2.into())));
            notes.push("采样帧数从 5 改成 2（取位置列表两端 0.15 / 0.75）：单文件抓帧次数少 60%，整库速度快一倍以上，海报质量基本没差别；想更挑剔改回 5 即可".into());
        }
        let thumb_key = Value::String("thumb".into());
        let need_thumb_migration = match scrape.get(&thumb_key) {
            Some(Value::Mapping(thumb)) => {
                thumb.get(Value::String("enabled".into())) == Some(&Value::Bool(false))
                    && !truthy(thumb.get(Value::String("enabled_explicit".into())))
            }
            _ => false,
        };
        if need_thumb_migration {
            if let Some(Value::Mapping(thumb)) = scrape.get_mut(&thumb_key) {
                thumb.insert(Value::String("enabled".into()), Value::Bool(true));
                thumb.insert(Value::String("enabled_explicit".into()), Value::Bool(true));
            }
            changed.push(("scrape".into(), "thumb.enabled".into(), Value::Bool(false), Value::Bool(true)));
            notes.push("缩略图默认改为开启（写 <名称>-thumb.jpg，Emby 的列表视图直接用）：已有文件会在下次扫描时补抓一帧生成；不想要的话在设置里关掉".into());
        }
    }
    (notes, changed)
}

/// 旧默认「只扫 .strm」→ 支持的全部格式。只认 `['.strm']` 这个旧默认值本身。
fn upgrade_extensions(raw: &mut serde_yaml::Mapping) -> bool {
    let Some(Value::Mapping(scan)) = raw.get_mut(Value::String("scan".into())) else {
        return false;
    };
    let key = Value::String("extensions".into());
    let is_old_default = match scan.get(&key) {
        Some(Value::Sequence(seq)) if seq.len() == 1 => seq[0].as_str() == Some(".strm"),
        _ => false,
    };
    if !is_old_default {
        return false;
    }
    let items: Vec<Value> = SUPPORTED_EXTENSIONS
        .iter()
        .map(|s| Value::String((*s).to_string()))
        .collect();
    scan.insert(key, Value::Sequence(items));
    true
}

fn legacy_server(legacy: &Value) -> Value {
    let mut map = serde_yaml::Mapping::new();
    let get = |m: &serde_yaml::Mapping, k: &str| m.get(Value::String(k.into())).cloned();
    match legacy {
        Value::Mapping(m) => {
            map.insert(Value::String("name".into()), Value::String("jellyfin".into()));
            map.insert(Value::String("type".into()), Value::String("jellyfin".into()));
            map.insert(
                Value::String("enabled".into()),
                Value::Bool(truthy(get(m, "enabled").as_ref())),
            );
            map.insert(
                Value::String("url".into()),
                get(m, "url").unwrap_or_else(|| Value::String(String::new())),
            );
            map.insert(
                Value::String("api_key".into()),
                get(m, "api_key").unwrap_or_else(|| Value::String(String::new())),
            );
            map.insert(
                Value::String("timeout".into()),
                get(m, "timeout").unwrap_or(Value::Number(30.into())),
            );
            let path_map = match get(m, "path_map") {
                Some(v) if matches!(v, Value::Mapping(_)) => v,
                _ => Value::Mapping(serde_yaml::Mapping::new()),
            };
            map.insert(Value::String("path_map".into()), path_map);
            map.insert(
                Value::String("refresh_after".into()),
                get(m, "refresh_after").unwrap_or(Value::Bool(true)),
            );
        }
        _ => {
            map.insert(Value::String("name".into()), Value::String("jellyfin".into()));
            map.insert(Value::String("type".into()), Value::String("jellyfin".into()));
            map.insert(Value::String("enabled".into()), Value::Bool(false));
        }
    }
    Value::Mapping(map)
}

fn normalize_nulls(value: &mut Value) {
    match value {
        Value::Mapping(map) => {
            let keys: Vec<Value> = map.keys().cloned().collect();
            for key in keys {
                let remove = matches!(map.get(&key), Some(Value::Null));
                if remove {
                    map.remove(&key);
                } else if let Some(entry) = map.get_mut(&key) {
                    normalize_nulls(entry);
                }
            }
        }
        Value::Sequence(seq) => {
            for entry in seq.iter_mut() {
                normalize_nulls(entry);
            }
        }
        _ => {}
    }
}

fn find_config_file() -> Option<PathBuf> {
    if let Ok(env) = std::env::var("WS_CONFIG") {
        let path = PathBuf::from(env);
        if path.is_file() {
            return Some(path);
        }
    }
    for candidate in [PathBuf::from("config.yaml"), PathBuf::from(DEFAULT_CONFIG_PATH)] {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

impl Config {
    /// 加载配置：`$WS_CONFIG` → `./config.yaml` → `/config/config.yaml`。
    pub fn load(path: Option<&Path>) -> ConfigResult<Config> {
        let mut raw = serde_yaml::to_value(Config::default())
            .map_err(|e| ConfigError(e.to_string()))?;
        let mut notes: Vec<String> = Vec::new();

        let candidate: Option<PathBuf> = match path {
            Some(p) => Some(p.to_path_buf()),
            None => find_config_file(),
        };
        let had_file = candidate.as_ref().map(|p| p.is_file()).unwrap_or(false);
        if let Some(candidate_path) = candidate.clone() {
            if had_file {
                let text = fs::read_to_string(&candidate_path)?;
                let loaded: Value = serde_yaml::from_str(&text)
                    .map_err(|e| ConfigError(format!("读取配置文件失败（{}）：{e}", candidate_path.display())))?;
                let loaded = if loaded.is_null() {
                    Value::Mapping(serde_yaml::Mapping::new())
                } else {
                    loaded
                };
                let Value::Mapping(mut loaded_map) = loaded else {
                    return Err(ConfigError(format!(
                        "配置文件格式不对，顶层应该是字典：{}",
                        candidate_path.display()
                    )));
                };

                // 老版本用的是单个 jellyfin 段，自动转成 servers 列表
                let legacy = loaded_map.remove(Value::String("jellyfin".into()));

                let (stale_notes, changed) = migrate_stale_defaults(&mut loaded_map);
                notes.extend(stale_notes);

                if upgrade_extensions(&mut loaded_map) {
                    notes.push("扫描格式从「只扫 .strm」改成支持的全部格式：mp4 / mkv / avi / ts / m2ts / mov / wmv / flv / rmvb / webm / mpg 放进媒体库就会直接刮，不用再改配置".into());
                    rewrite_extensions(&candidate_path, &default_extensions());
                }

                let loaded_value = Value::Mapping(loaded_map);
                deep_merge(&mut raw, loaded_value.clone());
                if let Some(legacy_value) = legacy {
                    let servers_empty = match raw.get(Value::String("servers".into())) {
                        None | Some(Value::Null) => true,
                        Some(Value::Sequence(seq)) => seq.is_empty(),
                        _ => false,
                    };
                    if servers_empty {
                        if let Some(map) = as_mapping_mut(&mut raw) {
                            map.insert(
                                Value::String("servers".into()),
                                Value::Sequence(vec![legacy_server(&legacy_value)]),
                            );
                        }
                    }
                }
                if !changed.is_empty() {
                    let flat: Vec<_> = changed
                        .iter()
                        .filter(|(_, key, _, _)| key != "thumb.enabled")
                        .cloned()
                        .collect();
                    if !flat.is_empty() {
                        persist_migrations(&candidate_path, &flat);
                    }
                    if changed.iter().any(|(_, key, _, _)| key == "thumb.enabled") {
                        rewrite_thumb_enabled(&candidate_path);
                    }
                }
            }
        }

        apply_env(&mut raw, "WS_");
        normalize_nulls(&mut raw);

        let mut cfg: Config = serde_yaml::from_value(raw)
            .map_err(|e| ConfigError(format!("配置内容解析失败：{e}")))?;
        cfg.source = if had_file { candidate } else { None };
        cfg.migration_notes = notes;
        cfg.validate();
        Ok(cfg)
    }

    /// 把当前配置写回 yaml（网页「设置」页保存时用）。
    ///
    /// 写的是完整生效配置，所以 config.yaml 里的注释会丢；先写同名临时文件
    /// 再替换，写一半断电也不会留下半个配置文件。
    pub fn save(&mut self, path: Option<&Path>) -> Result<PathBuf, String> {
        let target: PathBuf = match path {
            Some(p) => p.to_path_buf(),
            None => self
                .source
                .clone()
                .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH)),
        };
        let payload = self.to_yaml_dict().map_err(|e| e.to_string())?;
        let body = serde_yaml::to_string(&payload).map_err(|e| e.to_string())?;
        let text = format!(
            "# 由网页「设置」页保存，注释不会保留；想写注释请直接编辑本文件\n{body}"
        );
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let name = target
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let tmp = target.with_file_name(format!("{name}.tmp"));
        fs::write(&tmp, text.as_bytes()).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
        self.source = Some(target.clone());
        Ok(target)
    }

    /// 可序列化的完整配置。
    pub fn to_yaml_dict(&self) -> Result<Value, serde_yaml::Error> {
        serde_yaml::to_value(self)
    }

    /// 校正明显不对的配置，返回需要提示的条目。
    pub fn validate(&mut self) -> Vec<String> {
        if self.scan.schedule_mode != "incremental" && self.scan.schedule_mode != "full" {
            self.scan.schedule_mode = "incremental".into();
        }
        let mut notes: Vec<String> = self.migration_notes.clone();

        // 海报 / 背景图 / 缩略图尺寸按比例校正
        let poster_conform = specs::conform(self.scrape.poster.width, self.scrape.poster.height, "poster");
        self.scrape.poster.width = poster_conform.0;
        self.scrape.poster.height = poster_conform.1;
        if !poster_conform.2.is_empty() {
            notes.push(poster_conform.2);
        }
        let fanart_conform = specs::conform(self.scrape.fanart.width, self.scrape.fanart.height, "fanart");
        self.scrape.fanart.width = fanart_conform.0;
        self.scrape.fanart.height = fanart_conform.1;
        if !fanart_conform.2.is_empty() {
            notes.push(fanart_conform.2);
        }
        let thumb_conform = specs::conform(self.scrape.thumb.width, self.scrape.thumb.height, "thumb");
        self.scrape.thumb.width = thumb_conform.0;
        self.scrape.thumb.height = thumb_conform.1;
        if !thumb_conform.2.is_empty() {
            notes.push(thumb_conform.2);
        }

        let pmode = self.scrape.poster.mode.clone();
        if !matches!(pmode.as_str(), "blur" | "gradient" | "crop") {
            notes.push(format!(
                "poster.mode={pmode} 不认识（可选 crop/blur/gradient），已回退为 crop"
            ));
            self.scrape.poster.mode = "crop".into();
        } else if matches!(pmode.as_str(), "blur" | "gradient") && !self.scrape.poster.mode_explicit {
            notes.push(format!(
                "海报模式从旧的 {pmode}（补边）改成 crop（满幅裁切）：横版视频也铺满 2:3；想保留留白可在设置里改回 blur"
            ));
            self.scrape.poster.mode = "crop".into();
        } else if matches!(pmode.as_str(), "blur" | "gradient") {
            notes.push(format!(
                "海报是 {pmode} 补边模式，四周会有背景条；想要满幅裁切、和 PC 版一致，把 scrape.poster.mode 改成 crop"
            ));
        }

        if !matches!(self.scrape.overwrite.as_str(), "missing" | "always") {
            notes.push(format!(
                "overwrite={} 不认识，已回退为 missing",
                self.scrape.overwrite
            ));
            self.scrape.overwrite = "missing".into();
        }

        if self.scan.roots.is_empty() {
            notes.push("scan.roots 为空，已改成 /media".into());
            self.scan.roots = default_roots();
        }
        if self.scan.extensions.is_empty() {
            notes.push("scan.extensions 为空，已改成支持的全部格式".into());
            self.scan.extensions = default_extensions();
        }
        if self.scrape.frame_positions.is_empty() {
            self.scrape.frame_positions = default_frame_positions();
        }

        let mode_low = self.scan.mode.to_lowercase();
        if !matches!(mode_low.as_str(), "auto" | "full" | "incremental" | "manual") {
            notes.push(format!(
                "scan.mode={} 不认识，已回退为 auto",
                self.scan.mode
            ));
            self.scan.mode = "auto".into();
        }

        if self.scan.concurrency < 1 {
            notes.push("scan.concurrency 小于 1，已改为 1".into());
            self.scan.concurrency = 1;
        }

        // 115 节奏参数：写错也不能把闸门变成无限并发 + 无限速率
        struct IntRule {
            key: &'static str,
            low: i64,
            high: i64,
        }
        macro_rules! int_field {
            ($field:ident) => {
                self.links.$field
            };
        }
        let int_rules = [
            IntRule { key: "max_inflight", low: 1, high: 64 },
            IntRule { key: "per_host_inflight", low: 1, high: 64 },
            IntRule { key: "burst", low: 1, high: 64 },
            IntRule { key: "min_gap_ms", low: 0, high: 60000 },
            IntRule { key: "queue_max", low: 0, high: 1_000_000 },
            IntRule { key: "degrade_gap_ms", low: 0, high: 60000 },
            IntRule { key: "recover_every", low: 1, high: 1000 },
            IntRule { key: "link_ttl_minutes", low: 1, high: 100000 },
            IntRule { key: "verify_budget_per_minute", low: 0, high: 10000 },
            IntRule { key: "batch_size", low: 1, high: 10000 },
            IntRule { key: "batch_interval_ms", low: 0, high: 60000 },
            IntRule { key: "retry_max_attempts", low: 0, high: 100 },
        ];
        for rule in int_rules {
            let value = match rule.key {
                "max_inflight" => int_field!(max_inflight),
                "per_host_inflight" => int_field!(per_host_inflight),
                "burst" => int_field!(burst),
                "min_gap_ms" => int_field!(min_gap_ms),
                "queue_max" => int_field!(queue_max),
                "degrade_gap_ms" => int_field!(degrade_gap_ms),
                "recover_every" => int_field!(recover_every),
                "link_ttl_minutes" => int_field!(link_ttl_minutes),
                "verify_budget_per_minute" => int_field!(verify_budget_per_minute),
                "batch_size" => int_field!(batch_size),
                "batch_interval_ms" => int_field!(batch_interval_ms),
                "retry_max_attempts" => int_field!(retry_max_attempts),
                _ => continue,
            };
            if !(rule.low..=rule.high).contains(&value) {
                notes.push(format!(
                    "links.{}={value} 超出 {}–{}，已收回范围内",
                    rule.key, rule.low, rule.high
                ));
                let clamped = value.clamp(rule.low, rule.high);
                match rule.key {
                    "max_inflight" => self.links.max_inflight = clamped,
                    "per_host_inflight" => self.links.per_host_inflight = clamped,
                    "burst" => self.links.burst = clamped,
                    "min_gap_ms" => self.links.min_gap_ms = clamped,
                    "queue_max" => self.links.queue_max = clamped,
                    "degrade_gap_ms" => self.links.degrade_gap_ms = clamped,
                    "recover_every" => self.links.recover_every = clamped,
                    "link_ttl_minutes" => self.links.link_ttl_minutes = clamped,
                    "verify_budget_per_minute" => self.links.verify_budget_per_minute = clamped,
                    "batch_size" => self.links.batch_size = clamped,
                    "batch_interval_ms" => self.links.batch_interval_ms = clamped,
                    "retry_max_attempts" => self.links.retry_max_attempts = clamped,
                    _ => {}
                }
            }
        }

        struct FloatRule {
            key: &'static str,
            low: f64,
            high: f64,
        }
        let float_rules = [
            FloatRule { key: "rate_per_minute", low: 0.1, high: 100000.0 },
            FloatRule { key: "acquire_timeout", low: 1.0, high: 86400.0 },
            FloatRule { key: "cooldown_seconds", low: 0.0, high: 86400.0 },
            FloatRule { key: "retry_base_seconds", low: 1.0, high: 86400.0 },
            FloatRule { key: "retry_max_seconds", low: 1.0, high: 604800.0 },
            FloatRule { key: "retry_jitter", low: 0.0, high: 0.9 },
        ];
        for rule in float_rules {
            let value = match rule.key {
                "rate_per_minute" => self.links.rate_per_minute,
                "acquire_timeout" => self.links.acquire_timeout,
                "cooldown_seconds" => self.links.cooldown_seconds,
                "retry_base_seconds" => self.links.retry_base_seconds,
                "retry_max_seconds" => self.links.retry_max_seconds,
                "retry_jitter" => self.links.retry_jitter,
                _ => continue,
            };
            if !(rule.low..=rule.high).contains(&value) {
                notes.push(format!("links.{} 超出范围，已收回", rule.key));
                let clamped = value.clamp(rule.low, rule.high);
                match rule.key {
                    "rate_per_minute" => self.links.rate_per_minute = clamped,
                    "acquire_timeout" => self.links.acquire_timeout = clamped,
                    "cooldown_seconds" => self.links.cooldown_seconds = clamped,
                    "retry_base_seconds" => self.links.retry_base_seconds = clamped,
                    "retry_max_seconds" => self.links.retry_max_seconds = clamped,
                    "retry_jitter" => self.links.retry_jitter = clamped,
                    _ => {}
                }
            }
        }
        if self.links.retry_max_seconds < self.links.retry_base_seconds {
            self.links.retry_max_seconds = self.links.retry_base_seconds;
        }
        if self.links.burst > self.links.max_inflight {
            self.links.burst = self.links.max_inflight;
        }
        if self.links.per_host_inflight > self.links.max_inflight {
            self.links.per_host_inflight = self.links.max_inflight;
        }
        let url_trimmed = self.links.refresh_url.trim().to_string();
        if !url_trimmed.is_empty() {
            let low = url_trimmed.to_lowercase();
            if !(low.starts_with("http://") || low.starts_with("https://")) {
                notes.push("links.refresh_url 要以 http:// 或 https:// 开头，已清空".into());
                self.links.refresh_url.clear();
            }
        }
        self.links.bypass_hosts = self
            .links
            .bypass_hosts
            .iter()
            .map(|h| h.trim().to_lowercase())
            .filter(|h| !h.is_empty())
            .collect();

        if !(1..=65535).contains(&self.web.port) {
            notes.push(format!("web.port={} 不合法，已改成 6666", self.web.port));
            self.web.port = 6666;
        }
        let hours = self.web.auth.session_hours;
        if !(1..=24 * 365).contains(&hours) {
            notes.push(format!("web.auth.session_hours={hours} 超出 1–8760，已改成 168"));
            self.web.auth.session_hours = 168;
        }
        if self.web.auth.file.trim().is_empty() {
            notes.push("web.auth.file 为空，已改成 /config/auth.json".into());
            self.web.auth.file = "/config/auth.json".into();
        }

        // 服务器：补齐名字、去重、校验必填项
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut cleaned: Vec<ServerConfig> = Vec::new();
        for (index, mut server) in self.servers.clone().into_iter().enumerate() {
            if server.name.is_empty() {
                let kind = if server.r#type.is_empty() { "server" } else { &server.r#type };
                server.name = format!("{kind}-{}", index + 1);
            }
            if seen.contains(&server.name) {
                server.name = format!("{}-{}", server.name, index + 1);
            }
            seen.insert(server.name.clone());

            if !matches!(server.r#type.as_str(), "jellyfin" | "emby" | "auto") {
                notes.push(format!(
                    "servers[{}].type={} 不认识，已改为 auto",
                    server.name, server.r#type
                ));
                server.r#type = "auto".into();
            }
            if server.enabled && (server.url.is_empty() || server.api_key.is_empty()) {
                notes.push(format!(
                    "servers[{}] 已启用但缺少 url 或 api_key，本轮跳过",
                    server.name
                ));
                server.enabled = false;
            }
            cleaned.push(server);
        }
        self.servers = cleaned;

        for note in &notes {
            log_warn("config", &format!("配置校正：{note}"));
        }
        notes
    }

    pub fn enabled_servers(&self) -> Vec<&ServerConfig> {
        self.servers.iter().filter(|s| s.enabled).collect()
    }

    pub fn as_dict(&self) -> ConfigResult<Value> {
        self.to_yaml_dict().map_err(|e| ConfigError(e.to_string()))
    }

    /// 给日志用的一行概要。
    pub fn describe(&self) -> String {
        let roots = self.scan.roots.join(", ");
        let servers = {
            let parts: Vec<String> = self
                .enabled_servers()
                .iter()
                .map(|s| format!("{}({})", s.name, s.r#type))
                .collect();
            if parts.is_empty() {
                "无".to_string()
            } else {
                parts.join(", ")
            }
        };
        format!(
            "roots=[{roots}] mode={} autostart={} concurrency={} links={}({}路/{}次每分) interval={}min({}) web={}:{} auth={}({}h) servers=[{}] log={}",
            self.scan.mode,
            if self.scan.autostart { "on" } else { "off" },
            self.scan.concurrency,
            if self.links.enabled { "on" } else { "off" },
            self.links.max_inflight,
            self.links.rate_per_minute,
            self.scan.interval_minutes,
            self.scan.schedule_mode,
            self.web.host,
            self.web.port,
            if self.web.auth.enabled { "on" } else { "off" },
            self.web.auth.session_hours,
            servers,
            if self.log.dir.is_empty() { "仅控制台" } else { &self.log.dir },
        )
    }

    /// 海报与背景图的最终规格，启动时打一行，方便核对。
    pub fn image_summary(&self) -> String {
        let mut parts = vec![
            format!("poster {}×{}（2:3）", self.scrape.poster.width, self.scrape.poster.height),
            format!("fanart {}×{}（16:9）", self.scrape.fanart.width, self.scrape.fanart.height),
        ];
        if self.scrape.thumb.enabled {
            parts.push(format!(
                "thumb {}×{}（16:9）",
                self.scrape.thumb.width, self.scrape.thumb.height
            ));
        }
        parts.join("，")
    }
}

// ----------------------------------------------------------------------
// 旧默认值迁移的原地写回（保留注释与其它内容）
// ----------------------------------------------------------------------

fn py_scalar(value: &Value) -> String {
    match value {
        Value::Bool(b) => if *b { "True".into() } else { "False".into() },
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => format!("{other:?}"),
    }
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!("{name}.tmp"));
    fs::write(&tmp, text.as_bytes())?;
    fs::rename(&tmp, path)
}

fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(stripped) = line.strip_suffix('\n') {
        let body = stripped.strip_suffix('\r').unwrap_or(stripped);
        (body, "\n")
    } else {
        (line, "")
    }
}

fn persist_migrations(path: &Path, changed: &[(String, String, Value, Value)]) {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(exc) => {
            log_warn(
                "config",
                &format!("配置迁移结果没能写回 {}：{exc}", path.display()),
            );
            return;
        }
    };
    let mut section = String::new();
    let mut hit: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, ending) = split_line_ending(line);
        let stripped = body.trim();
        let is_top = !stripped.is_empty()
            && !stripped.starts_with('#')
            && !body.chars().next().map(|c| c.is_whitespace()).unwrap_or(false);
        if is_top {
            let head = stripped.split(':').next().unwrap_or("").trim();
            section = head.to_string();
            out.push_str(line);
            continue;
        }
        let mut replaced = false;
        for (want_section, key, old, new) in changed {
            if section != *want_section || hit.contains(&(want_section.clone(), key.clone())) {
                continue;
            }
            if !stripped.starts_with(&format!("{key}:")) {
                continue;
            }
            let Some(colon) = body.find(':') else {
                continue;
            };
            let prefix = &body[..colon];
            let tail = &body[colon + 1..];
            let (value_part, comment) = match tail.find('#') {
                Some(idx) => (&tail[..idx], Some(&tail[idx..])),
                None => (tail, None),
            };
            let current: Value = match serde_yaml::from_str(value_part.trim()) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if &current != old {
                continue;
            }
            let comment_part = comment
                .map(|c| format!(" {}", c.trim()))
                .unwrap_or_default();
            out.push_str(&format!("{prefix}: {}{comment_part}{ending}", py_scalar(new)));
            hit.insert((want_section.clone(), key.clone()));
            replaced = true;
            break;
        }
        if !replaced {
            out.push_str(line);
        }
    }
    if hit.is_empty() {
        log_info(
            "config",
            &format!(
                "配置里没找到需要写回的旧默认值（{}），只按内存值运行",
                path.display()
            ),
        );
        return;
    }
    if let Err(exc) = write_atomic(path, &out) {
        log_warn(
            "config",
            &format!("配置迁移结果没能写回 {}：{exc}", path.display()),
        );
        return;
    }
    log_info(
        "config",
        &format!(
            "已把 {} 项迁移后的默认值写回 {}（注释与其它设置未改动）",
            hit.len(),
            path.display()
        ),
    );
}

/// 只换 yaml 里 extensions 那段列表（块写法或行内写法），注释与其它内容原样保留。
fn rewrite_extensions(path: &Path, items: &[String]) -> bool {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(exc) => {
            log_warn(
                "config",
                &format!("扩展名列表没能写回 {}：{exc}", path.display()),
            );
            return false;
        }
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len());
    let mut handled = false;
    let mut i = 0;
    while i < lines.len() {
        let (body, _ending) = split_line_ending(lines[i]);
        // 块写法：extensions: 后面为空或注释，后续是缩进相同的 - item
        let trimmed_start = body.len() - body.trim_start().len();
        let indent = &body[..trimmed_start];
        let after_indent = &body[trimmed_start..];
        if !handled && after_indent.starts_with("extensions:") {
            let rest = after_indent["extensions:".len()..].trim_start();
            let is_block_header = rest.is_empty() || rest.starts_with('#');
            if is_block_header {
                let mut j = i + 1;
                while j < lines.len() {
                    let (b, _) = split_line_ending(lines[j]);
                    let mut k = 0;
                    let bytes = b.as_bytes();
                    while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
                        k += 1;
                    }
                    let cand = &b[k..];
                    let ind = &b[..k];
                    let item_indent_ok = ind.len() >= indent.len() && ind.starts_with(indent);
                    if item_indent_ok && cand.starts_with('-') {
                        j += 1;
                    } else {
                        break;
                    }
                }
                out.push_str(&format!("{indent}extensions:\n"));
                for item in items {
                    out.push_str(&format!("{indent}  - {item}\n"));
                }
                i = j;
                handled = true;
                continue;
            }
            // 行内写法：extensions: [ ... ] 可带注释
            let rest_body = rest;
            if rest_body.starts_with('[') {
                if let Some(close) = rest_body.find(']') {
                    let tail = rest_body[close + 1..].trim();
                    if tail.is_empty() || tail.starts_with('#') {
                        out.push_str(&format!("{indent}extensions:\n"));
                        for item in items {
                            out.push_str(&format!("{indent}  - {item}\n"));
                        }
                        i += 1;
                        handled = true;
                        continue;
                    }
                }
            }
        }
        out.push_str(lines[i]);
        i += 1;
    }
    if !handled {
        log_info(
            "config",
            &format!("没认出 {} 里 extensions 的写法，只在内存里生效", path.display()),
        );
        return false;
    }
    if let Err(exc) = write_atomic(path, &out) {
        log_warn(
            "config",
            &format!("扩展名列表没能写回 {}：{exc}", path.display()),
        );
        return false;
    }
    log_info(
        "config",
        &format!("已把 {} 的 scan.extensions 扩成支持的全部格式", path.display()),
    );
    true
}

/// 把 thumb 的 `enabled: false` 换成 `true` 并补 `enabled_explicit: true`。
fn rewrite_thumb_enabled(path: &Path) -> bool {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(exc) => {
            log_warn(
                "config",
                &format!("缩略图默认值没能写回 {}：{exc}", path.display()),
            );
            return false;
        }
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len());
    let mut hits = 0usize;

    // 1) 块写法
    let mut i = 0;
    while i < lines.len() {
        if hits == 0 {
            let (body, ending) = split_line_ending(lines[i]);
            let trim_start = body.len() - body.trim_start().len();
            let indent = &body[..trim_start];
            let after = &body[trim_start..];
            if after.starts_with("thumb:") && !after.trim_start_matches("thumb:").trim_start().starts_with('{') {
                if i + 1 < lines.len() {
                    let (b2, e2) = split_line_ending(lines[i + 1]);
                    let ts2 = b2.len() - b2.trim_start().len();
                    let ind2 = &b2[..ts2];
                    let after2 = &b2[ts2..];
                    if ind2.len() > indent.len() && after2.starts_with("enabled:") {
                        let val = after2["enabled:".len()..].trim_start();
                        // 值必须正好是 false（后面可带注释）
                        let is_false = val == "false"
                            || val.starts_with("false ")
                            || val.starts_with("false#")
                            || val.starts_with("false\t");
                        if is_false {
                            let tail = &val["false".len()..];
                            out.push_str(lines[i]);
                            out.push_str(&format!("{ind2}enabled: true{tail}{e2}"));
                            if !e2.is_empty() {
                                out.push_str(&format!("{ind2}enabled_explicit: true\n"));
                            } else {
                                out.push_str(&format!("\n{ind2}enabled_explicit: true"));
                            }
                            hits += 1;
                            i += 2;
                            continue;
                        }
                    }
                }
            }
            // 2) 行内写法：thumb: { enabled: false, ... }（按行处理）
            if hits == 0 && after.starts_with("thumb:") && after.contains('{') {
                if let Some(open) = body.find('{') {
                    if let Some(close_rel) = body[open..].find('}') {
                        let close = open + close_rel;
                        let inside = &body[open + 1..close];
                        if let Some(pos) = inside.find("enabled:") {
                            let after_enabled = &inside[pos + "enabled:".len()..];
                            let ws_len = after_enabled.len() - after_enabled.trim_start().len();
                            let after_ws = &after_enabled[ws_len..];
                            if after_ws.starts_with("false") {
                                let abs = open + 1 + pos + "enabled:".len() + ws_len;
                                let mut replaced = String::new();
                                replaced.push_str(&body[..abs]);
                                replaced.push_str("true, enabled_explicit: true");
                                replaced.push_str(&body[abs + "false".len()..]);
                                out.push_str(&replaced);
                                out.push_str(ending);
                                hits += 1;
                                i += 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        out.push_str(lines[i]);
        i += 1;
    }

    if hits == 0 {
        log_info(
            "config",
            &format!("没认出 {} 里 thumb.enabled 的写法，只在内存里生效", path.display()),
        );
        return false;
    }
    if let Err(exc) = write_atomic(path, &out) {
        log_warn(
            "config",
            &format!("缩略图默认值没能写回 {}：{exc}", path.display()),
        );
        return false;
    }
    log_info(
        "config",
        &format!("已把 {} 的缩略图默认开启写回（注释与其它设置未改动）", path.display()),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use once_cell::sync::Lazy;
    use std::sync::Mutex;

    static ENV_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

    fn guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn defaults_match_python() {
        let cfg = Config::default();
        assert_eq!(cfg.scan.roots, vec!["/media".to_string()]);
        assert_eq!(cfg.scan.extensions.len(), 13);
        assert_eq!(cfg.scan.extensions[0], ".strm");
        assert_eq!(cfg.scan.extensions[12], ".mpg");
        assert_eq!(cfg.scan.mode, "manual");
        assert_eq!(cfg.scrape.frames, 2);
        assert_eq!(cfg.scrape.frame_positions, vec![0.15, 0.30, 0.45, 0.60, 0.75]);
        assert_eq!(cfg.scrape.poster.width, 1000);
        assert_eq!(cfg.scrape.poster.height, 1500);
        assert_eq!(cfg.scrape.thumb.enabled, true);
        assert_eq!(cfg.scrape.thumb.enabled_explicit, true);
        assert_eq!(cfg.links.max_inflight, 2);
        assert_eq!(cfg.links.bypass_hosts, vec!["127.0.0.1", "localhost", "::1"]);
        assert_eq!(cfg.web.port, 6666);
        assert_eq!(cfg.web.auth.file, "/config/auth.json");
        assert_eq!(cfg.storage.state_db, "/config/state.db");
        assert_eq!(cfg.log.backups, 5);

        let desc = cfg.describe();
        assert!(desc.contains("roots=[/media] mode=manual autostart=off concurrency=3"), "{desc}");
        assert!(desc.contains("links=on(2路/60次每分)"), "{desc}");
        assert!(desc.contains("servers=[无] log=/config/logs"), "{desc}");
        assert_eq!(
            cfg.image_summary(),
            "poster 1000×1500（2:3），fanart 1920×1080（16:9），thumb 1000×562（16:9）"
        );
    }

    #[test]
    fn load_nonexistent_path_uses_defaults() {
        let _g = guard();
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load(Some(&dir.path().join("nope.yaml"))).unwrap();
        assert!(cfg.source.is_none());
        assert_eq!(cfg.web.port, 6666);
        assert!(cfg.migration_notes.is_empty());
    }

    #[test]
    fn env_overrides_nested_values_and_lists() {
        let _g = guard();
        std::env::set_var("WS_SCAN__CONCURRENCY", "7");
        std::env::set_var("WS_SCAN__AUTOSTART", "true");
        std::env::set_var("WS_WEB__PORT", "9000");
        std::env::set_var("WS_LINKS__HOST_MAP__WWW-MEDIA.EXAMPLE.APP:41034", "192.168.31.202:5211");
        std::env::set_var("WS_SCAN__ROOTS", "/a,/b");
        std::env::set_var("WS_SCRAPE__FRAMES", "4");
        let cfg = Config::load(Some(Path::new("/nonexistent/config.yaml"))).unwrap();
        assert_eq!(cfg.scan.concurrency, 7);
        assert!(cfg.scan.autostart);
        assert_eq!(cfg.web.port, 9000);
        assert_eq!(cfg.scrape.frames, 4);
        assert_eq!(cfg.scan.roots, vec!["/a".to_string(), "/b".to_string()]);
        assert_eq!(
            cfg.links.host_map.get("www-media.example.app:41034").map(|s| s.as_str()),
            Some("192.168.31.202:5211")
        );
        for key in [
            "WS_SCAN__CONCURRENCY",
            "WS_SCAN__AUTOSTART",
            "WS_WEB__PORT",
            "WS_LINKS__HOST_MAP__WWW-MEDIA.EXAMPLE.APP:41034",
            "WS_SCAN__ROOTS",
            "WS_SCRAPE__FRAMES",
        ] {
            std::env::remove_var(key);
        }
    }

    #[test]
    fn coerce_follows_yaml_rules() {
        assert_eq!(coerce("true"), Value::Bool(true));
        assert_eq!(coerce("Off"), Value::Bool(false));
        assert_eq!(coerce("null"), Value::Null);
        assert_eq!(coerce(""), Value::Null);
        assert_eq!(coerce("42"), Value::Number(42.into()));
        assert_eq!(coerce("-3"), Value::Number((-3).into()));
        assert!(matches!(coerce("1.5"), Value::Number(_)));
        assert_eq!(
            coerce("a, b ,,"),
            Value::Sequence(vec![Value::String("a".into()), Value::String("b".into())])
        );
        assert_eq!(coerce("hello"), Value::String("hello".into()));
    }

    #[test]
    fn validate_clamps_and_reports_notes() {
        let mut cfg = Config::default();
        cfg.migration_notes.clear();
        cfg.scan.roots.clear();
        cfg.scan.mode = "weird".into();
        cfg.scrape.poster.mode = "blur".into();
        cfg.scrape.poster.mode_explicit = false;
        cfg.scrape.overwrite = "never".into();
        cfg.links.max_inflight = 0;
        cfg.links.rate_per_minute = 0.0;
        cfg.links.retry_base_seconds = 50.0;
        cfg.links.retry_max_seconds = 10.0;
        cfg.links.refresh_url = "ftp://x".into();
        cfg.web.auth.session_hours = 0;
        cfg.servers = vec![ServerConfig {
            enabled: true,
            ..Default::default()
        }];
        let notes = cfg.validate();
        assert!(notes.iter().any(|n| n == "scan.roots 为空，已改成 /media"), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("scan.mode=weird 不认识")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("海报模式从旧的 blur")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("overwrite=never 不认识")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("links.max_inflight=0 超出 1–64")), "{notes:?}");
        assert!(notes.iter().any(|n| n == "links.rate_per_minute 超出范围，已收回"), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("links.refresh_url 要以 http://")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("session_hours=0 超出 1–8760")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("已启用但缺少 url 或 api_key")), "{notes:?}");
        assert_eq!(cfg.scan.mode, "auto");
        assert_eq!(cfg.scrape.poster.mode, "crop");
        assert_eq!(cfg.scrape.overwrite, "missing");
        assert_eq!(cfg.links.max_inflight, 1);
        assert_eq!(cfg.links.burst, 1);
        assert_eq!(cfg.links.per_host_inflight, 1);
        assert_eq!(cfg.links.rate_per_minute, 0.1);
        assert_eq!(cfg.links.retry_max_seconds, 50.0);
        assert_eq!(cfg.web.auth.session_hours, 168);
        assert!(!cfg.servers[0].enabled);
        assert_eq!(cfg.servers[0].name, "auto-1");
    }

    #[test]
    fn conforms_image_sizes_in_validate() {
        let mut cfg = Config::default();
        cfg.scrape.poster.width = 1000;
        cfg.scrape.poster.height = 1000;
        cfg.migration_notes.clear();
        cfg.validate();
        assert_eq!((cfg.scrape.poster.width, cfg.scrape.poster.height), (1000, 1500));
    }

    #[test]
    fn load_yaml_merges_and_migrates_old_defaults() {
        let _g = guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(
            &path,
            "# 顶部注释\nscan:\n  roots: /data\n  timeout: 240   # 旧默认\n  probe_timeout: 20\n  extensions:\n  - .strm\nscrape:\n  frames: 5\n  thumb:\n    enabled: false\n    width: 640\nlegacy_unknown: 1\njellyfin:\n  enabled: true\n  url: http://jf:8096\n  api_key: key1\n",
        )
        .unwrap();
        let cfg = Config::load(Some(&path)).unwrap();
        assert_eq!(cfg.scan.roots, vec!["/data".to_string()]);
        assert_eq!(cfg.scan.timeout, 30);
        assert_eq!(cfg.scan.probe_timeout, 8);
        assert_eq!(cfg.scrape.frames, 2);
        assert_eq!(cfg.scan.extensions, default_extensions());
        assert!(cfg.scrape.thumb.enabled);
        assert!(cfg.scrape.thumb.enabled_explicit);
        assert_eq!(cfg.scrape.thumb.width, 640);
        assert_eq!(cfg.servers.len(), 1);
        assert_eq!(cfg.servers[0].name, "jellyfin");
        assert_eq!(cfg.servers[0].r#type, "jellyfin");
        assert!(cfg.servers[0].enabled);
        assert_eq!(cfg.servers[0].url, "http://jf:8096");
        assert!(cfg.migration_notes.iter().any(|n| n.contains("抓帧超时从 240")));
        assert!(cfg.migration_notes.iter().any(|n| n.contains("扫描格式从「只扫 .strm」")));
        assert!(cfg.migration_notes.iter().any(|n| n.contains("缩略图默认改为开启")));

        // 迁移已写回原文件，注释保留
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("# 顶部注释"));
        assert!(saved.contains("timeout: 30 # 旧默认"), "{}", saved);
        assert!(saved.contains("probe_timeout: 8"));
        assert!(saved.contains("frames: 2"));
        assert!(saved.contains("enabled: true"));
        assert!(saved.contains("enabled_explicit: true"));
        assert!(saved.contains("  - .mpg"));
        assert!(!saved.contains("  - .strm\nscrape"));
        // 再次加载不再产生迁移
        let again = Config::load(Some(&path)).unwrap();
        assert!(again.migration_notes.is_empty(), "{:?}", again.migration_notes);
    }

    #[test]
    fn load_rejects_non_mapping_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.yaml");
        fs::write(&path, "- a\n- b\n").unwrap();
        let err = Config::load(Some(&path)).unwrap_err();
        assert!(err.0.contains("配置文件格式不对，顶层应该是字典"), "{}", err.0);
    }

    #[test]
    fn servers_accept_single_mapping_and_skip_bad_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(
            &path,
            "servers:\n  name: 我的Emby\n  type: emby\n  enabled: true\n  url: http://192.168.1.2:8096\n  api_key: abc\n  path_map:\n    /media: /vol1\n",
        )
        .unwrap();
        let cfg = Config::load(Some(&path)).unwrap();
        assert_eq!(cfg.servers.len(), 1);
        assert_eq!(cfg.servers[0].name, "我的Emby");
        assert_eq!(cfg.servers[0].r#type, "emby");
        assert_eq!(cfg.servers[0].path_map.get("/media").map(|s| s.as_str()), Some("/vol1"));
        assert!(cfg.enabled_servers().len() == 1);
        assert_eq!(cfg.image_summary().is_empty(), false);

        fs::write(&path, "servers:\n  - not-a-dict\n  - name: s2\n    type: weird\n").unwrap();
        let cfg = Config::load(Some(&path)).unwrap();
        assert_eq!(cfg.servers.len(), 1);
        assert_eq!(cfg.servers[0].name, "s2");
        assert_eq!(cfg.servers[0].r#type, "auto");
    }

    #[test]
    fn save_roundtrip_preserves_values_and_order() {
        let _g = guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("config.yaml");
        let mut cfg = Config::default();
        cfg.web.port = 7777;
        cfg.links.host_map.insert("a.example:1".into(), "192.168.1.5:2".into());
        cfg.servers.push(ServerConfig {
            name: "e".into(),
            r#type: "emby".into(),
            enabled: true,
            url: "http://x:8096".into(),
            api_key: "k".into(),
            ..Default::default()
        });
        cfg.validate();
        let target = cfg.save(Some(&path)).unwrap();
        assert_eq!(target, path);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# 由网页「设置」页保存，注释不会保留；想写注释请直接编辑本文件\n"));
        let order = ["scan:", "scrape:", "links:", "servers:", "web:", "storage:", "log:"];
        let mut last = 0;
        for key in order {
            let pos = text.find(key).unwrap_or_else(|| panic!("missing {key} in {text}"));
            assert!(pos >= last, "key order wrong at {key}");
            last = pos;
        }
        assert!(text.contains("port: 7777"));
        assert!(text.contains("a.example:1: 192.168.1.5:2"));

        let mut loaded = Config::load(Some(&path)).unwrap();
        loaded.validate();
        assert_eq!(loaded.web.port, 7777);
        assert_eq!(loaded.links.host_map, cfg.links.host_map);
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].name, "e");
    }

    #[test]
    fn inline_migration_forms_are_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(
            &path,
            "scan:\n  extensions: [.strm]\nscrape:\n  thumb: {enabled: false, width: 800}\n",
        )
        .unwrap();
        let cfg = Config::load(Some(&path)).unwrap();
        assert_eq!(cfg.scan.extensions, default_extensions());
        assert!(cfg.scrape.thumb.enabled);
        assert!(cfg.scrape.thumb.enabled_explicit);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("- .mpg"), "{saved}");
        assert!(saved.contains("thumb: {enabled: true, enabled_explicit: true, width: 800}"), "{saved}");
    }
}
