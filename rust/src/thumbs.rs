//! 海报 / 背景图的网页缩略图缓存（对应 Python `scraper/thumbs.py`）。
//!
//! 任务列表里的海报格子只有几十像素，直接发原图（1000×1500、1920×1080）
//! 条目一多就是几百兆流量。这里按「源文件 + 修改时间 + 大小 + 目标宽度」
//! 算指纹，把缩成的 JPEG 小图缓存在磁盘上，文件名算法与 Python 版一致
//! （sha1 前 20 位 + `.jpg`），两边共用同一个 `thumbs/` 目录。
//!
//! 生成过程按输出文件名加锁去重（同一张图被并发请求时只解码一次），
//! 每写 50 张按 TTL 与总量上限清扫一次；出图失败退回原图，不影响页面。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use sha1::{Digest, Sha1};

use crate::logs::log_debug;

/// 缓存有效期与总量上限（一张小图 5～20KB，2000 张约 30MB）。
pub const CACHE_TTL: f64 = 14.0 * 24.0 * 3600.0;
pub const CACHE_MAX_FILES: usize = 2000;
/// 出图质量：列表里只占几十像素，82 足够。
pub const JPEG_QUALITY: u8 = 82;
/// 允许请求的最大宽度，防止有人用 w=99999 让服务端白干活。
pub const MAX_WIDTH: u32 = 512;

/// 与 Python `_fingerprint` 相同的指纹串：`路径|mtime_ns|字节数`。
///
/// Windows 上 `SystemTime` 底层就是 100ns 精度的 FILETIME，转成 Unix 纳秒
/// 与 Python `st_mtime_ns` 的取值一致，因此两边算出的缓存文件名相同。
pub fn fingerprint(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ns = match meta.modified().ok()?.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(err) => -(err.duration().as_nanos() as i128),
    };
    Some(format!("{}|{}|{}", path.display(), mtime_ns, meta.len()))
}

/// 由指纹与宽度得到缓存文件名（Java/Python 版共用算法）。
pub fn cache_file_name(fingerprint: &str, width: u32) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("{fingerprint}|{width}").as_bytes());
    let hex = hasher.finalize();
    let mut digest = String::with_capacity(20);
    for byte in &hex[..10] {
        digest.push_str(&format!("{byte:02x}"));
    }
    format!("{digest}.jpg")
}

enum RenderOutcome {
    /// 原图不比目标宽度宽，不需要缓存
    TooSmall,
    /// 已生成缓存文件
    Made,
}

struct ThumbInner {
    cache_dir: PathBuf,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    writes: AtomicUsize,
}

pub struct ThumbCache {
    inner: Arc<ThumbInner>,
}

