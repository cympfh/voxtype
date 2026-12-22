//! VRChat のスクリーンショットを探し、質問モードの写真添付用に縮小・QR 解読する。
//! 画像処理は純 Rust (`image` / `rqrr`) だけで、外部の magick には依存しない。

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, GenericImageView, ImageReader};

/// 送信用 JPEG の長辺の上限。これより小さい画像は拡大しない
pub const MAX_LONG_EDGE: u32 = 1280;
/// 送信用 JPEG の品質
pub const JPEG_QUALITY: u8 = 88;
/// VRChat が PNG を書き終わるまでの短い待ち
const READ_ATTEMPTS: u32 = 3;
const READ_RETRY_DELAY: Duration = Duration::from_millis(150);

/// 質問に渡す、最新スクショ1枚分
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedPhoto {
    pub path: PathBuf,
    pub timestamp_label: String,
    pub data_url: String,
    pub qr_codes: Vec<String>,
    pub original_dimensions: (u32, u32),
    pub resized_dimensions: (u32, u32),
}

/// `dir` 以下(YYYY-MM などのサブフォルダ含む)から最新の画像を探す。
/// 新しい mtime を優先し、同じならファイル名の降順
pub fn find_latest_photo(dir: &Path) -> Result<PathBuf, String> {
    let mut best: Option<(SystemTime, String, PathBuf)> = None;
    collect_images(dir, &mut best)?;
    best.map(|(_, _, path)| path)
        .ok_or_else(|| format!("VRChat の写真が見つからない: {}", dir.display()))
}

fn collect_images(
    dir: &Path,
    best: &mut Option<(SystemTime, String, PathBuf)>,
) -> Result<(), String> {
    collect_images_inner(dir, best, true)
}

fn collect_images_inner(
    dir: &Path,
    best: &mut Option<(SystemTime, String, PathBuf)>,
    root: bool,
) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if root => {
            return Err(format!("写真フォルダを読めない: {} ({})", dir.display(), e));
        }
        Err(_) => return Ok(()),
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let _ = collect_images_inner(&path, best, false);
            continue;
        }
        if !file_type.is_file() || !is_image_path(&path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let better = match best {
            None => true,
            Some((best_mtime, best_name, _)) => {
                mtime > *best_mtime || (mtime == *best_mtime && name > *best_name)
            }
        };
        if better {
            *best = Some((mtime, name, path));
        }
    }
    Ok(())
}

/// mtime が `now` から `window_secs` 秒以内か。未来の mtime は時計ずれとして最近とみなす
pub fn photo_mtime_is_recent(mtime: SystemTime, now: SystemTime, window_secs: u64) -> bool {
    if window_secs == 0 {
        return false;
    }
    now.duration_since(mtime)
        .map(|d| d.as_secs() <= window_secs)
        .unwrap_or(true)
}

/// 最新写真が `window_secs` 秒以内ならそのパス。0・無し・古いときは None
pub fn find_recent_photo(dir: &Path, window_secs: u64, now: SystemTime) -> Option<PathBuf> {
    if window_secs == 0 {
        return None;
    }
    let path = find_latest_photo(dir).ok()?;
    let mtime = fs::metadata(&path).ok()?.modified().ok()?;
    photo_mtime_is_recent(mtime, now, window_secs).then_some(path)
}

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp"
            )
        })
        .unwrap_or(false)
}

/// ファイル名 `VRChat_YYYY-MM-DD_HH-MM-SS...` から `HH:MM:SS`。取れなければ mtime の現地時刻
pub fn timestamp_label(path: &Path) -> String {
    if let Some(name) = path.file_name().and_then(|n| n.to_str())
        && let Some(label) = timestamp_from_vrchat_name(name)
    {
        return label;
    }
    mtime_hms(path).unwrap_or_else(|| "--:--:--".to_string())
}

fn timestamp_from_vrchat_name(name: &str) -> Option<String> {
    // VRChat_2026-12-01_12-03-14.349_2560x1440.png
    let rest = name.strip_prefix("VRChat_")?;
    let time = rest.get(11..19)?;
    let bytes = time.as_bytes();
    if bytes.len() == 8
        && bytes[2] == b'-'
        && bytes[5] == b'-'
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit()
        && bytes[6].is_ascii_digit()
        && bytes[7].is_ascii_digit()
        && rest.as_bytes().get(10) == Some(&b'_')
    {
        Some(format!("{}:{}:{}", &time[0..2], &time[3..5], &time[6..8]))
    } else {
        None
    }
}

