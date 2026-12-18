//! 抓帧与图片加工：采样多帧、挑最清晰的一帧、生成海报和背景图。
//!
//! 对应 Python `scraper/frames.py`。ffmpeg 仍作为外部进程调用，暂停 / 取消
//! 通过轮询中断并杀掉子进程；图片缩放裁切用 `image` crate 实现。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::{blur, crop_imm, resize, FilterType};
use image::{ExtendedColorType, Rgb, RgbImage};

use crate::links::{self, LinkDeferred};
use crate::logs::{log_debug, log_info, log_warn};
use crate::probe::find_binary;
use crate::specs;
use crate::throttle;

pub const MIN_FRAME_BYTES: u64 = 512;
pub const MIN_BRIGHTNESS: f64 = 12.0;
const POLL_SECONDS: f64 = 0.2;
/// 采样点全部失败时依次尝试的位置（秒）。
pub const FALLBACK_SECONDS: [f64; 5] = [0.0, 1.0, 3.0, 5.0, 8.0];

#[derive(Debug, Clone)]
pub struct FrameError(pub String);

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone)]
pub struct CaptureAborted(pub String);

impl std::fmt::Display for CaptureAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug)]
pub enum FrameFailure {
    Error(FrameError),
    Aborted(CaptureAborted),
    Deferred(LinkDeferred),
}

impl std::fmt::Display for FrameFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Error(e) => write!(f, "{}", e.0),
            Self::Aborted(e) => write!(f, "{}", e.0),
            Self::Deferred(e) => write!(f, "{}", e.0),
        }
    }
}

fn aborted(abort: Option<&AtomicBool>) -> bool {
    abort.map(|f| f.load(Ordering::SeqCst)).unwrap_or(false)
}

/// 跑 ffmpeg 并盯着退出状态，支持随时中断。返回（退出码, stderr）。
/// 退出码 -1 表示超时。
fn run_ffmpeg(
    cmd: &mut Command,
    timeout: i64,
    abort: Option<&AtomicBool>,
) -> Result<(i32, Vec<u8>), FrameFailure> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| FrameFailure::Error(FrameError("ffmpeg 未安装或不可执行".to_string())))?;
    let mut stderr_pipe = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(timeout.max(1) as u64);
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(_) => break,
        }
        if aborted(abort) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(FrameFailure::Aborted(CaptureAborted(
                "任务已暂停".to_string(),
            )));
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis((POLL_SECONDS * 1000.0) as u64));
    }
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    let err = reader.join().unwrap_or_default();
    if timed_out {
        return Ok((-1, b"timeout".to_vec()));
    }
    Ok((code, err))
}

/// 按秒抓一帧。失败返回 `Ok(false)`；暂停 / 取消返回 `Err(Aborted)`。
pub fn capture(
    source: &str,
    seconds: f64,
    output: &Path,
    timeout: i64,
    fast_seek: bool,
    width: i64,
    min_bytes: Option<u64>,
    abort: Option<&AtomicBool>,
) -> Result<bool, FrameFailure> {
    let ffmpeg = find_binary("ffmpeg").map_err(|e| FrameFailure::Error(FrameError(e.0)))?;
    let seek = ["-ss".to_string(), format!("{:.3}", seconds.max(0.0))];
    let mut tail: Vec<String> = vec!["-frames:v".into(), "1".into()];
    if width > 0 {
        tail.push("-vf".into());
        tail.push(format!("scale={}:-2", width));
    }
    tail.extend(["-q:v".into(), "2".into(), "-y".into(), output.to_string_lossy().to_string()]);
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if fast_seek {
        args.extend(seek.iter().cloned());
        args.extend(["-i".into(), source.to_string()]);
    } else {
        args.extend(["-i".into(), source.to_string()]);
        args.extend(seek.iter().cloned());
    }
    args.extend(tail);
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(&args);

    let floor = min_bytes.unwrap_or(if width <= 0 { MIN_FRAME_BYTES } else { 128 });
    let mut ticket = match links::lease(source, abort) {
        Ok(t) => t,
        Err(links::LinkQueueError::Aborted(e)) => {
            return Err(FrameFailure::Aborted(CaptureAborted(e.0)))
        }
        Err(links::LinkQueueError::Deferred(e)) => return Err(FrameFailure::Deferred(e)),
    };
    let (code, err) = run_ffmpeg(&mut cmd, timeout, abort)?;
    if code == -1 {
        ticket.note(false, "timeout");
        log_debug("frames", &format!("抓帧超时 {timeout}s @{seconds:.1}s"));
        drop_file(output);
        return Ok(false);
    }
    let err_text = String::from_utf8_lossy(&err).to_string();
    if code != 0 {
        let note: String = err_text.trim().chars().take(300).collect();
        log_debug("frames", &format!("ffmpeg 退出码 {code} @{seconds:.1}s：{note}"));
    }
    if code != 0 || !valid(output, floor) {
        throttle::GUARD.report(&err_text);
        ticket.note(false, &err_text);
        drop_file(output);
        return Ok(false);
    }
    throttle::GUARD.ok();
    ticket.note(true, "");
    Ok(true)
}

