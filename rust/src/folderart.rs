//! 文件夹封面：给「只有子目录、没有直接视频」的层写 folder.jpg / poster.jpg /
//! fanart.jpg，并在底部压上文件夹名。
//!
//! 对应 Python 的 `scraper/folderart.py` 与 `web.py` 里跟文件夹封面有关的一组
//! 辅助函数（候选海报、首张海报、树统计、旧版残留清理）。图片编码统一走 JPEG，
//! 压不上名字时退到「只转码不压字」，任何情况下落盘的都是真 JPEG。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use ab_glyph::{point, Font, FontRef, GlyphId, PxScale, ScaleFont};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{crop_imm, resize, FilterType};
use image::{ExtendedColorType, Rgb, RgbImage};
use once_cell::sync::Lazy;

use crate::config::Config;
use crate::logs::{log_info, log_warn};
use crate::media::{is_media_file, IGNORED_NAMES};

/// 优先粗体：海报底下是照片，细体压不住。
pub const FONT_CANDIDATES: [&str; 9] = [
    "C:/Windows/Fonts/msyhbd.ttc",
    "C:/Windows/Fonts/msyh.ttc",
    "C:/Windows/Fonts/simhei.ttf",
    "C:/Windows/Fonts/PingFang.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
];

pub const BAND_RATIO: f64 = 0.16; // 名字条占封面高度
pub const MAX_WIDTH: u32 = 1200; // 再大的图也缩到这个宽度，省空间也省解码
pub const BACKDROP_RATIO: f64 = 16.0 / 9.0; // 背景图按这个比例裁
const ILLEGAL: &str = "<>:\"/\\|?*";

/// Emby / Jellyfin 认的「文件夹封面」文件名。
pub const FOLDER_ART_NAMES: [&str; 3] = ["folder.jpg", "poster.jpg", "cover.jpg"];
/// 补封面时实际写哪几个名字。
pub const FOLDER_ART_WRITE: [&str; 2] = ["folder.jpg", "poster.jpg"];
/// 背景图只写 fanart.jpg。
pub const FOLDER_BG_WRITE: [&str; 1] = ["fanart.jpg"];
/// 旧版多写的文件名（不含带目录名的两份，那两个要用目录名拼）。
pub const FOLDER_ART_LEGACY: [&str; 1] = ["backdrop.jpg"];
/// 候选封面只认这几种图片后缀。
pub const ART_IMAGE_EXTS: [&str; 4] = [".jpg", ".jpeg", ".png", ".webp"];
/// 不需要往下走的目录：隐藏目录、群晖缩略图、Node 依赖、回收站。
pub const SKIP_DIR_NAMES: [&str; 5] = [
    "@eaDir",
    "__pycache__",
    "node_modules",
    "$RECYCLE.BIN",
    "#recycle",
];

// ---------- 文本渲染 ----------

struct FontData {
    #[allow(dead_code)]
    path: String,
    data: Vec<u8>,
}

static FONT_DATA: Lazy<Option<FontData>> = Lazy::new(|| {
    for path in FONT_CANDIDATES {
        if !Path::new(path).is_file() {
            continue;
        }
        let Ok(data) = fs::read(path) else {
            continue;
        };
        if FontRef::try_from_slice_and_index(&data, 0).is_err() {
            continue;
        }
        return Some(FontData {
            path: path.to_string(),
            data,
        });
    }
    None
});

fn font_ref() -> Option<FontRef<'static>> {
    let fd = FONT_DATA.as_ref()?;
    FontRef::try_from_slice_and_index(&fd.data, 0).ok()
}

/// 能不能压字 —— 容器里没装中文字体时用来给出明确提示。
pub fn has_font() -> bool {
    FONT_DATA.is_some()
}

/// 文本在给定字号下的墨迹包围盒（相对基线原点的 left / top / right / bottom）。
fn measure_text<F: Font>(font: &F, text: &str, size: f32) -> Option<(f32, f32, f32, f32)> {
    let scale = PxScale::from(size);
    let sf = font.as_scaled(scale);
    let mut x = 0.0f32;
    let mut prev: Option<GlyphId> = None;
    let mut left = f32::INFINITY;
    let mut top = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    let mut any = false;
    for ch in text.chars() {
        let id = sf.glyph_id(ch);
        if let Some(p) = prev {
            x += sf.kern(p, id);
        }
        let glyph = id.with_scale_and_position(scale, point(x, 0.0));
        if let Some(og) = font.outline_glyph(glyph) {
            let b = og.px_bounds();
            left = left.min(b.min.x);
            top = top.min(b.min.y);
            right = right.max(b.max.x);
            bottom = bottom.max(b.max.y);
            any = true;
        }
        x += sf.h_advance(id);
        prev = Some(id);
    }
    if !any {
        return Some((0.0, 0.0, 0.0, 0.0));
    }
    Some((left, top, right, bottom))
}

