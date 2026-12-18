//! 图片规格：Emby 与 Jellyfin 对海报/背景图的硬性要求。
//!
//! 两家文档给的尺寸不同，但比例是一致的（这也是它们能通用同一套文件的原因）：
//! poster 2:3 1000×1500；fanart 16:9 1920×1080；thumb 16:9 1000×562。
//! 比例不对的结果是「图能被读进去，但显示被拉变形或者被裁成一条」，
//! 所以配置里的尺寸一律按比例校正，偏了就在日志里明确告警。

pub const POSTER_RATIO: f64 = 2.0 / 3.0;
pub const WIDE_RATIO: f64 = 16.0 / 9.0;

pub fn min_width(kind: &str) -> i64 {
    match kind {
        "poster" => 500,
        "fanart" => 1280,
        _ => 640,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub kind: String,
    pub width: i64,
    pub height: i64,
    pub ratio: f64,
    pub label: &'static str,
}

impl Spec {
    pub fn ok(&self) -> bool {
        if self.width == 0 || self.height == 0 {
            return false;
        }
        let actual = self.width as f64 / self.height as f64;
        (actual - self.ratio).abs() / self.ratio < 0.01
    }
}

pub fn spec_for(kind: &str) -> Spec {
    match kind {
        "poster" => Spec {
            kind: "poster".into(),
            width: 1000,
            height: 1500,
            ratio: POSTER_RATIO,
            label: "2:3",
        },
        "fanart" => Spec {
            kind: "fanart".into(),
            width: 1920,
            height: 1080,
            ratio: WIDE_RATIO,
            label: "16:9",
        },
        _ => Spec {
            kind: "thumb".into(),
            width: 1000,
            height: 562,
            ratio: WIDE_RATIO,
            label: "16:9",
        },
    }
}

/// 把尺寸校正到合法比例，返回（宽, 高, 提示）。
///
/// 以宽度为基准，按比例算高度；宽度太小则抬到最低要求。比例本来就对的
/// 时候原样返回，不动用户的值。Python 的 `round()` 是银行家舍入（.5 取偶），
/// 这里用 `round_ties_even` 保持逐值一致（例如 1000 / (16/9) = 562.5 → 562）。
pub fn conform(width: i64, height: i64, kind: &str) -> (i64, i64, String) {
    let spec = spec_for(kind);
    let width = 16.max(if width == 0 { spec.width } else { width });
    let height = 16.max(if height == 0 { spec.height } else { height });

    let actual = width as f64 / height as f64;
    if (actual - spec.ratio).abs() / spec.ratio < 0.01 {
        let min_w = min_width(kind);
        if width < min_w {
            let new_w = min_w;
            let new_h = (new_w as f64 / spec.ratio).round_ties_even() as i64;
            return (
                new_w,
                new_h,
                format!("{kind} 宽度 {width} 偏小，已抬到 {new_w}"),
            );
        }
        return (width, height, String::new());
    }

    let new_h = (width as f64 / spec.ratio).round_ties_even() as i64;
    let note = format!(
        "{kind} 配置的是 {width}×{height}（比例 {:.2}:1），不符合 {}，已自动校正为 {width}×{new_h}",
        width as f64 / height as f64,
        spec.label
    );
    (width, new_h, note)
}

pub fn is_conforming(width: i64, height: i64, kind: &str) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let target = spec_for(kind).ratio;
    let actual = width as f64 / height as f64;
    (actual - target).abs() / target < 0.01
}

pub fn describe_all(width: i64, height: i64) -> String {
    format!(
        "{width}×{height}，比例 {:.3}:1",
        width as f64 / height as f64
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conform_keeps_valid_ratio() {
        assert_eq!(conform(1000, 1500, "poster"), (1000, 1500, String::new()));
        assert_eq!(conform(1920, 1080, "fanart"), (1920, 1080, String::new()));
        assert_eq!(conform(1000, 562, "thumb"), (1000, 562, String::new()));
    }

    #[test]
    fn conform_fixes_bad_ratio_with_python_rounding() {
        let (w, h, note) = conform(1000, 1000, "poster");
        assert_eq!((w, h), (1000, 1500));
        assert!(note.contains("不符合 2:3"), "{note}");

        // 1000 / (16/9) = 562.5 → Python round() 取偶 = 562
        let (w, h, _) = conform(1000, 900, "thumb");
        assert_eq!((w, h), (1000, 562));
    }

    #[test]
    fn conform_raises_too_small_width() {
        let (w, h, note) = conform(320, 480, "poster");
        assert_eq!((w, h), (500, 750));
        assert!(note.contains("偏小"), "{note}");
    }

    #[test]
    fn zeros_fall_back_to_spec_size() {
        assert_eq!(conform(0, 0, "poster"), (1000, 1500, String::new()));
        assert_eq!(conform(0, 0, "fanart"), (1920, 1080, String::new()));
    }

    #[test]
    fn conforming_check() {
        assert!(is_conforming(1000, 1500, "poster"));
        assert!(!is_conforming(1000, 1000, "poster"));
        assert!(!is_conforming(0, 0, "fanart"));
        assert_eq!(describe_all(1920, 1080), "1920×1080，比例 1.778:1");
    }
}