impl ThumbCache {
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(ThumbInner {
                cache_dir: cache_dir.into(),
                locks: Mutex::new(HashMap::new()),
                writes: AtomicUsize::new(0),
            }),
        }
    }

    pub fn cache_dir(&self) -> &Path {
        &self.inner.cache_dir
    }

    /// 返回宽度不超过 `width` 的小图路径。
    ///
    /// `width == 0` 或源图本身不比 `width` 宽时直接返回原图；出图失败也退回
    /// 原图——缩略图只是加速手段，不能因为它让列表裂掉。
    pub fn get(&self, source: &Path, width: u32) -> PathBuf {
        if width == 0 {
            return source.to_path_buf();
        }
        let width = width.clamp(16, MAX_WIDTH);
        let Some(fp) = fingerprint(source) else {
            return source.to_path_buf();
        };
        let out = self.inner.cache_dir.join(cache_file_name(&fp, width));
        if fresh(&out) {
            touch(&out);
            return out;
        }

        let lock = self.lock_for(out.file_name().and_then(|n| n.to_str()).unwrap_or(""));
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if fresh(&out) {
            // 等锁期间别的请求已经生成好
            return out;
        }
        let made = match self.render(source, &out, width) {
            Ok(RenderOutcome::Made) => Some(out.clone()),
            Ok(RenderOutcome::TooSmall) => None,
            Err(exc) => {
                log_debug(
                    "thumbs",
                    &format!("缩略图生成失败，退回原图：{}（{exc}）", source.display()),
                );
                None
            }
        };
        self.sweep();
        made.unwrap_or_else(|| source.to_path_buf())
    }

    fn lock_for(&self, name: &str) -> Arc<Mutex<()>> {
        let mut map = self
            .inner
            .locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(name.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn render(&self, source: &Path, out: &Path, width: u32) -> Result<RenderOutcome, String> {
        fs::create_dir_all(&self.inner.cache_dir).map_err(|e| e.to_string())?;
        let stem = out
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let tmp = out.with_file_name(format!("{stem}.{}.part", std::process::id()));
        let result = render_into(source, &tmp, width);
        match result {
            Ok(RenderOutcome::TooSmall) => {
                let _ = fs::remove_file(&tmp);
                Ok(RenderOutcome::TooSmall)
            }
            Ok(RenderOutcome::Made) => {
                if let Err(exc) = fs::rename(&tmp, out) {
                    let _ = fs::remove_file(&tmp);
                    return Err(exc.to_string());
                }
                Ok(RenderOutcome::Made)
            }
            Err(exc) => {
                let _ = fs::remove_file(&tmp);
                Err(exc)
            }
        }
    }

    /// 每写 50 张扫一次：清掉过期和超量的（按 mtime 从旧到新删）。
    fn sweep(&self) {
        let count = self.inner.writes.fetch_add(1, Ordering::SeqCst) + 1;
        if count % 50 != 0 {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.inner.cache_dir) else {
            return;
        };
        let mut files: Vec<(f64, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("jpg") {
                continue;
            }
            files.push((mtime_of(&path), path));
        }
        files.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let now = now_secs();
        let total = files.len();
        for (index, (mtime, path)) in files.iter().enumerate() {
            let stale = now - *mtime > CACHE_TTL;
            let overflow = total - index > CACHE_MAX_FILES;
            if !(stale || overflow) {
                break;
            }
            let _ = fs::remove_file(path);
        }
    }
}

fn render_into(source: &Path, tmp: &Path, width: u32) -> Result<RenderOutcome, String> {
    let img = image::open(source).map_err(|e| e.to_string())?;
    if img.width() <= width {
        return Ok(RenderOutcome::TooSmall);
    }
    let ratio = width as f64 / img.width() as f64;
    let height = ((img.height() as f64 * ratio).round_ties_even() as i64).max(1) as u32;
    let small = image::imageops::resize(&img.to_rgb8(), width, height, FilterType::Lanczos3);
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY)
        .encode_image(&small)
        .map_err(|e| e.to_string())?;
    fs::write(tmp, &bytes).map_err(|e| e.to_string())?;
    Ok(RenderOutcome::Made)
}

fn fresh(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.len() > 0,
        Err(_) => false,
    }
}