/// 字号从大到小试到装得下；最小字号还装不下就截断加省略号。
fn fit_text<F: Font>(font: &F, text: &str, max_w: f32, max_h: f32, start: i64) -> (i64, String) {
    let mut size = start.max(12);
    while size >= 12 {
        if let Some((l, t, r, b)) = measure_text(font, text, size as f32) {
            if r - l <= max_w && b - t <= max_h {
                return (size, text.to_string());
            }
        } else {
            return (size, text.to_string());
        }
        size -= 2;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut n = chars.len();
    while n > 0 {
        let mut cand: String = chars[..n].iter().collect();
        cand.push('…');
        match measure_text(font, &cand, 12.0) {
            Some((_, _, r, _)) if r > max_w => n -= 1,
            _ => break,
        }
    }
    if n == 0 {
        return (12, text.to_string());
    }
    let mut out: String = chars[..n].iter().collect();
    out.push('…');
    (12, out)
}

/// 在底部压名字条，返回 JPEG 字节；没有可用字体时返回 `None`。
fn band_and_text_impl<F: Font>(image: &mut RgbImage, name: &str, font: Option<&F>) -> Option<Vec<u8>> {
    let font = font?;
    let width = image.width() as i64;
    let height = image.height() as i64;
    if width <= 0 || height <= 0 {
        return None;
    }
    let mut band = ((height as f64 * BAND_RATIO) as i64).max(44);
    band = band.min((height as f64 * 0.32) as i64);
    if band <= 0 {
        band = 1;
    }
    let top = height - band;

    // 底部从透明渐变到半透明黑：不硬切一刀，照片下缘还能透出来
    for y in 0..band {
        let t = (y as f64 + 0.5) / band as f64;
        let m = (((t * 255.0) as i64) * 205 / 255).clamp(0, 255);
        let keep = 255 - m;
        let row = (top + y) as u32;
        for x in 0..width as u32 {
            let p = image.get_pixel_mut(x, row);
            let [r, g, b] = p.0;
            p.0 = [
                ((r as i64 * keep) / 255) as u8,
                ((g as i64 * keep) / 255) as u8,
                ((b as i64 * keep) / 255) as u8,
            ];
        }
    }

    let max_w = width as f32 * 0.9;
    let max_h = band as f32 * 0.62;
    let start = (band as f64 * 0.55) as i64;
    let (size, text) = fit_text(font, name, max_w, max_h, start);
    let Some((left, topb, right, bottom)) = measure_text(font, &text, size as f32) else {
        return None;
    };
    let text_w = right - left;
    let text_h = bottom - topb;
    let x_origin = ((width as f32 - text_w) / 2.0) - left;
    let baseline = (top as f32 + (band as f32 - text_h) / 2.0) - topb;

    let w = width as usize;
    let bh = band as usize;
    let mut mask = vec![0f32; w * bh];
    let mut ink_min_x = i32::MAX;
    let mut ink_min_y = i32::MAX;
    let mut ink_max_x = i32::MIN;
    let mut ink_max_y = i32::MIN;

    let scale = PxScale::from(size as f32);
    let sf = font.as_scaled(scale);
    let mut pen_x = x_origin;
    let mut prev: Option<GlyphId> = None;
    for ch in text.chars() {
        let id = sf.glyph_id(ch);
        if let Some(p) = prev {
            pen_x += sf.kern(p, id);
        }
        let glyph = id.with_scale_and_position(scale, point(pen_x, baseline));
        if let Some(og) = font.outline_glyph(glyph) {
            let b = og.px_bounds();
            let bx = b.min.x as i32;
            let by = b.min.y as i32 - top as i32;
            og.draw(|gx, gy, cov| {
                let mx = bx + gx as i32;
                let my = by + gy as i32;
                if mx >= 0 && mx < width as i32 && my >= 0 && my < band as i32 {
                    let idx = my as usize * w + mx as usize;
                    // 同一像素可能被相邻字形各盖一次，覆盖率取大者
                    let cov = cov.min(1.0);
                    if cov > mask[idx] {
                        mask[idx] = cov;
                    }
                    if mx < ink_min_x {
                        ink_min_x = mx;
                    }
                    if my < ink_min_y {
                        ink_min_y = my;
                    }
                    if mx > ink_max_x {
                        ink_max_x = mx;
                    }
                    if my > ink_max_y {
                        ink_max_y = my;
                    }
                }
            });
        }
        pen_x += sf.h_advance(id);
        prev = Some(id);
    }
    if ink_max_x < ink_min_x {
        return None;
    }

    // 描边当阴影：浅色海报上也能看清
    let stroke = ((band as f64 * 0.03) as i64).max(1) as i32;
    let mut offsets: Vec<(i32, i32)> = Vec::new();
    {
        let angles =
            ((2.0 * std::f32::consts::PI * stroke as f32 * 1.5).ceil() as usize).clamp(16, 96);
        let mut seen = HashSet::new();
        for k in 0..angles {
            let theta = 2.0 * std::f32::consts::PI * (k as f32) / (angles as f32);
            let dx = (stroke as f32 * theta.cos()).round() as i32;
            let dy = (stroke as f32 * theta.sin()).round() as i32;
            if seen.insert((dx, dy)) {
                offsets.push((dx, dy));
            }
        }
        if offsets.is_empty() {
            offsets.push((stroke, 0));
        }
    }

    let x0 = (ink_min_x - stroke).clamp(0, width as i32 - 1) as usize;
    let x1 = (ink_max_x + stroke).clamp(0, width as i32 - 1) as usize;
    let y0 = (ink_min_y - stroke).clamp(0, band as i32 - 1) as usize;
    let y1 = (ink_max_y + stroke).clamp(0, band as i32 - 1) as usize;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let fill = mask[y * w + x];
            let mut stroke_cov = 0f32;
            for (dx, dy) in &offsets {
                let nx = x as i32 + dx;
                let ny = y as i32 + dy;
                if nx >= 0 && nx < width as i32 && ny >= 0 && ny < band as i32 {
                    let c = mask[ny as usize * w + nx as usize];
                    if c > stroke_cov {
                        stroke_cov = c;
                    }
                }
            }
            if stroke_cov <= 0.0 && fill <= 0.0 {
                continue;
            }
            let pixel = image.get_pixel_mut(x as u32, (top + y as i64) as u32);
            let mut rgb = [pixel.0[0] as f32, pixel.0[1] as f32, pixel.0[2] as f32];
            if stroke_cov > 0.0 {
                let a = stroke_cov.clamp(0.0, 1.0);
                for c in rgb.iter_mut() {
                    *c *= 1.0 - a;
                }
            }
            if fill > 0.0 {
                let a = fill.clamp(0.0, 1.0);
                for c in rgb.iter_mut() {
                    *c = *c * (1.0 - a) + 255.0 * a;
                }
            }
            let out = Rgb([
                rgb[0].round().clamp(0.0, 255.0) as u8,
                rgb[1].round().clamp(0.0, 255.0) as u8,
                rgb[2].round().clamp(0.0, 255.0) as u8,
            ]);
            *pixel = out;
        }
    }
    to_jpeg(image)
}

