//! 媒体文件扫描与产物命名规则。
//!
//! 扫描遍历、过滤规则、产物命名与 Python 版逐条对齐；目标结构在
//! `Target`，磁盘上「产物是否齐全」按 `product_state` 判断。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::logs::log_warn;

/// 视频目录里常见但不是视频的文件，扫描时直接跳过
pub const IGNORED_NAMES: &[&str] = &["thumbs.db", "desktop.ini", ".ds_store"];

/// 默认扫描的容器格式（strm 排最前）。
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    ".strm", ".mp4", ".m4v", ".mkv", ".avi", ".ts", ".m2ts", ".mov", ".wmv", ".flv", ".rmvb",
    ".webm", ".mpg",
];

/// Emby / Jellyfin 的「附加内容」命名后缀（预告、花絮、样片…）。
const EXTRA_SUFFIXES: &[&str] = &[
    "-trailer",
    ".trailer",
    "-sample",
    ".sample",
    "-featurette",
    ".featurette",
    "-behindthescenes",
    ".behindthescenes",
    "-deleted",
    ".deleted",
    "-interview",
    ".interview",
    "-scene",
    ".scene",
    "-short",
    ".short",
    "-other",
    ".other",
    "-makingof",
    ".makingof",
    "-clip",
    ".clip",
    "-theme",
    ".theme",
];

/// 递归遍历时跳过的目录：隐藏目录 + 群晖缩略图 + 依赖 + 回收站
const SKIP_DIRS: &[&str] = &["@eaDir", "__pycache__", "node_modules", "$RECYCLE.BIN"];
const SKIP_SCAN_DIRS: &[&str] = &["@eaDir", "__pycache__", "node_modules", "$RECYCLE.BIN", "#recycle"];

/// 是不是媒体服务器眼里的「附加内容」（预告 / 花絮 / 样片…）。
pub fn is_extra(name: &str) -> bool {
    let stem = match name.rfind('.') {
        Some(i) => name[..i].to_lowercase(),
        None => name.to_lowercase(),
    };
    EXTRA_SUFFIXES.iter().any(|suf| stem.ends_with(suf))
}

/// 配置里的扩展名统一成带点的小写集合（`strm` 和 `.STRM` 都认）。
pub fn wanted_extensions(extensions: &[String]) -> HashSet<String> {
    extensions
        .iter()
        .map(|ext| {
            let low = ext.to_lowercase();
            if low.starts_with('.') {
                low
            } else {
                format!(".{low}")
            }
        })
        .collect()
}

fn dotted_ext(name: &str) -> Option<String> {
    Path::new(name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
}

fn is_ignored_name(name: &str) -> bool {
    let low = name.to_lowercase();
    IGNORED_NAMES.contains(&low.as_str())
}

/// 在扫描范围内、而且不是预告花絮这类附加内容。
pub fn is_media_file(name: &str, wanted: &HashSet<String>) -> bool {
    let Some(ext) = dotted_ext(name) else {
        return false;
    };
    if !wanted.contains(&ext) {
        return false;
    }
    !is_extra(name)
}

/// 一个媒体文件（strm 或本地视频）及其产物路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub source: PathBuf,
    pub nfo: PathBuf,
    pub poster: PathBuf,
    pub fanart: PathBuf,
    pub thumb: PathBuf,
}