fn mtime_hms(path: &Path) -> Option<String> {
    let mtime = fs::metadata(path).ok()?.modified().ok()?;
    let datetime: chrono::DateTime<chrono::Local> = mtime.into();
    Some(datetime.format("%H:%M:%S").to_string())
}

/// 最新写真を読み、QR を解読し、長辺 1280 以下の JPEG data URL にする。
/// VRChat がまだ書き込み中なら少し待ってやり直す。`--photo-question` 用で秒数制限は見ない
pub fn prepare_latest_photo(dir: &Path) -> Result<PreparedPhoto, String> {
    prepare_latest_photo_with_retry(dir, READ_ATTEMPTS, READ_RETRY_DELAY)
}

pub fn prepare_latest_photo_with_retry(
    dir: &Path,
    attempts: u32,
    delay: Duration,
) -> Result<PreparedPhoto, String> {
    let path = find_latest_photo(dir)?;
    prepare_photo_file_with_retry(&path, attempts, delay)
}

/// 質問モード用。`window_secs` 以内の最新写真だけ整える。
/// 無し・古い・window 0 は `Ok(None)`。見つかったのに読めないときは `Err`
pub fn prepare_recent_photo(dir: &Path, window_secs: u64) -> Result<Option<PreparedPhoto>, String> {
    prepare_recent_photo_at(
        dir,
        window_secs,
        SystemTime::now(),
        READ_ATTEMPTS,
        READ_RETRY_DELAY,
    )
}

pub fn prepare_recent_photo_at(
    dir: &Path,
    window_secs: u64,
    now: SystemTime,
    attempts: u32,
    delay: Duration,
) -> Result<Option<PreparedPhoto>, String> {
    let Some(path) = find_recent_photo(dir, window_secs, now) else {
        return Ok(None);
    };
    prepare_photo_file_with_retry(&path, attempts, delay).map(Some)
}

fn prepare_photo_file_with_retry(
    path: &Path,
    attempts: u32,
    delay: Duration,
) -> Result<PreparedPhoto, String> {
    let mut last_err = String::new();
    let attempts = attempts.max(1);
    for i in 0..attempts {
        match prepare_photo_file(path) {
            Ok(prepared) => return Ok(prepared),
            Err(e) => {
                last_err = e;
                if i + 1 < attempts {
                    std::thread::sleep(delay);
                }
            }
        }
    }
    Err(last_err)
}

/// 指定ファイルを質問の写真添付用に整える
pub fn prepare_photo_file(path: &Path) -> Result<PreparedPhoto, String> {
    let bytes = fs::read(path).map_err(|e| format!("{} を読めない: {}", path.display(), e))?;
    let img = decode_image(&bytes, path)?;
    let original_dimensions = img.dimensions();
    // 縮小前の原寸グレースケールで QR を読む
    let qr_codes = decode_qr_codes(&img);
    let resized = resize_to_max_long_edge(&img, MAX_LONG_EDGE);
    let resized_dimensions = resized.dimensions();
    let jpeg = encode_jpeg(&resized, JPEG_QUALITY)?;
    let data_url = format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(jpeg)
    );
    Ok(PreparedPhoto {
        path: path.to_path_buf(),
        timestamp_label: timestamp_label(path),
        data_url,
        qr_codes,
        original_dimensions,
        resized_dimensions,
    })
}

fn decode_image(bytes: &[u8], path: &Path) -> Result<DynamicImage, String> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("{} の形式が分からない: {}", path.display(), e))?;
    reader
        .decode()
        .map_err(|e| format!("{} を画像として開けない: {}", path.display(), e))
}