/// 抓指定时间点的一帧：先试快速跳转，不行再退化解码定位。
pub fn capture_at(
    source: &str,
    seconds: f64,
    output: &Path,
    timeout: i64,
    width: i64,
    abort: Option<&AtomicBool>,
) -> Result<bool, FrameFailure> {
    let hits_before = throttle::GUARD.status()["hits"].as_u64().unwrap_or(0);
    if capture(source, seconds, output, timeout, true, width, None, abort)? {
        return Ok(true);
    }
    if aborted(abort) || seconds <= 1.0 {
        return Ok(false);
    }
    let hits_after = throttle::GUARD.status()["hits"].as_u64().unwrap_or(0);
    if hits_after != hits_before {
        return Ok(false);
    }
    capture(source, seconds, output, timeout, false, width, None, abort)
}

/// 从给定的时间比例里均匀挑 count 个。
pub fn pick_positions(positions: &[f64], count: i64) -> Vec<f64> {
    let items: Vec<f64> = if positions.is_empty() {
        vec![0.45]
    } else {
        positions.to_vec()
    };
    let count = count.max(1) as usize;
    if count >= items.len() {
        return items;
    }
    if count == 1 {
        return vec![items[items.len() / 2]];
    }
    let mut picked: Vec<f64> = Vec::new();
    for i in 0..count {
        let idx = ((i as f64) * ((items.len() - 1) as f64) / ((count - 1) as f64))
            .round_ties_even() as usize;
        picked.push(items[idx.min(items.len() - 1)]);
    }
    let mut seen: Vec<f64> = Vec::new();
    for p in picked {
        if !seen.iter().any(|v| (*v - p).abs() == 0.0) {
            seen.push(p);
        }
    }
    seen
}

/// 按片长比例采样若干帧，返回（最清晰的一帧, 成功抓到的帧数）。
pub fn capture_best(
    source: &str,
    duration: f64,
    positions: &[f64],
    workdir: &Path,
    timeout: i64,
    abort: Option<&AtomicBool>,
) -> Result<(PathBuf, usize), FrameFailure> {
    let mut frames: Vec<(PathBuf, f64)> = Vec::new();
    for (index, ratio) in positions.iter().enumerate() {
        let target = workdir.join(format!("f{index:02}.jpg"));
        let seconds = if duration > 0.0 { duration * ratio } else { 0.0 };

        if !throttle::GUARD.wait_blocking(abort) {
            return Err(FrameFailure::Aborted(CaptureAborted(
                "任务已暂停".to_string(),
            )));
        }

        let mut ok = capture(source, seconds, &target, timeout, true, 0, None, abort)?;
        if !ok && seconds > 1.0 && !aborted(abort) {
            ok = capture(source, seconds, &target, timeout, false, 0, None, abort)?;
        }
        if !ok {
            if aborted(abort) {
                return Err(FrameFailure::Aborted(CaptureAborted(
                    "任务已暂停".to_string(),
                )));
            }
            log_debug("frames", &format!("位置 {ratio:.2}（{seconds:.1}s）抓帧失败"));
            continue;
        }
        let score = match sharpness(&target) {
            Some(s) => s,
            None => {
                log_debug(
                    "frames",
                    &format!("位置 {ratio:.2}（{seconds:.1}s）帧不可用（黑屏 / 纯色），换下一个"),
                );
                drop_file(&target);
                continue;
            }
        };
        frames.push((target, score));
    }

    if frames.is_empty() {
        frames.extend(fallback_frames(source, duration, workdir, timeout, abort)?);
    }
    if frames.is_empty() {
        let offsets = FALLBACK_SECONDS
            .iter()
            .map(|s| format!("{}s", *s as i64))
            .collect::<Vec<_>>()
            .join(" / ");
        return Err(FrameFailure::Error(FrameError(format!(
            "{} 个时间点全部抓帧失败，兜底位置（{offsets}）也没有可用画面：\
             链接可能已失效、源站拒绝 Range 请求，或视频编码无法解码（看 DEBUG 日志里的 ffmpeg 输出）",
            positions.len()
        ))));
    }

    log_debug(
        "frames",
        &format!("采样 {} 帧，成功 {} 帧", positions.len(), frames.len()),
    );
    // 稳定排序：分数高到低
    frames.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let count = frames.len();
    Ok((frames[0].0.clone(), count))
}

