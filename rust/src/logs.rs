//! 日志：控制台 + 滚动文件 + 内存环形缓冲。
//!
//! 三路输出各自解决一个问题：
//! - 控制台 —— `docker logs` 里看，容器前台随时有输出；
//! - 滚动文件 —— 事后排查。按大小切分，主日志记全量，错误日志只记 WARNING 及以上；
//! - 内存缓冲 —— 网页实时看，支持按级别、关键字过滤，不用登服务器。
//!
//! 格式统一成 `时间 级别 [来源] 消息`。

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Local;
use once_cell::sync::Lazy;
use serde::Serialize;

/// 网页上按级别上色
pub fn level_style(level: &str) -> &'static str {
    match level {
        "DEBUG" => "dim",
        "INFO" => "info",
        "WARNING" => "warn",
        "ERROR" | "CRITICAL" => "err",
        _ => "info",
    }
}

/// 日志级别排序，用于「只看某级别以上」
pub fn level_rank(level: &str) -> i32 {
    match level.to_ascii_uppercase().as_str() {
        "DEBUG" => 10,
        "INFO" => 20,
        "WARNING" | "WARN" => 30,
        "ERROR" => 40,
        "CRITICAL" => 50,
        _ => 0,
    }
}

/// 把 `scraper.worker` 这类长名字压成 `worker`。
pub fn short_name(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("scraper.") {
        rest.rsplit('.').next().unwrap_or(rest).to_string()
    } else {
        name.to_string()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub id: u64,
    pub time: String,
    pub level: String,
    pub level_style: String,
    pub name: String,
    pub item: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LogFiles {
    #[serde(skip)]
    pub directory: Option<PathBuf>,
    #[serde(skip)]
    pub main: Option<PathBuf>,
    #[serde(skip)]
    pub errors: Option<PathBuf>,
}

impl LogFiles {
    pub fn describe(&self) -> String {
        match &self.main {
            Some(p) => p.display().to_string(),
            None => "未写文件（log.dir 为空或不可写）".to_string(),
        }
    }
}

/// 按大小滚动的文件句柄，命名与 Python RotatingFileHandler 一致：
/// `name`、`name.1` … `name.<backups>`。
struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    backups: usize,
}

impl RotatingFile {
    fn new(path: PathBuf, max_bytes: u64, backups: usize) -> Self {
        Self {
            path,
            max_bytes,
            backups,
        }
    }

    fn path_with(&self, index: usize) -> PathBuf {
        let name = self
            .path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        match self.path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join(format!("{name}.{index}")),
            _ => PathBuf::from(format!("{name}.{index}")),
        }
    }

    fn rotate(&self) {
        if self.backups == 0 {
            let _ = fs::remove_file(&self.path);
            return;
        }
        let _ = fs::remove_file(self.path_with(self.backups));
        for i in (1..self.backups).rev() {
            let from = self.path_with(i);
            if from.exists() {
                let _ = fs::rename(&from, self.path_with(i + 1));
            }
        }
        if self.path.exists() {
            let _ = fs::rename(&self.path, self.path_with(1));
        }
    }

    fn write_line(&self, line: &str) {
        let bytes = line.as_bytes();
        let current = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if current > 0 && current + bytes.len() as u64 > self.max_bytes {
            self.rotate();
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(bytes);
        }
    }
}

struct Logger {
    level: i32,
    console: bool,
    records: VecDeque<LogEntry>,
    seq: u64,
    main: Option<RotatingFile>,
    errors: Option<RotatingFile>,
}

impl Logger {
    fn new() -> Self {
        Self {
            level: level_rank("INFO"),
            console: true,
            records: VecDeque::with_capacity(1024),
            seq: 0,
            main: None,
            errors: None,
        }
    }
}

static LOGGER: Lazy<Mutex<Logger>> = Lazy::new(|| Mutex::new(Logger::new()));
const RING_CAPACITY: usize = 1000;

fn escape_level(level: &str) -> String {
    let up = level.to_ascii_uppercase();
    match up.as_str() {
        "DEBUG" | "INFO" | "WARNING" | "ERROR" | "CRITICAL" => up,
        // Python 只会有这几个标准级别；WARN 归到 WARNING 保持前端样式一致
        "WARN" => "WARNING".to_string(),
        _ => up,
    }
}

pub fn log_at(level: &str, name: &str, item: &str, message: &str) {
    let level = escape_level(level);
    let rank = level_rank(&level);
    let name = short_name(name);
    let now = Local::now();
    let mut g = LOGGER.lock().unwrap_or_else(|e| e.into_inner());
    if rank < g.level {
        return;
    }
    let item = item.trim();
    g.seq += 1;
    let entry = LogEntry {
        id: g.seq,
        time: now.format("%m-%d %H:%M:%S").to_string(),
        level: level.clone(),
        level_style: level_style(&level).to_string(),
        name: name.clone(),
        item: item.to_string(),
        message: message.to_string(),
    };
    if g.records.len() >= RING_CAPACITY {
        g.records.pop_front();
    }
    g.records.push_back(entry);

    let file_line = format!(
        "{} {:<7} [{:<12}] {}\n",
        now.format("%Y-%m-%d %H:%M:%S"),
        level,
        name,
        message
    );
    if g.console {
        print!("{} {:<7} [{:<12}] {}\n", now.format("%H:%M:%S"), level, name, message);
        // 容器前台日志及时可见
        let _ = std::io::stdout().flush();
    }
    if let Some(file) = &g.main {
        file.write_line(&file_line);
    }
    if rank >= level_rank("WARNING") {
        if let Some(file) = &g.errors {
            file.write_line(&file_line);
        }
    }
}

pub fn log_debug(name: &str, message: &str) {
    log_at("DEBUG", name, "", message);
}