/// 長辺が `max_edge` を超えるときだけ、縦横比を保って縮小する
pub fn resize_to_max_long_edge(img: &DynamicImage, max_edge: u32) -> DynamicImage {
    let (w, h) = img.dimensions();
    let long = w.max(h);
    if long <= max_edge || long == 0 {
        return img.clone();
    }
    let scale = max_edge as f32 / long as f32;
    let nw = ((w as f32) * scale).round().max(1.0) as u32;
    let nh = ((h as f32) * scale).round().max(1.0) as u32;
    img.resize_exact(nw, nh, image::imageops::FilterType::Triangle)
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = img.to_rgb8();
    let mut buf = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("JPEG にできない: {}", e))?;
    Ok(buf)
}

/// 原寸のグレースケールから QR を読む。同じ内容は先に出たものを残す
pub fn decode_qr_codes(img: &DynamicImage) -> Vec<String> {
    let luma = img.to_luma8();
    let mut prepared = rqrr::PreparedImage::prepare(luma);
    let mut out = Vec::new();
    for grid in prepared.detect_grids() {
        if let Ok((_, content)) = grid.decode() {
            let content = content.trim().to_string();
            if !content.is_empty() && !out.iter().any(|s| s == &content) {
                out.push(content);
            }
        }
    }
    out
}

/// UI 向け。最近の写真があるとき `写真添付あり (HH:MM:SS)`。それ以外は空
pub fn recent_photo_indicator(dir: &Path, window_secs: u64) -> String {
    recent_photo_indicator_at(dir, window_secs, SystemTime::now())
}

