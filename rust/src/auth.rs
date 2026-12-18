//! 登录鉴权。
//!
//! 只支持一个账号，存在 `auth.json` 里：
//! - 密码用 PBKDF2-SHA256 加盐哈希，文件里没有明文；
//! - 登录状态是 HMAC 签名的 cookie，服务端不存 session，重启不用重建表；
//! - 改用户名或密码时把 `token_version` 加一，所有旧 cookie 立刻失效；
//! - 登录失败按来源 IP 计数，5 次锁 5 分钟，并有全站 30 次 / 5 分钟熔断。
//!
//! 文件格式、哈希参数、cookie 令牌格式与 Python 版逐字节兼容（可互相登录）。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::logs::{log_error, log_info, log_warn};

pub const COOKIE_NAME: &str = "ws_session";
pub const DEFAULT_USERNAME: &str = "admin";
pub const DEFAULT_PASSWORD: &str = "admin";
pub const MIN_PASSWORD_LEN: usize = 6;
pub const MAX_PASSWORD_LEN: usize = 128;

pub const ITERATIONS: u32 = 200_000;
const TOKEN_PREFIX: &str = "v1";

type HmacSha256 = Hmac<Sha256>;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn b64(raw: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(raw)
}

fn unb64(text: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let trimmed = text.trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(trimmed)
}

// ----------------------------------------------------------------------
// 哈希
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PasswordRecord {
    #[serde(default)]
    pub algo: String,
    #[serde(default)]
    pub iterations: u32,
    #[serde(default)]
    pub salt: String,
    #[serde(default)]
    pub hash: String,
}

fn derive(password: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iterations, &mut out);
    out
}

/// 生成密码记录（盐随密码一起存，不存明文）。
pub fn hash_password(password: &str, salt: Option<&[u8]>, iterations: u32) -> PasswordRecord {
    let salt_bytes: Vec<u8> = match salt {
        Some(s) => s.to_vec(),
        None => {
            let mut buf = vec![0u8; 16];
            rand::thread_rng().fill_bytes(&mut buf);
            buf
        }
    };
    let iterations = if iterations == 0 { ITERATIONS } else { iterations };
    let derived = derive(password, &salt_bytes, iterations);
    PasswordRecord {
        algo: "pbkdf2_sha256".to_string(),
        iterations,
        salt: b64(&salt_bytes),
        hash: b64(&derived),
    }
}

pub fn verify_password(password: &str, record: &PasswordRecord) -> bool {
    let Ok(salt) = unb64(&record.salt) else {
        return false;
    };
    let Ok(expected) = unb64(&record.hash) else {
        return false;
    };
    if password.is_empty() {
        return false;
    }
    let iterations = if record.iterations == 0 {
        ITERATIONS
    } else {
        record.iterations
    };
    let derived = derive(password, &salt, iterations);
    derived.ct_eq(expected.as_slice()).into()
}

/// 用户名放宽到中文，只挡空白和控制字符。
pub fn validate_username(value: &str) -> Result<String, String> {
    let name = value.trim();
    let len = name.chars().count();
    if !(2..=32).contains(&len) {
        return Err("用户名长度需在 2–32 之间".to_string());
    }
    if name.chars().any(|ch| ch.is_whitespace()) {
        return Err("用户名不能包含空格".to_string());
    }
    if name.chars().any(|ch| (ch as u32) < 32 || ch as u32 == 127) {
        return Err("用户名包含不可见字符".to_string());
    }
    Ok(name.to_string())
}

pub fn validate_password(value: &str, username: &str) -> Result<String, String> {
    let pwd = value;
    let len = pwd.chars().count();
    if len < MIN_PASSWORD_LEN {
        return Err(format!("密码至少 {MIN_PASSWORD_LEN} 位"));
    }
    if len > MAX_PASSWORD_LEN {
        return Err(format!("密码最多 {MAX_PASSWORD_LEN} 位"));
    }
    if !username.is_empty()
        && pwd.trim().to_lowercase() == username.trim().to_lowercase()
    {
        return Err("密码不能和用户名相同".to_string());
    }
    Ok(pwd.to_string())
}

// ----------------------------------------------------------------------
// 账号存储
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AuthFile {
    #[serde(default = "default_file_version")]
    file_version: u32,
    username: String,
    password: PasswordRecord,
    secret: String,
    token_version: i64,
    default_password: bool,
    created: f64,
    changed: f64,
}

fn default_file_version() -> u32 {
    1
}

