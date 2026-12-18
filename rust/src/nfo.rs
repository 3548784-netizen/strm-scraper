//! NFO 生成：输出 Emby / Jellyfin 都能识别的 Kodi 风格 movie NFO。
//!
//! XML 结构、缩进、数值格式与 Python `xml.etree.ElementTree` 版本逐字符对齐
//! （由单元测试里的快照断言锁住）。

use std::fs;
use std::path::Path;

use chrono::{DateTime, Local};
use once_cell::sync::Lazy;
use regex::Regex;

use crate::probe::MediaInfo;

/// 文件名里常见的“伪扩展名”，strm 命名常写成 xxx.AVI.strm
const VIDEO_EXTENSIONS: &[&str] = &[
    "avi", "mkv", "mp4", "m4v", "wmv", "rmvb", "rm", "ts", "m2ts", "mts", "tp", "mpg", "mpeg",
    "mov", "flv", "webm", "iso", "vob", "3gp", "f4v", "asf", "divx", "xvid", "ogv", "m2v", "dat",
    "vro", "wtv", "dvr-ms",
];

/// 清晰度后缀，出现在方括号或圆括号里时一并去掉
static QUALITY_TAGS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)[\[\(（【]?\s*(2160p|1080p|1080i|720p|480p|4k|8k|uhd|hdr|bluray|blu-ray|web-?dl|webrip|hdrip|bdrip)\s*[\]\)）】]?")
        .expect("quality regex")
});

/// 资源站的广告前缀：`【mtcang.net】` / `[www.98T.la]` / `www.98T.la@`
/// 只认带回点域名的那一段，避免把正常的【】片名削掉。
const TLDS: &str = r"com|net|org|cc|la|tv|me|xyz|top|vip|cn|info|club|app|io|co|link|site|pro";

static SITE_BRACKET: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"(?i)^\s*[\[【]\s*[^】\]]{{0,60}}?(?:\.(?:{TLDS})\b)[^】\]]{{0,20}}\s*[\]】]\s*"
    ))
    .expect("site bracket regex")
});

static SITE_AT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"(?i)^\s*(?:https?://)?(?:www\.)?[\w.\-]+\.(?:{TLDS})@\s*"
    ))
    .expect("site at regex")
});

static SITE_URL: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^\s*https?://\S+\s+").expect("site url regex"));

/// 紧跟站名后面的营销词，一并去掉：`【精品】`、`[推荐]`
static PROMO_TAG: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\s*[\[【]\s*(?:精品|高清|超清|原画|推荐|首发|独家|原创|自拍|合集|搬运|完整版?)\s*[\]】]\s*")
        .expect("promo regex")
});

static MULTI_SPACE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s{2,}").expect("space regex"));