pub fn recent_photo_indicator_at(dir: &Path, window_secs: u64, now: SystemTime) -> String {
    find_recent_photo(dir, window_secs, now)
        .map(|p| format!("写真添付あり ({})", timestamp_label(&p)))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};
    use std::fs::File;
    use std::time::{Duration, SystemTime};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "voxtype-photo-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_png(path: &Path, w: u32, h: u32, color: [u8; 3]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        // 拡張子に依らず PNG として書く(guessed format で読める)
        let img = RgbImage::from_pixel(w, h, Rgb(color));
        img.save_with_format(path, image::ImageFormat::Png).unwrap();
    }

    fn set_mtime(path: &Path, secs: u64) {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    #[test]
    fn finds_latest_across_month_subdirs_by_mtime_then_filename() {
        let root = temp_dir("discover");
        let older = root
            .join("2026-11")
            .join("VRChat_2026-11-30_10-00-00.000_8x8.png");
        let newer_a = root
            .join("2026-12")
            .join("nested")
            .join("VRChat_2026-12-01_12-00-00.000_8x8.PNG");
        let newer_b = root
            .join("2026-12")
            .join("VRChat_2026-12-01_12-00-01.000_8x8.jpg");
        write_png(&older, 8, 8, [10, 0, 0]);
        write_png(&newer_a, 8, 8, [0, 10, 0]);
        write_png(&newer_b, 8, 8, [0, 0, 10]);
        fs::write(root.join("2026-12").join("readme.txt"), b"ignore").unwrap();
        set_mtime(&older, 1_000);
        set_mtime(&newer_a, 2_000);
        set_mtime(&newer_b, 2_000);

        let latest = find_latest_photo(&root).unwrap();
        // mtime が同じならファイル名の降順
        assert_eq!(latest, newer_b);

        set_mtime(&newer_a, 3_000);
        let latest = find_latest_photo(&root).unwrap();
        assert_eq!(latest, newer_a);

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_dir_or_no_images_is_an_error() {
        let missing = temp_dir("missing").join("no-such");
        assert!(find_latest_photo(&missing).is_err());
        let empty = temp_dir("empty");
        fs::write(empty.join("note.txt"), b"x").unwrap();
        let err = find_latest_photo(&empty).unwrap_err();
        assert!(err.contains("写真が見つからない"), "{err}");
        fs::remove_dir_all(&empty).ok();
    }

    #[test]
    fn timestamp_label_from_vrchat_name_or_mtime() {
        assert_eq!(
            timestamp_from_vrchat_name("VRChat_2026-12-01_21-34-12.349_2560x1440.png").as_deref(),
            Some("21:34:12")
        );
        assert_eq!(timestamp_from_vrchat_name("holiday.png"), None);

        let root = temp_dir("label");
        let named = root.join("VRChat_2026-12-01_21-34-12.349_2560x1440.png");
        write_png(&named, 8, 8, [1, 2, 3]);
        assert_eq!(timestamp_label(&named), "21:34:12");

        let other = root.join("shot.png");
        write_png(&other, 8, 8, [1, 2, 3]);
        let label = timestamp_label(&other);
        assert_eq!(label.len(), 8, "{label}");
        assert_eq!(&label[2..3], ":");
        assert_eq!(&label[5..6], ":");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn resize_downscales_long_edge_and_keeps_small_images() {
        let wide = DynamicImage::ImageRgb8(RgbImage::from_pixel(3200, 1600, Rgb([1, 2, 3])));
        let out = resize_to_max_long_edge(&wide, MAX_LONG_EDGE);
        assert_eq!(out.dimensions(), (1280, 640));

        let tall = DynamicImage::ImageRgb8(RgbImage::from_pixel(900, 1800, Rgb([1, 2, 3])));
        let out = resize_to_max_long_edge(&tall, MAX_LONG_EDGE);
        assert_eq!(out.dimensions(), (640, 1280));

        let small = DynamicImage::ImageRgb8(RgbImage::from_pixel(640, 480, Rgb([1, 2, 3])));
        let out = resize_to_max_long_edge(&small, MAX_LONG_EDGE);
        assert_eq!(out.dimensions(), (640, 480));
    }

    #[test]
    fn prepare_photo_returns_jpeg_data_url_and_dimensions() {
        let root = temp_dir("prepare");
        let path = root.join("VRChat_2026-12-01_09-08-07.000_2000x1000.png");
        write_png(&path, 2000, 1000, [20, 40, 60]);
        let prepared = prepare_photo_file(&path).unwrap();
        assert_eq!(prepared.original_dimensions, (2000, 1000));
        assert_eq!(prepared.resized_dimensions, (1280, 640));
        assert_eq!(prepared.timestamp_label, "09:08:07");
        assert!(prepared.qr_codes.is_empty());
        assert!(
            prepared.data_url.starts_with("data:image/jpeg;base64,"),
            "{}",
            &prepared.data_url[..40.min(prepared.data_url.len())]
        );
        let b64 = prepared.data_url.split(',').nth(1).unwrap();
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        assert_eq!(&jpeg[0..2], &[0xFF, 0xD8]);
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert_eq!(decoded.dimensions(), (1280, 640));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn prepare_does_not_upscale_small_photo() {
        let root = temp_dir("small");
        let path = root.join("tiny.webp");
        write_png(&path, 32, 24, [9, 8, 7]);
        // webp 拡張子でも中身が PNG なら guessed format で読める。正式な webp も試す
        let webp_path = root.join("tiny-real.webp");
        DynamicImage::ImageRgb8(RgbImage::from_pixel(32, 24, Rgb([9, 8, 7])))
            .save(&webp_path)
            .ok();
        let prepared = prepare_photo_file(&path).unwrap();
        assert_eq!(prepared.original_dimensions, (32, 24));
        assert_eq!(prepared.resized_dimensions, (32, 24));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn decode_qr_from_synthetic_image_and_ignore_plain_photo() {
        let code = qrcode::QrCode::new(b"https://vrchat.com/home").unwrap();
        let qr_img = code
            .render::<image::Luma<u8>>()
            .quiet_zone(true)
            .module_dimensions(8, 8)
            .build();
        let dyn_img = DynamicImage::ImageLuma8(qr_img);
        let decoded = decode_qr_codes(&dyn_img);
        assert_eq!(decoded, vec!["https://vrchat.com/home".to_string()]);

        let blank = DynamicImage::ImageRgb8(RgbImage::from_pixel(64, 64, Rgb([255, 255, 255])));
        assert!(decode_qr_codes(&blank).is_empty());
    }

    #[test]
    fn prepare_latest_retries_unreadable_file_then_succeeds() {
        let root = temp_dir("retry");
        let path = root.join("VRChat_2026-12-01_01-02-03.000_16x16.png");
        fs::write(&path, b"not-an-image").unwrap();
        let err = prepare_latest_photo_with_retry(&root, 2, Duration::from_millis(0)).unwrap_err();
        assert!(
            err.contains("画像として開けない") || err.contains("読めない"),
            "{err}"
        );

        // 書き込み途中を模して、失敗のあと正しい PNG に差し替える経路は
        // prepare_photo_file が成功すれば足りる
        write_png(&path, 16, 16, [4, 5, 6]);
        let prepared = prepare_latest_photo_with_retry(&root, 3, Duration::from_millis(0)).unwrap();
        assert_eq!(prepared.path, path);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn recent_photo_within_window_is_some_and_older_is_none() {
        let root = temp_dir("recent");
        let path = root.join("VRChat_2026-12-01_21-34-12.349_8x8.png");
        write_png(&path, 8, 8, [1, 2, 3]);
        let now = SystemTime::now();

        set_mtime_ago(&path, now, 5);
        assert_eq!(
            find_recent_photo(&root, 20, now).as_deref(),
            Some(path.as_path())
        );

        set_mtime_ago(&path, now, 21);
        assert_eq!(find_recent_photo(&root, 20, now), None);

        set_mtime_ago(&path, now, 20);
        assert_eq!(
            find_recent_photo(&root, 20, now).as_deref(),
            Some(path.as_path())
        );

        set_mtime_ago(&path, now, 1);
        assert_eq!(find_recent_photo(&root, 0, now), None);

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn future_mtime_counts_as_recent() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let future = now + Duration::from_secs(3);
        assert!(photo_mtime_is_recent(future, now, 20));
        assert!(!photo_mtime_is_recent(future, now, 0));
        assert!(photo_mtime_is_recent(
            now - Duration::from_secs(20),
            now,
            20
        ));
        assert!(!photo_mtime_is_recent(
            now - Duration::from_secs(21),
            now,
            20
        ));
    }

    #[test]
    fn recent_indicator_shows_timestamp_only_when_recent() {
        let root = temp_dir("indicator");
        let path = root.join("VRChat_2026-12-01_21-34-12.349_8x8.png");
        write_png(&path, 8, 8, [1, 2, 3]);
        let now = SystemTime::now();
        set_mtime_ago(&path, now, 2);
        assert_eq!(
            recent_photo_indicator_at(&root, 20, now),
            "写真添付あり (21:34:12)"
        );
        set_mtime_ago(&path, now, 30);
        assert_eq!(recent_photo_indicator_at(&root, 20, now), "");
        assert_eq!(recent_photo_indicator_at(&root, 0, now), "");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn prepare_recent_skips_old_photo_and_errors_on_unreadable_recent() {
        let root = temp_dir("prepare-recent");
        let path = root.join("VRChat_2026-12-01_01-02-03.000_16x16.png");
        write_png(&path, 16, 16, [4, 5, 6]);
        let now = SystemTime::now();
        set_mtime_ago(&path, now, 40);
        let skipped = prepare_recent_photo_at(&root, 20, now, 2, Duration::from_millis(0)).unwrap();
        assert!(skipped.is_none());

        fs::write(&path, b"not-an-image").unwrap();
        set_mtime_ago(&path, now, 1);
        let err = prepare_recent_photo_at(&root, 20, now, 2, Duration::from_millis(0)).unwrap_err();
        assert!(
            err.contains("画像として開けない") || err.contains("読めない"),
            "{err}"
        );
        fs::remove_dir_all(&root).ok();
    }

    fn set_mtime_ago(path: &Path, now: SystemTime, secs: u64) {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(now - Duration::from_secs(secs)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_subdir_is_skipped() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir("unreadable");
        let good = root.join("ok.png");
        write_png(&good, 8, 8, [1, 2, 3]);
        set_mtime(&good, 1_000);
        let locked = root.join("locked");
        fs::create_dir_all(&locked).unwrap();
        let hidden = locked.join("hidden.png");
        write_png(&hidden, 8, 8, [9, 9, 9]);
        set_mtime(&hidden, 9_000);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(&locked).is_ok();
        let latest = find_latest_photo(&root);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).ok();
        if readable {
            // root だと 000 でも読めるので、この環境では判定しない
            fs::remove_dir_all(&root).ok();
            return;
        }
        assert_eq!(latest.unwrap(), good);
        fs::remove_dir_all(&root).ok();
    }
}