struct AuthInner {
    username: String,
    default_password: bool,
    created: f64,
    changed: f64,
    password: PasswordRecord,
    secret: String,
    token_version: i64,
}

/// 读写 auth.json，兼管会话签发与校验。
pub struct AuthStore {
    path: PathBuf,
    session_hours: u32,
    inner: Mutex<AuthInner>,
}

impl AuthStore {
    pub fn open(path: impl AsRef<Path>, session_hours: u32) -> std::io::Result<Self> {
        let session_hours = session_hours.clamp(1, 24 * 365);
        let store = Self {
            path: path.as_ref().to_path_buf(),
            session_hours,
            inner: Mutex::new(AuthInner {
                username: DEFAULT_USERNAME.to_string(),
                default_password: true,
                created: 0.0,
                changed: 0.0,
                password: PasswordRecord {
                    algo: "pbkdf2_sha256".into(),
                    iterations: ITERATIONS,
                    salt: String::new(),
                    hash: String::new(),
                },
                secret: String::new(),
                token_version: 0,
            }),
        };
        store.load()?;
        Ok(store)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AuthInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn session_hours(&self) -> u32 {
        self.session_hours
    }

    pub fn username(&self) -> String {
        self.lock().username.clone()
    }

    pub fn default_password(&self) -> bool {
        self.lock().default_password
    }

    fn load(&self) -> std::io::Result<()> {
        let mut data: Option<Value> = None;
        if self.path.is_file() {
            match fs::read_to_string(&self.path) {
                Ok(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(v) => data = Some(v),
                    Err(exc) => {
                        let broken_name = format!(
                            "{}.broken",
                            self.path.file_name().unwrap_or_default().to_string_lossy()
                        );
                        let broken = self.path.with_file_name(&broken_name);
                        log_error(
                            "auth",
                            &format!(
                                "账号文件读取失败（{}），已备份为 {} 并重建默认账号：{}",
                                self.path.display(),
                                broken_name,
                                exc
                            ),
                        );
                        let _ = fs::rename(&self.path, &broken);
                    }
                },
                Err(exc) => {
                    let broken_name = format!(
                        "{}.broken",
                        self.path.file_name().unwrap_or_default().to_string_lossy()
                    );
                    let broken = self.path.with_file_name(&broken_name);
                    log_error(
                        "auth",
                        &format!(
                            "账号文件读取失败（{}），已备份为 {} 并重建默认账号：{}",
                            self.path.display(),
                            broken_name,
                            exc
                        ),
                    );
                    let _ = fs::rename(&self.path, &broken);
                }
            }
        }

        let valid = data
            .as_ref()
            .and_then(|v| v.as_object())
            .filter(|obj| obj.get("password").map(|p| p.is_object()).unwrap_or(false))
            .and_then(|_| serde_json::from_value::<AuthFile>(data.clone().unwrap()).ok());

        match valid {
            Some(file) => {
                let mut g = self.lock();
                g.username = if file.username.is_empty() {
                    DEFAULT_USERNAME.to_string()
                } else {
                    file.username
                };
                g.password = file.password;
                g.secret = if file.secret.is_empty() {
                    let mut buf = [0u8; 32];
                    rand::thread_rng().fill_bytes(&mut buf);
                    b64(&buf)
                } else {
                    file.secret
                };
                g.token_version = if file.token_version == 0 {
                    1
                } else {
                    file.token_version
                };
                g.default_password = file.default_password;
                g.created = file.created;
                g.changed = file.changed;
                Ok(())
            }
            None => {
                {
                    let mut g = self.lock();
                    g.username = DEFAULT_USERNAME.to_string();
                    g.password = hash_password(DEFAULT_PASSWORD, None, ITERATIONS);
                    let mut buf = [0u8; 32];
                    rand::thread_rng().fill_bytes(&mut buf);
                    g.secret = b64(&buf);
                    g.token_version = 1;
                    g.default_password = true;
                    let now = now_secs();
                    g.created = now;
                    g.changed = now;
                }
                self.save()?;
                log_warn(
                    "auth",
                    &format!(
                        "已创建默认账号 {} / {}（文件：{}）。登录后请在右上角「账号」里改掉",
                        DEFAULT_USERNAME,
                        DEFAULT_PASSWORD,
                        self.path.display()
                    ),
                );
                Ok(())
            }
        }
    }

    fn save_locked(&self, g: &AuthInner) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let payload = AuthFile {
            file_version: 1,
            username: g.username.clone(),
            password: g.password.clone(),
            secret: g.secret.clone(),
            token_version: g.token_version,
            default_password: g.default_password,
            created: g.created,
            changed: g.changed,
        };
        let text = serde_json::to_string_pretty(&payload)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        let name = self
            .path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let tmp = self.path.with_file_name(format!("{name}.tmp"));
        fs::write(&tmp, text.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn save(&self) -> std::io::Result<()> {
        let g = self.lock();
        self.save_locked(&g)
    }

    /// 校验用户名密码。
    pub fn verify(&self, username: &str, password: &str) -> bool {
        if username.is_empty() || password.is_empty() {
            return false;
        }
        let (stored_name, record) = {
            let g = self.lock();
            (g.username.clone(), g.password.clone())
        };
        if username.trim().to_lowercase() != stored_name.trim().to_lowercase() {
            // 用户名不对也跑一遍哈希，避免靠响应时间探测账号是否存在
            let _ = verify_password(password, &record);
            return false;
        }
        verify_password(password, &record)
    }

    /// 修改用户名 / 密码。改完 token_version 加一，旧会话全部作废。
    pub fn update(&self, username: Option<&str>, password: Option<&str>) -> std::io::Result<()> {
        let (final_name, password_changed);
        {
            let mut g = self.lock();
            if let Some(u) = username {
                if !u.is_empty() {
                    g.username = u.trim().to_string();
                }
            }
            password_changed = match password {
                Some(p) if !p.is_empty() => {
                    g.password = hash_password(p, None, ITERATIONS);
                    g.default_password = false;
                    true
                }
                _ => false,
            };
            g.token_version += 1; // 旧 cookie 全部作废
            g.changed = now_secs();
            final_name = g.username.clone();
            self.save_locked(&g)?;
        }
        log_info(
            "auth",
            &format!(
                "账号已更新：用户名 {}，密码{}",
                final_name,
                if password_changed { "已修改" } else { "未变" }
            ),
        );
        Ok(())
    }

    /// 签发登录 cookie 令牌。
    pub fn issue(&self, username: Option<&str>) -> String {
        let (name, version, secret) = {
            let g = self.lock();
            (
                username.unwrap_or(&g.username).to_string(),
                g.token_version,
                g.secret.clone(),
            )
        };
        #[derive(Serialize)]
        struct Payload<'a> {
            u: &'a str,
            v: i64,
            exp: i64,
        }
        let payload = Payload {
            u: &name,
            v: version,
            exp: now_secs() as i64 + i64::from(self.session_hours) * 3600,
        };
        let json = serde_json::to_string(&payload).unwrap_or_default();
        let body = b64(json.as_bytes());
        format!("{TOKEN_PREFIX}.{body}.{}", self.sign(&body, &secret))
    }

    fn sign(&self, body: &str, secret: &str) -> String {
        let key = unb64(secret).unwrap_or_default();
        let mut mac = HmacSha256::new_from_slice(&key).expect("HMAC accepts any key length");
        mac.update(body.as_bytes());
        let out = mac.finalize().into_bytes();
        b64(&out)
    }

    /// 校验 cookie，通过返回用户名，否则 None。
    pub fn read(&self, token: Option<&str>) -> Option<String> {
        let token = token?;
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 || parts[0] != TOKEN_PREFIX {
            return None;
        }
        let (_, body, signature) = (parts[0], parts[1], parts[2]);
        let (secret, current_version) = {
            let g = self.lock();
            (g.secret.clone(), g.token_version)
        };
        let expected = self.sign(body, &secret);
        if !bool::from(signature.as_bytes().ct_eq(expected.as_bytes())) {
            return None;
        }
        let raw = unb64(body).ok()?;
        let payload: Value = serde_json::from_slice(&raw).ok()?;
        let v = payload.get("v").and_then(|x| x.as_i64()).unwrap_or(-1);
        if v != current_version {
            return None; // 改过账号，旧会话作废
        }
        let exp = payload.get("exp").and_then(|x| x.as_i64()).unwrap_or(0);
        if (exp as f64) < now_secs() {
            return None;
        }
        match payload.get("u").and_then(|x| x.as_str()) {
            Some(u) if !u.is_empty() => Some(u.to_string()),
            _ => None,
        }
    }

    pub fn describe(&self) -> String {
        let g = self.lock();
        let state = if g.default_password { "默认密码" } else { "已改密码" };
        format!("用户 {}（{}），会话 {} 小时", g.username, state, self.session_hours)
    }
}

// ----------------------------------------------------------------------
// 登录限流
// ----------------------------------------------------------------------

struct ThrottleInner {
    fails: HashMap<String, Vec<f64>>,
    global: Vec<f64>,
}

/// 同一个 IP 连续失败多次就短暂锁定，另加一道与 IP 无关的全站熔断。
pub struct LoginThrottle {
    max_fails: usize,
    window: f64,
    global_max_fails: usize,
    inner: Mutex<ThrottleInner>,
}

impl Default for LoginThrottle {
    fn default() -> Self {
        Self::new(5, 300.0, 30)
    }
}

impl LoginThrottle {
    pub fn new(max_fails: usize, window: f64, global_max_fails: usize) -> Self {
        Self {
            max_fails,
            window,
            global_max_fails,
            inner: Mutex::new(ThrottleInner {
                fails: HashMap::new(),
                global: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ThrottleInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn recent_locked(g: &mut ThrottleInner, key: &str, window: f64, now: f64) {
        let empty = match g.fails.get_mut(key) {
            Some(stamps) => {
                stamps.retain(|t| now - *t < window);
                stamps.is_empty()
            }
            None => false,
        };
        if empty {
            g.fails.remove(key);
        }
    }

    fn blocked_of(stamps: &[f64], max_fails: usize, window: f64, now: f64) -> i64 {
        if stamps.len() >= max_fails {
            let wait = window - (now - stamps[0]);
            return (wait as i64).max(1);
        }
        0
    }

    /// 还要等多少秒才能再试，0 表示没锁。
    pub fn blocked(&self, key: &str) -> i64 {
        let now = now_secs();
        let mut g = self.lock();
        Self::recent_locked(&mut g, key, self.window, now);
        let stamps = g.fails.get(key).map(|v| v.as_slice()).unwrap_or(&[]);
        Self::blocked_of(stamps, self.max_fails, self.window, now)
    }

    pub fn fail(&self, key: &str) -> usize {
        let now = now_secs();
        let mut g = self.lock();
        g.fails.entry(key.to_string()).or_default().push(now);
        Self::recent_locked(&mut g, key, self.window, now);
        g.fails.get(key).map(|v| v.len()).unwrap_or(0)
    }

    pub fn reset(&self, key: &str) {
        self.lock().fails.remove(key);
    }

    fn recent_global_locked(g: &mut ThrottleInner, window: f64, now: f64) {
        g.global.retain(|t| now - *t < window);
    }

    pub fn blocked_global(&self) -> i64 {
        let now = now_secs();
        let mut g = self.lock();
        Self::recent_global_locked(&mut g, self.window, now);
        Self::blocked_of(&g.global, self.global_max_fails, self.window, now)
    }

    pub fn fail_global(&self) -> usize {
        let now = now_secs();
        let mut g = self.lock();
        g.global.push(now);
        Self::recent_global_locked(&mut g, self.window, now);
        g.global.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_hash_fixture_verifies() {
        // 由 Python 版 auth.hash_password("secret123", salt=b"0123456789abcdef", iterations=1000) 生成
        let record = PasswordRecord {
            algo: "pbkdf2_sha256".into(),
            iterations: 1000,
            salt: "MDEyMzQ1Njc4OWFiY2RlZg".into(),
            hash: "Cm4Rd8C7aL1JjoG7FTAttGITBdO_FpN_uRezBYl3h1I".into(),
        };
        assert!(verify_password("secret123", &record));
        assert!(!verify_password("wrong", &record));
        assert!(!verify_password("", &record));
    }

    #[test]
    fn python_token_fixture_reads() {
        // 由 Python 版 AuthStore.issue 生成的固定令牌（secret 为 32 字节固定值）
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let record = PasswordRecord {
            algo: "pbkdf2_sha256".into(),
            iterations: 1000,
            salt: "MDEyMzQ1Njc4OWFiY2RlZg".into(),
            hash: "Cm4Rd8C7aL1JjoG7FTAttGITBdO_FpN_uRezBYl3h1I".into(),
        };
        let file = json!({
            "file_version": 1,
            "username": "管理员",
            "password": record,
            "secret": "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY",
            "token_version": 3,
            "default_password": false,
            "created": 1.0,
            "changed": 2.0,
        });
        fs::write(&path, serde_json::to_string_pretty(&file).unwrap()).unwrap();
        let store = AuthStore::open(&path, 168).unwrap();
        let token = "v1.eyJ1Ijoi566h55CG5ZGYIiwidiI6MywiZXhwIjoxODAwMDAwMDAwfQ.SzrD82ZqpWKOhDovIFbeTC4341kQeGjLHHG3NU4JIio";
        assert_eq!(store.read(Some(token)), Some("管理员".to_string()));
        // 改一个字符签名不对
        let bad = token.replace("SzrD", "SzrE");
        assert_eq!(store.read(Some(&bad)), None);
        assert_eq!(store.read(Some("garbage")), None);
        assert_eq!(store.read(None), None);
    }

    #[test]
    fn python_verifies_rust_tokens_and_file() {
        // 与 Python 的互操作由 tools/check_rust_phase1.py 端到端验证；
        // 这里先验证结构：issue 出的令牌能被自己读回，且 payload 与 Python 同格式。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let store = AuthStore::open(&path, 168).unwrap();
        assert_eq!(store.username(), "admin");
        assert!(store.default_password());
        assert!(store.verify("admin", "admin"));
        assert!(!store.verify("admin", "nope"));
        assert!(!store.verify("ADMIN ", ""));
        // 用户名大小写/空白不敏感
        assert!(store.verify(" ADMIN ", "admin"));

        let token = store.issue(None);
        assert_eq!(store.read(Some(&token)), Some("admin".to_string()));
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let payload: Value = serde_json::from_slice(&unb64(parts[1]).unwrap()).unwrap();
        let keys: Vec<&String> = payload.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 3);
        assert_eq!(payload["u"], "admin");
        assert_eq!(payload["v"], 1);
        assert!(payload["exp"].as_i64().unwrap() > now_secs() as i64);

        // 落盘后能被重新打开（字段完整）
        let again = AuthStore::open(&path, 168).unwrap();
        assert_eq!(again.read(Some(&token)), Some("admin".to_string()));
        assert!(again.default_password());

        // 更新账号：旧令牌立刻失效
        let store = AuthStore::open(&path, 168).unwrap();
        store.update(Some("新用户"), Some("newpass123")).unwrap();
        assert_eq!(store.read(Some(&token)), None);
        let token2 = store.issue(None);
        assert_eq!(store.read(Some(&token2)), Some("新用户".to_string()));
        assert!(store.verify("新用户", "newpass123"));
        assert!(!store.verify("admin", "newpass123"));
        let reloaded = AuthStore::open(&path, 168).unwrap();
        assert_eq!(reloaded.username(), "新用户");
        assert!(!reloaded.default_password());
        assert_eq!(reloaded.read(Some(&token2)), Some("新用户".to_string()));
    }

    #[test]
    fn broken_auth_file_backs_up_and_rebuilds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        fs::write(&path, "{not json").unwrap();
        let store = AuthStore::open(&path, 168).unwrap();
        assert_eq!(store.username(), "admin");
        assert!(dir.path().join("auth.json.broken").exists());
        let again = AuthStore::open(&path, 168).unwrap();
        assert_eq!(again.username(), "admin");
    }

    #[test]
    fn validators_match_python_messages() {
        assert_eq!(validate_username("  张三  ").unwrap(), "张三");
        assert_eq!(validate_username("a").unwrap_err(), "用户名长度需在 2–32 之间");
        assert_eq!(validate_username("张 三").unwrap_err(), "用户名不能包含空格");
        assert_eq!(validate_username("张\u{7}三").unwrap_err(), "用户名包含不可见字符");
        assert!(validate_username("a").is_err());
        assert_eq!(validate_password("123", "").unwrap_err(), "密码至少 6 位");
        assert_eq!(
            validate_password(&"x".repeat(129), "").unwrap_err(),
            "密码最多 128 位"
        );
        assert_eq!(
            validate_password("AdminUser", "adminuser").unwrap_err(),
            "密码不能和用户名相同"
        );
        assert!(validate_password("goodpass", "admin").is_ok());
    }

    #[test]
    fn throttle_locks_and_resets() {
        let t = LoginThrottle::new(3, 300.0, 5);
        assert_eq!(t.blocked("1.2.3.4"), 0);
        for i in 1..=3 {
            assert_eq!(t.fail("1.2.3.4"), i);
        }
        let wait = t.blocked("1.2.3.4");
        assert!(wait > 290 && wait <= 300, "wait={wait}");
        assert_eq!(t.blocked("5.6.7.8"), 0);
        t.reset("1.2.3.4");
        assert_eq!(t.blocked("1.2.3.4"), 0);

        for _ in 0..5 {
            t.fail_global();
        }
        assert!(t.blocked_global() > 0);
    }
}