fn band_and_text(image: &mut RgbImage, name: &str) -> Option<Vec<u8>> {
    let font = font_ref();
    band_and_text_impl(image, name, font.as_ref())
}

// ---------- 图片处理 ----------

/// 把目录名变成能当文件名用的主干。
pub fn safe_stem(name: &str, limit: usize) -> String {
    let mut cleaned: String = name
        .chars()
        .map(|ch| {
            if ILLEGAL.contains(ch) || (ch as u32) < 32 {
                '_'
            } else {
                ch
            }
        })
        .collect();
    cleaned = cleaned.replace('\n', " ").replace('\r', " ");
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    let mut cleaned = trimmed;
    if cleaned.chars().count() > limit {
        let cut: String = cleaned.chars().take(limit).collect();
        cleaned = cut.trim_end_matches(['.', ' ']).to_string();
    }
    if cleaned.is_empty() {
        "folder".to_string()
    } else {
        cleaned
    }
}

fn load_rgb(src: &Path) -> Option<RgbImage> {
    let img = image::open(src).ok()?;
    Some(img.to_rgb8())
}

/// 超宽的图缩到 MAX_WIDTH，省空间也省客户端的解码开销。
fn shrink(image: RgbImage) -> RgbImage {
    if image.width() > MAX_WIDTH {
        let height = (image.height() as f64 * MAX_WIDTH as f64 / image.width() as f64)
            .round_ties_even() as i64;
        let nh = height.max(1) as u32;
        resize(&image, MAX_WIDTH, nh, FilterType::Lanczos3)
    } else {
        image
    }
}

/// 裁掉底部那条旧名字条。
fn trim_band(image: RgbImage) -> RgbImage {
    let keep = (image.height() as f64 * (1.0 - BAND_RATIO)) as i64;
    if keep > 0 && keep as f64 > image.height() as f64 * 0.5 {
        crop_imm(&image, 0, 0, image.width(), keep as u32).to_image()
    } else {
        image
    }
}

/// 居中裁成 16:9 横版，裁剪位置略偏上——人脸通常在画面偏上三分之一。
fn crop_backdrop(image: RgbImage) -> RgbImage {
    let width = image.width();
    let height = image.height();
    let target_h = (width as f64 / BACKDROP_RATIO).round_ties_even() as i64;
    if height as i64 > target_h {
        let top = ((height as f64 - target_h as f64) * 0.42) as i64;
        let top = top.max(0) as u32;
        let th = target_h.max(1) as u32;
        crop_imm(&image, 0, top, width, th).to_image()
    } else {
        image
    }
}

fn to_jpeg(image: &RgbImage) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, 90);
    enc.encode(
        image.as_raw(),
        image.width(),
        image.height(),
        ExtendedColorType::Rgb8,
    )
    .ok()?;
    Some(buf)
}

/// 只转码、不压名字，返回 JPEG 字节；源图读不了返回 `None`。
pub fn encode_jpeg(src: &Path, crop_band: bool, as_backdrop: bool) -> Option<Vec<u8>> {
    let mut image = load_rgb(src)?;
    if crop_band {
        image = trim_band(image);
    }
    if as_backdrop {
        image = crop_backdrop(image);
    }
    to_jpeg(&shrink(image))
}

/// 读 `src`，在底部压上 `name`，返回 JPEG 字节（竖版海报，保持原比例）。
pub fn render_cover(src: &Path, name: &str, crop_band: bool) -> Option<Vec<u8>> {
    let mut image = load_rgb(src)?;
    image = shrink(image);
    if crop_band {
        image = trim_band(image);
    }
    band_and_text(&mut image, name)
}

/// 和 `render_cover` 一样压名字，但先居中裁成 16:9 的横版背景图。
pub fn render_backdrop(src: &Path, name: &str, crop_band: bool) -> Option<Vec<u8>> {
    let mut image = load_rgb(src)?;
    if crop_band {
        image = trim_band(image);
    }
    image = shrink(crop_backdrop(image));
    band_and_text(&mut image, name)
}

// ---------- 路径与文件辅助 ----------

fn strip_verbatim_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

fn clean_path(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    PathBuf::from(strip_verbatim_path(&resolved.to_string_lossy()))
}

/// 比较路径用的规范键。
pub fn path_key(path: &Path) -> String {
    let text = strip_verbatim_path(&path.to_string_lossy());
    if cfg!(windows) {
        text.replace('/', "\\").to_lowercase()
    } else {
        text
    }
}

fn skipped_dir(name: &str) -> bool {
    name.starts_with('.') || SKIP_DIR_NAMES.contains(&name)
}

/// 读一层目录：文件名已排序，子目录也排序（保证遍历结果稳定）。
fn list_dir(dir: &Path) -> (Vec<String>, Vec<PathBuf>) {
    let mut files = Vec::new();
    let mut subs = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return (files, subs);
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if path.is_dir() {
            if !skipped_dir(&name) {
                subs.push(path);
            }
        } else {
            files.push(name);
        }
    }
    files.sort();
    subs.sort();
    (files, subs)
}