fn mtime_of(path: &Path) -> f64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 更新访问时间，让常看的缩略图不被清扫掉（失败无所谓）。
fn touch(path: &Path) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgb, RgbImage};
    use tempfile::tempdir;

    fn write_image(path: &Path, w: u32, h: u32) {
        let mut img = RgbImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            let r = ((x * 255 / w.max(1)) as u8).wrapping_add(30);
            let g = ((y * 255 / h.max(1)) as u8).wrapping_add(60);
            *px = Rgb([r, g, 120]);
        }
        img.save_with_format(path, ImageFormat::Jpeg).unwrap();
    }

    #[test]
    fn cache_name_matches_python_fixture() {
        // 由 Python 计算：hashlib.sha1(b"C:/media/a.jpg|1700000000123456700|12345|96").hexdigest()[:20]
        let fp = "C:/media/a.jpg|1700000000123456700|12345";
        assert_eq!(cache_file_name(fp, 96), "d44176ca87b2a6eedf0c.jpg");
    }

    #[test]
    fn zero_width_and_unknown_source_return_original() {
        let dir = tempdir().unwrap();
        let cache = ThumbCache::new(dir.path().join("thumbs"));
        let src = dir.path().join("missing.jpg");
        assert_eq!(cache.get(&src, 0), src);
        assert_eq!(cache.get(&src, 96), src);
        assert!(!cache.cache_dir().exists());
    }

    #[test]
    fn renders_scaled_jpeg_and_reuses_cache() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("poster.jpg");
        write_image(&src, 400, 600);
        let cache = ThumbCache::new(dir.path().join("thumbs"));

        let out = cache.get(&src, 96);
        assert_ne!(out, src);
        assert_eq!(out.parent().unwrap(), cache.cache_dir());
        let img = image::open(&out).unwrap();
        assert_eq!((img.width(), img.height()), (96, 144));

        // 第二次直接命中缓存，文件名一致
        let again = cache.get(&src, 96);
        assert_eq!(again, out);
        assert_eq!(fs::read_dir(cache.cache_dir()).unwrap().count(), 1);

        // 宽度夹到上限 512：400 宽的原图不比 512 宽，直接给原图
        let big = cache.get(&src, 99999);
        assert_eq!(big, src);
        // 宽度夹到下限 16
        let tiny = cache.get(&src, 3);
        let img = image::open(&tiny).unwrap();
        assert_eq!((img.width(), img.height()), (16, 24));
    }

    #[test]
    fn small_source_is_returned_as_is() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("small.jpg");
        write_image(&src, 60, 90);
        let cache = ThumbCache::new(dir.path().join("thumbs"));
        assert_eq!(cache.get(&src, 96), src);
        assert_eq!(cache.get(&src, 60), src);
        // 60 宽请求更小的 32 会生成缓存
        let made = cache.get(&src, 32);
        assert_ne!(made, src);
        assert_eq!(image::open(&made).unwrap().width(), 32);
    }

    #[test]
    fn corrupt_source_falls_back_to_original() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("broken.jpg");
        fs::write(&src, b"not a jpeg").unwrap();
        let cache = ThumbCache::new(dir.path().join("thumbs"));
        assert_eq!(cache.get(&src, 96), src);
        // 失败的半成品已被清掉
        let leftovers: Vec<_> = fs::read_dir(cache.cache_dir())
            .map(|rd| rd.flatten().collect())
            .unwrap_or_default();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn concurrent_requests_share_one_cache_file() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("poster.jpg");
        write_image(&src, 600, 900);
        let cache = Arc::new(ThumbCache::new(dir.path().join("thumbs")));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let src = src.clone();
            handles.push(std::thread::spawn(move || cache.get(&src, 120)));
        }
        let paths: Vec<PathBuf> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(paths.windows(2).all(|w| w[0] == w[1]));
        assert!(paths[0].is_file());
        assert_eq!(fs::read_dir(cache.cache_dir()).unwrap().count(), 1);
    }

    #[test]
    fn sweep_drops_expired_entries() {
        let dir = tempdir().unwrap();
        let cache = ThumbCache::new(dir.path().join("thumbs"));
        fs::create_dir_all(cache.cache_dir()).unwrap();
        let old = cache.cache_dir().join("old.jpg");
        let keep = cache.cache_dir().join("keep.jpg");
        fs::write(&old, b"x").unwrap();
        fs::write(&keep, b"y").unwrap();
        // 把 old.jpg 的 mtime 拨回 20 天前
        let past = SystemTime::now() - std::time::Duration::from_secs(20 * 24 * 3600);
        fs::OpenOptions::new()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(past)
            .unwrap();
        for _ in 0..50 {
            cache.sweep();
        }
        assert!(!old.exists());
        assert!(keep.exists());
    }
}