/// 从去掉了 .strm 的文件名推出干净的标题。
///
/// 例：`片名.AVI` → `片名`；`片名.2024.1080p` → `片名.2024`；
/// `www.98T.la@片名 (1)` → `片名 (1)`；`【mtcang.net】【精品】片名` → `片名`。
pub fn display_title(stem: &str) -> String {
    let mut name = stem.trim().to_string();
    if name.is_empty() {
        return stem.to_string();
    }

    // 去掉末尾的伪视频扩展名，可能有多层（xxx.AVI）
    loop {
        let Some(idx) = name.rfind('.') else {
            break;
        };
        let head = &name[..idx];
        let ext = &name[idx + 1..];
        if !head.trim().is_empty() && VIDEO_EXTENSIONS.contains(&ext.to_lowercase().as_str()) {
            let next = head.to_string();
            name = next;
            continue;
        }
        break;
    }

    // 反复剥开头的站名 / URL / 营销词
    loop {
        let before = name.clone();
        for pattern in [
            &*SITE_URL,
            &*SITE_BRACKET,
            &*SITE_AT,
            &*PROMO_TAG,
        ] {
            if pattern.is_match(&name) {
                name = pattern.replacen(&name, 1, "").into_owned();
            }
        }
        if name == before {
            break;
        }
    }

    let cleaned = QUALITY_TAGS.replace_all(&name, "");
    let cleaned = MULTI_SPACE.replace_all(&cleaned, " ");
    let cleaned = cleaned.trim_matches(|c: char| matches!(c, ' ' | '.' | '_' | '-'));
    if cleaned.is_empty() {
        return stem.to_string(); // 整段都是广告词（少见），宁可保留原名
    }
    cleaned.to_string()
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

fn aspect_label(width: i64, height: i64) -> String {
    if width == 0 || height == 0 {
        return "16:9".to_string();
    }
    fn gcd(mut a: i64, mut b: i64) -> i64 {
        a = a.abs();
        b = b.abs();
        while b != 0 {
            let t = a % b;
            a = b;
            b = t;
        }
        a
    }
    let divisor = match gcd(width, height) {
        0 => 1,
        d => d,
    };
    let (w, h) = (width / divisor, height / divisor);
    if w <= 32 && h <= 32 {
        return format!("{w}:{h}");
    }
    let ratio = width as f64 / height as f64;
    for (label, value) in [
        ("16:9", 16.0 / 9.0),
        ("4:3", 4.0 / 3.0),
        ("21:9", 21.0 / 9.0),
        ("1:1", 1.0),
    ] {
        if (ratio - value).abs() < 0.03 {
            return label.to_string();
        }
    }
    format!("{ratio:.2}:1")
}

fn py_round_i64(value: f64) -> i64 {
    value.round_ties_even() as i64
}

/// 组装 NFO 文本。
pub fn build_nfo(info: &MediaInfo, title: &str, added: Option<DateTime<Local>>) -> String {
    let mut s = String::with_capacity(1024);
    s.push_str("<movie>\n");
    s.push_str("  <plot />\n");
    s.push_str("  <outline />\n");
    s.push_str("  <lockdata>false</lockdata>\n");
    let dateadded = added
        .unwrap_or_else(Local::now)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    s.push_str(&format!("  <dateadded>{dateadded}</dateadded>\n"));
    s.push_str(&format!("  <title>{}</title>\n", xml_escape(title)));
    s.push_str(&format!("  <sorttitle>{}</sorttitle>\n", xml_escape(title)));
    let runtime = if info.duration != 0.0 {
        (info.duration / 60.0).round_ties_even().max(1.0) as i64
    } else {
        0
    };
    s.push_str(&format!("  <runtime>{runtime}</runtime>\n"));
    s.push_str("  <fileinfo>\n");
    s.push_str("    <streamdetails>\n");

    if let Some(video) = &info.video {
        let codec = if video.codec.is_empty() { "unknown" } else { &video.codec };
        let aspect = aspect_label(video.width, video.height);
        s.push_str("      <video>\n");
        s.push_str(&format!("        <codec>{}</codec>\n", xml_escape(codec)));
        s.push_str(&format!("        <micodec>{}</micodec>\n", xml_escape(codec)));
        s.push_str(&format!("        <bitrate>{}</bitrate>\n", video.bitrate));
        s.push_str(&format!("        <width>{}</width>\n", video.width));
        s.push_str(&format!("        <height>{}</height>\n", video.height));
        s.push_str(&format!("        <aspect>{aspect}</aspect>\n"));
        s.push_str(&format!("        <aspectratio>{aspect}</aspectratio>\n"));
        if video.fps != 0.0 {
            let formatted = format!("{:.5}", video.fps);
            let trimmed = formatted.trim_end_matches('0');
            s.push_str(&format!("        <framerate>{trimmed}</framerate>\n"));
        }
        let language = if video.language.is_empty() { "und" } else { &video.language };
        s.push_str(&format!("        <language>{}</language>\n", xml_escape(language)));
        s.push_str("        <scantype>progressive</scantype>\n");
        s.push_str("        <default>True</default>\n");
        s.push_str("        <forced>False</forced>\n");
        if info.duration != 0.0 {
            s.push_str(&format!(
                "        <duration>{}</duration>\n",
                py_round_i64(info.duration / 60.0).max(1)
            ));
            s.push_str(&format!(
                "        <durationinseconds>{}</durationinseconds>\n",
                info.duration as i64
            ));
        }
        s.push_str("      </video>\n");
    }

    for (index, audio) in info.audio.iter().enumerate() {
        let codec = if audio.codec.is_empty() { "unknown" } else { &audio.codec };
        let language = if audio.language.is_empty() { "und" } else { &audio.language };
        let channels = if audio.channels == 0 { 2 } else { audio.channels };
        let sampling = if audio.sampling_rate == 0 { 48000 } else { audio.sampling_rate };
        s.push_str("      <audio>\n");
        s.push_str(&format!("        <codec>{}</codec>\n", xml_escape(codec)));
        s.push_str(&format!("        <micodec>{}</micodec>\n", xml_escape(codec)));
        s.push_str(&format!("        <bitrate>{}</bitrate>\n", audio.bitrate));
        s.push_str(&format!("        <language>{}</language>\n", xml_escape(language)));
        s.push_str("        <scantype>progressive</scantype>\n");
        s.push_str(&format!("        <channels>{channels}</channels>\n"));
        s.push_str(&format!("        <samplingrate>{sampling}</samplingrate>\n"));
        s.push_str(&format!(
            "        <default>{}</default>\n",
            if index == 0 { "True" } else { "False" }
        ));
        s.push_str("        <forced>False</forced>\n");
        s.push_str("      </audio>\n");
    }

    s.push_str("    </streamdetails>\n");
    s.push_str("  </fileinfo>\n");
    s.push_str("</movie>");
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n{s}\n"
    )
}