impl Target {
    pub fn stem(&self) -> String {
        self.source
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    pub fn parent(&self) -> PathBuf {
        self.source
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default()
    }
}

/// 按「同名」规则推出产物路径。
///
/// `片名.AVI.strm` → `片名.AVI.nfo` / `片名.AVI-poster.jpg` /
/// `片名.AVI-fanart.jpg` / `片名.AVI-thumb.jpg`
pub fn build_target(source: &Path) -> Target {
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let parent = source.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    Target {
        source: source.to_path_buf(),
        nfo: parent.join(format!("{stem}.nfo")),
        poster: parent.join(format!("{stem}-poster.jpg")),
        fanart: parent.join(format!("{stem}-fanart.jpg")),
        thumb: parent.join(format!("{stem}-thumb.jpg")),
    }
}

/// 遍历所有待处理文件。
pub fn iter_sources(roots: &[String], extensions: &[String], recursive: bool) -> Vec<PathBuf> {
    let wanted = wanted_extensions(extensions);
    let mut out = Vec::new();
    for root in roots {
        let base = Path::new(root);
        if !base.is_dir() {
            log_warn("media", &format!("扫描根目录不存在，已跳过：{}", base.display()));
            continue;
        }
        if !recursive {
            let mut names: Vec<String> = read_names(base)
                .into_iter()
                .map(|(name, is_dir)| (name, is_dir))
                .filter(|(name, is_dir)| {
                    !*is_dir && is_media_file(name, &wanted) && base.join(name).is_file()
                })
                .map(|(name, _)| name)
                .collect();
            names.sort();
            for name in names {
                out.push(base.join(name));
            }
            continue;
        }
        walk_sources(base, &wanted, &SKIP_DIRS, &mut out);
    }
    out
}

fn walk_sources(dir: &Path, wanted: &HashSet<String>, skip_dirs: &[&str], out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    let mut files: Vec<String> = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            // 注意：iter_sources 的跳过集合里没有 #recycle（与 Python 一致）
            if !name.starts_with('.') && !skip_dirs.contains(&name.as_str()) {
                dirs.push(entry.path());
            }
        } else {
            files.push(name);
        }
    }
    files.sort();
    for name in files {
        if is_ignored_name(&name) {
            continue;
        }
        if is_media_file(&name, wanted) {
            out.push(dir.join(name));
        }
    }
    dirs.sort();
    for sub in dirs {
        walk_sources(&sub, wanted, skip_dirs, out);
    }
}

/// 读取目录项，返回 (名称, 是否目录)；按名称排序。
fn read_names(dir: &Path) -> Vec<(String, bool)> {
    let mut names: Vec<(String, bool)> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            names.push((name, is_dir));
        }
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    names
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round_ties_even() / 1000.0
}

