//! 刮削状态库（SQLite）：记录每个文件的处理结果，支撑增量与失败重试。
//!
//! 表结构与 Python 版 [`scraper/state.py`] 逐列一致：老的 `state.db` 可以直接
//! 拿给 Rust 版读，反过来也一样。打开时自动补齐老库缺少的列（`frame_at` /
//! `added` / `next_retry`）并补建索引，不要求用户删库。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS items (
    path      TEXT PRIMARY KEY,
    size      INTEGER NOT NULL DEFAULT 0,
    mtime     REAL    NOT NULL DEFAULT 0,
    status    TEXT    NOT NULL DEFAULT 'pending',
    reason    TEXT    NOT NULL DEFAULT '',
    title     TEXT    NOT NULL DEFAULT '',
    duration  REAL    NOT NULL DEFAULT 0,
    attempts  INTEGER NOT NULL DEFAULT 0,
    updated   REAL    NOT NULL DEFAULT 0,
    frame_at  REAL    NOT NULL DEFAULT 0,
    added     REAL    NOT NULL DEFAULT 0,
    -- 失败项到期才能重新入队；0 表示不等待 / 不再自动重试
    next_retry REAL   NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_items_status ON items(status);
-- idx_items_retry 放到 _migrate() 里建：老库还没补 next_retry 列时，
-- 在 SCHEMA 阶段建这个索引会直接报 "no such column"

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- 115 直链台账：strm → 播放地址。任务和记录被删掉也不清这里，
-- 「已有连接保持有效」比「列表干净」重要。
CREATE TABLE IF NOT EXISTS strm_links (
    path        TEXT PRIMARY KEY,
    url         TEXT NOT NULL DEFAULT '',
    host        TEXT NOT NULL DEFAULT '',
    signature   TEXT NOT NULL DEFAULT '',
    state       TEXT NOT NULL DEFAULT 'fresh',  -- fresh / stale / invalid
    verified_at REAL NOT NULL DEFAULT 0,
    expires_at  REAL NOT NULL DEFAULT 0,
    fail_count  INTEGER NOT NULL DEFAULT 0,
    last_error  TEXT NOT NULL DEFAULT '',
    updated     REAL NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_links_state ON strm_links(state);

-- 文件夹封面的「指定来源」：某一层用哪张图当封面，这里记一笔。
-- 不记的话每次补封面都会退回「子树里按名字排第一张」，合集类目录就总会
-- 挑到用户不想要的那张。source 为空表示恢复自动。
CREATE TABLE IF NOT EXISTS folder_art (
    folder  TEXT PRIMARY KEY,
    source  TEXT NOT NULL DEFAULT '',
    updated REAL NOT NULL DEFAULT 0
);
"#;

/// pending: 待处理 / running: 处理中 / ok: 已生成 / skipped: 产物齐全无需处理
/// failed: 失败（reason 里有原因）
pub const ACTIVE: [&str; 2] = ["pending", "running"];

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 取所在目录。不依赖平台路径规则，Windows 路径在 Linux 容器里也要判对。
pub fn parent_dir(path: &str) -> String {
    let cut = path.rfind('/').map(|i| i as isize).unwrap_or(-1)
        .max(path.rfind('\\').map(|i| i as isize).unwrap_or(-1));
    if cut > 0 {
        path[..cut as usize].to_string()
    } else {
        String::new()
    }
}

/// 目录的显示名：最后一段，取不到就用全路径。
pub fn dir_label(path: &str) -> String {
    let cut = path.rfind('/').map(|i| i as isize).unwrap_or(-1)
        .max(path.rfind('\\').map(|i| i as isize).unwrap_or(-1));
    let name = if cut >= 0 { &path[(cut + 1) as usize..] } else { path };
    if name.is_empty() {
        path.to_string()
    } else {
        name.to_string()
    }
}

fn sql_basename(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let cut = path.rfind('/').map(|i| i as isize).unwrap_or(-1)
        .max(path.rfind('\\').map(|i| i as isize).unwrap_or(-1));
    if cut >= 0 {
        path[(cut + 1) as usize..].to_string()
    } else {
        path.to_string()
    }
}

fn round_to(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round_ties_even() / factor
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub path: String,
    pub size: i64,
    pub mtime: f64,
    pub status: String,
    pub reason: String,
    pub title: String,
    pub duration: f64,
    pub attempts: i64,
    pub updated: f64,
    /// 手动选定的帧位置（秒），0 表示交给程序自动挑
    pub frame_at: f64,
    /// 加入任务列表的时间，用来按「添加时间」排序（updated 每次处理都会变）
    pub added: f64,
    /// 到期才能重新派发（失败退避 / 队列满退回）；0 表示随时可跑
    pub next_retry: f64,
}

impl Item {
    pub fn name(&self) -> String {
        let cut = self.path.rfind('/').map(|i| i as isize).unwrap_or(-1)
            .max(self.path.rfind('\\').map(|i| i as isize).unwrap_or(-1));
        if cut >= 0 {
            self.path[(cut + 1) as usize..].to_string()
        } else {
            self.path.clone()
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct LinkRecord {
    pub path: String,
    pub url: String,
    pub host: String,
    pub signature: String,
    pub state: String,
    pub verified_at: f64,
    pub expires_at: f64,
    pub fail_count: i64,
    pub last_error: String,
    pub updated: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LinkStats {
    pub fresh: i64,
    pub stale: i64,
    pub invalid: i64,
    pub total: i64,
    pub hosts: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RetryCounts {
    pub waiting: i64,
    pub due: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ItemStats {
    pub pending: i64,
    pub running: i64,
    pub ok: i64,
    pub skipped: i64,
    pub failed: i64,
    pub total: i64,
    pub retry_waiting: i64,
    pub retry_due: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DirGroup {
    pub path: String,
    pub name: String,
    pub total: i64,
    pub pending: i64,
    pub running: i64,
    pub ok: i64,
    pub skipped: i64,
    pub failed: i64,
    pub updated: f64,
    pub added: f64,
    pub done: i64,
    pub pct: i64,
}

/// 列表查询条件（对应 web `/api/items` 的查询参数）。
#[derive(Debug, Clone)]
pub struct ItemsQuery {
    pub status: Option<String>,
    pub keyword: String,
    pub dir_path: String,
    pub root: String,
    pub limit: i64,
    pub offset: i64,
    pub sort: String,
    pub order: String,
}

impl Default for ItemsQuery {
    fn default() -> Self {
        Self {
            status: None,
            keyword: String::new(),
            dir_path: String::new(),
            root: String::new(),
            limit: 50,
            offset: 0,
            sort: "added".to_string(),
            order: "desc".to_string(),
        }
    }
}

/// 轻量封装，单连接 + 锁，够用且不会踩线程坑。
pub struct StateStore {
    pub path: PathBuf,
    conn: Mutex<Connection>,
}

impl StateStore {
    pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(&path)?;
        conn.execute_batch(SCHEMA)?;
        let store = Self {
            path,
            conn: Mutex::new(conn),
        };
        {
            let conn = store.lock();
            Self::migrate(&conn)?;
        }
        Ok(store)
    }

    /// 内存库（测试用）。
    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        let store = Self {
            path: PathBuf::from(":memory:"),
            conn: Mutex::new(conn),
        };
        {
            let conn = store.lock();
            Self::migrate(&conn)?;
        }
        Ok(store)
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 老库平滑升级：缺列就补上，不要求用户删 state.db。
    fn migrate(conn: &Connection) -> rusqlite::Result<()> {
        let mut columns: HashSet<String> = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(items)")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>("name"))?;
            for name in rows {
                columns.insert(name?);
            }
        }
        if !columns.contains("frame_at") {
            conn.execute(
                "ALTER TABLE items ADD COLUMN frame_at REAL NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !columns.contains("added") {
            // 老库没有「加入时间」这一列：用 updated 兜底，至少不会全是 0
            conn.execute(
                "ALTER TABLE items ADD COLUMN added REAL NOT NULL DEFAULT 0",
                [],
            )?;
            conn.execute("UPDATE items SET added = updated WHERE added = 0", [])?;
        }
        if !columns.contains("next_retry") {
            conn.execute(
                "ALTER TABLE items ADD COLUMN next_retry REAL NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // 索引要在补列之后建（老库没有这一列时建索引会直接报错）
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_items_added ON items(added)",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_items_retry ON items(status, next_retry)",
            [],
        )?;
        conn.create_scalar_function(
            "fname",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let path: Option<String> = ctx.get(0)?;
                Ok(sql_basename(&path.unwrap_or_default()))
            },
        )?;
        Ok(())
    }

    // ---------- 写入 ----------

    /// 登记扫描到的文件，返回新增数量。已有记录不动。
    pub fn ensure(&self, sources: &[(String, i64, f64)]) -> rusqlite::Result<usize> {
        if sources.is_empty() {
            return Ok(0);
        }
        let now = now_ts();
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let before = tx.total_changes();
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO items(path, size, mtime, status, updated, added) \
                 VALUES(?,?,?, 'pending', ?, ?)",
            )?;
            for (path, size, mtime) in sources {
                stmt.execute(params![path, size, mtime, now, now])?;
            }
        }
        let added = (tx.total_changes() - before) as usize;
        tx.commit()?;
        Ok(added)
    }

    pub fn mark_running(&self, path: &str) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE items SET status='running', reason='', updated=? WHERE path=?",
            params![now_ts(), path],
        )?;
        Ok(())
    }

    pub fn mark_ok(
        &self,
        path: &str,
        title: &str,
        duration: f64,
        size: Option<i64>,
        mtime: Option<f64>,
    ) -> rusqlite::Result<()> {
        let conn = self.lock();
        match size {
            None => {
                conn.execute(
                    "UPDATE items SET status='ok', reason='', title=?, duration=?, \
                     attempts=attempts+1, next_retry=0, updated=? WHERE path=?",
                    params![title, duration, now_ts(), path],
                )?;
            }
            Some(size) => {
                conn.execute(
                    "UPDATE items SET status='ok', reason='', title=?, duration=?, \
                     size=?, mtime=?, attempts=attempts+1, next_retry=0, updated=? WHERE path=?",
                    params![title, duration, size, mtime.unwrap_or(0.0), now_ts(), path],
                )?;
            }
        }
        Ok(())
    }

    pub fn mark_skipped(&self, path: &str, reason: &str) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE items SET status='skipped', reason=?, next_retry=0, updated=? WHERE path=?",
            params![reason, now_ts(), path],
        )?;
        Ok(())
    }

    /// 标记失败；`retry_after` > 0 时记下到期时间，到期才会重新入队。
    pub fn mark_failed(&self, path: &str, reason: &str, retry_after: f64) -> rusqlite::Result<()> {
        let due = if retry_after > 0.0 {
            now_ts() + retry_after
        } else {
            0.0
        };
        let reason: String = reason.chars().take(400).collect();
        let conn = self.lock();
        conn.execute(
            "UPDATE items SET status='failed', reason=?, attempts=attempts+1, \
             next_retry=?, updated=? WHERE path=?",
            params![reason, due, now_ts(), path],
        )?;
        Ok(())
    }

    /// 请求没发出去（排队满 / 等待超时）：退回队列，**不计失败次数**。
    pub fn defer_one(&self, path: &str, seconds: f64) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE items SET status='pending', reason='', next_retry=? WHERE path=?",
            params![now_ts() + seconds.max(1.0), path],
        )?;
        Ok(())
    }

    fn scope_list(only: Option<&[String]>) -> Option<Vec<String>> {
        only.map(|items| {
            let mut seen = HashSet::new();
            items
                .iter()
                .filter(|p| !p.is_empty() && seen.insert((*p).clone()))
                .cloned()
                .collect()
        })
    }

    /// 把**已到期且没超次数**的失败项放回 pending，一次事务完成。
    pub fn requeue_due(&self, max_attempts: i64, only: Option<&[String]>) -> rusqlite::Result<i64> {
        let now = now_ts();
        let limit = max_attempts.max(1);
        let scope = Self::scope_list(only);
        let head = "UPDATE items SET status='pending', reason='', next_retry=0 \
                    WHERE status='failed' AND next_retry>0 AND next_retry<=? \
                    AND attempts<?";
        let conn = self.lock();
        if let Some(scope) = &scope {
            if scope.is_empty() {
                return Ok(0);
            }
            let mut total = 0i64;
            for chunk in scope.chunks(400) {
                let marks = vec!["?"; chunk.len()].join(",");
                let sql = format!("{head} AND path IN ({marks})");
                let mut args: Vec<Value> = vec![Value::Real(now), Value::Integer(limit)];
                args.extend(chunk.iter().map(|p| Value::Text(p.clone())));
                total += conn.execute(&sql, params_from_iter(args.iter()))? as i64;
            }
            return Ok(total);
        }
        let changed = conn.execute(head, params![now, limit])? as i64;
        Ok(changed)
    }

    /// 等退避 / 已到期的数量；范围任务只数范围内的，别为范围外的空等。
    pub fn retry_counts(&self, only: Option<&[String]>) -> rusqlite::Result<RetryCounts> {
        let now = now_ts();
        let scope = Self::scope_list(only);
        let mut out = RetryCounts::default();
        let parts = [
            ("status='pending' AND next_retry>?", "waiting"),
            ("status='failed' AND next_retry>0 AND next_retry<=?", "due"),
        ];
        let conn = self.lock();
        if let Some(scope) = &scope {
            if scope.is_empty() {
                return Ok(out);
            }
        }
        for (where_clause, key) in parts {
            let mut count = 0i64;
            match &scope {
                None => {
                    let sql = format!("SELECT COUNT(*) FROM items WHERE {where_clause}");
                    count = conn.query_row(&sql, params![now], |row| row.get(0))?;
                }
                Some(scope) => {
                    for chunk in scope.chunks(400) {
                        let marks = vec!["?"; chunk.len()].join(",");
                        let sql = format!(
                            "SELECT COUNT(*) FROM items WHERE {where_clause} AND path IN ({marks})"
                        );
                        let mut args: Vec<Value> = vec![Value::Real(now)];
                        args.extend(chunk.iter().map(|p| Value::Text(p.clone())));
                        count += conn.query_row(&sql, params_from_iter(args.iter()), |row| {
                            row.get::<_, i64>(0)
                        })?;
                    }
                }
            }
            if key == "waiting" {
                out.waiting = count;
            } else {
                out.due = count;
            }
        }
        Ok(out)
    }

    /// 把指定状态重置为 pending，用于全量重刮或用户手动重试失败项。
    pub fn reset(&self, statuses: &[String]) -> rusqlite::Result<i64> {
        if statuses.is_empty() {
            return Ok(0);
        }
        let marks = vec!["?"; statuses.len()].join(",");
        let sql = format!(
            "UPDATE items SET status='pending', reason='', next_retry=0 WHERE status IN ({marks})"
        );
        let conn = self.lock();
        let changed = conn.execute(&sql, params_from_iter(statuses.iter()))? as i64;
        Ok(changed)
    }

    pub fn reset_one(&self, path: &str) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE items SET status='pending', reason='', next_retry=0 WHERE path=?",
            params![path],
        )?;
        Ok(())
    }

    // ---------- 批量写入 ----------

    fn update_many(&self, sql: &str, paths: &[String], prefix: &[Value]) -> rusqlite::Result<i64> {
        let mut seen = HashSet::new();
        let wanted: Vec<&String> = paths
            .iter()
            .filter(|p| !p.is_empty() && seen.insert((*p).clone()))
            .collect();
        if wanted.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let before = tx.total_changes();
        {
            let mut stmt = tx.prepare(sql)?;
            for start in (0..wanted.len()).step_by(400) {
                let end = (start + 400).min(wanted.len());
                for path in &wanted[start..end] {
                    let mut args: Vec<Value> = prefix.to_vec();
                    args.push(Value::Text((*path).clone()));
                    stmt.execute(params_from_iter(args.iter()))?;
                }
            }
        }
        let changed = (tx.total_changes() - before) as i64;
        tx.commit()?;
        Ok(changed)
    }

    /// 批量重置为 pending（等价于对每个路径调用一次 reset_one）。
    pub fn reset_many(&self, paths: &[String], statuses: Option<&[String]>) -> rusqlite::Result<i64> {
        match statuses {
            None => self.update_many(
                "UPDATE items SET status='pending', reason='', next_retry=0 WHERE path=?",
                paths,
                &[],
            ),
            Some(statuses) => {
                let marks = vec!["?"; statuses.len()].join(",");
                let sql = format!(
                    "UPDATE items SET status='pending', reason='', next_retry=0 \
                     WHERE status IN ({marks}) AND path=?"
                );
                let prefix: Vec<Value> = statuses.iter().cloned().map(Value::Text).collect();
                self.update_many(&sql, paths, &prefix)
            }
        }
    }

    /// 批量标记「产物齐全，跳过」。
    pub fn mark_skipped_many(&self, paths: &[String], reason: &str) -> rusqlite::Result<i64> {
        self.update_many(
            "UPDATE items SET status='skipped', reason=?, next_retry=0, \
             updated=? WHERE path=?",
            paths,
            &[Value::Text(reason.to_string()), Value::Real(now_ts())],
        )
    }

    /// 一次派发多条时批量改状态，别为每条任务单独 commit。
    pub fn mark_running_many(&self, paths: &[String]) -> rusqlite::Result<i64> {
        self.update_many(
            "UPDATE items SET status='running', reason='', next_retry=0 WHERE path=?",
            paths,
            &[],
        )
    }

    pub fn touch_signature(&self, path: &str, size: i64, mtime: f64) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE items SET size=?, mtime=? WHERE path=?",
            params![size, mtime, path],
        )?;
        Ok(())
    }

    /// 从任务列表里彻底删掉这些记录（不动磁盘上的文件）。
    pub fn delete(&self, paths: &[String]) -> rusqlite::Result<i64> {
        let mut seen = HashSet::new();
        let wanted: Vec<&String> = paths
            .iter()
            .filter(|p| !p.is_empty() && seen.insert((*p).clone()))
            .collect();
        if wanted.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let mut removed = 0i64;
        for chunk in wanted.chunks(400) {
            let marks = vec!["?"; chunk.len()].join(",");
            let sql = format!("DELETE FROM items WHERE path IN ({marks})");
            let args: Vec<Value> = chunk.iter().map(|p| Value::Text((*p).clone())).collect();
            removed += tx.execute(&sql, params_from_iter(args.iter()))? as i64;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// 取某个目录下的记录路径，任务列表按文件夹删除时用。
    pub fn paths_in(&self, dir_path: &str, recursive: bool) -> rusqlite::Result<Vec<String>> {
        let base = dir_path.trim_end_matches(['/', '\\']).to_string();
        if base.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT path FROM items WHERE path LIKE ?")?;
        let rows = stmt.query_map(params![format!("{base}%")], |row| row.get::<_, String>(0))?;
        let mut result = Vec::new();
        for row in rows {
            let path = row?;
            let where_dir = parent_dir(&path);
            if where_dir == base {
                result.push(path);
            } else if recursive
                && (where_dir.starts_with(&format!("{base}/"))
                    || where_dir.starts_with(&format!("{base}\\")))
            {
                result.push(path);
            }
        }
        Ok(result)
    }

    // ---------- 文件夹封面的指定来源 ----------

    /// 指定某一层文件夹用哪张图当封面；source 传空就是恢复自动。
    pub fn set_folder_art(&self, folder: &str, source: &str) -> rusqlite::Result<()> {
        let folder = folder.trim_end_matches(['/', '\\']);
        if folder.is_empty() {
            return Ok(());
        }
        let conn = self.lock();
        if source.is_empty() {
            conn.execute("DELETE FROM folder_art WHERE folder=?", params![folder])?;
        } else {
            conn.execute(
                "INSERT INTO folder_art(folder, source, updated) VALUES(?,?,?) \
                 ON CONFLICT(folder) DO UPDATE SET source=excluded.source, \
                 updated=excluded.updated",
                params![folder, source, now_ts()],
            )?;
        }
        Ok(())
    }

    /// 这一层指定的封面，没有就返回空串。
    pub fn get_folder_art(&self, folder: &str) -> rusqlite::Result<String> {
        let key = folder.trim_end_matches(['/', '\\']);
        let conn = self.lock();
        conn.query_row(
            "SELECT source FROM folder_art WHERE folder=?",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map(|v| v.unwrap_or_default())
    }

    /// 一次性取出全部指定关系，列表接口拿来做标记，避免逐行查库。
    pub fn folder_art_map(&self) -> rusqlite::Result<HashMap<String, String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT folder, source FROM folder_art WHERE source <> ''")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    /// 记住手选的帧位置，之后重刮也用这一帧；传 0 表示恢复自动选帧。
    pub fn set_frame_at(&self, path: &str, seconds: f64) -> rusqlite::Result<()> {
        let value = round_to(seconds, 2).max(0.0);
        // 避免 -0.0
        let value = if value == 0.0 { 0.0 } else { value };
        let conn = self.lock();
        conn.execute(
            "UPDATE items SET frame_at=?, updated=? WHERE path=?",
            params![value, now_ts(), path],
        )?;
        Ok(())
    }

    // ---------- 115 直链台账 ----------

    pub fn link_get(&self, path: &str) -> rusqlite::Result<Option<LinkRecord>> {
        let conn = self.lock();
        conn.query_row("SELECT * FROM strm_links WHERE path=?", params![path], row_to_link)
            .optional()
    }

    /// 登记 / 更新一条直链，重置为 fresh 但**保留失败次数**供排查。
    pub fn link_upsert(
        &self,
        path: &str,
        url: &str,
        host: &str,
        signature: &str,
        ttl_seconds: f64,
    ) -> rusqlite::Result<()> {
        let now = now_ts();
        let conn = self.lock();
        conn.execute(
            "INSERT INTO strm_links(path, url, host, signature, state, \
             verified_at, expires_at, fail_count, last_error, updated) \
             VALUES(?,?,?,?,'fresh',?,?,0,'',?) \
             ON CONFLICT(path) DO UPDATE SET url=excluded.url, host=excluded.host, \
             signature=excluded.signature, state='fresh', \
             verified_at=excluded.verified_at, expires_at=excluded.expires_at, \
             last_error='', updated=excluded.updated",
            params![path, url, host, signature, now, now + ttl_seconds.max(0.0), now],
        )?;
        Ok(())
    }

    /// 只更新地址与签名，**不动 state / last_error / fail_count**。
    pub fn link_touch(
        &self,
        path: &str,
        url: &str,
        host: &str,
        signature: &str,
        ttl_seconds: f64,
    ) -> rusqlite::Result<()> {
        let now = now_ts();
        let expires = now + ttl_seconds.max(0.0);
        let conn = self.lock();
        conn.execute(
            "INSERT INTO strm_links(path, url, host, signature, state, \
             verified_at, expires_at, fail_count, last_error, updated) \
             VALUES(?,?,?,?,'fresh',?,?,0,'',?) \
             ON CONFLICT(path) DO UPDATE SET url=excluded.url, host=excluded.host, \
             signature=excluded.signature, expires_at=excluded.expires_at, \
             updated=excluded.updated",
            params![path, url, host, signature, now, expires, now],
        )?;
        Ok(())
    }

    /// 回写一次真实请求的结果；只改状态，绝不删除 url。
    pub fn link_mark(
        &self,
        path: &str,
        state: &str,
        error: &str,
        ttl_seconds: f64,
        ok: bool,
    ) -> rusqlite::Result<()> {
        let now = now_ts();
        let ttl = if ttl_seconds.is_finite() {
            ttl_seconds.max(0.0)
        } else {
            0.0
        };
        let conn = self.lock();
        if ok {
            conn.execute(
                "UPDATE strm_links SET state='fresh', verified_at=?, expires_at=?, \
                 fail_count=0, last_error='', updated=? WHERE path=?",
                params![now, now + ttl, now, path],
            )?;
        } else {
            let error: String = error.chars().take(300).collect();
            conn.execute(
                "UPDATE strm_links SET state=?, fail_count=fail_count+1, \
                 last_error=?, updated=? WHERE path=?",
                params![state, error, now, path],
            )?;
        }
        Ok(())
    }

    pub fn link_stats(&self) -> rusqlite::Result<LinkStats> {
        let conn = self.lock();
        let mut stats = LinkStats::default();
        {
            let mut stmt = conn.prepare("SELECT state, COUNT(*) FROM strm_links GROUP BY state")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (state, count) = row?;
                match state.as_str() {
                    "fresh" => stats.fresh = count,
                    "stale" => stats.stale = count,
                    "invalid" => stats.invalid = count,
                    _ => {}
                }
            }
        }
        stats.total = stats.fresh + stats.stale + stats.invalid;
        stats.hosts = conn.query_row(
            "SELECT COUNT(DISTINCT host) FROM strm_links",
            [],
            |row| row.get(0),
        )?;
        Ok(stats)
    }

    pub fn link_list(&self, limit: i64, state: &str) -> rusqlite::Result<Vec<LinkRecord>> {
        let mut sql = "SELECT * FROM strm_links".to_string();
        let mut args: Vec<Value> = Vec::new();
        if !state.is_empty() {
            sql.push_str(" WHERE state=?");
            args.push(Value::Text(state.to_string()));
        }
        sql.push_str(" ORDER BY updated DESC LIMIT ?");
        args.push(Value::Integer(limit.clamp(1, 500)));
        let conn = self.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), row_to_link)?;
        rows.collect()
    }

    // ---------- 查询 ----------

    pub fn get(&self, path: &str) -> rusqlite::Result<Option<Item>> {
        let conn = self.lock();
        conn.query_row("SELECT * FROM items WHERE path=?", params![path], row_to_item)
            .optional()
    }

    /// 一次查一批，文件管理页面列表用，避免逐条查询。
    pub fn get_many(&self, paths: &[String]) -> rusqlite::Result<HashMap<String, Item>> {
        let mut seen = HashSet::new();
        let wanted: Vec<&String> = paths
            .iter()
            .filter(|p| !p.is_empty() && seen.insert((*p).clone()))
            .collect();
        let mut result = HashMap::new();
        if wanted.is_empty() {
            return Ok(result);
        }
        let conn = self.lock();
        for chunk in wanted.chunks(400) {
            let marks = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT * FROM items WHERE path IN ({marks})");
            let args: Vec<Value> = chunk.iter().map(|p| Value::Text((*p).clone())).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args.iter()), row_to_item)?;
            for row in rows {
                let item = row?;
                result.insert(item.path.clone(), item);
            }
        }
        Ok(result)
    }

    /// 取待处理队列。失败过多次的排到最后；未到重试时间的不取。
    pub fn next_pending(
        &self,
        limit: i64,
        only: Option<&[String]>,
    ) -> rusqlite::Result<Vec<Item>> {
        let scope: Vec<String> = match only {
            None => Vec::new(),
            Some(items) => {
                let mut seen = HashSet::new();
                items
                    .iter()
                    .filter(|p| !p.is_empty() && seen.insert((*p).clone()))
                    .cloned()
                    .collect()
            }
        };
        if only.is_some() && scope.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_ts();
        let conn = self.lock();
        if scope.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT * FROM items WHERE status='pending' \
                 AND (next_retry=0 OR next_retry<=?) \
                 ORDER BY attempts ASC, updated ASC LIMIT ?",
            )?;
            let rows = stmt.query_map(params![now, limit], row_to_item)?;
            return rows.collect();
        }
        let mut found: Vec<Item> = Vec::new();
        for chunk in scope.chunks(400) {
            let marks = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT * FROM items WHERE status='pending' AND path IN ({marks}) \
                 AND (next_retry=0 OR next_retry<=?)"
            );
            let mut args: Vec<Value> = chunk.iter().map(|p| Value::Text(p.clone())).collect();
            args.push(Value::Real(now));
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args.iter()), row_to_item)?;
            for row in rows {
                found.push(row?);
            }
        }
        // SQLite 的排序规则：attempts 升序、updated 升序（稳定排序）
        found.sort_by(|a, b| {
            a.attempts
                .cmp(&b.attempts)
                .then_with(|| a.updated.total_cmp(&b.updated))
        });
        found.truncate(limit.max(0) as usize);
        Ok(found)
    }

    fn build_items_filter(
        q: &ItemsQuery,
    ) -> (String, Vec<Value>, Option<String>) {
        let mut sql = "SELECT * FROM items WHERE 1=1".to_string();
        let mut args: Vec<Value> = Vec::new();
        if let Some(status) = q.status.as_deref() {
            if !status.is_empty() && status != "all" {
                sql.push_str(" AND status=?");
                args.push(Value::Text(status.to_string()));
            }
        }
        if !q.keyword.is_empty() {
            sql.push_str(" AND path LIKE ?");
            args.push(Value::Text(format!("%{}%", q.keyword)));
        }
        if !q.root.is_empty() {
            let base = q.root.trim_end_matches(['\\', '/']);
            sql.push_str(" AND (path LIKE ? OR path LIKE ?)");
            args.push(Value::Text(format!("{base}\\%")));
            args.push(Value::Text(format!("{base}/%")));
        }
        let dir = if q.dir_path.is_empty() {
            None
        } else {
            sql.push_str(" AND path LIKE ?");
            args.push(Value::Text(format!("{}%", q.dir_path)));
            Some(q.dir_path.clone())
        };
        (sql, args, dir)
    }

    pub fn items(&self, q: &ItemsQuery) -> rusqlite::Result<Vec<Item>> {
        let (mut sql, mut args, dir) = Self::build_items_filter(q);
        sql.push_str(" ORDER BY ");
        sql.push_str(&order_by(&q.sort, &q.order));
        if dir.is_none() {
            sql.push_str(" LIMIT ? OFFSET ?");
            args.push(Value::Integer(q.limit));
            args.push(Value::Integer(q.offset));
        }
        let conn = self.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), row_to_item)?;
        let mut picked: Vec<Item> = rows.collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        drop(conn);
        if let Some(dir) = dir {
            picked.retain(|it| parent_dir(&it.path) == dir);
            let start = q.offset.max(0) as usize;
            let end = if q.limit <= 0 {
                start
            } else {
                (start + q.limit as usize).min(picked.len())
            };
            picked = if start >= picked.len() {
                Vec::new()
            } else {
                picked[start..end].to_vec()
            };
        }
        Ok(picked)
    }

    pub fn count(
        &self,
        status: Option<&str>,
        keyword: &str,
        dir_path: &str,
        root: &str,
    ) -> rusqlite::Result<i64> {
        let q = ItemsQuery {
            status: status.map(|s| s.to_string()),
            keyword: keyword.to_string(),
            dir_path: dir_path.to_string(),
            root: root.to_string(),
            ..Default::default()
        };
        let (mut sql, args, dir) = Self::build_items_filter(&q);
        sql = sql.replacen("SELECT * FROM items", "SELECT path FROM items", 1);
        let conn = self.lock();
        let mut stmt = conn.prepare(&sql)?;
        if let Some(dir) = dir {
            let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
                row.get::<_, String>(0)
            })?;
            let mut n = 0i64;
            for row in rows {
                if parent_dir(&row?) == dir {
                    n += 1;
                }
            }
            return Ok(n);
        }
        let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
            row.get::<_, String>(0)
        })?;
        let mut n = 0i64;
        for row in rows {
            row?;
            n += 1;
        }
        Ok(n)
    }

    /// 按所在文件夹聚合，任务列表的「按文件夹」视图用。
    pub fn dir_groups(
        &self,
        status: Option<&str>,
        keyword: &str,
        limit: i64,
        sort: &str,
        order: &str,
    ) -> rusqlite::Result<Vec<DirGroup>> {
        let mut sql = "SELECT path, status, updated, added FROM items WHERE 1=1".to_string();
        let mut args: Vec<Value> = Vec::new();
        if let Some(status) = status {
            if !status.is_empty() && status != "all" {
                sql.push_str(" AND status=?");
                args.push(Value::Text(status.to_string()));
            }
        }
        if !keyword.is_empty() {
            sql.push_str(" AND path LIKE ?");
            args.push(Value::Text(format!("%{keyword}%")));
        }
        let conn = self.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, f64>(3)?,
            ))
        })?;
        let mut groups: HashMap<String, DirGroup> = HashMap::new();
        for row in rows {
            let (path, st, updated, added) = row?;
            let key = parent_dir(&path);
            let group = groups.entry(key.clone()).or_insert_with(|| DirGroup {
                path: key.clone(),
                name: dir_label(&key),
                ..Default::default()
            });
            group.total += 1;
            match st.as_str() {
                "pending" => group.pending += 1,
                "running" => group.running += 1,
                "ok" => group.ok += 1,
                "skipped" => group.skipped += 1,
                "failed" => group.failed += 1,
                _ => {}
            }
            if updated != 0.0 && updated > group.updated {
                group.updated = updated;
            }
            if added != 0.0 && added > group.added {
                group.added = added;
            }
        }
        drop(stmt);
        drop(conn);
        let mut result: Vec<DirGroup> = groups.into_values().collect();
        for group in &mut result {
            group.done = group.ok + group.skipped;
            group.pct = if group.total > 0 {
                (100.0 * group.done as f64 / group.total as f64).round_ties_even() as i64
            } else {
                0
            };
        }
        let desc = order == "desc";
        match sort {
            "name" => result.sort_by(|a, b| {
                let ord = a.name.to_lowercase().cmp(&b.name.to_lowercase());
                if desc { ord.reverse() } else { ord }
            }),
            "added" => result.sort_by(|a, b| {
                let ord = a
                    .added
                    .total_cmp(&b.added)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
                if desc { ord.reverse() } else { ord }
            }),
            "updated" => result.sort_by(|a, b| {
                let ord = a
                    .updated
                    .total_cmp(&b.updated)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
                if desc { ord.reverse() } else { ord }
            }),
            _ => result.sort_by(|a, b| {
                (-a.running, -a.failed, -a.pending)
                    .cmp(&(-b.running, -b.failed, -b.pending))
                    .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase()))
            }),
        }
        result.truncate(limit.max(0) as usize);
        Ok(result)
    }

    /// 按状态取路径，用于「让媒体服务器重建图片」这类批量操作。
    pub fn paths(&self, statuses: &[String], limit: i64) -> rusqlite::Result<Vec<String>> {
        if statuses.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; statuses.len()].join(",");
        let sql = format!(
            "SELECT path FROM items WHERE status IN ({marks}) ORDER BY updated DESC LIMIT ?"
        );
        let mut args: Vec<Value> = statuses.iter().cloned().map(Value::Text).collect();
        args.push(Value::Integer(limit));
        let conn = self.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
            row.get::<_, String>(0)
        })?;
        rows.collect()
    }

    pub fn stats(&self) -> rusqlite::Result<ItemStats> {
        let conn = self.lock();
        let mut stats = ItemStats::default();
        {
            let mut stmt =
                conn.prepare("SELECT status, COUNT(*) FROM items GROUP BY status")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (status, count) = row?;
                match status.as_str() {
                    "pending" => stats.pending = count,
                    "running" => stats.running = count,
                    "ok" => stats.ok = count,
                    "skipped" => stats.skipped = count,
                    "failed" => stats.failed = count,
                    _ => {}
                }
                stats.total += count;
            }
        }
        drop(conn);
        let retry = self.retry_counts(None)?;
        stats.retry_waiting = retry.waiting;
        stats.retry_due = retry.due;
        Ok(stats)
    }

    // ---------- meta ----------

    pub fn get_meta(&self, key: &str, default: &str) -> rusqlite::Result<String> {
        let conn = self.lock();
        conn.query_row("SELECT value FROM meta WHERE key=?", params![key], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map(|v| v.unwrap_or_else(|| default.to_string()))
    }

    pub fn set_meta(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES(?,?) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

fn row_to_item(row: &Row<'_>) -> rusqlite::Result<Item> {
    let updated: f64 = row.get("updated")?;
    Ok(Item {
        path: row.get("path")?,
        size: row.get("size")?,
        mtime: row.get("mtime")?,
        status: row.get("status")?,
        reason: row.get("reason")?,
        title: row.get("title")?,
        duration: row.get("duration")?,
        attempts: row.get("attempts")?,
        updated,
        frame_at: row.get("frame_at").unwrap_or(0.0),
        added: row.get("added").unwrap_or(updated),
        next_retry: row.get("next_retry").unwrap_or(0.0),
    })
}

fn row_to_link(row: &Row<'_>) -> rusqlite::Result<LinkRecord> {
    Ok(LinkRecord {
        path: row.get("path")?,
        url: row.get("url")?,
        host: row.get("host")?,
        signature: row.get("signature")?,
        state: row.get("state")?,
        verified_at: row.get("verified_at")?,
        expires_at: row.get("expires_at")?,
        fail_count: row.get("fail_count")?,
        last_error: row.get("last_error")?,
        updated: row.get("updated")?,
    })
}

/// 拼 ORDER BY 片段。合法值之外一律退回「最近处理优先」。
pub fn order_by(sort: &str, order: &str) -> String {
    let direction = if order.to_lowercase() == "asc" {
        "ASC"
    } else {
        "DESC"
    };
    match sort {
        "name" => format!("fname(path) COLLATE NOCASE {direction}, path {direction}"),
        "added" => format!("added {direction}, rowid {direction}"),
        "status" => format!("status {direction}, updated DESC, path ASC"),
        _ => format!("updated {direction}, path ASC"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(path: &str) -> (String, i64, f64) {
        (path.to_string(), 100, 1.0)
    }

    #[test]
    fn path_helpers_match_python() {
        assert_eq!(parent_dir("/a/b/c.mp4"), "/a/b");
        assert_eq!(parent_dir("C:\\media\\a.mkv"), "C:\\media");
        assert_eq!(parent_dir("plain"), "");
        assert_eq!(dir_label("/a/b/c"), "c");
        assert_eq!(dir_label("C:\\media\\a.mkv"), "a.mkv");
        assert_eq!(dir_label(""), "");
        assert_eq!(sql_basename("/a/b/c.mp4"), "c.mp4");
        assert_eq!(sql_basename("a\\b.mp4"), "b.mp4");
    }

    #[test]
    fn ensure_is_idempotent_and_lifecycle_works() {
        let store = StateStore::open_in_memory().unwrap();
        let rows = vec![src("/media/a.strm"), src("/media/b.strm")];
        assert_eq!(store.ensure(&rows).unwrap(), 2);
        assert_eq!(store.ensure(&rows).unwrap(), 0);
        let item = store.get("/media/a.strm").unwrap().unwrap();
        assert_eq!(item.status, "pending");
        assert_eq!(item.name(), "a.strm");
        assert!(item.added > 0.0);
        assert_eq!(item.added, item.updated);

        store.mark_running("/media/a.strm").unwrap();
        assert_eq!(store.get("/media/a.strm").unwrap().unwrap().status, "running");

        store
            .mark_ok("/media/a.strm", "标题", 84.5, Some(999), Some(2.0))
            .unwrap();
        let done = store.get("/media/a.strm").unwrap().unwrap();
        assert_eq!(done.status, "ok");
        assert_eq!(done.title, "标题");
        assert_eq!(done.size, 999);
        assert_eq!(done.mtime, 2.0);
        assert_eq!(done.attempts, 1);

        store.mark_failed("/media/b.strm", &"x".repeat(500), 0.0).unwrap();
        let failed = store.get("/media/b.strm").unwrap().unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.reason.chars().count(), 400);
        assert_eq!(failed.next_retry, 0.0);
        assert_eq!(failed.attempts, 1);

        let stats = store.stats().unwrap();
        assert_eq!((stats.ok, stats.failed, stats.total), (1, 1, 2));
    }

    #[test]
    fn retry_and_defer_semantics() {
        let store = StateStore::open_in_memory().unwrap();
        let rows: Vec<_> = (0..3).map(|i| src(&format!("/m/{i}.strm"))).collect();
        store.ensure(&rows).unwrap();
        store.mark_failed("/m/0.strm", "boom", 60.0).unwrap();
        store.mark_failed("/m/1.strm", "boom", 0.0).unwrap();
        store.defer_one("/m/2.strm", 0.1).unwrap();
        let due = store.retry_counts(None).unwrap();
        assert_eq!(due.waiting, 1); // defer 至少 1 秒
        assert_eq!(due.due, 0);
        assert_eq!(store.requeue_due(5, None).unwrap(), 0);

        // 把到期时间改到过去
        {
            let conn = store.lock();
            conn.execute("UPDATE items SET next_retry=1", []).unwrap();
        }
        assert_eq!(store.requeue_due(5, None).unwrap(), 2);
        let due = store.retry_counts(None).unwrap();
        assert_eq!((due.waiting, due.due), (0, 0));
        // 已到最大次数的不恢复
        store.mark_failed("/m/0.strm", "again", -1.0).unwrap();
        assert_eq!(store.requeue_due(2, None).unwrap(), 0);

        let only = vec!["/m/0.strm".to_string()];
        store.mark_failed("/m/0.strm", "again", 10.0).unwrap();
        let conn = store.lock();
        conn.execute("UPDATE items SET next_retry=1", []).unwrap();
        drop(conn);
        assert_eq!(store.requeue_due(4, Some(&only)).unwrap(), 1);
        assert_eq!(
            store.get("/m/0.strm").unwrap().unwrap().status,
            "pending"
        );
    }

    #[test]
    fn batch_updates_and_reset_scope() {
        let store = StateStore::open_in_memory().unwrap();
        let rows = vec![
            src("/m/a.strm"),
            src("/m/b.strm"),
            src("/m/c.strm"),
            src("/other/d.strm"),
        ];
        store.ensure(&rows).unwrap();
        store.mark_skipped("/other/d.strm", "产物已存在").unwrap();
        let picked = vec!["/m/a.strm".to_string(), "/m/b.strm".to_string()];
        assert_eq!(store.mark_running_many(&picked).unwrap(), 2);
        assert_eq!(
            store.mark_skipped_many(&picked, "已有").unwrap(),
            2
        );
        assert_eq!(store.get("/m/a.strm").unwrap().unwrap().reason, "已有");
        // 限定状态时不能把别的状态拉回 pending
        let only_skipped = vec!["skipped".to_string()];
        let all = store.paths(&["skipped".to_string()], 10).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(store.reset_many(&all, Some(&only_skipped)).unwrap(), 3);
        assert_eq!(store.get("/other/d.strm").unwrap().unwrap().status, "pending");
        // 不存在的路径不虚报成功
        assert_eq!(store.reset_many(&["/nope.strm".to_string()], None).unwrap(), 0);
        assert_eq!(store.reset(&["failed".to_string()]).unwrap(), 0);
    }

    #[test]
    fn deletion_and_paths_in() {
        let store = StateStore::open_in_memory().unwrap();
        let rows = vec![
            src("/m/a.strm"),
            src("/m/sub/b.strm"),
            src("/m/sub/deep/c.strm"),
            src("/m2/d.strm"),
        ];
        store.ensure(&rows).unwrap();
        let direct = store.paths_in("/m", false).unwrap();
        assert_eq!(direct, vec!["/m/a.strm".to_string()]);
        let rec = store.paths_in("/m/", true).unwrap();
        assert_eq!(rec.len(), 3);
        assert_eq!(store.delete(&["/m/a.strm".to_string(), "/nope".to_string()]).unwrap(), 1);
        assert_eq!(store.count(None, "", "", "").unwrap(), 3);
    }

    #[test]
    fn query_filters_and_sorting() {
        let store = StateStore::open_in_memory().unwrap();
        let rows = vec![
            src("/lib/A/b.mp4"),
            src("/lib/A/a.mp4"),
            src("/lib/B/x.mkv"),
            src("/lib2/z.mp4"),
        ];
        store.ensure(&rows).unwrap();
        store.mark_ok("/lib/A/a.mp4", "t", 1.0, None, None).unwrap();
        {
            let conn = store.lock();
            conn.execute(
                "UPDATE items SET attempts=?, updated=?, added=? WHERE path=?",
                params![2, 100.0, 5.0, "/lib/A/a.mp4"],
            )
            .unwrap();
            conn.execute(
                "UPDATE items SET attempts=?, updated=?, added=? WHERE path=?",
                params![1, 100.0, 3.0, "/lib/A/b.mp4"],
            )
            .unwrap();
            conn.execute(
                "UPDATE items SET attempts=?, updated=?, added=? WHERE path=?",
                params![1, 50.0, 4.0, "/lib/B/x.mkv"],
            )
            .unwrap();
            conn.execute(
                "UPDATE items SET attempts=?, updated=?, added=? WHERE path=?",
                params![0, 10.0, 9.0, "/lib2/z.mp4"],
            )
            .unwrap();
        }
        let q = ItemsQuery {
            sort: "name".into(),
            order: "asc".into(),
            ..Default::default()
        };
        let names: Vec<String> = store.items(&q).unwrap().into_iter().map(|i| i.name()).collect();
        assert_eq!(names, vec!["a.mp4", "b.mp4", "x.mkv", "z.mp4"]);

        let q = ItemsQuery {
            root: "/lib".into(),
            ..Default::default()
        };
        assert_eq!(store.items(&q).unwrap().len(), 3);
        assert_eq!(store.count(None, "", "", "/lib").unwrap(), 3);

        let q = ItemsQuery {
            dir_path: "/lib/A".into(),
            sort: "name".into(),
            order: "asc".into(),
            ..Default::default()
        };
        let picked = store.items(&q).unwrap();
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[0].name(), "a.mp4");

        let q = ItemsQuery {
            status: Some("ok".into()),
            keyword: "a.mp4".into(),
            ..Default::default()
        };
        assert_eq!(store.items(&q).unwrap().len(), 1);

        // next_pending：按 attempts, updated 排序，跳过未到期的
        let q = store.next_pending(2, None).unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].path, "/lib2/z.mp4");
        assert_eq!(q[1].path, "/lib/B/x.mkv");
    }

    #[test]
    fn dir_groups_and_pct() {
        let store = StateStore::open_in_memory().unwrap();
        let rows = vec![
            src("/lib/A/1.mp4"),
            src("/lib/A/2.mp4"),
            src("/lib/A/3.mp4"),
            src("/lib/B/4.mp4"),
        ];
        store.ensure(&rows).unwrap();
        store.mark_ok("/lib/A/1.mp4", "", 0.0, None, None).unwrap();
        store.mark_skipped("/lib/A/2.mp4", "x").unwrap();
        store.mark_ok("/lib/B/4.mp4", "", 0.0, None, None).unwrap();
        let groups = store.dir_groups(None, "", 400, "added", "desc").unwrap();
        assert_eq!(groups.len(), 2);
        let a = groups.iter().find(|g| g.path == "/lib/A").unwrap();
        assert_eq!(a.name, "A");
        assert_eq!(a.total, 3);
        assert_eq!(a.pending, 1);
        assert_eq!(a.done, 2);
        assert_eq!(a.pct, 67);

        let g = store.dir_groups(Some("failed"), "", 400, "name", "asc").unwrap();
        assert!(g.is_empty());
    }

    #[test]
    fn links_ledger_and_meta() {
        let store = StateStore::open_in_memory().unwrap();
        store
            .link_upsert("/m/a.strm", "http://x/a", "x", "sig1", 60.0)
            .unwrap();
        store.link_mark("/m/a.strm", "invalid", &"e".repeat(400), 0.0, false).unwrap();
        let rec = store.link_get("/m/a.strm").unwrap().unwrap();
        assert_eq!(rec.state, "invalid");
        assert_eq!(rec.fail_count, 1);
        assert_eq!(rec.last_error.chars().count(), 300);
        // touch 不改状态
        store
            .link_touch("/m/a.strm", "http://x/b", "x", "sig2", 60.0)
            .unwrap();
        let rec = store.link_get("/m/a.strm").unwrap().unwrap();
        assert_eq!(rec.url, "http://x/b");
        assert_eq!(rec.state, "invalid");
        assert_eq!(rec.fail_count, 1);
        // upsert 洗回 fresh、清 last_error，但保留 fail_count
        store
            .link_upsert("/m/a.strm", "http://x/c", "x", "sig3", 60.0)
            .unwrap();
        let rec = store.link_get("/m/a.strm").unwrap().unwrap();
        assert_eq!(rec.state, "fresh");
        assert_eq!(rec.last_error, "");
        assert_eq!(rec.fail_count, 1);
        store.link_mark("/m/a.strm", "fresh", "", 60.0, true).unwrap();
        let rec = store.link_get("/m/a.strm").unwrap().unwrap();
        assert_eq!(rec.fail_count, 0);
        store
            .link_upsert("/m/b.strm", "http://y/b", "y", "s", 60.0)
            .unwrap();
        let stats = store.link_stats().unwrap();
        assert_eq!((stats.fresh, stats.stale, stats.invalid, stats.total, stats.hosts), (2, 0, 0, 2, 2));
        assert_eq!(store.link_list(50, "fresh").unwrap().len(), 2);
        assert_eq!(store.link_list(50, "stale").unwrap().len(), 0);
        assert!(store.link_get("/nope").unwrap().is_none());

        assert_eq!(store.get_meta("k", "d").unwrap(), "d");
        store.set_meta("k", "v").unwrap();
        store.set_meta("k", "v2").unwrap();
        assert_eq!(store.get_meta("k", "d").unwrap(), "v2");
    }

    #[test]
    fn folder_art_and_frame_at() {
        let store = StateStore::open_in_memory().unwrap();
        store.ensure(&[src("/m/a.strm")]).unwrap();
        store.set_folder_art("/m/", "/m/poster.jpg").unwrap();
        assert_eq!(store.get_folder_art("/m").unwrap(), "/m/poster.jpg");
        let map = store.folder_art_map().unwrap();
        assert_eq!(map.get("/m").map(|s| s.as_str()), Some("/m/poster.jpg"));
        store.set_folder_art("/m", "").unwrap();
        assert_eq!(store.get_folder_art("/m").unwrap(), "");
        assert!(store.folder_art_map().unwrap().is_empty());

        store.set_frame_at("/m/a.strm", 12.346).unwrap();
        assert_eq!(store.get("/m/a.strm").unwrap().unwrap().frame_at, 12.35);
        store.set_frame_at("/m/a.strm", -5.0).unwrap();
        assert_eq!(store.get("/m/a.strm").unwrap().unwrap().frame_at, 0.0);
    }

    #[test]
    fn old_database_is_migrated_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE items (\
                    path TEXT PRIMARY KEY, size INTEGER NOT NULL DEFAULT 0, \
                    mtime REAL NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'pending', \
                    reason TEXT NOT NULL DEFAULT '', title TEXT NOT NULL DEFAULT '', \
                    duration REAL NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0, \
                    updated REAL NOT NULL DEFAULT 0);\
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);\
                 INSERT INTO items(path,size,mtime,status,updated) \
                 VALUES('/old/a.strm', 5, 1.0, 'ok', 123.0);",
            )
            .unwrap();
        }
        let store = StateStore::open(&path).unwrap();
        let item = store.get("/old/a.strm").unwrap().unwrap();
        assert_eq!(item.added, 123.0); // 老库用 updated 兜底
        assert_eq!(item.frame_at, 0.0);
        assert_eq!(item.next_retry, 0.0);
        // fname() 已注册
        let q = ItemsQuery {
            sort: "name".into(),
            order: "asc".into(),
            ..Default::default()
        };
        assert_eq!(store.items(&q).unwrap().len(), 1);
        // 新库自带所有表
        store.set_meta("a", "b").unwrap();
        store.set_folder_art("/x", "/x/y.jpg").unwrap();
        store.link_upsert("/x/a.strm", "u", "h", "s", 1.0).unwrap();
        let conn = store.lock();
        let tables: HashSet<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        for t in ["items", "meta", "strm_links", "folder_art"] {
            assert!(tables.contains(t), "missing {t}");
        }
    }
}