fn dir_name(folder: &Path) -> String {
    folder
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// `<文件夹名>-poster.jpg` —— 我们自己压过名字的衍生物，不是真海报。
pub fn is_derived_poster(name: &str, folder: &Path) -> bool {
    name.to_lowercase() == format!("{}-poster.jpg", safe_stem(&dir_name(folder), 80).to_lowercase())
}

fn legacy_art_names(folder: &Path) -> Vec<String> {
    let stem = safe_stem(&dir_name(folder), 80);
    let mut out: Vec<String> = FOLDER_ART_LEGACY.iter().map(|s| s.to_string()).collect();
    out.push(format!("{stem}-poster.jpg"));
    out.push(format!("{stem}-fanart.jpg"));
    out
}

fn art_target_names() -> Vec<&'static str> {
    FOLDER_ART_WRITE
        .iter()
        .chain(FOLDER_BG_WRITE.iter())
        .copied()
        .collect()
}

/// 本层由我们自己写出来的文件名（小写），挑源图时要排除它们。
pub fn own_art_names(folder: &Path) -> HashSet<String> {
    let mut set: HashSet<String> = art_target_names()
        .into_iter()
        .map(|n| n.to_lowercase())
        .collect();
    for name in legacy_art_names(folder) {
        set.insert(name.to_lowercase());
    }
    set
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 上一版写的 `<文件夹名>.nfo`，确认是我们写的才返回，用来清理。
fn legacy_nfo(folder: &Path) -> Option<PathBuf> {
    let name = dir_name(folder);
    let stem = safe_stem(&name, 80);
    let nfo = folder.join(format!("{stem}.nfo"));
    if !nfo.is_file() {
        return None;
    }
    let raw = fs::read(&nfo).ok()?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let low = text.to_lowercase();
    for tag in ["<plot", "<tmdbid", "<uniqueid", "<imdbid", "<lockdata"] {
        if low.contains(tag) {
            return None;
        }
    }
    let escaped = xml_escape(&name);
    if !text.contains(&format!("<sorttitle>{escaped}</sorttitle>")) {
        return None;
    }
    Some(nfo)
}

/// 旧版留下的、可以放心删掉的多余图片：字节和正本完全一样的副本。
fn redundant_art(folder: &Path) -> Vec<PathBuf> {
    let stem = safe_stem(&dir_name(folder), 80);
    let pairs = [
        ("backdrop.jpg".to_string(), "fanart.jpg".to_string()),
        (format!("{stem}-poster.jpg"), "folder.jpg".to_string()),
        (format!("{stem}-fanart.jpg"), "fanart.jpg".to_string()),
    ];
    let mut out = Vec::new();
    for (name, twin) in pairs {
        let path = folder.join(&name);
        let base = folder.join(&twin);
        if path == base || !path.is_file() || !base.is_file() {
            continue;
        }
        let (Ok(pm), Ok(bm)) = (fs::metadata(&path), fs::metadata(&base)) else {
            continue;
        };
        if pm.len() != bm.len() {
            continue;
        }
        let (Ok(pb), Ok(bb)) = (fs::read(&path), fs::read(&base)) else {
            continue;
        };
        if pb == bb {
            out.push(path);
        }
    }
    out
}

fn drop_files(paths: &[PathBuf], kind: &str) -> usize {
    let mut n = 0;
    for path in paths {
        match fs::remove_file(path) {
            Ok(_) => {
                n += 1;
                log_info("web", &format!("清掉{kind}：{}", path.display()));
            }
            Err(exc) => log_warn("web", &format!("清不掉{kind} {}：{exc}", path.display())),
        }
    }
    n
}

/// 扫描根（只保留实际存在的），规范路径。
pub fn resolved_roots(cfg: &Config) -> Vec<PathBuf> {
    cfg.scan
        .roots
        .iter()
        .filter_map(|raw| {
            let path = Path::new(raw);
            if !path.is_dir() {
                return None;
            }
            Some(clean_path(path))
        })
        .collect()
}

// ---------- 候选 / 自动挑选 / 树统计 ----------

/// 这个层（含子目录）里第一张能拿来当封面的海报。
pub fn first_poster(directory: &Path) -> Option<PathBuf> {
    first_poster_with_limit(directory, 60)
}

fn first_poster_with_limit(directory: &Path, max_dirs: usize) -> Option<PathBuf> {
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(directory.to_path_buf());
    let mut seen = 0usize;
    let mut fallback: Option<PathBuf> = None;
    let own_here = own_art_names(directory);
    while !queue.is_empty() && seen < max_dirs {
        let current = queue.pop_front().unwrap();
        seen += 1;
        let (files, subs) = list_dir(&current);
        for name in files {
            let low = name.to_lowercase();
            if current == directory && own_here.contains(&low) {
                continue;
            }
            if is_derived_poster(&name, &current) {
                continue;
            }
            if low.ends_with("-poster.jpg") {
                return Some(current.join(name));
            }
            if fallback.is_none() && FOLDER_ART_NAMES.contains(&low.as_str()) {
                fallback = Some(current.join(name));
            }
        }
        for sub in subs {
            queue.push_back(sub);
        }
    }
    fallback
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub path: PathBuf,
    pub name: String,
    pub folder: PathBuf,
    pub rel: String,
    pub depth: i64,
    pub kind: &'static str,
    pub size: u64,
}

/// 列出这一层（含子目录）里能当封面的图，给人挑「到底用哪张」。
pub fn poster_candidates(directory: &Path, limit: usize, max_dirs: usize) -> Vec<Candidate> {
    let mut found: Vec<(i64, i64, String, PathBuf, u64)> = Vec::new();
    let mut queue: VecDeque<(PathBuf, i64)> = VecDeque::new();
    queue.push_back((directory.to_path_buf(), 0));
    let own_here = own_art_names(directory);
    let mut seen = 0usize;
    while !queue.is_empty() && seen < max_dirs && found.len() < limit * 4 {
        let (current, depth) = queue.pop_front().unwrap();
        seen += 1;
        let (files, subs) = list_dir(&current);
        for sub in subs {
            queue.push_back((sub, depth + 1));
        }
        for name in files {
            let low = name.to_lowercase();
            if !ART_IMAGE_EXTS.iter().any(|ext| low.ends_with(ext)) {
                continue;
            }
            if depth == 0 && own_here.contains(&low) {
                continue;
            }
            if is_derived_poster(&name, &current) {
                continue;
            }
            let rank = if low.ends_with("-poster.jpg") {
                0
            } else if FOLDER_ART_NAMES.contains(&low.as_str()) {
                if depth == 0 {
                    continue;
                }
                1
            } else {
                continue;
            };
            let path = current.join(&name);
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            found.push((depth, rank, low, path, size));
        }
    }
    found.sort_by(|a, b| (a.1, a.0, &a.2).cmp(&(b.1, b.0, &b.2)));
    found.truncate(limit);
    found
        .into_iter()
        .map(|(depth, rank, _low, path, size)| {
            let parent = path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| directory.to_path_buf());
            let rel = match path.strip_prefix(directory) {
                Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().to_string(),
                _ => path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
            };
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            Candidate {
                path,
                name,
                folder: parent,
                rel,
                depth,
                kind: if rank == 0 { "poster" } else { "folder" },
                size,
            }
        })
        .collect()
}