fn mtime_secs(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn row_of(path: &Path, name: &str, wanted: &HashSet<String>, want_dir: bool) -> Option<(String, u64, f64)> {
    if want_dir && is_ignored_name(name) {
        return None;
    }
    if !is_media_file(name, wanted) {
        return None;
    }
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some((
        path.to_string_lossy().to_string(),
        meta.len(),
        round3(mtime_secs(&meta)),
    ))
}

/// 一次遍历拿到（路径, 大小, 修改时间）。
///
/// 多扫描根时用线程并发（std::thread::scope），与 Python 用线程池重叠网络盘
/// I/O 等待的意图一致。
pub fn scan_rows(
    roots: &[String],
    extensions: &[String],
    recursive: bool,
    progress: Option<&(dyn Fn(usize) + Sync)>,
) -> Vec<(String, u64, f64)> {
    let wanted = wanted_extensions(extensions);
    let walk_one = |root: &str| -> Vec<(String, u64, f64)> {
        let base = Path::new(root);
        if !base.is_dir() {
            log_warn("media", &format!("扫描根目录不存在，已跳过：{}", base.display()));
            return Vec::new();
        }
        let mut found = Vec::new();
        if !recursive {
            for (name, is_dir) in read_names(base) {
                if is_dir {
                    continue;
                }
                if let Some(row) = row_of(&base.join(&name), &name, &wanted, false) {
                    found.push(row);
                }
            }
            return found;
        }
        let mut stack = vec![base.to_path_buf()];
        while let Some(current) = stack.pop() {
            let entries = match fs::read_dir(&current) {
                Ok(rd) => rd,
                Err(exc) => {
                    log_warn(
                        "media",
                        &format!("读取目录失败，已跳过：{}（{exc}）", current.display()),
                    );
                    continue;
                }
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let ft = entry.file_type();
                let is_dir = ft.as_ref().map(|t| t.is_dir()).unwrap_or(false);
                if is_dir {
                    if !name.starts_with('.') && !SKIP_SCAN_DIRS.contains(&name.as_str()) {
                        stack.push(entry.path());
                    }
                    continue;
                }
                if let Some(row) = row_of(&entry.path(), &name, &wanted, true) {
                    found.push(row);
                }
            }
        }
        found
    };

    let mut result: Vec<(String, u64, f64)> = Vec::new();
    if roots.len() > 1 {
        let chunks: Vec<Vec<(String, u64, f64)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = roots
                .iter()
                .map(|root| {
                    let walk_one = &walk_one;
                    scope.spawn(move || walk_one(root.as_str()))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });
        for chunk in chunks {
            result.extend(chunk);
        }
    } else {
        for root in roots {
            result.extend(walk_one(root.as_str()));
        }
    }
    if let Some(cb) = progress {
        cb(result.len());
    }
    result
}

fn non_empty(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
}

/// 检查产物是否齐全，返回（是否完整, 缺失项名称列表）。
pub fn product_state(
    target: &Target,
    want_nfo: bool,
    want_poster: bool,
    want_fanart: bool,
    want_thumb: bool,
) -> (bool, Vec<String>) {
    let mut missing = Vec::new();
    if want_nfo && !non_empty(&target.nfo) {
        missing.push("nfo".to_string());
    }
    if want_poster && !non_empty(&target.poster) {
        missing.push("poster".to_string());
    }
    if want_fanart && !non_empty(&target.fanart) {
        missing.push("fanart".to_string());
    }
    if want_thumb && !non_empty(&target.thumb) {
        missing.push("thumb".to_string());
    }
    (missing.is_empty(), missing)
}

/// 按磁盘上的产物把媒体文件分成（齐全, 缺失）两组。
pub fn split_by_products(
    sources: &[String],
    want_nfo: bool,
    want_poster: bool,
    want_fanart: bool,
    want_thumb: bool,
) -> (Vec<String>, Vec<String>) {
    let mut seen = HashSet::new();
    let mut paths: Vec<String> = Vec::new();
    for p in sources {
        if seen.insert(p.clone()) {
            paths.push(p.clone());
        }
    }
    if paths.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut ready = Vec::new();
    let mut missing = Vec::new();
    for path in paths {
        let (ok, _) = product_state(
            &build_target(Path::new(&path)),
            want_nfo,
            want_poster,
            want_fanart,
            want_thumb,
        );
        if ok {
            ready.push(path);
        } else {
            missing.push(path);
        }
    }
    (ready, missing)
}

#[derive(Debug, Clone, Default, serde::Serialize, PartialEq, Eq)]
pub struct Artifacts {
    pub nfo: u64,
    pub poster: u64,
    pub fanart: u64,
    pub thumb: u64,
}

/// 各产物的字节数，0 表示不存在。网页上用来判断缺哪一项。
pub fn artifacts(target: &Target) -> Artifacts {
    let size = |p: &Path| -> u64 {
        fs::metadata(p)
            .map(|m| if m.is_file() { m.len() } else { 0 })
            .unwrap_or(0)
    };
    Artifacts {
        nfo: size(&target.nfo),
        poster: size(&target.poster),
        fanart: size(&target.fanart),
        thumb: size(&target.thumb),
    }
}

/// 用大小 + 修改时间判断文件是否变化过。
pub fn signature(path: &Path) -> (u64, f64) {
    match fs::metadata(path) {
        Ok(meta) => (meta.len(), round3(mtime_secs(&meta))),
        Err(_) => (0, 0.0),
    }
}

/// 目录里的文件名检查辅助：给上层（items 列表）判断文件夹封面。
pub fn dir_has_folder_art(dir: &Path) -> bool {
    const FOLDER_ART_SET: &[&str] = &["folder.jpg", "poster.jpg", "cover.jpg"];
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if FOLDER_ART_SET.contains(&name.as_str()) {
                return true;
            }
        }
    }
    false
}