/// 写 NFO 文件（UTF-8 无 BOM，Emby / Jellyfin 都认）。
pub fn write_nfo(
    path: &Path,
    info: &MediaInfo,
    title: &str,
    added: Option<DateTime<Local>>,
) -> std::io::Result<()> {
    let text = build_nfo(info, title, added);
    fs::write(path, text.replace("\r\n", "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::StreamInfo;

    fn sample_info() -> MediaInfo {
        MediaInfo {
            source: "http://example/x.mkv".into(),
            duration: 5025.4,
            size: 4_200_000_000,
            bitrate: 4_000_000,
            container: "mkv".into(),
            video: Some(StreamInfo {
                codec: "h264".into(),
                width: 1920,
                height: 1080,
                fps: 29.97,
                bitrate: 3_500_000,
                channels: 0,
                sampling_rate: 0,
                language: "und".into(),
            }),
            audio: vec![
                StreamInfo {
                    codec: "aac".into(),
                    language: "chi".into(),
                    channels: 2,
                    sampling_rate: 48000,
                    bitrate: 192_000,
                    ..StreamInfo::default()
                },
                StreamInfo {
                    codec: "".into(),
                    language: "".into(),
                    channels: 0,
                    sampling_rate: 0,
                    bitrate: 0,
                    ..StreamInfo::default()
                },
            ],
        }
    }

    #[test]
    fn display_title_rules() {
        assert_eq!(display_title("片名.AVI"), "片名");
        assert_eq!(display_title("片名.2024.1080p"), "片名.2024");
        assert_eq!(display_title("www.98T.la@片名 (1)"), "片名 (1)");
        assert_eq!(display_title("【mtcang.net】【精品】片名"), "片名");
        assert_eq!(display_title("片名 [1080p]"), "片名");
        assert_eq!(display_title("https://example.com/x 片名 4K HDR"), "片名");
        // 整段都是广告词时保留原名
        assert_eq!(display_title("【精品】"), "【精品】");
        // 纯名字不动
        assert_eq!(display_title("正常片名 (2024)"), "正常片名 (2024)");
    }

    #[test]
    fn build_nfo_snapshot_matches_elementtree() {
        let added = chrono::NaiveDateTime::parse_from_str("2026-12-17 10:00:00", "%Y-%m-%d %H:%M:%S")
            .unwrap()
            .and_local_timezone(Local)
            .unwrap();
        let text = build_nfo(&sample_info(), "片名 & <测试>", Some(added));
        let expected = r#"<?xml version="1.0" encoding="utf-8" standalone="yes"?>
<movie>
  <plot />
  <outline />
  <lockdata>false</lockdata>
  <dateadded>2026-12-17 10:00:00</dateadded>
  <title>片名 &amp; &lt;测试&gt;</title>
  <sorttitle>片名 &amp; &lt;测试&gt;</sorttitle>
  <runtime>84</runtime>
  <fileinfo>
    <streamdetails>
      <video>
        <codec>h264</codec>
        <micodec>h264</micodec>
        <bitrate>3500000</bitrate>
        <width>1920</width>
        <height>1080</height>
        <aspect>16:9</aspect>
        <aspectratio>16:9</aspectratio>
        <framerate>29.97</framerate>
        <language>und</language>
        <scantype>progressive</scantype>
        <default>True</default>
        <forced>False</forced>
        <duration>84</duration>
        <durationinseconds>5025</durationinseconds>
      </video>
      <audio>
        <codec>aac</codec>
        <micodec>aac</micodec>
        <bitrate>192000</bitrate>
        <language>chi</language>
        <scantype>progressive</scantype>
        <channels>2</channels>
        <samplingrate>48000</samplingrate>
        <default>True</default>
        <forced>False</forced>
      </audio>
      <audio>
        <codec>unknown</codec>
        <micodec>unknown</micodec>
        <bitrate>0</bitrate>
        <language>und</language>
        <scantype>progressive</scantype>
        <channels>2</channels>
        <samplingrate>48000</samplingrate>
        <default>False</default>
        <forced>False</forced>
      </audio>
    </streamdetails>
  </fileinfo>
</movie>
"#;
        assert_eq!(text, expected);
    }

    #[test]
    fn nfo_without_video_and_duration() {
        let info = MediaInfo::default();
        let added = chrono::NaiveDateTime::parse_from_str("2026-12-17 10:00:00", "%Y-%m-%d %H:%M:%S")
            .unwrap()
            .and_local_timezone(Local)
            .unwrap();
        let text = build_nfo(&info, "空", Some(added));
        assert!(text.contains("<runtime>0</runtime>"));
        assert!(text.contains("<streamdetails>\n    </streamdetails>"));
        assert!(!text.contains("<video>"));
        assert!(!text.contains("<audio>"));
    }

    #[test]
    fn aspect_and_fps_formats() {
        assert_eq!(aspect_label(1920, 1080), "16:9");
        assert_eq!(aspect_label(1440, 1080), "4:3");
        assert_eq!(aspect_label(1280, 720), "16:9");
        assert_eq!(aspect_label(1000, 1500), "2:3");
        assert_eq!(aspect_label(1920, 800), "12:5");
        assert_eq!(aspect_label(2560, 1080), "2.37:1");
        assert_eq!(aspect_label(0, 0), "16:9");
    }
}