fn fallback_frames(
    source: &str,
    duration: f64,
    workdir: &Path,
    timeout: i64,
    abort: Option<&AtomicBool>,
) -> Result<Vec<(PathBuf, f64)>, FrameFailure> {
    for offset in FALLBACK_SECONDS {
        if duration > 0.0 && offset >= duration {
            break;
        }
        if aborted(abort) {
            return Err(FrameFailure::Aborted(CaptureAborted(
                "任务已暂停".to_string(),
            )));
        }
        if !throttle::GUARD.wait_blocking(abort) {
            return Err(FrameFailure::Aborted(CaptureAborted(
                "任务已暂停".to_string(),
            )));
        }
        let fallback = workdir.join("f_fallback.jpg");
        if !capture(source, offset, &fallback, timeout, true, 0, None, abort)? {
            continue;
        }
        match sharpness(&fallback) {
            Some(score) => {
                log_info(
                    "frames",
                    &format!("采样点全部失败，兜底在 {offset:.1}s 抓到可用画面"),
                );
                return Ok(vec![(fallback, score)]);
            }
            None => {
                log_debug("frames", &format!("兜底 {offset:.1}s 是黑屏 / 纯色，再往后试"));
                drop_file(&fallback);
            }
        }
    }
    Ok(Vec::new())
}

/// 用边缘检测后的方差衡量清晰度，越锐利值越大；黑屏返回 None。
pub fn sharpness(path: &Path) -> Option<f64> {
    let img = image::open(path).ok()?.to_rgb8();
    let (w, h) = (img.width(), img.height());
    if w < 2 || h < 2 {
        return None;
    }
    let mut luma = vec![0.0f64; (w * h) as usize];
    let mut total = 0.0f64;
    for (i, px) in img.pixels().enumerate() {
        let l = 0.299 * px[0] as f64 + 0.587 * px[1] as f64 + 0.114 * px[2] as f64;
        luma[i] = l;
        total += l;
    }
    let brightness = total / (w * h) as f64;
    if brightness < MIN_BRIGHTNESS {
        return None;
    }
    // Pillow FIND_EDGES 3x3：[-1,-1,-1,-1,8,-1,-1,-1,-1]，结果夹到 0~255
    let mut edges = Vec::with_capacity(((w - 2) * (h - 2)) as usize);
    let mut edge_sum = 0.0f64;
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let at = |dx: i64, dy: i64| luma[((y as i64 + dy) as u32 * w + (x as i64 + dx) as u32) as usize];
            let v = 8.0 * at(0, 0)
                - at(-1, 0)
                - at(1, 0)
                - at(0, -1)
                - at(0, 1)
                - at(-1, -1)
                - at(-1, 1)
                - at(1, -1)
                - at(1, 1);
            let v = v.clamp(0.0, 255.0);
            edges.push(v);
            edge_sum += v;
        }
    }
    if edges.is_empty() {
        return None;
    }
    let mean = edge_sum / edges.len() as f64;
    let var = edges.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / edges.len() as f64;
    Some(var * (1.0 + brightness.min(128.0) / 256.0))
}