/// 供上层复用的目录名→是否目录缓存类型别名（占位，后续文件管理用）。
pub type NameMap = HashMap<String, bool>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_suffix_detection() {
        assert!(is_extra("片名-trailer.mkv"));
        assert!(is_extra("movie.sample.mkv"));
        assert!(is_extra("A.BEHINDTHESCENES.mp4"));
        assert!(!is_extra("trailer.mkv"));
        assert!(!is_extra("片名.mkv"));
    }

    #[test]
    fn wanted_extensions_normalize() {
        let w = wanted_extensions(&["strm".into(), ".MKV".into()]);
        assert!(w.contains(".strm"));
        assert!(w.contains(".mkv"));
        assert!(is_media_file("a.strm", &w));
        assert!(is_media_file("b.MKV", &w));
        assert!(!is_media_file("a-trailer.mkv", &w));
        assert!(!is_media_file("c.avi", &w));
    }

    #[test]
    fn target_naming_matches_python() {
        let t = build_target(Path::new("/media/电影/片名.AVI.strm"));
        assert_eq!(t.nfo, Path::new("/media/电影/片名.AVI.nfo"));
        assert_eq!(t.poster, Path::new("/media/电影/片名.AVI-poster.jpg"));
        assert_eq!(t.fanart, Path::new("/media/电影/片名.AVI-fanart.jpg"));
        assert_eq!(t.thumb, Path::new("/media/电影/片名.AVI-thumb.jpg"));
        assert_eq!(t.stem(), "片名.AVI");

        let local = build_target(Path::new("/media/电影/片名.mkv"));
        assert_eq!(local.poster, Path::new("/media/电影/片名-poster.jpg"));
    }

    #[test]
    fn iter_and_scan_skip_hidden_and_extras() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path();
        fs::create_dir_all(base.join("子目录")).unwrap();
        fs::create_dir_all(base.join(".hidden")).unwrap();
        fs::create_dir_all(base.join("@eaDir")).unwrap();
        fs::create_dir_all(base.join("子目录").join(".___")).unwrap();

        fs::write(base.join("a.mkv"), b"x").unwrap();
        fs::write(base.join("b-trailer.mp4"), b"x").unwrap();
        fs::write(base.join("c.strm"), b"http://x").unwrap();
        fs::write(base.join("thumbs.db"), b"x").unwrap();
        fs::write(base.join("sub.mkv2"), b"x").unwrap();
        fs::write(base.join("子目录").join("d.mp4"), b"xx").unwrap();
        fs::write(base.join("子目录").join("e-sample.mp4"), b"xx").unwrap();
        fs::write(base.join(".hidden").join("f.mkv"), b"xx").unwrap();
        fs::write(base.join("@eaDir").join("g.mkv"), b"xx").unwrap();

        let exts: Vec<String> = SUPPORTED_EXTENSIONS.iter().map(|s| s.to_string()).collect();
        let roots = vec![base.to_string_lossy().to_string()];
        let mut got: Vec<String> = iter_sources(&roots, &exts, true)
            .iter()
            .map(|p| p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        got.sort();
        assert_eq!(got, vec!["a.mkv", "c.strm", "子目录/d.mp4"]);

        let flat = iter_sources(&roots, &exts, false);
        assert_eq!(flat.len(), 2);

        let rows = scan_rows(&roots, &exts, true, None);
        assert_eq!(rows.len(), 3);
        let row = rows.iter().find(|r| r.0.ends_with("d.mp4")).unwrap();
        assert_eq!(row.1, 2);
    }

    #[test]
    fn product_state_and_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("片名.mkv");
        fs::write(&src, b"video").unwrap();
        let t = build_target(&src);
        let (ok, missing) = product_state(&t, true, true, true, true);
        assert!(!ok);
        assert_eq!(missing, vec!["nfo", "poster", "fanart", "thumb"]);

        fs::write(&t.nfo, b"<movie/>").unwrap();
        fs::write(&t.poster, b"jpg").unwrap();
        let (ok, missing) = product_state(&t, true, true, false, false);
        assert!(ok, "{missing:?}");

        let a = artifacts(&t);
        assert_eq!(a.nfo, 8);
        assert_eq!(a.poster, 3);
        assert_eq!(a.fanart, 0);

        let (ready, miss) = split_by_products(
            &[src.to_string_lossy().to_string()],
            true,
            true,
            false,
            false,
        );
        assert_eq!(ready.len(), 1);
        assert!(miss.is_empty());
    }
}