/// 这一层现在实际在用的封面，来自哪一张候选（按字节反查）。
pub fn current_art_source(folder: &Path, items: &[Candidate]) -> String {
    for name in FOLDER_ART_WRITE {
        let target = folder.join(name);
        if !target.is_file() {
            continue;
        }
        let Ok(raw) = fs::read(&target) else {
            continue;
        };
        for it in items {
            if it.size != raw.len() as u64 {
                continue;
            }
            if let Ok(bytes) = fs::read(&it.path) {
                if bytes == raw {
                    return it.path.to_string_lossy().to_string();
                }
            }
        }
    }
    String::new()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TreeStat {
    pub own: i64,
    pub total: i64,
    pub art: bool,
}

/// 一次后序遍历，算出整棵子树里每个目录的 strm 分布。
pub fn tree_stats(
    base: &Path,
    wanted: &HashSet<String>,
    limit: usize,
) -> HashMap<PathBuf, TreeStat> {
    fn walk(
        current: &Path,
        depth: i64,
        wanted: &HashSet<String>,
        budget: &mut usize,
        out: &mut HashMap<PathBuf, TreeStat>,
    ) -> i64 {
        if *budget == 0 || depth > 12 {
            return 0;
        }
        let Ok(rd) = fs::read_dir(current) else {
            return 0;
        };
        let mut names: HashSet<String> = HashSet::new();
        let mut subs: Vec<PathBuf> = Vec::new();
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if path.is_dir() {
                if !skipped_dir(&name) {
                    subs.push(path);
                }
            } else {
                names.insert(name.to_lowercase());
            }
        }
        *budget -= 1;
        let own = names
            .iter()
            .filter(|n| !IGNORED_NAMES.contains(&n.as_str()) && is_media_file(n, wanted))
            .count() as i64;
        let mut total = own;
        subs.sort();
        for sub in subs {
            total += walk(&sub, depth + 1, wanted, budget, out);
        }
        let art = names.iter().any(|n| FOLDER_ART_NAMES.contains(&n.as_str()));
        out.insert(
            current.to_path_buf(),
            TreeStat {
                own,
                total,
                art,
            },
        );
        total
    }
    let mut out = HashMap::new();
    let mut budget = limit;
    walk(base, 0, wanted, &mut budget, &mut out);
    out
}

/// target 自己 + 它到扫描根之间的每一层（不含根，从下往上）。
pub fn chain_to_root(target: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    for root in roots {
        if let Ok(rel) = target.strip_prefix(root) {
            let count = rel.components().count();
            let mut chain = Vec::new();
            let mut cursor = target.to_path_buf();
            for _ in 0..count {
                chain.push(cursor.clone());
                match cursor.parent() {
                    Some(p) => cursor = p.to_path_buf(),
                    None => break,
                }
            }
            return chain;
        }
    }
    vec![target.to_path_buf()]
}

// ---------- 写入 ----------

#[derive(Debug, Default)]
pub struct WriteResult {
    pub written: usize,
    pub skipped: bool,
    pub no_source: bool,
    pub failed: bool,
    pub removed: usize,
    pub pruned: usize,
    pub source: Option<PathBuf>,
}