fn encode_jpeg(img: &RgbImage, output: &Path, quality: i64) -> Result<(), String> {
    let file = File::create(output).map_err(|e| e.to_string())?;
    let mut writer = std::io::BufWriter::new(file);
    let mut enc = JpegEncoder::new_with_quality(&mut writer, quality.clamp(1, 100) as u8);
    enc.encode(
        img.as_raw(),
        img.width(),
        img.height(),
        ExtendedColorType::Rgb8,
    )
    .map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn open_rgb(path: &Path) -> Result<RgbImage, FrameError> {
    image::open(path)
        .map(|img| img.to_rgb8())
        .map_err(|e| FrameError(format!("读取图片失败：{e}")))
}

/// 生成 2:3 竖版海报，返回实际像素尺寸。
pub fn make_poster(
    frame: &Path,
    output: &Path,
    width: i64,
    height: i64,
    mode: &str,
    quality: i64,
) -> Result<(i64, i64), FrameFailure> {
    let (width, height, note) = specs::conform(width, height, "poster");
    if !note.is_empty() {
        let name = output
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        log_warn("frames", &format!("{name}：{note}"));
    }
    let img = open_rgb(frame).map_err(FrameFailure::Error)?;
    let canvas = if mode == "blur" {
        contain_with_blur(&img, width, height)
    } else if mode == "gradient" {
        contain_with_gradient(&img, width, height)
    } else {
        cover(&img, width, height, 0.28)
    };
    encode_jpeg(&canvas, output, quality).map_err(|e| FrameFailure::Error(FrameError(e)))?;
    Ok((width, height))
}

/// 生成 16:9 横版背景图（fanart / backdrop）。
pub fn make_fanart(
    frame: &Path,
    output: &Path,
    width: i64,
    height: i64,
    quality: i64,
) -> Result<(i64, i64), FrameFailure> {
    let (width, height, note) = specs::conform(width, height, "fanart");
    if !note.is_empty() {
        let name = output
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        log_warn("frames", &format!("{name}：{note}"));
    }
    let img = open_rgb(frame).map_err(FrameFailure::Error)?;
    let canvas = cover(&img, width, height, 0.28);
    encode_jpeg(&canvas, output, quality).map_err(|e| FrameFailure::Error(FrameError(e)))?;
    Ok((width, height))
}

/// 生成 16:9 缩略图（`<名称>-thumb.jpg`）。
pub fn make_thumb(
    frame: &Path,
    output: &Path,
    width: i64,
    height: i64,
    quality: i64,
) -> Result<(i64, i64), FrameFailure> {
    let (width, height, note) = specs::conform(width, height, "thumb");
    if !note.is_empty() {
        let name = output
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        log_warn("frames", &format!("{name}：{note}"));
    }
    let img = open_rgb(frame).map_err(FrameFailure::Error)?;
    let canvas = cover(&img, width, height, 0.28);
    encode_jpeg(&canvas, output, quality).map_err(|e| FrameFailure::Error(FrameError(e)))?;
    Ok((width, height))
}

/// 等比缩放后裁切，铺满目标尺寸。
pub fn cover(img: &RgbImage, width: i64, height: i64, top_bias: f64) -> RgbImage {
    let width = width.max(1) as u32;
    let height = height.max(1) as u32;
    let iw = img.width();
    let ih = img.height();
    let scale = (width as f64 / iw as f64).max(height as f64 / ih as f64);
    let nw = ((iw as f64 * scale).round_ties_even() as i64).max(1) as u32;
    let nh = ((ih as f64 * scale).round_ties_even() as i64).max(1) as u32;
    let resized = resize(img, nw, nh, FilterType::Lanczos3);
    let left = (nw as i64 - width as i64) / 2;
    let top = ((nh as i64 - height as i64).max(0) as f64
        * top_bias.clamp(0.0, 1.0))
    .round_ties_even() as i64;
    let left = left.max(0) as u32;
    let top = top.max(0) as u32;
    let right = (left + width).min(resized.width());
    let bottom = (top + height).min(resized.height());
    let cropped = crop_imm(&resized, left, top, right - left, bottom - top).to_image();
    if cropped.width() == width && cropped.height() == height {
        return cropped;
    }
    // 边界取整极端情况：补一块同尺寸画布
    let mut out = RgbImage::new(width, height);
    for (x, y, px) in cropped.enumerate_pixels() {
        if x < width && y < height {
            out.put_pixel(x, y, *px);
        }
    }
    out
}

fn fit_inside(img: &RgbImage, width: u32, height: u32) -> (RgbImage, i64, i64) {
    let scale = (width as f64 / img.width() as f64).min(height as f64 / img.height() as f64);
    let nw = ((img.width() as f64 * scale).round_ties_even() as i64).max(1) as u32;
    let nh = ((img.height() as f64 * scale).round_ties_even() as i64).max(1) as u32;
    let resized = resize(img, nw, nh, FilterType::Lanczos3);
    (
        resized,
        (width as i64 - nw as i64) / 2,
        (height as i64 - nh as i64) / 2,
    )
}

fn paste_center(canvas: &mut RgbImage, fg: &RgbImage, ox: i64, oy: i64) {
    for (x, y, px) in fg.enumerate_pixels() {
        let dx = x as i64 + ox;
        let dy = y as i64 + oy;
        if dx >= 0 && dy >= 0 && (dx as u32) < canvas.width() && (dy as u32) < canvas.height() {
            canvas.put_pixel(dx as u32, dy as u32, *px);
        }
    }
}

/// 背景取原图虚化铺满，前景等比缩放居中放置。
fn contain_with_blur(img: &RgbImage, width: i64, height: i64) -> RgbImage {
    let width_u = width.max(1) as u32;
    let height_u = height.max(1) as u32;
    let radius = (width as f64 / 10.0).round_ties_even().max(10.0) as f32;
    let mut background = cover(img, width, height, 0.28);
    background = blur(&background, radius);
    for px in background.pixels_mut() {
        for c in 0..3 {
            px[c] = (px[c] as f64 * 0.42).round_ties_even().clamp(0.0, 255.0) as u8;
        }
    }
    let mut canvas = vignette(&background, 0.45);
    let (fg, ox, oy) = fit_inside(img, width_u, height_u);
    paste_center(&mut canvas, &fg, ox, oy);
    canvas
}

/// 背景用画面上下边缘的平均色做竖直渐变。
fn contain_with_gradient(img: &RgbImage, width: i64, height: i64) -> RgbImage {
    let width_u = width.max(1) as u32;
    let height_u = height.max(1) as u32;
    let iw = img.width();
    let ih = img.height();
    let strip = (ih / 8).max(1);
    let mut top = [0.0f64; 3];
    let mut bottom = [0.0f64; 3];
    for c in 0..3 {
        let mut ts = 0.0;
        let mut bs = 0.0;
        for y in 0..strip {
            for x in 0..iw {
                ts += img.get_pixel(x, y)[c] as f64;
                bs += img.get_pixel(x, ih - strip + y)[c] as f64;
            }
        }
        let n = (strip * iw) as f64;
        top[c] = ts / n;
        bottom[c] = bs / n;
    }
    let mut canvas = RgbImage::new(width_u, height_u);
    for y in 0..height_u {
        let ratio = y as f64 / (height_u.saturating_sub(1)).max(1) as f64;
        let color = Rgb([
            ((top[0] * (1.0 - ratio) + bottom[0] * ratio).round_ties_even() * 0.5)
                .clamp(0.0, 255.0) as u8,
            ((top[1] * (1.0 - ratio) + bottom[1] * ratio).round_ties_even() * 0.5)
                .clamp(0.0, 255.0) as u8,
            ((top[2] * (1.0 - ratio) + bottom[2] * ratio).round_ties_even() * 0.5)
                .clamp(0.0, 255.0) as u8,
        ]);
        for x in 0..width_u {
            canvas.put_pixel(x, y, color);
        }
    }
    let (fg, ox, oy) = fit_inside(img, width_u, height_u);
    paste_center(&mut canvas, &fg, ox, oy);
    canvas
}

/// 四周压暗，中心不动。
fn vignette(canvas: &RgbImage, strength: f64) -> RgbImage {
    let (w, h) = (canvas.width(), canvas.height());
    let mut out = canvas.clone();
    let cx = (w as f64 - 1.0) / 2.0;
    let cy = (h as f64 - 1.0) / 2.0;
    let rx = (w as f64 / 2.0).max(1.0);
    let ry = (h as f64 / 2.0).max(1.0);
    for y in 0..h {
        for x in 0..w {
            let dx = (x as f64 - cx) / rx;
            let dy = (y as f64 - cy) / ry;
            let dist = (dx * dx + dy * dy).sqrt().min(1.0);
            let a = dist * strength;
            let px = out.get_pixel_mut(x, y);
            for c in 0..3 {
                px[c] = (px[c] as f64 * (1.0 - a)).round_ties_even().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// 判断这张图是不是真的写完了：大小门槛 + JPEG 头尾标记。
pub fn valid(path: &Path, min_bytes: u64) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < min_bytes {
        return false;
    }
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut head = [0u8; 2];
    if f.read_exact(&mut head).is_err() || head != [0xFF, 0xD8] {
        return false;
    }
    if f.seek(SeekFrom::End(-2)).is_err() {
        return false;
    }
    let mut tail = [0u8; 2];
    if f.read_exact(&mut tail).is_err() || tail != [0xFF, 0xD9] {
        return false;
    }
    true
}

/// 删掉临时文件，失败忽略。
pub fn drop_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_positions_spreads_evenly() {
        let pos = [0.15, 0.30, 0.45, 0.60, 0.75];
        assert_eq!(pick_positions(&pos, 2), vec![0.15, 0.75]);
        assert_eq!(pick_positions(&pos, 3), vec![0.15, 0.45, 0.75]);
        assert_eq!(pick_positions(&pos, 1), vec![0.45]);
        assert_eq!(pick_positions(&pos, 5), pos.to_vec());
        assert_eq!(pick_positions(&[], 2), vec![0.45]);
        assert_eq!(pick_positions(&[0.2, 0.2, 0.8], 2), vec![0.2, 0.8]);
        assert_eq!(pick_positions(&[0.2, 0.2, 0.8], 3), vec![0.2, 0.2, 0.8]);
    }

    #[test]
    fn jpeg_valid_and_sharpness() {
        let dir = tempfile::tempdir().unwrap();
        // 纯黑图：亮度太低判定不可用
        let black = RgbImage::from_pixel(64, 64, Rgb([0, 0, 0]));
        let bp = dir.path().join("black.jpg");
        encode_jpeg(&black, &bp, 92).unwrap();
        assert!(valid(&bp, 128));
        assert!(sharpness(&bp).is_none());
        // 渐变 + 棋盘：有亮度有边缘
        let mut img = RgbImage::new(64, 64);
        for y in 0..64 {
            for x in 0..64 {
                let v = if (x / 4 + y / 4) % 2 == 0 { 220 } else { 40 };
                img.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let p = dir.path().join("sharp.jpg");
        encode_jpeg(&img, &p, 92).unwrap();
        let s = sharpness(&p).unwrap();
        assert!(s > 0.0, "{s}");
        assert!(valid(&p, 128));
        // 截断的 JPEG 不算合法
        let bad = dir.path().join("bad.jpg");
        std::fs::write(&bad, b"\xff\xd8not-a-full-jpeg").unwrap();
        assert!(!valid(&bad, 1));
    }

    #[test]
    fn poster_and_fanart_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let mut img = RgbImage::new(640, 360);
        for y in 0..360 {
            for x in 0..640 {
                img.put_pixel(x, y, Rgb([(x % 256) as u8, (y % 256) as u8, 120]));
            }
        }
        let frame = dir.path().join("f.jpg");
        encode_jpeg(&img, &frame, 95).unwrap();
        let poster = dir.path().join("p-poster.jpg");
        assert_eq!(make_poster(&frame, &poster, 1000, 1500, "crop", 92).unwrap(), (1000, 1500));
        let out = image::open(&poster).unwrap();
        assert_eq!((out.width(), out.height()), (1000, 1500));
        let fanart = dir.path().join("p-fanart.jpg");
        assert_eq!(make_fanart(&frame, &fanart, 1920, 1080, 92).unwrap(), (1920, 1080));
        let out = image::open(&fanart).unwrap();
        assert_eq!((out.width(), out.height()), (1920, 1080));
        let blur_p = dir.path().join("p-blur.jpg");
        assert_eq!(make_poster(&frame, &blur_p, 1000, 1500, "blur", 92).unwrap(), (1000, 1500));
        let grad_p = dir.path().join("p-grad.jpg");
        assert_eq!(make_poster(&frame, &grad_p, 1000, 1500, "gradient", 92).unwrap(), (1000, 1500));
    }
}