pub fn log_info(name: &str, message: &str) {
    log_at("INFO", name, "", message);
}

pub fn log_warn(name: &str, message: &str) {
    log_at("WARNING", name, "", message);
}

pub fn log_error(name: &str, message: &str) {
    log_at("ERROR", name, "", message);
}

/// 单条任务的失败/成功带上文件路径，网页可以按文件过滤。
pub fn log_item(level: &str, name: &str, item: &str, message: &str) {
    log_at(level, name, item, message);
}

/// 初始化全局 logger，返回文件信息。
pub fn setup_logging(
    level: &str,
    log_dir: Option<&Path>,
    filename: &str,
    max_mb: f64,
    backups: usize,
    console: bool,
) -> LogFiles {
    let numeric = match level.to_ascii_uppercase().as_str() {
        "DEBUG" => 10,
        "INFO" => 20,
        "WARNING" | "WARN" => 30,
        "ERROR" => 40,
        "CRITICAL" => 50,
        _ => 20,
    };
    {
        let mut g = LOGGER.lock().unwrap_or_else(|e| e.into_inner());
        g.level = numeric;
        g.console = console;
        g.records.clear();
        g.seq = 0;
        g.main = None;
        g.errors = None;
    }

    let mut files = LogFiles::default();
    if let Some(dir) = log_dir {
        if dir.as_os_str().is_empty() {
            return files;
        }
        if let Err(exc) = fs::create_dir_all(dir) {
            log_warn(
                "logs",
                &format!("日志目录不可写，只输出到控制台：{exc}"),
            );
            return files;
        }
        let max_bytes = (max_mb * 1024.0 * 1024.0) as u64;
        let main = dir.join(filename);
        let errors = dir.join(format!("errors-{filename}"));
        files.directory = Some(dir.to_path_buf());
        files.main = Some(main.clone());
        files.errors = Some(errors.clone());
        let mut g = LOGGER.lock().unwrap_or_else(|e| e.into_inner());
        g.main = Some(RotatingFile::new(main, max_bytes, backups));
        g.errors = Some(RotatingFile::new(errors, max_bytes, backups));
    }
    files
}

/// 按条件取最近的日志。`since` 是上次看到的最大 id，用于增量拉取。
pub fn ring_tail(limit: usize, min_level: &str, keyword: &str, since: u64) -> Vec<LogEntry> {
    let floor = {
        let upper = min_level.to_ascii_uppercase();
        let r = level_rank(&upper);
        if r == 0 {
            0
        } else {
            r
        }
    };
    let needle = keyword.trim().to_lowercase();
    let g = LOGGER.lock().unwrap_or_else(|e| e.into_inner());
    let mut picked: Vec<LogEntry> = g
        .records
        .iter()
        .filter(|entry| {
            if entry.id <= since {
                return false;
            }
            if level_rank(&entry.level) < floor {
                return false;
            }
            if !needle.is_empty() {
                let hit = entry.message.to_lowercase().contains(&needle)
                    || entry.item.to_lowercase().contains(&needle);
                if !hit {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();
    // Python `picked[-limit:]`：limit 为 0 时等价于全取
    if limit > 0 && picked.len() > limit {
        picked = picked.split_off(picked.len() - limit);
    }
    picked
}

pub fn last_id() -> u64 {
    let g = LOGGER.lock().unwrap_or_else(|e| e.into_inner());
    g.seq
}

/// 读日志文件末尾若干行，网页「原始日志」用。
pub fn tail_file(path: Option<&Path>, limit: usize) -> Vec<String> {
    let Some(path) = path else {
        return Vec::new();
    };
    let Ok(mut handle) = fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(size) = handle.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let block = size.min(256 * 1024);
    if handle.seek(SeekFrom::Start(size - block)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::with_capacity(block as usize);
    if handle.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    if lines.len() > limit {
        lines[lines.len() - limit..].to_vec()
    } else {
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn level_order_and_style_match_python() {
        assert_eq!(level_rank("DEBUG"), 10);
        assert_eq!(level_rank("warning"), 30);
        assert_eq!(level_rank("ERROR"), 40);
        assert_eq!(level_rank("nope"), 0);
        assert_eq!(level_style("WARNING"), "warn");
        assert_eq!(level_style("CRITICAL"), "err");
        assert_eq!(short_name("scraper.worker"), "worker");
        assert_eq!(short_name("auth"), "auth");
    }

    #[test]
    fn rotating_file_keeps_backups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let rf = RotatingFile::new(path.clone(), 20, 2);
        rf.write_line("aaaaaaaaaa\n"); // 11 bytes
        rf.write_line("bbbbbbbbbb\n"); // would exceed 20 → rotate
        rf.write_line("cccccccccc\n"); // rotate again
        rf.write_line("dddddddddd\n"); // rotate third, .2 dropped
        assert!(path.exists());
        assert!(dir.path().join("app.log.1").exists());
        assert!(dir.path().join("app.log.2").exists());
        assert!(!dir.path().join("app.log.3").exists());
        assert_eq!(fs::read_to_string(path).unwrap(), "dddddddddd\n");
        assert_eq!(fs::read_to_string(dir.path().join("app.log.1")).unwrap(), "cccccccccc\n");
    }

    #[test]
    fn tail_file_reads_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.log");
        let mut f = fs::File::create(&path).unwrap();
        for i in 0..10 {
            writeln!(f, "line {i}").unwrap();
        }
        drop(f);
        let lines = tail_file(Some(&path), 3);
        assert_eq!(lines, vec!["line 7", "line 8", "line 9"]);
        assert!(tail_file(None, 3).is_empty());
        assert!(tail_file(Some(&dir.path().join("missing.log")), 3).is_empty());
    }
}