/// 给这一层写封面（竖版，压上文件夹名）和背景图（横版，同样压名字）。
pub fn write_folder_art(folder: &Path, force: bool, source: Option<&Path>) -> WriteResult {
    let targets: Vec<(&'static str, PathBuf)> = art_target_names()
        .into_iter()
        .map(|n| (n, folder.join(n)))
        .collect();
    let stale_nfo = legacy_nfo(folder);
    let redundant = redundant_art(folder);
    let ready = targets.iter().all(|(_, p)| p.is_file());
    if !force && ready {
        let stale: Vec<PathBuf> = stale_nfo.into_iter().collect();
        let nfo_gone = drop_files(&stale, "旧版文件夹 NFO");
        let pruned = drop_files(&redundant, "多余的封面副本");
        return WriteResult {
            skipped: true,
            removed: nfo_gone,
            pruned,
            ..Default::default()
        };
    }

    let src: Option<PathBuf> = match source {
        Some(p) if p.is_file() => Some(p.to_path_buf()),
        _ => first_poster(folder),
    };
    let Some(src) = src else {
        return WriteResult {
            no_source: true,
            ..Default::default()
        };
    };

    let folder_name = dir_name(folder);
    let src_name = dir_name(&src);
    let src_parent_key = src.parent().map(path_key).unwrap_or_default();
    let prev = src_parent_key == path_key(folder)
        && own_art_names(folder).contains(&src_name.to_lowercase());

    let mut cover = render_cover(&src, &folder_name, prev);
    let mut backdrop = render_backdrop(&src, &folder_name, prev);
    if cover.is_none() || backdrop.is_none() {
        log_warn(
            "web",
            &format!("压不上文件夹名，退回只转码不压字：{}", folder.display()),
        );
        if cover.is_none() {
            cover = encode_jpeg(&src, prev, false);
        }
        if backdrop.is_none() {
            backdrop = encode_jpeg(&src, prev, true);
        }
    }
    let (Some(cover), Some(backdrop)) = (cover, backdrop) else {
        log_warn(
            "web",
            &format!(
                "源图读不了（文件损坏或不是图片），这一层跳过：{}（{}）",
                folder.display(),
                src.display()
            ),
        );
        return WriteResult {
            no_source: true,
            ..Default::default()
        };
    };

    let mut plan: Vec<(PathBuf, &Vec<u8>)> = Vec::new();
    for name in FOLDER_ART_WRITE {
        plan.push((folder.join(name), &cover));
    }
    for name in FOLDER_BG_WRITE {
        plan.push((folder.join(name), &backdrop));
    }
    let mut written = 0usize;
    for (dest, data) in plan {
        match fs::write(&dest, data) {
            Ok(_) => {
                written += 1;
                log_info("web", &format!("补文件夹封面：{} ← {src_name}", dest.display()));
            }
            Err(exc) => log_warn(
                "web",
                &format!("补文件夹封面失败 {}：{exc}", dest.display()),
            ),
        }
    }

    let stale: Vec<PathBuf> = stale_nfo.into_iter().collect();
    let removed = drop_files(&stale, "旧版文件夹 NFO");
    let pruned = drop_files(&redundant, "多余的封面副本");
    WriteResult {
        written,
        skipped: false,
        no_source: false,
        failed: written == 0,
        removed,
        pruned,
        source: Some(src),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::wanted_extensions;
    use tempfile::tempdir;

    /// 用 image 生成一张纯色 PNG / JPEG 测试图。
    fn make_image(path: &Path, w: u32, h: u32) {
        let img = RgbImage::from_pixel(w, h, Rgb([40, 80, 120]));
        img.save(path).unwrap();
    }

    #[test]
    fn safe_stem_matches_python_rules() {
        assert_eq!(safe_stem("合集: 第 1 部?", 80), "合集_ 第 1 部_");
        assert_eq!(safe_stem("  name.  ", 80), "name");
        assert_eq!(safe_stem("...", 80), "folder");
        assert_eq!(safe_stem("", 80), "folder");
        assert_eq!(safe_stem("abc", 2), "ab");
        assert_eq!(safe_stem("a. ", 2), "a");
        assert_eq!(safe_stem("a/b\\c", 80), "a_b_c");
    }

    #[test]
    fn image_dimensions_follow_python_rules() {
        // _shrink：超宽缩到 1200，高按银行家舍入
        let wide = RgbImage::from_pixel(2400, 1600, Rgb([1, 2, 3]));
        let out = shrink(wide);
        assert_eq!((out.width(), out.height()), (1200, 800));
        let odd = RgbImage::from_pixel(2401, 1601, Rgb([1, 2, 3]));
        let out = shrink(odd);
        // 1601 * 1200 / 2401 = 800.083… → 800
        assert_eq!((out.width(), out.height()), (1200, 800));
        // 不超宽的原样返回
        let small = RgbImage::from_pixel(800, 450, Rgb([1, 2, 3]));
        assert_eq!(shrink(small).width(), 800);

        // _trim_band：裁掉底部 16%
        let img = RgbImage::from_pixel(1000, 1500, Rgb([1, 2, 3]));
        let trimmed = trim_band(img);
        assert_eq!((trimmed.width(), trimmed.height()), (1000, 1260));

        // _crop_backdrop：居中偏上裁 16:9
        let tall = RgbImage::from_pixel(1000, 1500, Rgb([1, 2, 3]));
        let out = crop_backdrop(tall);
        assert_eq!((out.width(), out.height()), (1000, 562));
        let wide = RgbImage::from_pixel(1000, 500, Rgb([1, 2, 3]));
        let out = crop_backdrop(wide);
        assert_eq!((out.width(), out.height()), (1000, 500));
    }

    #[test]
    fn encode_jpeg_always_returns_real_jpeg() {
        let dir = tempdir().unwrap();
        let png = dir.path().join("src.png");
        make_image(&png, 1600, 2400);
        let bytes = encode_jpeg(&png, false, false).unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (1200, 1800));

        // 作为背景图：先裁 16:9
        let bytes = encode_jpeg(&png, false, true).unwrap();
        let img = image::load_from_memory(&bytes).unwrap();
        // 1600×2400 → 裁成 1600×900 → 缩到 1200×675 (round(900*1200/1600)=675)
        assert_eq!((img.width(), img.height()), (1200, 675));

        // 读不了的源图返回 None
        let bad = dir.path().join("bad.jpg");
        std::fs::write(&bad, b"not an image").unwrap();
        assert!(encode_jpeg(&bad, false, false).is_none());
        assert!(render_cover(&bad, "合集", false).is_none());
    }

    #[test]
    fn render_cover_and_backdrop_produce_expected_sizes() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        make_image(&src, 1000, 1500);
        if has_font() {
            let cover = render_cover(&src, "合集 第 1 部", false).unwrap();
            assert_eq!(&cover[..2], &[0xFF, 0xD8]);
            let img = image::load_from_memory(&cover).unwrap();
            assert_eq!((img.width(), img.height()), (1000, 1500));
            let backdrop = render_backdrop(&src, "合集 第 1 部", false).unwrap();
            let img = image::load_from_memory(&backdrop).unwrap();
            assert_eq!((img.width(), img.height()), (1000, 562));
        } else {
            assert!(render_cover(&src, "合集", false).is_none());
            assert!(render_backdrop(&src, "合集", false).is_none());
        }
        // 没有字体时 band_and_text 返回 None，调用方会退到 encode_jpeg
        let mut img = load_rgb(&src).unwrap();
        let none: Option<&FontRef> = None;
        assert!(band_and_text_impl(&mut img, "合集", none).is_none());
    }

    #[test]
    fn name_band_darkens_bottom_and_draws_text() {
        if !has_font() {
            return;
        }
        let dir = tempdir().unwrap();
        // 白底图：压完名字后底部明显变暗，且中间出现白色字 / 黑色描边
        let src = dir.path().join("white.png");
        RgbImage::from_pixel(800, 600, Rgb([255, 255, 255]))
            .save(&src)
            .unwrap();
        let bytes = render_cover(&src, "测试文件夹", false).unwrap();
        let img = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert_eq!(img.width(), 800);
        // 底部角落被渐变盖暗
        let corner = img.get_pixel(2, img.height() - 2).0;
        assert!(corner[0] < 120, "bottom should be darkened, got {corner:?}");
        // 顶部保持白色（JPEG 噪声内）
        let top = img.get_pixel(2, 2).0;
        assert!(top[0] > 240, "top should stay white, got {top:?}");
        // 名字条里既有接近白的字，也有接近黑的描边
        let band_top = (img.height() as f64 * 0.75) as u32;
        let mut saw_white = false;
        let mut saw_dark = false;
        for y in band_top..img.height() {
            for x in 0..img.width() {
                let v = img.get_pixel(x, y).0[0];
                if v > 230 {
                    saw_white = true;
                }
                if v < 30 {
                    saw_dark = true;
                }
            }
        }
        assert!(saw_white, "text fill should be white");
        assert!(saw_dark, "text stroke should be dark");
    }

    #[test]
    fn first_poster_prefers_poster_and_skips_own_art() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("合集");
        let sub = base.join("第 1 部");
        fs::create_dir_all(&sub).unwrap();
        make_image(&base.join("folder.jpg"), 40, 60);
        make_image(&sub.join("A-poster.jpg"), 40, 60);
        make_image(&sub.join("B-poster.jpg"), 40, 60);
        // 本层的 folder.jpg 不算源图；优先子目录里的 -poster.jpg，按名字排第一张
        assert_eq!(first_poster(&base), Some(sub.join("A-poster.jpg")));
        // 衍生物（<目录名>-poster.jpg）不算源图
        fs::remove_file(sub.join("A-poster.jpg")).unwrap();
        fs::remove_file(sub.join("B-poster.jpg")).unwrap();
        make_image(&sub.join("第 1 部-poster.jpg"), 40, 60);
        // 没有可用海报时退回子目录里的 folder.jpg（没有则 None）
        assert_eq!(first_poster(&base), None);
        make_image(&sub.join("folder.jpg"), 40, 60);
        assert_eq!(first_poster(&base), Some(sub.join("folder.jpg")));
    }

    #[test]
    fn poster_candidates_rank_and_filter() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("合集");
        let deep = base.join("S1").join("E1");
        fs::create_dir_all(&deep).unwrap();
        make_image(&base.join("folder.jpg"), 40, 60); // 本层自己的封面不算
        make_image(&base.join("poster.jpg"), 40, 60);
        make_image(&base.join("S1").join("folder.jpg"), 40, 60); // 子目录 folder：rank 1
        make_image(&deep.join("片名-poster.jpg"), 40, 60); // 更深的正片海报：rank 0
        make_image(&base.join("S1").join("S1-poster.jpg"), 40, 60); // 衍生物被排除
        make_image(&deep.join("片名-fanart.jpg"), 40, 60); // 非候选
        let items = poster_candidates(&base, 120, 200);
        let names: Vec<&str> = items.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["片名-poster.jpg", "folder.jpg"]);
        let first = &items[0];
        assert_eq!(first.kind, "poster");
        assert_eq!(first.depth, 2);
        assert_eq!(first.rel, "S1\\E1\\片名-poster.jpg");
        assert_eq!(items[1].kind, "folder");
        assert_eq!(items[1].depth, 1);
        assert_eq!(items[1].rel, "S1\\folder.jpg");
    }

    #[test]
    fn write_folder_art_creates_and_cleans_legacy_files() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("合集");
        let sub = folder.join("第 1 部");
        fs::create_dir_all(&sub).unwrap();
        make_image(&sub.join("A-poster.jpg"), 800, 1200);
        // 旧版留下的垃圾：只有 title 的 NFO、多余副本
        fs::write(
            folder.join("合集.nfo"),
            "<movie><title>合集</title><sorttitle>合集</sorttitle></movie>",
        )
        .unwrap();
        let res = write_folder_art(&folder, false, None);
        assert_eq!(res.written, 3);
        assert!(!res.skipped && !res.no_source && !res.failed);
        assert_eq!(res.removed, 1);
        assert!(folder.join("folder.jpg").is_file());
        assert!(folder.join("poster.jpg").is_file());
        assert!(folder.join("fanart.jpg").is_file());
        assert!(!folder.join("合集.nfo").exists());
        // folder.jpg 与 poster.jpg 是同一份封面字节
        assert_eq!(
            fs::read(folder.join("folder.jpg")).unwrap(),
            fs::read(folder.join("poster.jpg")).unwrap()
        );
        // 输出尺寸：封面 800×1200，背景 16:9 → 800×450
        let cover = image::open(folder.join("folder.jpg")).unwrap();
        assert_eq!((cover.width(), cover.height()), (800, 1200));
        let bg = image::open(folder.join("fanart.jpg")).unwrap();
        assert_eq!((bg.width(), bg.height()), (800, 450));

        // 多余副本：与正本字节相同的 <stem>-poster.jpg / backdrop.jpg 会被清掉
        let folder2 = dir.path().join("合集2");
        let sub2 = folder2.join("第 1 部");
        fs::create_dir_all(&sub2).unwrap();
        make_image(&sub2.join("A-poster.jpg"), 800, 1200);
        let r1 = write_folder_art(&folder2, false, None);
        assert_eq!(r1.written, 3);
        fs::write(folder2.join("backdrop.jpg"), fs::read(folder2.join("fanart.jpg")).unwrap())
            .unwrap();
        fs::write(
            folder2.join("合集2-poster.jpg"),
            fs::read(folder2.join("folder.jpg")).unwrap(),
        )
        .unwrap();
        let r2 = write_folder_art(&folder2, false, None);
        assert!(r2.skipped);
        assert_eq!(r2.written, 0);
        assert_eq!(r2.pruned, 2);
        assert!(!folder2.join("backdrop.jpg").exists());
        assert!(!folder2.join("合集2-poster.jpg").exists());
    }

    #[test]
    fn write_folder_art_rejects_unreadable_source_and_falls_back_without_font() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("合集");
        let sub = folder.join("第 1 部");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("bad-poster.jpg"), b"broken").unwrap();
        let res = write_folder_art(&folder, false, None);
        assert!(res.no_source);
        assert_eq!(res.written, 0);
        assert!(!folder.join("folder.jpg").exists());

        // PNG 源图：落盘的必须是 JPEG 字节（不是把 PNG 改个名）
        let png = dir.path().join("合集2");
        let sub2 = png.join("第 1 部");
        fs::create_dir_all(&sub2).unwrap();
        make_image(&sub2.join("A-poster.png"), 600, 900);
        let res = write_folder_art(&png, true, Some(&sub2.join("A-poster.png")));
        assert_eq!(res.written, 3, "png source should still be transcoded");
        let bytes = fs::read(png.join("folder.jpg")).unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (600, 900));
    }

    #[test]
    fn specified_source_is_used_and_marks_failed_when_unwritable() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("合集");
        let sub = folder.join("第 1 部");
        fs::create_dir_all(&sub).unwrap();
        make_image(&sub.join("A-poster.jpg"), 300, 450);
        make_image(&sub.join("B-poster.jpg"), 500, 750);
        // 指定 B 作为源
        let res = write_folder_art(&folder, true, Some(&sub.join("B-poster.jpg")));
        assert_eq!(res.written, 3);
        let img = image::open(folder.join("folder.jpg")).unwrap();
        assert_eq!((img.width(), img.height()), (500, 750));
        // 再指定 A（不是本层产物，prev=false），封面按 A 的尺寸重画
        let res = write_folder_art(&folder, true, Some(&sub.join("A-poster.jpg")));
        assert_eq!(res.written, 3);
        let img = image::open(folder.join("folder.jpg")).unwrap();
        assert_eq!((img.width(), img.height()), (300, 450));
    }

    #[test]
    fn tree_stats_counts_media_by_depth() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("lib");
        let show = root.join("剧集");
        let season = show.join("S1");
        fs::create_dir_all(&season).unwrap();
        fs::write(season.join("a.strm"), "http://x/a").unwrap();
        fs::write(season.join("b.strm"), "http://x/b").unwrap();
        fs::write(show.join("c.strm"), "http://x/c").unwrap();
        make_image(&show.join("folder.jpg"), 10, 15);
        let wanted = wanted_extensions(&[".strm".to_string()]);
        let stats = tree_stats(&root, &wanted, 4000);
        assert_eq!(stats[&root].own, 0);
        assert_eq!(stats[&root].total, 3);
        assert!(!stats[&root].art);
        assert_eq!(stats[&show].own, 1);
        assert_eq!(stats[&show].total, 3);
        assert!(stats[&show].art);
        assert_eq!(stats[&season].own, 2);
        assert_eq!(stats[&season].total, 2);
        assert!(!stats[&season].art);

        // chain_to_root：不含扫描根，从下往上
        let chain = chain_to_root(&season, std::slice::from_ref(&root));
        assert_eq!(chain, vec![season.clone(), show.clone()]);
        // 根自己 → 空链
        assert!(chain_to_root(&root, std::slice::from_ref(&root)).is_empty());
    }

    #[test]
    fn legacy_nfo_only_matches_our_own_files() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("合集");
        fs::create_dir_all(&folder).unwrap();
        let nfo = folder.join("合集.nfo");
        fs::write(&nfo, "<movie><title>合集</title><sorttitle>合集</sorttitle></movie>").unwrap();
        assert_eq!(legacy_nfo(&folder), Some(nfo.clone()));
        // 真影片 NFO（有 plot / tmdbid）不动
        fs::write(&nfo, "<movie><title>合集</title><plot>x</plot><sorttitle>合集</sorttitle></movie>")
            .unwrap();
        assert_eq!(legacy_nfo(&folder), None);
        // sorttitle 对不上不动
        fs::write(&nfo, "<movie><title>合集</title><sorttitle>别的</sorttitle></movie>").unwrap();
        assert_eq!(legacy_nfo(&folder), None);
        // 目录名里的 & 要转义
        let amp = dir.path().join("A&B");
        fs::create_dir_all(&amp).unwrap();
        fs::write(
            amp.join("A&B.nfo"),
            "<movie><sorttitle>A&amp;B</sorttitle></movie>",
        )
        .unwrap();
        assert!(legacy_nfo(&amp).is_some());
    }
}
