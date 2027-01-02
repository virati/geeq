// geeq: a minimal geeqie-2020-style image viewer.
// Left panel: folder navigator (top) + file list (bottom).
// Right panel: image view + EXIF metadata + RGB histogram.

use eframe::egui;
use egui::{Color32, ColorImage, TextureHandle, TextureOptions};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

mod dragout;
mod kgallery;
mod looks;
mod rawpull;

/// Number keys 1-9: looks in filter mode; 1-4 toggle label groups 1-4 outside filter mode.
const DIGIT_KEYS: [egui::Key; 9] = [
    egui::Key::Num1, egui::Key::Num2, egui::Key::Num3,
    egui::Key::Num4, egui::Key::Num5, egui::Key::Num6,
    egui::Key::Num7, egui::Key::Num8, egui::Key::Num9,
];
/// Five label groups (0-4): group 0 is always kept on the clipboard; groups 1-4
/// copy to the clipboard from the bottom bar.
const TAG_COUNT: usize = 5;

/// Messages from a running raw pull back to the UI thread.
enum PullEvent {
    Progress(usize),
    Done(rawpull::Summary),
}

/// A background copy of one tag's raws off the camera card.
struct TagPull {
    tag: usize,
    total: usize,
    done: usize,
    rx: mpsc::Receiver<PullEvent>,
}

/// What a button in the groups bottom bar asked for.
enum TagAction {
    Copy,
    Select,
    Pull,
    Clear,
    Dismiss,
}

/// Distinct accent color for each numbered label group (0-4).
fn tag_color(tag: usize) -> Color32 {
    match tag {
        0 => Color32::from_rgb(95, 180, 240),  // Sky blue (clipboard)
        1 => Color32::from_rgb(235, 110, 100), // Coral
        2 => Color32::from_rgb(240, 190, 75),  // Gold
        3 => Color32::from_rgb(95, 200, 130),  // Emerald
        4 => Color32::from_rgb(180, 130, 240), // Violet
        _ => Color32::from_gray(180),
    }
}

/// Whether none, some, or all target files belong to a label group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupMembership {
    None,
    Some,
    All,
}

fn group_membership(list: &[PathBuf], targets: &[PathBuf]) -> GroupMembership {
    if targets.is_empty() {
        return GroupMembership::None;
    }
    let count = targets.iter().filter(|p| list.contains(*p)).count();
    if count == 0 {
        GroupMembership::None
    } else if count == targets.len() {
        GroupMembership::All
    } else {
        GroupMembership::Some
    }
}

fn config_file(name: &str) -> Option<PathBuf> {
    let config_home = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok()?;
    Some(config_home.join("geeq").join(name))
}

/// Where the per-directory activity weights are persisted between runs.
fn recent_dirs_file() -> Option<PathBuf> {
    config_file("recent_dirs.txt")
}

/// Remembers which snaplite looks file was last loaded.
fn looks_path_file() -> Option<PathBuf> {
    config_file("looks_path.txt")
}


/// Optional: the camera card's mount point (or its DCIM folder), for when
/// it should not be searched for under /run/media and /media.
fn card_root_file() -> Option<PathBuf> {
    config_file("card_root.txt")
}

fn load_card_root() -> Option<PathBuf> {
    let text = fs::read_to_string(card_root_file()?).ok()?;
    let line = text.trim();
    (!line.is_empty()).then(|| PathBuf::from(line))
}

/// Whether geeq opens in the thumbnail grid instead of the single-image view.
fn start_in_grid_file() -> Option<PathBuf> {
    config_file("start_in_grid.txt")
}

fn load_start_in_grid() -> bool {
    start_in_grid_file()
        .and_then(|f| fs::read_to_string(f).ok())
        .is_some_and(|t| t.trim() == "1")
}

fn save_start_in_grid(on: bool) {
    let Some(path) = start_in_grid_file() else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, if on { "1\n" } else { "0\n" });
}

fn load_dir_activity() -> HashMap<PathBuf, u32> {
    let mut map = HashMap::new();
    let Some(path) = recent_dirs_file() else { return map };
    let Ok(contents) = fs::read_to_string(path) else { return map };
    for line in contents.lines() {
        if let Some((weight, dir)) = line.split_once('\t') {
            if let Ok(weight) = weight.parse::<u32>() {
                map.insert(PathBuf::from(dir), weight);
            }
        }
    }
    map
}

/// Rewrites the whole file each time; activity is recorded per user action,
/// not per frame, so this stays cheap. Caps to the most active entries so
/// the file (and the eventual UI list) doesn't grow without bound.
fn save_dir_activity(map: &HashMap<PathBuf, u32>) {
    let Some(path) = recent_dirs_file() else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut entries: Vec<(u32, &PathBuf)> = map.iter().map(|(p, &w)| (w, p)).collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.truncate(200);
    let content = entries
        .iter()
        .map(|(w, p)| format!("{w}\t{}", p.display()))
        .collect::<Vec<_>>()
        .join("\n");
    let _ = fs::write(path, content);
}

/// The longest shared path prefix of two directories, e.g. `/a/b/c` and
/// `/a/b/d` share `/a/b`. Used to fold clusters of active directories up
/// into a single representative "favorite" folder.
fn common_ancestor_path(a: &Path, b: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for (ca, cb) in a.components().zip(b.components()) {
        if ca == cb {
            result.push(ca.as_os_str());
        } else {
            break;
        }
    }
    result
}

/// The classic exposure triangle for one photo, pulled straight from EXIF
/// without decoding the image. Used to plot how exposure settings were used
/// across a whole folder.
#[derive(Clone)]
struct ExposurePoint {
    path: PathBuf,
    fstop: f32,
    shutter_secs: f32,
    iso: f32,
}

fn exif_rational_f32(value: &exif::Value) -> Option<f32> {
    match value {
        exif::Value::Rational(v) => v.first().map(exif::Rational::to_f32),
        exif::Value::SRational(v) => v.first().map(exif::SRational::to_f32),
        _ => None,
    }
}

fn exif_uint_f32(value: &exif::Value) -> Option<f32> {
    match value {
        exif::Value::Short(v) => v.first().map(|&x| x as f32),
        exif::Value::Long(v) => v.first().map(|&x| x as f32),
        _ => None,
    }
}

/// Reads just the three exposure-triangle fields from a file's EXIF header
/// (no image decode), skipping the photo if any of them is missing.
fn read_exposure_point(path: &Path) -> Option<ExposurePoint> {
    let file = fs::File::open(path).ok()?;
    let mut bufreader = std::io::BufReader::new(file);
    let exif_data = match exif::Reader::new().read_from_container(&mut bufreader) {
        Ok(d) => d,
        Err(_) if is_raw_file(path) => {
            let r = exif_info_from_raw(path)?.radial;
            return Some(ExposurePoint {
                path: path.to_path_buf(),
                fstop: r.fstop?,
                shutter_secs: r.shutter_secs?,
                iso: r.iso?,
            });
        }
        Err(_) => return None,
    };

    let fstop = exif_data
        .get_field(exif::Tag::FNumber, exif::In::PRIMARY)
        .and_then(|f| exif_rational_f32(&f.value))?;
    let shutter_secs = exif_data
        .get_field(exif::Tag::ExposureTime, exif::In::PRIMARY)
        .and_then(|f| exif_rational_f32(&f.value))?;
    let iso = exif_data
        .get_field(exif::Tag::PhotographicSensitivity, exif::In::PRIMARY)
        .and_then(|f| exif_uint_f32(&f.value))?;

    Some(ExposurePoint { path: path.to_path_buf(), fstop, shutter_secs, iso })
}

/// A focus-measure score for one photo (variance of the Laplacian), used to
/// build a sharpness histogram across a folder.
struct SharpnessPoint {
    path: PathBuf,
    score: f32,
}

/// Variance of the Laplacian: a standard, cheap full-image focus measure.
/// A sharp photo has lots of strong edges, so the second-derivative
/// response has high variance; a blurry one is smooth and stays near zero
/// everywhere. Computed on a small grayscale thumbnail rather than the full
/// decode - focus/blur is a low-frequency property of the image, so this
/// stays a good proxy while being orders of magnitude cheaper.
fn laplacian_variance(gray: &image::GrayImage) -> f32 {
    let (w, h) = (gray.width() as i64, gray.height() as i64);
    if w < 3 || h < 3 {
        return 0.0;
    }
    let get = |x: i64, y: i64| gray.get_pixel(x as u32, y as u32)[0] as f32;

    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut n = 0u64;
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let lap = -4.0 * get(x, y) + get(x - 1, y) + get(x + 1, y) + get(x, y - 1) + get(x, y + 1);
            sum += lap as f64;
            sum_sq += (lap as f64) * (lap as f64);
            n += 1;
        }
    }
    if n == 0 {
        return 0.0;
    }
    let mean = sum / n as f64;
    ((sum_sq / n as f64) - mean * mean).max(0.0) as f32
}

fn compute_sharpness(path: &Path) -> Option<f32> {
    let rgba = decode_to_rgba(path).ok()?;
    let dyn_img = image::DynamicImage::ImageRgba8(rgba);
    let thumb = dyn_img.thumbnail(256, 256).to_luma8();
    Some(laplacian_variance(&thumb))
}

const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "bmp", "ico", "tiff", "tif", "webp", "pnm", "tga", "dds", "hdr",
    "avif", "qoi",
];

/// Camera raw formats, decoded by `rawler` (which sniffs the content, so the
/// ambiguous `.raw` extension is fine).
const RAW_EXTENSIONS: &[&str] = &[
    "dng", "raw", "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "raf", "orf", "rw2",
    "rwl", "pef", "srw", "3fr", "erf", "kdc", "dcr", "mrw", "mef", "mos", "iiq", "x3f",
];

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "m4v", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "mts", "m2ts",
    "3gp",
];

fn has_extension(path: &Path, list: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| list.contains(&e.to_ascii_lowercase().as_str()))
}

fn is_image_file(path: &Path) -> bool {
    has_extension(path, IMAGE_EXTENSIONS) || is_raw_file(path) || is_pdf_file(path)
}

fn is_pdf_file(path: &Path) -> bool {
    has_extension(path, &["pdf"])
}

fn is_raw_file(path: &Path) -> bool {
    has_extension(path, RAW_EXTENSIONS)
}

fn is_video_file(path: &Path) -> bool {
    has_extension(path, VIDEO_EXTENSIONS)
}

/// Formats a browser can decode, so snaplite can open them.
const SNAPLITE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp", "avif"];

fn is_snaplite_file(path: &Path) -> bool {
    has_extension(path, SNAPLITE_EXTENSIONS)
}

/// snaplite's `index.html`: `$GEEQ_SNAPLITE` if set, else the usual
/// checkout under ~/xcloud or ~/mob.
fn snaplite_page() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("GEEQ_SNAPLITE") {
        return Some(PathBuf::from(p));
    }
    let home = PathBuf::from(std::env::var("HOME").ok()?);
    ["xcloud", "mob"]
        .iter()
        .map(|d| home.join(d).join("projects/tools/snaplite/index.html"))
        .find(|p| p.is_file())
}

/// A `file://` URL for an absolute path, percent-encoding anything that
/// isn't safe in a URL.
fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Opens `path` in snaplite (in Firefox). A `file://` page can't fetch a
/// local file, so this writes a script holding the image as a data URL to
/// the temp dir and opens `index.html?open=<that script>`. Returns the
/// error to show, if any.
fn open_in_snaplite(path: &Path) -> Result<(), String> {
    let page = snaplite_page().ok_or("snaplite not found (set GEEQ_SNAPLITE to its index.html)")?;
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let mime = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg".to_string(),
        other => format!("image/{other}"),
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let dir = std::env::temp_dir().join("geeq-snaplite");
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let script = dir.join(format!("open-{stamp}.js"));
    let body = format!(
        "window.snapliteOpen = {{name: {}, data: \"data:{mime};base64,{}\"}};\n",
        serde_json::to_string(&name).unwrap_or_else(|_| "\"image\"".into()),
        base64(&bytes)
    );
    fs::write(&script, body).map_err(|e| format!("{}: {e}", script.display()))?;
    let url = format!("{}?open={}", file_url(&page), file_url(&script));
    let mut child = std::process::Command::new("firefox")
        .arg(&url)
        .spawn()
        .map_err(|e| format!("firefox: {e}"))?;
    thread::spawn(move || child.wait());
    Ok(())
}

/// How videos show up outside video mode: left out of the list, listed
/// but only decoded on request, or listed with their frame previews loaded.
#[derive(Clone, Copy, PartialEq)]
enum VideoListing {
    Hide,
    List,
    Load,
}

fn videos_file() -> Option<PathBuf> {
    config_file("videos.txt")
}

fn load_video_listing() -> VideoListing {
    match videos_file().and_then(|f| fs::read_to_string(f).ok()).as_deref().map(str::trim) {
        Some("hide") => VideoListing::Hide,
        Some("list") => VideoListing::List,
        _ => VideoListing::Load,
    }
}

fn save_video_listing(v: VideoListing) {
    let Some(path) = videos_file() else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let text = match v {
        VideoListing::Hide => "hide\n",
        VideoListing::List => "list\n",
        VideoListing::Load => "load\n",
    };
    let _ = fs::write(path, text);
}

/// Whether a file type (PDFs, camera raws) is listed; saved as `1`/`0` in
/// `~/.config/geeq/<name>`. Missing file means shown.
fn load_shown(name: &str) -> bool {
    config_file(name)
        .and_then(|f| fs::read_to_string(f).ok())
        .is_none_or(|t| t.trim() != "0")
}

fn save_shown(name: &str, on: bool) {
    let Some(path) = config_file(name) else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, if on { "1\n" } else { "0\n" });
}

/// File list order, cycled by the sort button: name (A→Z), time (newest
/// first), size (largest first). Folders always list by name.
#[derive(Clone, Copy, PartialEq)]
enum SortBy {
    Name,
    Time,
    Size,
}

impl SortBy {
    fn next(self) -> Self {
        match self {
            SortBy::Name => SortBy::Time,
            SortBy::Time => SortBy::Size,
            SortBy::Size => SortBy::Name,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortBy::Name => "name",
            SortBy::Time => "time",
            SortBy::Size => "size",
        }
    }
}

fn load_sort_by() -> SortBy {
    match config_file("sort.txt").and_then(|f| fs::read_to_string(f).ok()).as_deref().map(str::trim) {
        Some("time") => SortBy::Time,
        Some("size") => SortBy::Size,
        _ => SortBy::Name,
    }
}

fn save_sort_by(v: SortBy) {
    let Some(path) = config_file("sort.txt") else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, format!("{}\n", v.label()));
}

/// Optional grouping in the Files panel: flat list, or grouped by Year / Month
/// from each file's last-modified timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupBy {
    None,
    Year,
    Month,
}

impl GroupBy {
    fn next(self) -> Self {
        match self {
            GroupBy::None => GroupBy::Year,
            GroupBy::Year => GroupBy::Month,
            GroupBy::Month => GroupBy::None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            GroupBy::None => "off",
            GroupBy::Year => "year",
            GroupBy::Month => "month",
        }
    }
}

fn load_group_by() -> GroupBy {
    match config_file("group_by.txt").and_then(|f| fs::read_to_string(f).ok()).as_deref().map(str::trim) {
        Some("year") => GroupBy::Year,
        Some("month") => GroupBy::Month,
        _ => GroupBy::None,
    }
}

fn save_group_by(v: GroupBy) {
    let Some(path) = config_file("group_by.txt") else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, format!("{}\n", v.label()));
}

fn load_show_hidden_folders() -> bool {
    config_file("show_hidden_folders.txt")
        .and_then(|f| fs::read_to_string(f).ok())
        .is_some_and(|t| t.trim() == "1")
}

fn save_show_hidden_folders(on: bool) {
    let Some(path) = config_file("show_hidden_folders.txt") else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, if on { "1\n" } else { "0\n" });
}

fn file_group_key(path: &Path, group_by: GroupBy) -> (Option<(i32, u32)>, String) {
    use chrono::Datelike;
    let local = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(system_time_to_utc)
        .map(|u| u.with_timezone(&chrono::Local));
    match (group_by, local) {
        (GroupBy::Year, Some(dt)) => {
            let y = dt.year();
            (Some((y, 0)), format!("{y:04}"))
        }
        (GroupBy::Month, Some(dt)) => {
            let (y, m) = (dt.year(), dt.month());
            (Some((y, m)), dt.format("%Y-%m (%b)").to_string())
        }
        _ => (None, "Unknown date".to_string()),
    }
}

/// Contiguous `(label, start, end)` spans of identical group labels.
fn group_ranges(labels: &[String]) -> Vec<(String, usize, usize)> {
    let mut out: Vec<(String, usize, usize)> = Vec::new();
    for (i, label) in labels.iter().enumerate() {
        if let Some(last) = out.last_mut().filter(|(l, _, _)| l == label) {
            last.2 = i + 1;
        } else {
            out.push((label.clone(), i, i + 1));
        }
    }
    out
}

fn load_grid_min_size() -> f32 {
    config_file("grid_min_size.txt")
        .and_then(|f| fs::read_to_string(f).ok())
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(GRID_MIN_SIZE_LO, GRID_MIN_SIZE_HI))
        .unwrap_or(GRID_MIN_SIZE_DEFAULT)
}

fn save_grid_min_size(v: f32) {
    let Some(path) = config_file("grid_min_size.txt") else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, format!("{:.0}\n", v.clamp(GRID_MIN_SIZE_LO, GRID_MIN_SIZE_HI)));
}

const SHOW_IMAGES_FILE: &str = "show_images.txt";
const SHOW_PDFS_FILE: &str = "show_pdfs.txt";
const SHOW_RAWS_FILE: &str = "show_raws.txt";

/// Drag-and-drop payload: one or more files dragged from the list or grid onto a folder.
struct DraggedFiles(Vec<PathBuf>);

/// The last delete or move, so it can be undone (Ctrl+Z or the notice).
enum Undo {
    /// Trashed; the files' full original paths.
    Trash(Vec<PathBuf>),
    /// Moved; `(from, to)` pairs.
    Move(Vec<(PathBuf, PathBuf)>),
}

/// Moves `file` to `dest` (rename, or copy then remove across
/// filesystems). Never overwrites: an existing `dest` is refused.
fn move_path(file: &Path, dest: &Path) -> Result<(), String> {
    if dest.symlink_metadata().is_ok() {
        return Err(format!("Not moved: {} already exists", dest.display()));
    }
    fs::rename(file, dest)
        .or_else(|_| {
            fs::copy(file, dest)?;
            fs::remove_file(file).inspect_err(|_| {
                let _ = fs::remove_file(dest);
            })
        })
        .map_err(|err| format!("Could not move {}: {err}", file.display()))
}

/// Puts the newest trashed copy of `original` back where it was. Refuses
/// if something now sits at that path.
fn restore_from_trash(original: &Path) -> Result<(), String> {
    let items = trash::os_limited::list().map_err(|e| format!("Could not read the trash: {e}"))?;
    let item = items
        .into_iter()
        .filter(|i| i.original_path() == original)
        .max_by_key(|i| i.time_deleted)
        .ok_or_else(|| format!("{} is no longer in the trash", original.display()))?;
    trash::os_limited::restore_all([item]).map_err(|e| match e {
        trash::Error::RestoreCollision { path, .. } => format!("Not restored: {} already exists", path.display()),
        e => format!("Could not restore {}: {e}", original.display()),
    })
}

/// Folders one level up from `dir`: its parent, then the parent's other
/// subfolders (the siblings), by name.
fn folders_above(dir: &Path, show_hidden: bool) -> Vec<PathBuf> {
    let Some(parent) = dir.parent() else { return Vec::new() };
    let mut siblings: Vec<PathBuf> = fs::read_dir(parent)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir() && p != dir && (show_hidden || !GeeqApp::is_hidden(p)))
                .collect()
        })
        .unwrap_or_default();
    siblings.sort_by_key(|p| p.file_name().unwrap_or_default().to_ascii_lowercase());
    std::iter::once(parent.to_path_buf()).chain(siblings).collect()
}

fn file_name_of(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string())
}

/// Frames sampled evenly across a video for its contact-sheet preview: the
/// midpoints of equal slices spanning the whole duration.
const VIDEO_PREVIEW_FRAMES: usize = 10;
/// Width the preview frames are scaled to by ffmpeg.
const VIDEO_FRAME_WIDTH: u32 = 480;
/// Concurrent ffmpeg processes extracting one video's preview frames.
const VIDEO_WORKERS: usize = 8;

#[derive(Clone, Copy)]
struct VideoInfo {
    duration: f64,
    width: u32,
    height: u32,
}

/// Duration and frame size of a video's first video stream, via ffprobe.
fn probe_video(path: &Path) -> Result<VideoInfo, String> {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .arg("stream=width,height:format=duration")
        .args(["-of", "default=nw=1"])
        .arg(path)
        .output()
        .map_err(|e| format!("ffprobe not available: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut info = VideoInfo { duration: 0.0, width: 0, height: 0 };
    for line in text.lines() {
        match line.split_once('=') {
            Some(("duration", v)) => info.duration = v.trim().parse().unwrap_or(0.0),
            Some(("width", v)) => info.width = v.trim().parse().unwrap_or(0),
            Some(("height", v)) => info.height = v.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    if info.width == 0 {
        return Err("No video stream found".to_string());
    }
    Ok(info)
}

/// One frame at `secs`, scaled to `width` wide. Input-side seeking jumps to
/// the nearest keyframe first, so this stays fast even deep into a file.
fn video_frame(path: &Path, secs: f64, width: u32) -> Result<ColorImage, String> {
    video_frame_vf(path, secs, &format!("scale={width}:-2"))
}

/// The same frame as `video_frame` at the video's own resolution, shrunk
/// only if a side is over `max_side` (the GPU's texture limit).
fn video_frame_full(path: &Path, secs: f64, max_side: usize) -> Result<ColorImage, String> {
    let vf = format!(
        "scale='min(iw,{max_side})':'min(ih,{max_side})':force_original_aspect_ratio=decrease"
    );
    video_frame_vf(path, secs, &vf)
}

fn video_frame_vf(path: &Path, secs: f64, vf: &str) -> Result<ColorImage, String> {
    let out = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-ss", &format!("{secs:.3}"), "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-an", "-sn", "-vf", vf])
        .args(["-f", "image2pipe", "-c:v", "ppm", "-"])
        .output()
        .map_err(|e| format!("ffmpeg not available: {e}"))?;
    let img = image::load_from_memory_with_format(&out.stdout, image::ImageFormat::Pnm)
        .map_err(|_| format!("No frame at {secs:.1}s"))?
        .to_rgba8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    Ok(ColorImage::from_rgba_unmultiplied([w, h], img.as_raw()))
}

/// A grid/clip-stack thumbnail for any listed file.
fn make_thumbnail(path: &Path) -> Option<ColorImage> {
    if is_video_file(path) {
        let info = probe_video(path).ok()?;
        return video_frame(path, info.duration * 0.1, THUMB_SIZE).ok();
    }
    // Render PDFs at thumbnail size instead of the full preview.
    let rgba = if is_pdf_file(path) {
        render_pdf_pages(path, THUMB_SIZE).ok()?
    } else {
        decode_to_rgba(path).ok()?
    };
    let thumb = image::DynamicImage::ImageRgba8(rgba).thumbnail(THUMB_SIZE, THUMB_SIZE).to_rgba8();
    let (w, h) = (thumb.width() as usize, thumb.height() as usize);
    Some(ColorImage::from_rgba_unmultiplied([w, h], thumb.as_raw()))
}

/// File size and last-modified timestamp read once from disk when a file is
/// opened, pre-formatted so drawing the info band does no filesystem or
/// timezone work per frame.
#[derive(Clone, Default)]
struct FileMeta {
    size: Option<String>,
    modified: Option<String>,
}

impl FileMeta {
    fn from_path(path: &Path) -> Self {
        match fs::metadata(path) {
            Ok(meta) => Self {
                size: Some(format_file_size(meta.len())),
                modified: meta.modified().ok().and_then(format_modified),
            },
            Err(_) => Self::default(),
        }
    }

    fn push_parts(&self, parts: &mut Vec<String>) {
        if let Some(size) = &self.size {
            parts.push(size.clone());
        }
        if let Some(modified) = &self.modified {
            parts.push(modified.clone());
        }
    }
}

fn format_file_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while unit + 1 < UNITS.len() && value >= 1023.5 {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 99.95 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn system_time_to_utc(time: std::time::SystemTime) -> Option<chrono::DateTime<chrono::Utc>> {
    let (secs, nanos) = match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (i64::try_from(d.as_secs()).ok()?, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let s = i64::try_from(d.as_secs()).ok()?;
            let neg = s.checked_neg()?;
            if d.subsec_nanos() == 0 {
                (neg, 0)
            } else {
                (neg.checked_sub(1)?, 1_000_000_000 - d.subsec_nanos())
            }
        }
    };
    chrono::DateTime::from_timestamp(secs, nanos)
}

fn format_modified(time: std::time::SystemTime) -> Option<String> {
    let utc = system_time_to_utc(time)?;
    Some(utc.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
}

fn format_image_header(
    name: &str,
    primary: &str,
    file_meta: &FileMeta,
    zoom: Option<f32>,
) -> String {
    let mut parts = vec![primary.to_string()];
    file_meta.push_parts(&mut parts);
    match zoom {
        Some(z) => format!("{name}  ({})  zoom {:.0}%", parts.join(", "), z * 100.0),
        None => format!("{name}  ({})", parts.join(", ")),
    }
}

fn format_video_header(name: &str, info: Option<VideoInfo>, file_meta: &FileMeta) -> String {
    let mut parts = Vec::new();
    if let Some(info) = info {
        parts.push(format!("{}x{}", info.width, info.height));
        parts.push(format!("{:.1} s", info.duration));
    }
    file_meta.push_parts(&mut parts);
    if parts.is_empty() {
        format!("🎬 {name}")
    } else {
        format!("🎬 {name}  ({})", parts.join(", "))
    }
}

/// The selected video: its probe info and the evenly spaced preview frames
/// as they stream in from the ffmpeg workers.
struct VideoView {
    path: PathBuf,
    file_meta: FileMeta,
    info: Option<VideoInfo>,
    frames: Vec<Option<TextureHandle>>,
    received: usize,
    /// Frames are being (or have been) extracted.
    loading: bool,
    error: Option<String>,
    /// A preview frame shown large instead of the contact sheet.
    enlarged: Option<usize>,
    /// Full-resolution copies of the enlarged frame and its neighbours,
    /// drawn over the preview once they land.
    full: HashMap<usize, TextureHandle>,
    full_pending: HashSet<usize>,
}

impl VideoView {
    fn expected(&self) -> usize {
        match self.info {
            Some(i) if i.duration > 0.0 => VIDEO_PREVIEW_FRAMES,
            Some(_) => 1,
            None => VIDEO_PREVIEW_FRAMES,
        }
    }

    fn frame_time(&self, index: usize) -> f64 {
        let d = self.info.map_or(0.0, |i| i.duration);
        d * (index as f64 + 0.5) / VIDEO_PREVIEW_FRAMES as f64
    }
}

enum VideoMsg {
    Info(u64, VideoInfo),
    Frame(u64, usize, ColorImage),
    Full(u64, usize, ColorImage),
    Error(u64, String),
}

struct Histogram {
    r: [u32; 256],
    g: [u32; 256],
    b: [u32; 256],
    max: u32,
}

impl Histogram {
    fn from_rgba(buf: &[u8]) -> Self {
        let mut r = [0u32; 256];
        let mut g = [0u32; 256];
        let mut b = [0u32; 256];

        // Sample rather than scanning every pixel on huge images, for responsiveness.
        let pixel_count = buf.len() / 4;
        let stride: usize = (pixel_count / 500_000).max(1);

        for i in (0..pixel_count).step_by(stride) {
            let px = i * 4;
            r[buf[px] as usize] += 1;
            g[buf[px + 1] as usize] += 1;
            b[buf[px + 2] as usize] += 1;
        }

        let max = r
            .iter()
            .chain(g.iter())
            .chain(b.iter())
            .copied()
            .max()
            .unwrap_or(1)
            .max(1);

        Self { r, g, b, max }
    }
}

/// Raw numeric shooting settings for the current photo, used to draw the
/// small radial overlay on top of the image. `None` fields (missing EXIF)
/// just drop that spoke from the plot.
#[derive(Clone, Copy, Default)]
struct RadialStats {
    focal_mm: Option<f32>,
    shutter_secs: Option<f32>,
    fstop: Option<f32>,
    iso: Option<f32>,
}

/// EXIF fields split into the handful most people actually look at (ISO,
/// shutter speed, f-stop, date) and everything else, so the UI can show the
/// key info up front and tuck the rest behind a collapsible section.
struct ExifInfo {
    /// Camera body ("Make Model") shown as the headline of the EXIF panel,
    /// since telling cameras apart matters more than any single setting.
    camera: Option<String>,
    key: Vec<(String, String)>,
    other: Vec<(String, String)>,
    radial: RadialStats,
}

/// An image load is split into independent pieces that each arrive on their
/// own schedule: the texture appears as soon as it's decoded rather than
/// waiting on the histogram or EXIF, which are computed in parallel on
/// background threads so the UI thread is never blocked by decoding.
struct LoadedImage {
    path: PathBuf,
    file_meta: FileMeta,
    texture: Option<TextureHandle>,
    size: egui::Vec2,
    exif: Option<ExifInfo>,
    histogram: Option<Histogram>,
    /// The decoded pixels before any looks, kept so the filter stack can be
    /// re-applied on the fly without re-reading the file.
    original: Option<Arc<image::RgbaImage>>,
    /// Animated GIFs: every decoded frame (with its delay in seconds), and
    /// the same frames rendered through the filter stack for playback.
    anim_src: Option<Arc<Vec<(image::RgbaImage, f64)>>>,
    anim: Option<Anim>,
}

struct Anim {
    frames: Vec<(Arc<ColorImage>, f64)>,
    index: usize,
    next_at: f64,
    paused: bool,
}

/// Decoded frames above this many bytes of RGBA are dropped, so a huge GIF
/// plays truncated instead of exhausting memory.
const ANIM_BYTE_BUDGET: usize = 512 << 20;

/// Texture/Histogram/Original carry the filter revision they were rendered
/// for; results from a superseded filter stack are dropped.
enum LoadMsg {
    Texture(u64, u64, PathBuf, ColorImage),
    Histogram(u64, u64, PathBuf, Histogram),
    Original(u64, u64, PathBuf, Arc<image::RgbaImage>),
    AnimSource(u64, u64, PathBuf, Arc<Vec<(image::RgbaImage, f64)>>),
    Frames(u64, u64, PathBuf, Vec<(ColorImage, f64)>),
    Exif(u64, PathBuf, ExifInfo),
    Error(u64, String),
}

const NAV_INITIAL_DELAY: f64 = 0.25;
const NAV_REPEAT_INTERVAL: f64 = 0.03;
const ZOOM_MIN: f32 = 1.0;
/// Longest edge of a decoded thumbnail (grid cells).
const THUMB_SIZE: u32 = 384;
/// Thumbnails decode on a small fixed pool so opening the grid on a big
/// folder doesn't spawn a thread per image.
const THUMB_WORKERS: usize = 4;
const GRID_MIN_SIZE_LO: f32 = 64.0;
const GRID_MIN_SIZE_HI: f32 = 512.0;
const GRID_MIN_SIZE_DEFAULT: f32 = 160.0;
const GRID_GAP: f32 = 2.0;
const GRID_PAD: f32 = 2.0;
const GRID_LABEL_H: f32 = 16.0;

/// Chooses `(cols, cell_size)` for `count` items inside `(avail_w, avail_h)`
/// so each photo is at least `min_size` on its limiting side (when the
/// viewport allows) while using as much of the full view space as possible:
/// - If all `count` items fit on screen without scrolling at `>= min_size`,
///   picks the `(cols, rows)` layout maximizing the limiting photo dimension
///   (breaking ties by fewest empty slots, then largest cell area) and fills
///   both the full width and full height.
/// - Otherwise packs the maximum number of columns that keep `cell_w >= min_size`
///   and stretches `cell_w` across 100% of `avail_w` (with square photo height).
fn compute_grid_layout(
    avail_w: f32,
    avail_h: f32,
    count: usize,
    min_size: f32,
    label_h: f32,
    gap: f32,
) -> (usize, egui::Vec2) {
    let avail_w = avail_w.max(1.0);
    let avail_h = avail_h.max(1.0);
    let min_size = min_size.max(1.0);
    if count == 0 {
        return (1, egui::vec2(avail_w.floor().max(1.0), min_size + label_h));
    }

    let max_cols = (((avail_w + gap) / (min_size + gap)).floor() as usize).max(1).min(count);

    // First try fitting every file on screen with no scrolling, maximizing
    // photo size and filling the entire width & height.
    let mut best_fit: Option<(usize, egui::Vec2, f32, usize, f32)> = None;
    for cols in 1..=max_cols {
        let rows = count.div_ceil(cols);
        let cell_w = ((avail_w - (cols as f32 - 1.0) * gap) / cols as f32).floor().max(1.0);
        let cell_h = ((avail_h - (rows as f32 - 1.0) * gap) / rows as f32).floor().max(1.0);
        let photo_h = cell_h - label_h;
        if cell_w >= min_size && photo_h >= min_size {
            let limiting = cell_w.min(photo_h);
            let empty = cols * rows - count;
            let area = cell_w * photo_h;
            let better = match best_fit {
                None => true,
                Some((_, _, best_lim, best_empty, best_area)) => {
                    limiting > best_lim
                        || (limiting == best_lim && empty < best_empty)
                        || (limiting == best_lim && empty == best_empty && area > best_area)
                }
            };
            if better {
                best_fit = Some((cols, egui::vec2(cell_w, cell_h), limiting, empty, area));
            }
        }
    }
    if let Some((cols, cell, _, _, _)) = best_fit {
        return (cols, cell);
    }

    // Scrollable grid: pack max_cols across the full width with zero right margin waste.
    let cols = max_cols;
    let cell_w = ((avail_w - (cols as f32 - 1.0) * gap) / cols as f32).floor().max(1.0);
    (cols, egui::vec2(cell_w, cell_w + label_h))
}
const ZOOM_MAX: f32 = 8.0;
const ZOOM_KEY_STEP: f32 = 1.25;
/// Pixel-delta wheel travel (points) that advances one photo. Wayland often
/// reports a wheel notch as ~15 px rather than a line, so this must stay
/// below one notch; trackpads accumulate to it.
const WHEEL_STEP: f32 = 10.0;
/// Longest edge of the on-screen texture. Larger photos are downscaled for
/// display, since a texture past the GPU's limit silently renders nothing.
const DISPLAY_MAX_SIDE: u32 = 8192;

/// Remembers which spot on the image was under the mouse when a Ctrl+scroll
/// zoom started, so multi-frame smooth zooming stays locked onto that spot
/// even while crossing from letterboxed (< viewport) to scrollable (> viewport).
struct ZoomAnchor {
    pointer: egui::Pos2,
    fraction: egui::Vec2,
    avail: egui::Vec2,
    rotation: u8,
}

struct GeeqApp {
    /// Drags files out to other apps (Wayland only; `None` elsewhere).
    drag_out: Option<dragout::DragOut>,
    /// The picture pane's rect on the last frame it was drawn, so a press
    /// on the picture can start a drag of the file it shows.
    picture_rect: Option<egui::Rect>,
    /// The file a press on the picture would drag out, until it lets go.
    picture_press: Option<PathBuf>,
    /// This press already handed its drag to another app.
    drag_out_started: bool,
    /// Tell egui the button went up: once another app has the drag, the
    /// real release never reaches geeq.
    release_after_drag_out: bool,
    /// kgallery: the folder's videos in a looping NxN grid (`K`, or `--kgallery`).
    kgallery: Option<kgallery::KGallery>,
    /// Open kgallery on the first frame (`--kgallery`).
    kgallery_at_start: bool,
    current_dir: PathBuf,
    path_input: String,
    subdirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
    selected_file: Option<PathBuf>,
    selected_index: Option<usize>,
    /// Multi-selected files in the current folder (empty during normal
    /// single-file browsing). Label, move, trash, drag and send act on all
    /// of these together when non-empty.
    multi_selected: HashSet<PathBuf>,
    /// Anchor index for Shift+Click and Shift+Arrow range selection.
    selection_anchor: Option<usize>,
    loaded: Option<LoadedImage>,
    error: Option<String>,
    nav_held_key: Option<egui::Key>,
    nav_next_repeat_at: f64,
    show_options: bool,
    show_hidden_folders: bool,
    show_hidden: bool,
    show_info_panel: bool,
    zoom: f32,
    /// Scroll the image pane back to its origin on the next frame (set
    /// whenever a new image loads, so it never opens scrolled off-screen).
    image_scroll_reset: bool,
    /// The `ScrollArea`'s real offset from the last frame (`output.state.offset`).
    image_scroll_offset: egui::Vec2,
    /// The `ScrollArea`'s real persistent `Id` (`output.id`), used to cancel
    /// lingering drag momentum when zooming.
    image_scroll_id: Option<egui::Id>,
    /// Locked cursor target during a stationary Ctrl+scroll zoom gesture.
    zoom_anchor: Option<ZoomAnchor>,
    /// Mouse-wheel travel over the image not yet turned into a photo step,
    /// so trackpads (many small deltas) and wheels (one big one) both work.
    wheel_accum: f32,
    /// Display-only rotation, in quarter turns clockwise (0..=3). Does not
    /// touch the file on disk.
    rotation: u8,
    /// Numbered label groups 0-4 (index = group number). Group 0 is always
    /// loaded into the clipboard; groups 1-4 copy from the bottom bar.
    tags: [Vec<PathBuf>; TAG_COUNT],
    /// Per tagged file, its groups as "[0,3]", for the caption and plain text.
    tag_marks: HashMap<PathBuf, String>,
    /// Per tagged file, its sorted group indices, for color-coded badges.
    tag_lists: HashMap<PathBuf, Vec<usize>>,
    /// The raw pull in flight, and the outcome line of the last one.
    tag_pull: Option<TagPull>,
    tag_status: String,
    /// Looks exported from snaplite, and the live filter mode that applies
    /// them to whatever image is shown.
    looks_lib: Vec<looks::Look>,
    looks_path: Option<PathBuf>,
    looks_error: Option<String>,
    filter_mode: bool,
    /// Indices into `looks_lib`, in the order they were switched on; looks
    /// are applied in this order, each to the previous one's output.
    active_looks: Vec<usize>,
    /// Fullscreen slideshow ("screensaver") mode: cycles through the folder
    /// with whatever filters are currently selected.
    slideshow: bool,
    slideshow_interval: f32,
    slideshow_shuffle: bool,
    slideshow_next_at: f64,
    slideshow_shown: Option<PathBuf>,
    slideshow_shown_at: f64,
    /// The previous image, drawn until the next one has decoded so the
    /// screen doesn't flash black between slides.
    slideshow_hold: Option<(TextureHandle, egui::Vec2)>,
    rng_state: u64,
    /// Bumped whenever the filter stack changes.
    filter_rev: u64,
    /// A re-filter is running in the background.
    filtering: bool,
    generation: u64,
    load_tx: mpsc::Sender<LoadMsg>,
    load_rx: mpsc::Receiver<LoadMsg>,
    /// Exposure-triangle points for every image in the current folder,
    /// scanned from EXIF headers in the background (no decoding).
    exposure_points: Vec<ExposurePoint>,
    /// Sharpness (Laplacian variance) for every image in the current folder,
    /// scanned from thumbnail decodes in the background.
    sharpness_points: Vec<SharpnessPoint>,
    dir_generation: u64,
    exposure_tx: mpsc::Sender<(u64, Vec<ExposurePoint>)>,
    exposure_rx: mpsc::Receiver<(u64, Vec<ExposurePoint>)>,
    sharpness_tx: mpsc::Sender<(u64, Vec<SharpnessPoint>)>,
    sharpness_rx: mpsc::Receiver<(u64, Vec<SharpnessPoint>)>,
    /// How many operations (viewing/rotating/clipping a file) have happened
    /// in each directory, persisted across runs so "recent" is meaningful.
    dir_activity: HashMap<PathBuf, u32>,
    /// Small thumbnails for the clip-stack popup, decoded in the background
    /// and cached so re-adding/toggling a file doesn't re-decode it.
    thumbnail_cache: HashMap<PathBuf, TextureHandle>,
    thumbnail_pending: HashSet<PathBuf>,
    thumb_rx: mpsc::Receiver<(PathBuf, ColorImage)>,
    /// Work queue for the thumbnail pool. Each job carries the folder
    /// generation it was requested under (0 = always decode); workers skip
    /// jobs from a folder that has since been navigated away from.
    thumb_jobs: mpsc::Sender<(u64, PathBuf)>,
    thumb_gen: Arc<AtomicU64>,
    /// Thumbnail grid of the whole folder in place of the single-image view.
    grid_mode: bool,
    /// Compact UI: the picture fills the window and everything else is
    /// reached through the right-click radial menu. Off is the full layout.
    /// geeq and cgeeq start compact, pgeeq full.
    compact: bool,
    /// Persisted setting: open in grid mode.
    start_in_grid: bool,
    /// Left folder/file panel: shut at start only for cgeeq; always on in
    /// the full UI.
    show_nav_panel: bool,
    /// Where the right-click radial menu is open, if it is (clamped to screen).
    radial: Option<egui::Pos2>,
    /// Exact pointer position where the opening right press happened, so
    /// edge-clamping never looks like pointer movement.
    radial_press_pos: egui::Pos2,
    /// Whether the pointer has been inside the center dead zone during the
    /// current hold (true at open unless the menu had to clamp off-center).
    radial_entered_center: bool,
    /// True only on the initial right-press that opened the file-list radial,
    /// so a quick press+release toggles group 0 (clipboard).
    radial_quick_eligible: bool,
    /// The right button that opened the radial menu is still down:
    /// releasing it picks the slot under the pointer (or group 0 on a quick
    /// right-click in the file list).
    radial_held: bool,
    /// The held pointer has moved past the drag dead zone from `radial_press_pos`.
    radial_moved: bool,
    /// The radial shows the file/grid wheel (inner numbered groups 0-4,
    /// far Move arc, and Delete when `radial_allow_delete` is true) instead
    /// of the picture view options.
    radial_numbers: bool,
    /// Whether the far-left Delete arc is enabled on the open file radial
    /// (true only from the file list, never on the picture or the grid).
    radial_allow_delete: bool,
    /// When the radial menu opened (or its hold began), for quick-click detection.
    radial_opened_at: f64,
    /// The file the wheel acts on: the right-clicked file list row or grid
    /// cell. `None` means the selected file(s).
    radial_file: Option<PathBuf>,
    /// The pointer went out to the far Move slot: the folder picker is
    /// open, at this point.
    radial_move: Option<egui::Pos2>,
    /// Folders one level up from the current one, cached per folder.
    folders_above: Option<(PathBuf, Vec<PathBuf>)>,
    /// Delete was picked: the file(s), and where the pointer was, until the
    /// confirm is answered.
    confirm_delete: Option<(Vec<PathBuf>, egui::Pos2)>,
    /// The last delete/move result line, and how to undo it.
    notice: Option<String>,
    undo: Option<Undo>,
    /// Last measured height of the bottom selection/groups bar so `show_notice`
    /// floats cleanly above it even when wrapped onto multiple lines.
    groups_bar_h: f32,
    /// Columns in the grid as last laid out, so Up/Down can move by a row.
    grid_cols: usize,
    /// Minimum size (px) of each photo in the thumbnail grid; layout optimizes
    /// cell size above this floor to fill the full view space.
    grid_min_size: f32,
    /// Show filenames beneath thumbnails in the grid (off by default).
    grid_show_names: bool,
    /// Scroll the grid to the selected cell on the next frame.
    grid_scroll_pending: bool,
    /// Scroll the file list to the selected row on the next frame.
    list_scroll_pending: bool,
    /// Folder-wide exposure/sharpness plots along the bottom.
    show_dir_stats: bool,
    video_listing: VideoListing,
    /// Which non-video filetypes are listed (the Types matrix dropdown).
    show_images: bool,
    show_pdfs: bool,
    show_raws: bool,
    sort_by: SortBy,
    group_by: GroupBy,
    /// Group label for each entry in `files` when `group_by != GroupBy::None`.
    file_groups: Vec<String>,
    video: Option<VideoView>,
    video_tx: mpsc::Sender<VideoMsg>,
    video_rx: mpsc::Receiver<VideoMsg>,
    /// Generation the preview workers check so a superseded video stops
    /// spawning ffmpeg processes (and preloading stops for a file left).
    video_gen: Arc<AtomicU64>,
    /// Decoded originals of the shown file and its neighbours, filled in
    /// the background after each load so stepping to the next file skips
    /// the decode.
    preloaded: Arc<Mutex<HashMap<PathBuf, Arc<image::RgbaImage>>>>,
    /// Page height the shown PDF is rendered at, and a sharper height
    /// wanted since when (rendered once the zoom holds still).
    pdf_height: u32,
    pdf_want: Option<(u32, f64)>,
}

impl GeeqApp {
    /// kgallery on the videos of the folder being browsed.
    fn open_kgallery(&mut self, ctx: &egui::Context) {
        let mut files: Vec<PathBuf> = fs::read_dir(&self.current_dir)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| is_video_file(p)).collect())
            .unwrap_or_default();
        files.sort();
        match kgallery::KGallery::new(ctx, self.current_dir.clone(), files) {
            Some(g) => self.kgallery = Some(g),
            None => self.error = Some(format!("No videos in {}", self.current_dir.display())),
        }
    }

    fn new(start_path: Option<PathBuf>, video_mode: bool, launch: &str) -> Self {
        let kgallery_at_start = std::env::args().any(|a| a == "--kgallery");
        let photo = launch == "pgeeq";
        let start_path = start_path.map(|p| fs::canonicalize(&p).unwrap_or(p));
        let start_file = start_path.clone().filter(|p| p.is_file());
        let start_dir = start_path
            .and_then(|p| {
                let p = fs::canonicalize(&p).unwrap_or(p);
                if p.is_dir() {
                    Some(p)
                } else {
                    p.parent().map(PathBuf::from)
                }
            })
            // No argument: the directory geeq was launched from.
            .or_else(|| std::env::current_dir().ok())
            .or_else(|| std::env::var("HOME").ok().map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));

        let (load_tx, load_rx) = mpsc::channel();
        let (exposure_tx, exposure_rx) = mpsc::channel();
        let (sharpness_tx, sharpness_rx) = mpsc::channel();
        let (thumb_tx, thumb_rx) = mpsc::channel();
        let (thumb_jobs, thumb_job_rx) = mpsc::channel::<(u64, PathBuf)>();
        let thumb_gen = Arc::new(AtomicU64::new(0));
        let thumb_job_rx = Arc::new(Mutex::new(thumb_job_rx));
        for _ in 0..THUMB_WORKERS {
            let jobs = Arc::clone(&thumb_job_rx);
            let tx = thumb_tx.clone();
            let gen = Arc::clone(&thumb_gen);
            thread::spawn(move || loop {
                let job = jobs.lock().unwrap().recv();
                let Ok((job_gen, path)) = job else { return };
                if job_gen != 0 && job_gen != gen.load(Ordering::Relaxed) {
                    continue;
                }
                if let Some(color_image) = make_thumbnail(&path) {
                    let _ = tx.send((path, color_image));
                }
            });
        }
        let start_in_grid = load_start_in_grid();
        let (video_tx, video_rx) = mpsc::channel();

        let mut app = Self {
            drag_out: None,
            picture_rect: None,
            picture_press: None,
            drag_out_started: false,
            release_after_drag_out: false,
            kgallery: None,
            kgallery_at_start,
            current_dir: start_dir.clone(),
            path_input: start_dir.display().to_string(),
            subdirs: Vec::new(),
            files: Vec::new(),
            selected_file: None,
            selected_index: None,
            multi_selected: HashSet::new(),
            selection_anchor: None,
            loaded: None,
            error: None,
            nav_held_key: None,
            nav_next_repeat_at: 0.0,
            show_options: false,
            show_hidden_folders: load_show_hidden_folders(),
            show_hidden: false,
            show_info_panel: photo,
            zoom: 1.0,
            image_scroll_reset: true,
            image_scroll_offset: egui::Vec2::ZERO,
            image_scroll_id: None,
            zoom_anchor: None,
            wheel_accum: 0.0,
            rotation: 0,
            tags: Default::default(),
            tag_marks: HashMap::new(),
            tag_lists: HashMap::new(),
            tag_pull: None,
            tag_status: String::new(),
            looks_lib: Vec::new(),
            looks_path: None,
            looks_error: None,
            filter_mode: false,
            active_looks: Vec::new(),
            slideshow: false,
            slideshow_interval: 7.0,
            slideshow_shuffle: false,
            slideshow_next_at: f64::INFINITY,
            slideshow_shown: None,
            slideshow_shown_at: 0.0,
            slideshow_hold: None,
            rng_state: 0x2545_F491_4F6C_DD1D,
            filter_rev: 0,
            filtering: false,
            generation: 0,
            load_tx,
            load_rx,
            exposure_points: Vec::new(),
            sharpness_points: Vec::new(),
            dir_generation: 0,
            exposure_tx,
            exposure_rx,
            sharpness_tx,
            sharpness_rx,
            dir_activity: load_dir_activity(),
            thumbnail_cache: HashMap::new(),
            thumbnail_pending: HashSet::new(),
            thumb_rx,
            thumb_jobs,
            thumb_gen,
            grid_mode: start_in_grid,
            compact: !photo,
            start_in_grid,
            show_nav_panel: launch != "cgeeq",
            radial: None,
            radial_press_pos: egui::Pos2::ZERO,
            radial_entered_center: false,
            radial_quick_eligible: false,
            radial_held: false,
            radial_moved: false,
            radial_numbers: false,
            radial_allow_delete: false,
            radial_opened_at: 0.0,
            radial_file: None,
            radial_move: None,
            folders_above: None,
            confirm_delete: None,
            notice: None,
            undo: None,
            groups_bar_h: 36.0,
            grid_cols: 1,
            grid_min_size: load_grid_min_size(),
            grid_show_names: false,
            grid_scroll_pending: true,
            list_scroll_pending: false,
            show_dir_stats: photo,
            video_listing: if video_mode { VideoListing::Load } else { load_video_listing() },
            show_images: if video_mode { false } else { load_shown(SHOW_IMAGES_FILE) },
            show_pdfs: if video_mode { false } else { load_shown(SHOW_PDFS_FILE) },
            show_raws: if video_mode { false } else { load_shown(SHOW_RAWS_FILE) },
            sort_by: load_sort_by(),
            group_by: load_group_by(),
            file_groups: Vec::new(),
            video: None,
            video_tx,
            video_rx,
            video_gen: Arc::new(AtomicU64::new(0)),
            preloaded: Arc::new(Mutex::new(HashMap::new())),
            pdf_height: PDF_PREVIEW_HEIGHT,
            pdf_want: None,
        };
        if let Some(path) = looks_path_file()
            .and_then(|f| fs::read_to_string(f).ok())
            .map(|t| PathBuf::from(t.trim()))
        {
            app.load_looks_file(path, false);
        }
        app.refresh_dir();
        // Launched on a specific file: open that one rather than the top photo.
        if let Some(idx) = start_file.and_then(|f| app.files.iter().position(|p| *p == f)) {
            app.open_index(idx);
        }
        app
    }

    /// Records one operation against the current directory and persists the
    /// updated weights immediately (cheap: only called on user actions, and
    /// the file is small).
    fn record_activity(&mut self) {
        *self.dir_activity.entry(self.current_dir.clone()).or_insert(0) += 1;
        save_dir_activity(&self.dir_activity);
    }

    /// Collapses the most-active directories down to a handful of "favorite"
    /// parent folders: each favorite is the closest common ancestor of a
    /// cluster of frequently-visited directories, so one click lands as
    /// close as possible to wherever activity is concentrated, rather than
    /// listing every visited leaf folder individually.
    fn compute_favorites(&self) -> Vec<(PathBuf, u32, usize)> {
        const MAX_SOURCE_DIRS: usize = 20;
        const TARGET_COUNT: usize = 8;
        const MAX_CLIMB: usize = 2;

        let mut clusters: Vec<(PathBuf, u32, usize)> = self
            .dir_activity
            .iter()
            .map(|(p, &w)| (p.clone(), w, 1usize))
            .collect();
        clusters.sort_by(|a, b| b.1.cmp(&a.1));
        clusters.truncate(MAX_SOURCE_DIRS);

        while clusters.len() > TARGET_COUNT {
            let mut best: Option<(usize, usize, PathBuf, usize)> = None;
            for i in 0..clusters.len() {
                for j in (i + 1)..clusters.len() {
                    let a = &clusters[i].0;
                    let b = &clusters[j].0;
                    let ancestor = common_ancestor_path(a, b);
                    let depth = ancestor.components().count();
                    if depth == 0 {
                        continue;
                    }
                    let min_depth = a.components().count().min(b.components().count());
                    if min_depth.saturating_sub(depth) > MAX_CLIMB {
                        continue;
                    }
                    if best.as_ref().map(|(_, _, _, d)| depth > *d).unwrap_or(true) {
                        best = Some((i, j, ancestor, depth));
                    }
                }
            }
            match best {
                Some((i, j, ancestor, _)) => {
                    let (_, wj, cj) = clusters.remove(j);
                    let (_, wi, ci) = clusters.remove(i);
                    clusters.push((ancestor, wi + wj, ci + cj));
                }
                None => break,
            }
        }

        clusters.sort_by(|a, b| b.1.cmp(&a.1));
        clusters.truncate(TARGET_COUNT);
        clusters
    }

    fn is_hidden(path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with('.'))
            .unwrap_or(false)
    }

    fn lists_file(&self, path: &Path) -> bool {
        if is_pdf_file(path) {
            return self.show_pdfs;
        }
        if is_raw_file(path) {
            return self.show_raws;
        }
        if is_video_file(path) {
            return self.video_listing != VideoListing::Hide;
        }
        self.show_images && has_extension(path, IMAGE_EXTENSIONS)
    }

    /// True when only videos are shown (no images, raws, or PDFs).
    fn is_video_only(&self) -> bool {
        !self.show_images && !self.show_raws && !self.show_pdfs && self.video_listing != VideoListing::Hide
    }

    /// Video previews (grid thumbnails and frame sheets) are decoded.
    fn loads_videos(&self) -> bool {
        self.video_listing == VideoListing::Load
    }

    /// Re-lists the current directory's contents without touching the
    /// current selection (used when toggling the "show hidden" option).
    fn rescan_dir(&mut self) {
        self.folders_above = None;
        self.subdirs.clear();
        self.files.clear();
        self.error = None;

        let entries = match fs::read_dir(&self.current_dir) {
            Ok(e) => e,
            Err(err) => {
                self.error = Some(format!("Cannot read directory: {err}"));
                return;
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            let hidden = Self::is_hidden(&path);
            if path.is_dir() {
                if !hidden || self.show_hidden_folders {
                    self.subdirs.push(path);
                }
            } else if (!hidden || self.show_hidden) && self.lists_file(&path) {
                self.files.push(path);
            }
        }

        self.subdirs
            .sort_by_key(|p| p.file_name().unwrap_or_default().to_ascii_lowercase());
        self.files
            .sort_by_key(|p| p.file_name().unwrap_or_default().to_ascii_lowercase());
        // Stable sorts, so equal times/sizes stay in name order.
        match self.sort_by {
            SortBy::Name => {}
            SortBy::Time => self.files.sort_by_cached_key(|p| {
                std::cmp::Reverse(fs::metadata(p).and_then(|m| m.modified()).ok())
            }),
            SortBy::Size => self.files.sort_by_cached_key(|p| {
                std::cmp::Reverse(fs::metadata(p).map(|m| m.len()).unwrap_or(0))
            }),
        }
        self.file_groups.clear();
        if self.group_by != GroupBy::None {
            let group_by = self.group_by;
            let mut keyed: Vec<(Option<(i32, u32)>, String, PathBuf)> = self
                .files
                .drain(..)
                .map(|p| {
                    let (key, label) = file_group_key(&p, group_by);
                    (key, label, p)
                })
                .collect();
            // Stable sort by newest group first (unknown date last), keeping
            // the active sort_by order inside each group.
            keyed.sort_by(|a, b| b.0.cmp(&a.0));
            self.files.reserve(keyed.len());
            self.file_groups.reserve(keyed.len());
            for (_, label, path) in keyed {
                self.files.push(path);
                self.file_groups.push(label);
            }
        }

        self.path_input = self.current_dir.display().to_string();

        // The previously selected file may have been filtered out (or its
        // position shifted); re-resolve rather than blindly keeping the index.
        self.selected_index = self
            .selected_file
            .as_ref()
            .and_then(|selected| self.files.iter().position(|f| f == selected));
        if !self.multi_selected.is_empty() {
            let listed: HashSet<&PathBuf> = self.files.iter().collect();
            self.multi_selected.retain(|p| listed.contains(p));
        }
        if let Some(anchor) = self.selection_anchor {
            if self.files.is_empty() {
                self.selection_anchor = None;
            } else if anchor >= self.files.len() {
                self.selection_anchor = Some(self.files.len() - 1);
            }
        }
        if let Some(loaded) = &mut self.loaded {
            loaded.file_meta = FileMeta::from_path(&loaded.path);
        }
        if let Some(video) = &mut self.video {
            video.file_meta = FileMeta::from_path(&video.path);
        }
    }

    fn refresh_dir(&mut self) {
        self.selected_index = None;
        self.selected_file = None;
        self.multi_selected.clear();
        self.selection_anchor = None;
        self.loaded = None;
        self.video = None;
        self.generation += 1;
        self.video_gen.store(self.generation, Ordering::Relaxed);
        self.rescan_dir();
        self.spawn_dir_scans();
        // Pending thumbnails for the old folder are dropped by the workers.
        self.thumb_gen.fetch_add(1, Ordering::Relaxed);
        self.thumbnail_pending.clear();
        self.grid_scroll_pending = true;
        // Every folder opens on its top photo.
        if !self.files.is_empty() {
            self.open_index(0);
        }
    }

    /// Scans every image in the current folder in the background: exposure
    /// EXIF fields (header-only, cheap) and sharpness (needs a thumbnail
    /// decode, heavier). Both runs share one generation number so navigating
    /// away cancels (ignores the results of) both consistently.
    fn spawn_dir_scans(&mut self) {
        self.dir_generation += 1;
        self.exposure_points.clear();
        self.sharpness_points.clear();
        let gen = self.dir_generation;
        // Documents have no exposure and their sharpness means nothing.
        let images: Vec<PathBuf> =
            self.files.iter().filter(|p| is_image_file(p) && !is_pdf_file(p)).cloned().collect();

        let exposure_files = images.clone();
        let exposure_tx = self.exposure_tx.clone();
        thread::spawn(move || {
            let points: Vec<ExposurePoint> =
                exposure_files.iter().filter_map(|p| read_exposure_point(p)).collect();
            let _ = exposure_tx.send((gen, points));
        });

        let sharpness_files = images;
        let sharpness_tx = self.sharpness_tx.clone();
        thread::spawn(move || {
            let points: Vec<SharpnessPoint> = sharpness_files
                .iter()
                .filter_map(|p| {
                    let score = compute_sharpness(p)?;
                    Some(SharpnessPoint { path: p.clone(), score })
                })
                .collect();
            let _ = sharpness_tx.send((gen, points));
        });
    }

    /// Folders one level up (parent, then siblings), cached per folder.
    fn up_folders(&mut self) -> Vec<PathBuf> {
        if self.folders_above.as_ref().is_none_or(|(dir, _)| *dir != self.current_dir) {
            let list = folders_above(&self.current_dir, self.show_hidden_folders);
            self.folders_above = Some((self.current_dir.clone(), list));
        }
        self.folders_above.as_ref().map(|(_, l)| l.clone()).unwrap_or_default()
    }

    fn navigate_to(&mut self, dir: PathBuf) {
        self.current_dir = dir;
        self.refresh_dir();
    }

    fn navigate_up(&mut self) {
        if let Some(parent) = self.current_dir.parent() {
            self.navigate_to(parent.to_path_buf());
        }
    }

    fn select_index(&mut self, index: usize) {
        if self.open_index(index) {
            self.record_activity();
        }
    }

    /// Selects and loads a file without counting it as user activity (used
    /// when a folder opens on its top photo).
    fn open_index(&mut self, index: usize) -> bool {
        let Some(path) = self.files.get(index).cloned() else { return false };
        self.selected_index = Some(index);
        self.selected_file = Some(path.clone());
        if is_video_file(&path) {
            self.open_video(path);
        } else {
            self.spawn_load(path);
        }
        true
    }

    /// Shows a video; its preview frames are extracted only if videos load
    /// (or later via the view's "Load preview" button).
    fn open_video(&mut self, path: PathBuf) {
        self.error = None;
        self.loaded = None;
        self.generation += 1;
        self.video_gen.store(self.generation, Ordering::Relaxed);
        let file_meta = FileMeta::from_path(&path);
        self.video = Some(VideoView {
            path,
            file_meta,
            info: None,
            frames: vec![None; VIDEO_PREVIEW_FRAMES],
            received: 0,
            loading: false,
            error: None,
            enlarged: None,
            full: HashMap::new(),
            full_pending: HashSet::new(),
        });
        if self.loads_videos() {
            self.load_video_preview();
        }
    }

    /// Probes the selected video, then pulls its preview frames on a few
    /// parallel ffmpeg workers; each frame is sent back as it lands.
    fn load_video_preview(&mut self) {
        let Some(video) = &mut self.video else { return };
        if video.loading {
            return;
        }
        video.loading = true;
        let gen = self.generation;
        let path = video.path.clone();
        let tx = self.video_tx.clone();
        let current = Arc::clone(&self.video_gen);
        thread::spawn(move || {
            let info = match probe_video(&path) {
                Ok(info) => info,
                Err(err) => {
                    let _ = tx.send(VideoMsg::Error(gen, err));
                    return;
                }
            };
            let _ = tx.send(VideoMsg::Info(gen, info));
            let count = if info.duration > 0.0 { VIDEO_PREVIEW_FRAMES } else { 1 };
            let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            for _ in 0..VIDEO_WORKERS.min(count) {
                let (tx, path, next, current) =
                    (tx.clone(), path.clone(), Arc::clone(&next), Arc::clone(&current));
                thread::spawn(move || loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= count || current.load(Ordering::Relaxed) != gen {
                        return;
                    }
                    let secs = info.duration * (i as f64 + 0.5) / VIDEO_PREVIEW_FRAMES as f64;
                    if let Ok(frame) = video_frame(&path, secs, VIDEO_FRAME_WIDTH) {
                        let _ = tx.send(VideoMsg::Frame(gen, i, frame));
                    }
                });
            }
        });
    }

    /// Multi-selected files in the current folder's display order.
    fn selected_files_ordered(&self) -> Vec<PathBuf> {
        if self.multi_selected.is_empty() {
            return Vec::new();
        }
        self.files
            .iter()
            .filter(|p| self.multi_selected.contains(*p))
            .cloned()
            .collect()
    }

    /// The file(s) that keyboard shortcuts and batch actions currently target:
    /// all multi-selected files when any are selected, otherwise the open file.
    fn active_targets(&self) -> Vec<PathBuf> {
        if !self.multi_selected.is_empty() {
            let ordered = self.selected_files_ordered();
            if !ordered.is_empty() {
                return ordered;
            }
        }
        self.selected_file.iter().cloned().collect()
    }

    /// Files carried when dragging `file` (all multi-selected files if `file`
    /// is part of the selection, otherwise just `file`).
    fn drag_payload_for(&self, file: &Path) -> Vec<PathBuf> {
        if self.multi_selected.contains(file) {
            let ordered = self.selected_files_ordered();
            if !ordered.is_empty() {
                return ordered;
            }
        }
        vec![file.to_path_buf()]
    }

    fn clear_multi_selection(&mut self) {
        self.multi_selected.clear();
    }

    fn select_all_files(&mut self) {
        self.multi_selected.clear();
        for p in &self.files {
            self.multi_selected.insert(p.clone());
        }
        if self.selection_anchor.is_none() && !self.files.is_empty() {
            self.selection_anchor = self.selected_index.or(Some(0));
        }
    }

    /// Selects every file in the current folder that belongs to label group `tag`.
    fn select_group_in_folder(&mut self, tag: usize) {
        let group: HashSet<&PathBuf> = self.tags[tag].iter().collect();
        self.multi_selected.clear();
        let mut first_idx = None;
        for (i, p) in self.files.iter().enumerate() {
            if group.contains(p) {
                self.multi_selected.insert(p.clone());
                if first_idx.is_none() {
                    first_idx = Some(i);
                }
            }
        }
        if let Some(i) = first_idx {
            self.selection_anchor = Some(i);
            self.select_index(i);
            self.list_scroll_pending = true;
            self.grid_scroll_pending = true;
        }
    }

    /// Toggles `self.files[idx]` in `multi_selected` and updates focus/anchor.
    /// When `seed_current` is true (file-list Ctrl+Click) and no multi-selection
    /// exists yet, the currently open file is included first so Click A then
    /// Ctrl+Click B selects both A and B.
    fn toggle_multi_select(&mut self, idx: usize, seed_current: bool) {
        let Some(path) = self.files.get(idx).cloned() else { return };
        if seed_current && self.multi_selected.is_empty() {
            if let Some(cur) = self.selected_file.clone() {
                if cur != path && self.files.contains(&cur) {
                    self.multi_selected.insert(cur);
                }
            }
        }
        if !self.multi_selected.remove(&path) {
            self.multi_selected.insert(path);
        }
        self.selection_anchor = Some(idx);
        if self.selected_index != Some(idx) {
            self.select_index(idx);
        }
    }

    /// Selects the contiguous range between `selection_anchor` and `idx`.
    /// When `additive` is true (Ctrl+Shift+Click), unions with existing selection.
    fn select_range_to(&mut self, idx: usize, additive: bool) {
        if idx >= self.files.len() {
            return;
        }
        let anchor = self
            .selection_anchor
            .or(self.selected_index)
            .unwrap_or(idx)
            .min(self.files.len().saturating_sub(1));
        self.selection_anchor = Some(anchor);
        if !additive {
            self.multi_selected.clear();
        }
        let (lo, hi) = if anchor <= idx { (anchor, idx) } else { (idx, anchor) };
        for p in &self.files[lo..=hi] {
            self.multi_selected.insert(p.clone());
        }
        if self.selected_index != Some(idx) {
            self.select_index(idx);
        }
    }

    /// A label group's files, shell-quoted and space-separated so they can
    /// be pasted straight into a terminal as arguments to `cp`/`mv`/etc.
    fn tag_text(&self, tag: usize) -> String {
        self.tags[tag].iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ")
    }

    /// Smart batch toggle for numbered label group `tag` (0-4):
    /// if all `paths` are already in the group, removes all of them;
    /// otherwise adds every missing path in order without duplicates.
    /// Group 0 is always loaded into the system clipboard.
    fn toggle_tag_many(&mut self, ctx: &egui::Context, tag: usize, paths: &[PathBuf]) {
        if paths.is_empty() || tag >= TAG_COUNT {
            return;
        }
        let list = &mut self.tags[tag];
        let all_present = paths.iter().all(|p| list.contains(p));
        if all_present {
            let remove: HashSet<&PathBuf> = paths.iter().collect();
            list.retain(|p| !remove.contains(p));
        } else {
            for path in paths {
                if !list.contains(path) {
                    list.push(path.clone());
                }
            }
        }
        self.rebuild_tag_marks();
        if tag == 0 {
            ctx.copy_text(self.tag_text(0));
        }
        self.record_activity();
    }

    fn clear_tag(&mut self, ctx: &egui::Context, tag: usize) {
        self.tags[tag].clear();
        self.rebuild_tag_marks();
        if tag == 0 {
            ctx.copy_text(String::new());
        }
    }

    fn rebuild_tag_marks(&mut self) {
        self.tag_marks = format_tag_marks(&self.tags);
        self.tag_lists = format_tag_lists(&self.tags);
    }

    /// Copies the raws of every file in group `tag` from the camera card to
    /// next to each file, on a background thread.
    fn start_pull(&mut self, ctx: &egui::Context, tag: usize) {
        if self.tag_pull.is_some() || self.tags[tag].is_empty() {
            return;
        }
        let dcims = rawpull::card_dcims(load_card_root().as_deref());
        if dcims.is_empty() {
            self.tag_status = "No camera card found: mount the card (it needs a DCIM folder), or put its path in ~/.config/geeq/card_root.txt".to_string();
            return;
        }
        let files = self.tags[tag].clone();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let total = files.len();
        thread::spawn(move || {
            let mut index = rawpull::CardIndex::new(dcims);
            let summary = rawpull::pull(&files, &mut index, |done| {
                let _ = tx.send(PullEvent::Progress(done));
                ctx.request_repaint();
            });
            let _ = tx.send(PullEvent::Done(summary));
            ctx.request_repaint();
        });
        self.tag_status.clear();
        self.tag_pull = Some(TagPull { tag, total, done: 0, rx });
    }

    /// Picks up progress and the final summary of a running raw pull.
    fn drain_pull(&mut self) {
        let Some(pull) = self.tag_pull.as_mut() else { return };
        let tag = pull.tag;
        let mut summary = None;
        let mut lost = false;
        loop {
            match pull.rx.try_recv() {
                Ok(PullEvent::Progress(done)) => pull.done = done,
                Ok(PullEvent::Done(s)) => summary = Some(s),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    lost = summary.is_none();
                    break;
                }
            }
        }
        if let Some(summary) = summary {
            self.tag_status = summary.describe(tag);
            self.tag_pull = None;
            if summary.copied > 0 {
                // The new raws sit next to their photos: list them.
                self.rescan_dir();
            }
        } else if lost {
            self.tag_status = format!("Tag {tag}: the pull stopped unexpectedly");
            self.tag_pull = None;
        }
    }

    /// Queues a thumbnail decode on the worker pool, unless one's already
    /// cached or in flight. `gen` 0 always decodes; otherwise the job is
    /// skipped if the folder changes before a worker reaches it.
    fn request_thumbnail(&mut self, path: PathBuf, gen: u64) {
        if self.thumbnail_cache.contains_key(&path) || self.thumbnail_pending.contains(&path) {
            return;
        }
        self.thumbnail_pending.insert(path.clone());
        let _ = self.thumb_jobs.send((gen, path));
    }

    /// Moves to the next sort order and re-lists, keeping the open file
    /// selected and scrolled into view.
    fn cycle_sort(&mut self) {
        self.sort_by = self.sort_by.next();
        save_sort_by(self.sort_by);
        self.rescan_dir();
        self.list_scroll_pending = true;
        self.grid_scroll_pending = true;
    }

    /// Cycles Files-panel grouping: off → year → month → off.
    fn cycle_group_by(&mut self) {
        self.group_by = self.group_by.next();
        save_group_by(self.group_by);
        self.rescan_dir();
        self.list_scroll_pending = true;
        self.grid_scroll_pending = true;
    }

    fn draw_file_row(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        idx: usize,
        file: PathBuf,
        font_id: &egui::FontId,
        text_color: Color32,
        list_mods: egui::Modifiers,
        list_sec_pressed: bool,
        list_interact_pos: Option<egui::Pos2>,
    ) {
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let name = if is_video_file(&file) { format!("🎬 {name}") } else { name };
        let mut job = egui::text::LayoutJob::default();
        if let Some(groups) = self.tag_lists.get(&file) {
            for &g in groups {
                job.append(
                    &format!("[{g}]"),
                    0.0,
                    egui::TextFormat {
                        font_id: font_id.clone(),
                        color: tag_color(g),
                        ..Default::default()
                    },
                );
            }
            job.append(
                " ",
                0.0,
                egui::TextFormat {
                    font_id: font_id.clone(),
                    color: text_color,
                    ..Default::default()
                },
            );
        }
        job.append(
            &name,
            0.0,
            egui::TextFormat {
                font_id: font_id.clone(),
                color: text_color,
                ..Default::default()
            },
        );
        let is_focused = self.selected_index == Some(idx);
        let is_multi = self.multi_selected.contains(&file);
        let highlight_row = is_multi || (is_focused && self.multi_selected.is_empty());
        let resp = ui
            .selectable_label(highlight_row, job)
            .on_hover_text("Click: open · Ctrl/Shift+Click: multi-select · Quick right-click: group 0 (clipboard) · Hold/drag: groups 0-4, Delete | Move · Drag to folder")
            .interact(egui::Sense::click_and_drag());
        if is_multi {
            let bar = egui::Rect::from_min_max(
                resp.rect.min,
                egui::pos2(resp.rect.min.x + 3.0, resp.rect.max.y),
            );
            ui.painter().rect_filled(bar, 1.0, Color32::from_rgb(95, 180, 245));
            if is_focused {
                ui.painter().rect_stroke(
                    resp.rect,
                    2.0,
                    egui::Stroke::new(1.0_f32, Color32::from_white_alpha(150)),
                    egui::StrokeKind::Inside,
                );
            }
        } else if is_focused && !self.multi_selected.is_empty() {
            ui.painter().rect_stroke(
                resp.rect,
                2.0,
                egui::Stroke::new(1.0_f32, Color32::from_white_alpha(120)),
                egui::StrokeKind::Inside,
            );
        }
        if resp.drag_started() {
            egui::DragAndDrop::set_payload(ctx, DraggedFiles(self.drag_payload_for(&file)));
        }
        if resp.clicked() {
            let ctrl = list_mods.command || list_mods.ctrl;
            if list_mods.shift {
                self.select_range_to(idx, ctrl);
            } else if ctrl {
                self.toggle_multi_select(idx, true);
            } else {
                self.clear_multi_selection();
                self.selection_anchor = Some(idx);
                self.select_index(idx);
            }
        }
        if resp.hovered() && list_sec_pressed {
            if let Some(pos) = list_interact_pos {
                self.open_file_radial(ctx, pos, file, true);
            }
        }
        if is_focused && std::mem::take(&mut self.list_scroll_pending) {
            resp.scroll_to_me(Some(egui::Align::Center));
        }
    }

    /// Re-lists after any filetype visibility/loading setting changes.
    /// If the open file is now hidden, opens the first listed file instead;
    /// if a video stays open and previews just turned on, re-opens it so
    /// frames begin extracting right away.
    fn apply_type_filter(&mut self) {
        let open = self.selected_file.clone();
        self.rescan_dir();
        self.spawn_dir_scans();
        if let Some(path) = open {
            if !self.lists_file(&path) {
                self.loaded = None;
                self.video = None;
                self.selected_file = None;
                self.selected_index = None;
                if !self.files.is_empty() {
                    self.open_index(0);
                }
            } else if self.video.is_some() {
                if let Some(i) = self.selected_index {
                    self.open_index(i);
                }
            }
        } else if !self.files.is_empty() {
            self.open_index(0);
        }
    }

    /// Moves one or more `files` into `dir` (rename, or copy + delete across
    /// filesystems), refusing to overwrite. Label groups follow moved files to
    /// their new paths, and Undo restores the entire batch.
    fn move_files_to_dir(&mut self, ctx: &egui::Context, files: Vec<PathBuf>, dir: PathBuf) {
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        for file in files {
            let Some(name) = file.file_name() else { continue };
            if file.parent() == Some(dir.as_path()) {
                continue;
            }
            let dest = dir.join(name);
            match move_path(&file, &dest) {
                Ok(()) => moved.push((file, dest)),
                Err(err) => errors.push(err),
            }
        }
        if moved.is_empty() {
            if let Some(err) = errors.into_iter().next() {
                self.notice = Some(err);
                self.undo = None;
            }
            return;
        }
        let summary = if moved.len() == 1 {
            format!("Moved {} to {}", file_name_of(&moved[0].0), dir.display())
        } else {
            format!("Moved {} files to {}", moved.len(), dir.display())
        };
        self.notice = Some(if errors.is_empty() {
            summary
        } else {
            format!("{summary} ({} skipped: {})", errors.len(), errors[0])
        });
        let updates: Vec<(PathBuf, Option<PathBuf>)> =
            moved.iter().map(|(from, to)| (from.clone(), Some(to.clone()))).collect();
        self.undo = Some(Undo::Move(moved));
        self.forget_files(ctx, updates);
    }

    /// Moves one or more `files` to the freedesktop trash (never a plain delete).
    fn trash_files(&mut self, ctx: &egui::Context, files: Vec<PathBuf>) {
        let mut trashed: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        for file in files {
            let original = fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
            match trash::delete(&file) {
                Ok(()) => trashed.push((file, original)),
                Err(e) => errors.push(format!("Could not move {} to the trash: {e}", file.display())),
            }
        }
        if trashed.is_empty() {
            if let Some(err) = errors.into_iter().next() {
                self.notice = Some(err);
                self.undo = None;
            }
            return;
        }
        let summary = if trashed.len() == 1 {
            format!("Moved {} to the trash", trashed[0].0.display())
        } else {
            format!("Moved {} files to the trash", trashed.len())
        };
        self.notice = Some(if errors.is_empty() {
            summary
        } else {
            format!("{summary} ({} failed)", errors.len())
        });
        let updates: Vec<(PathBuf, Option<PathBuf>)> =
            trashed.iter().map(|(file, _)| (file.clone(), None)).collect();
        let originals: Vec<PathBuf> = trashed.into_iter().map(|(_, orig)| orig).collect();
        self.undo = Some(Undo::Trash(originals));
        self.forget_files(ctx, updates);
    }

    /// Undoes the last delete or move (single file or batch), refusing to
    /// overwrite anything now in the way, then opens the restored file(s).
    fn undo_last(&mut self, ctx: &egui::Context) {
        let Some(undo) = self.undo.take() else { return };
        let mut restored: Vec<PathBuf> = Vec::new();
        let mut tag_updates: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        match undo {
            Undo::Trash(originals) => {
                for original in originals {
                    match restore_from_trash(&original) {
                        Ok(()) => restored.push(original),
                        Err(err) => errors.push(err),
                    }
                }
            }
            Undo::Move(pairs) => {
                for (from, to) in pairs {
                    match move_path(&to, &from) {
                        Ok(()) => {
                            tag_updates.push((to, Some(from.clone())));
                            restored.push(from);
                        }
                        Err(err) => errors.push(err),
                    }
                }
            }
        }
        if !tag_updates.is_empty() {
            self.forget_files(ctx, tag_updates);
        }
        if restored.is_empty() {
            if let Some(err) = errors.into_iter().next() {
                self.notice = Some(err);
            }
            return;
        }
        let summary = if restored.len() == 1 {
            format!("Undone: {} is back", restored[0].display())
        } else {
            format!("Undone: {} files are back", restored.len())
        };
        self.notice = Some(if errors.is_empty() {
            summary
        } else {
            format!("{summary} ({} failed)", errors.len())
        });
        self.rescan_dir();
        let canonical_back: Vec<PathBuf> = restored
            .into_iter()
            .map(|p| fs::canonicalize(&p).unwrap_or(p))
            .collect();
        let mut first_idx = None;
        let mut matched: Vec<PathBuf> = Vec::new();
        for (i, p) in self.files.iter().enumerate() {
            if fs::canonicalize(p).is_ok_and(|cp| canonical_back.contains(&cp)) {
                if first_idx.is_none() {
                    first_idx = Some(i);
                }
                matched.push(p.clone());
            }
        }
        if matched.len() > 1 {
            self.multi_selected = matched.into_iter().collect();
        }
        if let Some(i) = first_idx {
            self.open_index(i);
            self.selection_anchor = Some(i);
            self.list_scroll_pending = true;
            self.grid_scroll_pending = true;
        }
    }

    /// After one or more files were moved (`Some(dest)`) or trashed (`None`):
    /// label groups follow them (or drop them) — refreshing the clipboard if
    /// group 0 changed — and if the open file left, the nearest remaining one opens.
    fn forget_files(&mut self, ctx: &egui::Context, updates: Vec<(PathBuf, Option<PathBuf>)>) {
        if updates.is_empty() {
            return;
        }
        self.error = None;
        let mut group0_changed = false;
        let mut removed_set: HashSet<PathBuf> = HashSet::new();
        for (file, dest) in &updates {
            removed_set.insert(file.clone());
            self.multi_selected.remove(file);
            match dest {
                Some(dest) => {
                    for (i, list) in self.tags.iter_mut().enumerate() {
                        for entry in list.iter_mut().filter(|p| **p == *file) {
                            *entry = dest.clone();
                            if i == 0 {
                                group0_changed = true;
                            }
                        }
                    }
                }
                None => {
                    for (i, list) in self.tags.iter_mut().enumerate() {
                        let before = list.len();
                        list.retain(|p| *p != *file);
                        if i == 0 && list.len() != before {
                            group0_changed = true;
                        }
                    }
                }
            }
        }
        if group0_changed {
            ctx.copy_text(self.tag_text(0));
        }
        self.rebuild_tag_marks();
        self.exposure_points.retain(|p| !removed_set.contains(&p.path));
        self.sharpness_points.retain(|p| !removed_set.contains(&p.path));
        let was_open = self.selected_file.as_ref().is_some_and(|f| removed_set.contains(f));
        let old_index = self.selected_file.as_ref().and_then(|f| self.files.iter().position(|p| p == f));
        self.rescan_dir();
        if was_open {
            self.loaded = None;
            self.video = None;
            self.selected_file = None;
            let next = old_index.unwrap_or(0).min(self.files.len().saturating_sub(1));
            if !self.files.is_empty() {
                self.open_index(next);
            }
        }
        self.record_activity();
    }

    /// Short summary shown on the Files panel's single Types dropdown button.
    fn types_summary(&self) -> String {
        if self.show_images
            && self.show_raws
            && self.show_pdfs
            && self.video_listing == VideoListing::Load
        {
            return "Types: all ⏷".to_string();
        }
        let mut parts: Vec<&str> = Vec::new();
        if self.show_images {
            parts.push("img");
        }
        if self.show_raws {
            parts.push("raw");
        }
        if self.show_pdfs {
            parts.push("pdf");
        }
        match self.video_listing {
            VideoListing::Hide => {}
            VideoListing::List => parts.push("vid*"),
            VideoListing::Load => parts.push("vid"),
        }
        if parts.is_empty() {
            "Types: none ⏷".to_string()
        } else {
            format!("Types: {} ⏷", parts.join("+"))
        }
    }

    /// Persists all four filetype filter settings after a batch change
    /// (Only / Show all).
    fn save_all_type_filters(&self) {
        save_shown(SHOW_IMAGES_FILE, self.show_images);
        save_shown(SHOW_RAWS_FILE, self.show_raws);
        save_shown(SHOW_PDFS_FILE, self.show_pdfs);
        save_video_listing(self.video_listing);
    }

    /// Single matrix dropdown in the Files panel header: one row per filetype
    /// (Images, Raw, PDF, Video) and one column per option (Hide, List, Show,
    /// Only). Stays open while clicking so combinations can be set up in one go.
    fn types_menu(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        egui::containers::menu::MenuButton::new(self.types_summary())
            .config(
                egui::containers::menu::MenuConfig::new()
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
            )
            .ui(ui, |ui| {
                egui::Grid::new("files_type_matrix")
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.strong("Type");
                        ui.strong("Hide")
                            .on_hover_text("Exclude this filetype from the file list and grid");
                        ui.strong("List")
                            .on_hover_text("List filenames without decoding previews (videos)");
                        ui.strong("Show")
                            .on_hover_text("Show and load previews for this filetype");
                        ui.strong("Only")
                            .on_hover_text("Show only this filetype (hide all others)");
                        ui.end_row();

                        // Images
                        ui.label("Images");
                        if ui.radio(!self.show_images, "").clicked() && self.show_images {
                            self.show_images = false;
                            save_shown(SHOW_IMAGES_FILE, false);
                            changed = true;
                        }
                        ui.weak("—");
                        if ui.radio(self.show_images, "").clicked() && !self.show_images {
                            self.show_images = true;
                            save_shown(SHOW_IMAGES_FILE, true);
                            changed = true;
                        }
                        let images_only = self.show_images
                            && !self.show_raws
                            && !self.show_pdfs
                            && self.video_listing == VideoListing::Hide;
                        if ui.selectable_label(images_only, "Only").clicked() && !images_only {
                            self.show_images = true;
                            self.show_raws = false;
                            self.show_pdfs = false;
                            self.video_listing = VideoListing::Hide;
                            self.save_all_type_filters();
                            changed = true;
                        }
                        ui.end_row();

                        // Raw
                        ui.label("📷 Raw");
                        if ui.radio(!self.show_raws, "").clicked() && self.show_raws {
                            self.show_raws = false;
                            save_shown(SHOW_RAWS_FILE, false);
                            changed = true;
                        }
                        ui.weak("—");
                        if ui.radio(self.show_raws, "").clicked() && !self.show_raws {
                            self.show_raws = true;
                            save_shown(SHOW_RAWS_FILE, true);
                            changed = true;
                        }
                        let raws_only = !self.show_images
                            && self.show_raws
                            && !self.show_pdfs
                            && self.video_listing == VideoListing::Hide;
                        if ui.selectable_label(raws_only, "Only").clicked() && !raws_only {
                            self.show_images = false;
                            self.show_raws = true;
                            self.show_pdfs = false;
                            self.video_listing = VideoListing::Hide;
                            self.save_all_type_filters();
                            changed = true;
                        }
                        ui.end_row();

                        // PDF
                        ui.label("📄 PDF");
                        if ui.radio(!self.show_pdfs, "").clicked() && self.show_pdfs {
                            self.show_pdfs = false;
                            save_shown(SHOW_PDFS_FILE, false);
                            changed = true;
                        }
                        ui.weak("—");
                        if ui.radio(self.show_pdfs, "").clicked() && !self.show_pdfs {
                            self.show_pdfs = true;
                            save_shown(SHOW_PDFS_FILE, true);
                            changed = true;
                        }
                        let pdfs_only = !self.show_images
                            && !self.show_raws
                            && self.show_pdfs
                            && self.video_listing == VideoListing::Hide;
                        if ui.selectable_label(pdfs_only, "Only").clicked() && !pdfs_only {
                            self.show_images = false;
                            self.show_raws = false;
                            self.show_pdfs = true;
                            self.video_listing = VideoListing::Hide;
                            self.save_all_type_filters();
                            changed = true;
                        }
                        ui.end_row();

                        // Video
                        ui.label("🎬 Video");
                        if ui.radio(self.video_listing == VideoListing::Hide, "").clicked()
                            && self.video_listing != VideoListing::Hide
                        {
                            self.video_listing = VideoListing::Hide;
                            save_video_listing(VideoListing::Hide);
                            changed = true;
                        }
                        if ui.radio(self.video_listing == VideoListing::List, "").clicked()
                            && self.video_listing != VideoListing::List
                        {
                            self.video_listing = VideoListing::List;
                            save_video_listing(VideoListing::List);
                            changed = true;
                        }
                        if ui.radio(self.video_listing == VideoListing::Load, "").clicked()
                            && self.video_listing != VideoListing::Load
                        {
                            self.video_listing = VideoListing::Load;
                            save_video_listing(VideoListing::Load);
                            changed = true;
                        }
                        let video_only = self.is_video_only();
                        if ui.selectable_label(video_only, "Only").clicked() && !video_only {
                            self.show_images = false;
                            self.show_raws = false;
                            self.show_pdfs = false;
                            self.video_listing = VideoListing::Load;
                            self.save_all_type_filters();
                            changed = true;
                        }
                        ui.end_row();
                    });

                ui.separator();
                let all_shown = self.show_images
                    && self.show_raws
                    && self.show_pdfs
                    && self.video_listing == VideoListing::Load;
                if ui.add_enabled(!all_shown, egui::Button::new("Show all")).clicked() {
                    self.show_images = true;
                    self.show_raws = true;
                    self.show_pdfs = true;
                    self.video_listing = VideoListing::Load;
                    self.save_all_type_filters();
                    changed = true;
                }
            });
        if changed {
            self.apply_type_filter();
        }
    }

    /// Kicks off decoding on background threads so the UI thread never blocks:
    /// one thread decodes the image and, once it has the pixels in hand,
    /// computes the histogram; a second thread reads EXIF independently and
    /// in parallel. Each piece is sent back as soon as it's ready and tagged
    /// with a generation number so stale results from an image the user has
    /// since navigated away from (e.g. during fast arrow-key scrolling) are
    /// dropped instead of clobbering the current selection.
    fn spawn_load(&mut self, path: PathBuf) {
        self.error = None;
        self.zoom = 1.0;
        self.image_scroll_reset = true;
        self.image_scroll_offset = egui::Vec2::ZERO;
        self.zoom_anchor = None;
        self.rotation = 0;
        self.video = None;
        self.pdf_height = PDF_PREVIEW_HEIGHT;
        self.pdf_want = None;
        self.generation += 1;
        self.video_gen.store(self.generation, Ordering::Relaxed);
        let gen = self.generation;
        let file_meta = FileMeta::from_path(&path);
        self.loaded = Some(LoadedImage {
            path: path.clone(),
            file_meta,
            texture: None,
            size: egui::Vec2::ZERO,
            exif: None,
            histogram: None,
            original: None,
            anim_src: None,
            anim: None,
        });
        self.filtering = false;

        // Still images either side, decoded after this one; the cache keeps
        // only this file and those.
        let neighbours: Vec<PathBuf> = self
            .selected_index
            .into_iter()
            .flat_map(|i| [i + 1, i.wrapping_sub(1)])
            .filter_map(|i| self.files.get(i))
            .filter(|p| is_image_file(p) && !has_extension(p, &["gif", "webp"]))
            .cloned()
            .collect();
        let preloaded = Arc::clone(&self.preloaded);
        preloaded
            .lock()
            .unwrap()
            .retain(|p, _| *p == path || neighbours.contains(p));
        let current = Arc::clone(&self.video_gen);

        let decode_tx = self.load_tx.clone();
        let decode_path = path.clone();
        let rev = self.filter_rev;
        let active = self.active_look_list();
        thread::spawn(move || {
            // Animated GIF/WebP: the first frame shows as soon as it's
            // decoded, then the rest stream in and the animation starts. A
            // still WebP, or a GIF whose first frame fails, takes the
            // ordinary still-image path.
            let mut anim = anim_frames(&decode_path);
            let first = anim.as_mut().and_then(|it| it.next()).and_then(|f| f.ok()).map(frame_with_delay);
            let cached = preloaded.lock().unwrap().get(&decode_path).cloned();
            let decoded = match (&first, cached) {
                (Some((img, _)), _) => Ok(Arc::new(img.clone())),
                (None, Some(rgba)) => Ok(rgba),
                (None, None) => decode_to_rgba(&decode_path).map(Arc::new),
            };
            if let (None, Ok(rgba)) = (&first, &decoded) {
                preloaded.lock().unwrap().insert(decode_path.clone(), Arc::clone(rgba));
            }
            match decoded {
                Ok(rgba) => {
                    let _ = decode_tx.send(LoadMsg::Original(gen, rev, decode_path.clone(), rgba.clone()));
                    let (color_image, histogram) = render_filtered(&rgba, &active);
                    let _ = decode_tx.send(LoadMsg::Texture(gen, rev, decode_path.clone(), color_image));
                    let _ = decode_tx.send(LoadMsg::Histogram(gen, rev, decode_path.clone(), histogram));
                    let frames = match (first, anim) {
                        (Some(first), Some(rest)) => Some(collect_anim(first, rest)).filter(|f| f.len() > 1),
                        _ => None,
                    };
                    if let Some(frames) = frames {
                        let frames = Arc::new(frames);
                        let rendered = render_frames(&frames, &active);
                        let _ = decode_tx.send(LoadMsg::AnimSource(gen, rev, decode_path.clone(), frames));
                        let _ = decode_tx.send(LoadMsg::Frames(gen, rev, decode_path, rendered));
                    }
                }
                Err(err) => {
                    let _ = decode_tx.send(LoadMsg::Error(gen, format!(
                        "Failed to open {}: {err}",
                        decode_path.file_name().unwrap_or_default().to_string_lossy()
                    )));
                }
            }
            for p in neighbours {
                // Moved on (e.g. holding an arrow key): leave it to the
                // newer load.
                if current.load(Ordering::Relaxed) != gen {
                    return;
                }
                if preloaded.lock().unwrap().contains_key(&p) {
                    continue;
                }
                if let Ok(rgba) = decode_to_rgba(&p) {
                    preloaded.lock().unwrap().insert(p, Arc::new(rgba));
                }
            }
        });

        let exif_tx = self.load_tx.clone();
        thread::spawn(move || {
            let exif = read_exif(&path);
            let _ = exif_tx.send(LoadMsg::Exif(gen, path, exif));
        });
    }

    /// Applies any background load results that have arrived since the last
    /// frame. Called every frame; non-blocking.
    fn drain_load_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.load_rx.try_recv() {
            match msg {
                LoadMsg::Original(gen, rev, path, original) => {
                    if gen != self.generation {
                        continue;
                    }
                    if let Some(loaded) = &mut self.loaded {
                        if loaded.path == path {
                            loaded.original = Some(original);
                            // The stack changed while this was decoding.
                            if rev != self.filter_rev {
                                self.refilter();
                            }
                        }
                    }
                }
                LoadMsg::AnimSource(gen, rev, path, frames) => {
                    if gen != self.generation {
                        continue;
                    }
                    if let Some(loaded) = &mut self.loaded {
                        if loaded.path == path {
                            loaded.anim_src = Some(frames);
                            if rev != self.filter_rev {
                                self.refilter();
                            }
                        }
                    }
                }
                LoadMsg::Frames(gen, rev, path, frames) => {
                    if gen != self.generation || rev != self.filter_rev {
                        continue;
                    }
                    let now = ctx.input(|i| i.time);
                    if let Some(loaded) = &mut self.loaded {
                        if loaded.path == path {
                            let (index, paused) = loaded
                                .anim
                                .as_ref()
                                .map_or((0, false), |a| (a.index, a.paused));
                            let frames: Vec<_> =
                                frames.into_iter().map(|(img, d)| (Arc::new(img), d)).collect();
                            let index = index % frames.len().max(1);
                            let delay = frames.get(index).map_or(0.1, |f| f.1);
                            loaded.anim = Some(Anim { frames, index, next_at: now + delay, paused });
                        }
                    }
                }
                LoadMsg::Texture(gen, rev, path, color_image) => {
                    if gen != self.generation || rev != self.filter_rev {
                        continue;
                    }
                    self.filtering = false;
                    if let Some(loaded) = &mut self.loaded {
                        if loaded.path == path {
                            loaded.size = egui::vec2(
                                color_image.size[0] as f32,
                                color_image.size[1] as f32,
                            );
                            loaded.texture = Some(ctx.load_texture(
                                path.display().to_string(),
                                color_image,
                                TextureOptions::LINEAR,
                            ));
                        }
                    }
                }
                LoadMsg::Histogram(gen, rev, path, histogram) => {
                    if gen != self.generation || rev != self.filter_rev {
                        continue;
                    }
                    if let Some(loaded) = &mut self.loaded {
                        if loaded.path == path {
                            loaded.histogram = Some(histogram);
                        }
                    }
                }
                LoadMsg::Exif(gen, path, exif) => {
                    if gen != self.generation {
                        continue;
                    }
                    if let Some(loaded) = &mut self.loaded {
                        if loaded.path == path {
                            loaded.exif = Some(exif);
                        }
                    }
                }
                LoadMsg::Error(gen, err) => {
                    if gen == self.generation {
                        self.error = Some(err);
                        self.loaded = None;
                    }
                }
            }
        }

        // A load may still be in flight; keep polling so results show up
        // the moment the background threads finish instead of waiting for
        // the next externally-triggered repaint.
        let pending = self
            .loaded
            .as_ref()
            .map(|l| l.texture.is_none() || l.histogram.is_none() || l.exif.is_none())
            .unwrap_or(false);
        if pending || self.filtering {
            ctx.request_repaint();
        }

        while let Ok(msg) = self.video_rx.try_recv() {
            let gen = match &msg {
                VideoMsg::Info(g, _)
                | VideoMsg::Frame(g, _, _)
                | VideoMsg::Full(g, _, _)
                | VideoMsg::Error(g, _) => *g,
            };
            if gen != self.generation {
                continue;
            }
            let Some(video) = &mut self.video else { continue };
            match msg {
                VideoMsg::Info(_, info) => video.info = Some(info),
                VideoMsg::Frame(_, i, frame) => {
                    let texture = ctx.load_texture(format!("vframe:{i}"), frame, TextureOptions::LINEAR);
                    if video.frames[i].replace(texture).is_none() {
                        video.received += 1;
                    }
                }
                VideoMsg::Full(_, i, frame) => {
                    video.full_pending.remove(&i);
                    let texture = ctx.load_texture(format!("vfull:{i}"), frame, TextureOptions::LINEAR);
                    video.full.insert(i, texture);
                }
                VideoMsg::Error(_, err) => video.error = Some(err),
            }
        }
        if let Some(video) = &self.video {
            let frames_due = video.loading && video.error.is_none() && video.received < video.expected();
            if frames_due || !video.full_pending.is_empty() {
                // Frames that fail to extract never arrive; poll gently.
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }

        while let Ok((gen, points)) = self.exposure_rx.try_recv() {
            if gen == self.dir_generation {
                self.exposure_points = points;
            }
        }
        while let Ok((gen, points)) = self.sharpness_rx.try_recv() {
            if gen == self.dir_generation {
                self.sharpness_points = points;
            }
        }

        while let Ok((path, color_image)) = self.thumb_rx.try_recv() {
            let texture = ctx.load_texture(
                format!("thumb:{}", path.display()),
                color_image,
                TextureOptions::LINEAR,
            );
            self.thumbnail_cache.insert(path.clone(), texture);
            self.thumbnail_pending.remove(&path);
        }
    }

    /// The looks to apply to the displayed image, in stack order. Empty when
    /// filter mode is off.
    fn active_look_list(&self) -> Vec<looks::Look> {
        if !self.filter_mode {
            return Vec::new();
        }
        self.active_looks
            .iter()
            .filter_map(|&i| self.looks_lib.get(i).cloned())
            .collect()
    }

    /// Re-renders the current image through the filter stack in the
    /// background; the texture is swapped when it's ready.
    fn refilter(&mut self) {
        self.filter_rev += 1;
        let Some(loaded) = &self.loaded else { return };
        // Still decoding: its Original message will notice the new revision.
        let Some(original) = loaded.original.clone() else { return };
        let (gen, rev, path) = (self.generation, self.filter_rev, loaded.path.clone());
        let active = self.active_look_list();
        let tx = self.load_tx.clone();
        self.filtering = true;
        let anim_src = loaded.anim_src.clone();
        thread::spawn(move || {
            let (color_image, histogram) = render_filtered(&original, &active);
            let _ = tx.send(LoadMsg::Texture(gen, rev, path.clone(), color_image));
            let _ = tx.send(LoadMsg::Histogram(gen, rev, path.clone(), histogram));
            if let Some(src) = anim_src {
                let _ = tx.send(LoadMsg::Frames(gen, rev, path, render_frames(&src, &active)));
            }
        });
    }

    /// Advances an animated GIF/WebP's texture to the frame due at this time.
    fn tick_animation(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        let Some(loaded) = &mut self.loaded else { return };
        let (Some(anim), Some(texture)) = (&mut loaded.anim, &mut loaded.texture) else { return };
        if anim.paused || anim.frames.is_empty() {
            return;
        }
        if now >= anim.next_at {
            anim.index = (anim.index + 1) % anim.frames.len();
            let (frame, delay) = &anim.frames[anim.index];
            texture.set(egui::ImageData::Color(frame.clone()), TextureOptions::LINEAR);
            anim.next_at = now + delay;
        }
        ctx.request_repaint_after(std::time::Duration::from_secs_f64((anim.next_at - now).max(0.0)));
    }

    /// Reads a snaplite looks export. A failed read keeps the old library.
    fn load_looks_file(&mut self, path: PathBuf, remember: bool) {
        match looks::load_looks(&path) {
            Ok(list) => {
                self.looks_lib = list;
                self.looks_error = None;
                if remember {
                    if let Some(f) = looks_path_file() {
                        if let Some(parent) = f.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let _ = fs::write(f, path.to_string_lossy().as_bytes());
                    }
                }
                self.looks_path = Some(path);
                self.active_looks.clear();
                self.refilter();
            }
            Err(err) => self.looks_error = Some(format!("{}: {err}", path.display())),
        }
    }

    fn toggle_look(&mut self, index: usize) {
        if index >= self.looks_lib.len() {
            return;
        }
        if let Some(at) = self.active_looks.iter().position(|&i| i == index) {
            self.active_looks.remove(at);
        } else {
            self.active_looks.push(index);
        }
        self.refilter();
    }

    fn start_slideshow(&mut self, ctx: &egui::Context) {
        let Some(first_image) = self.files.iter().position(|p| is_image_file(p)) else { return };
        self.slideshow = true;
        self.slideshow_next_at = f64::INFINITY;
        self.slideshow_shown = None;
        self.rng_state ^= (ctx.input(|i| i.time) * 1e9) as u64 | 1;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        if self.video.is_some() || self.selected_index.is_none() {
            self.select_index(first_image);
        }
    }

    fn stop_slideshow(&mut self, ctx: &egui::Context) {
        self.slideshow = false;
        self.slideshow_hold = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
    }

    fn next_random(&mut self) -> u64 {
        // xorshift64
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }

    /// One frame of slideshow mode: advance on the timer (which starts once
    /// the image is on screen) and paint it fullscreen on black.
    fn run_slideshow(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        let (esc, s_key, clicked) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::S),
                i.pointer.any_click(),
            )
        });
        if esc || s_key || clicked {
            self.stop_slideshow(ctx);
            return;
        }
        ctx.set_cursor_icon(egui::CursorIcon::None);

        let shown_path = self
            .loaded
            .as_ref()
            .filter(|l| l.texture.is_some())
            .map(|l| l.path.clone());
        if shown_path.is_some() && shown_path != self.slideshow_shown {
            self.slideshow_shown = shown_path;
            self.slideshow_hold = None;
            self.slideshow_shown_at = now;
            self.slideshow_next_at = now + self.slideshow_interval as f64;
        } else if self.error.is_some() && self.slideshow_next_at.is_infinite() {
            // Unreadable image: move along quickly.
            self.slideshow_next_at = now + 1.0;
        }

        if now >= self.slideshow_next_at && !self.files.is_empty() {
            let len = self.files.len();
            let cur = self.selected_index.unwrap_or(0);
            let mut next = if self.slideshow_shuffle && len > 1 {
                (cur + 1 + (self.next_random() % (len as u64 - 1)) as usize) % len
            } else {
                (cur + 1) % len
            };
            // Videos have no slide to show; take the next image after it.
            for _ in 0..len {
                if is_image_file(&self.files[next]) {
                    break;
                }
                next = (next + 1) % len;
            }
            self.slideshow_next_at = f64::INFINITY;
            self.slideshow_hold = self
                .loaded
                .as_ref()
                .and_then(|l| l.texture.clone().map(|t| (t, l.size)));
            self.select_index(next);
        }

        let caption = self
            .loaded
            .as_ref()
            .filter(|_| now - self.slideshow_shown_at < 3.0)
            .map(|l| l.path.file_name().unwrap_or_default().to_string_lossy().to_string());
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::BLACK))
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let current = self
                    .loaded
                    .as_ref()
                    .and_then(|l| l.texture.as_ref().map(|t| (t, l.size)))
                    .or_else(|| self.slideshow_hold.as_ref().map(|(t, s)| (t, *s)));
                if let Some((texture, size)) = current {
                    if size.x > 0.0 && size.y > 0.0 {
                        let scale = (rect.width() / size.x).min(rect.height() / size.y);
                        let img = egui::Rect::from_center_size(rect.center(), size * scale);
                        ui.painter().image(
                            texture.id(),
                            img,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                }
                if let Some(name) = caption {
                    ui.painter().text(
                        rect.left_bottom() + egui::vec2(16.0, -16.0),
                        egui::Align2::LEFT_BOTTOM,
                        name,
                        egui::FontId::proportional(16.0),
                        Color32::from_white_alpha(150),
                    );
                }
            });

        if self.slideshow_next_at.is_finite() {
            let wait = (self.slideshow_next_at - now).clamp(0.0, 0.5);
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
        }
    }

    fn step_selection(&mut self, step: i32) {
        self.step_selection_with_mods(step, false, false);
    }

    /// Steps focus by `step` files.
    /// - Plain: moves focus and clears any multi-selection.
    /// - Shift: extends/contracts contiguous range from `selection_anchor`.
    /// - Ctrl: moves focus without clearing existing multi-selection.
    fn step_selection_with_mods(&mut self, step: i32, shift: bool, ctrl: bool) {
        if self.files.is_empty() {
            return;
        }
        let len = self.files.len() as i32;
        let current = self.selected_index.map(|i| i as i32).unwrap_or(-1);
        let next = (current + step).clamp(0, len - 1);
        if next == current {
            return;
        }
        let next_idx = next as usize;
        if shift {
            if self.selection_anchor.is_none() {
                self.selection_anchor = self.selected_index.or(Some(next_idx));
            }
            self.select_range_to(next_idx, ctrl);
        } else if ctrl {
            self.selection_anchor = Some(next_idx);
            self.select_index(next_idx);
        } else {
            self.clear_multi_selection();
            self.selection_anchor = Some(next_idx);
            self.select_index(next_idx);
        }
        self.list_scroll_pending = true;
    }

    /// Thumbnail grid of every image in the folder. Click opens a photo in
    /// the single-image view; Ctrl+Click / Shift+Click / corner check selects
    /// multiple photos; right-click opens the group/Move radial (quick
    /// right-click toggles group 0 / clipboard) and returns true so the
    /// picture radial menu stays shut.
    fn draw_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> bool {
        // Compact bottom bar keeps the entire area above it free for photos.
        egui::TopBottomPanel::bottom("grid_bar")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(ui.visuals().panel_fill)
                    .inner_margin(egui::Margin::symmetric(6, 3)),
            )
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    if self.multi_selected.is_empty() {
                        ui.label(format!("{} file(s)", self.files.len()));
                    } else {
                        ui.colored_label(
                            Color32::from_rgb(120, 195, 250),
                            format!("{} / {} selected", self.multi_selected.len(), self.files.len()),
                        );
                    }
                    ui.separator();
                    ui.label("Min size");
                    let slider = ui.add(
                        egui::Slider::new(&mut self.grid_min_size, GRID_MIN_SIZE_LO..=GRID_MIN_SIZE_HI)
                            .suffix(" px")
                            .integer(),
                    );
                    if slider.changed() {
                        save_grid_min_size(self.grid_min_size);
                        self.grid_scroll_pending = true;
                    }
                    ui.separator();
                    ui.checkbox(&mut self.grid_show_names, "Names");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("View ▶").on_hover_text("Open the selected photo (Enter / G)").clicked() {
                            self.grid_mode = false;
                        }
                    });
                });
            });

        if self.files.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(if self.is_video_only() { "No videos in this folder." } else { "No files match the current type filter." });
            });
            return false;
        }

        let label_h = if self.grid_show_names { GRID_LABEL_H } else { 0.0 };
        ui.spacing_mut().item_spacing = egui::vec2(GRID_GAP, GRID_GAP);
        let avail = ui.available_size();
        // Reserve non-floating scrollbar width when scrolling is needed so the
        // rightmost column never clips.
        let scroll_reserve = if ui.spacing().scroll.floating {
            0.0
        } else {
            ui.spacing().scroll.bar_width + ui.spacing().scroll.bar_inner_margin + ui.spacing().scroll.bar_outer_margin
        };
        let (cols, cell) = {
            let (c, sz) = compute_grid_layout(avail.x, avail.y, self.files.len(), self.grid_min_size, label_h, GRID_GAP);
            let total_h = self.files.len().div_ceil(c) as f32 * (sz.y + GRID_GAP) - GRID_GAP;
            if scroll_reserve > 0.0 && total_h > avail.y {
                compute_grid_layout(
                    (avail.x - scroll_reserve).max(1.0),
                    avail.y,
                    self.files.len(),
                    self.grid_min_size,
                    label_h,
                    GRID_GAP,
                )
            } else {
                (c, sz)
            }
        };
        self.grid_cols = cols;
        let rows = self.files.len().div_ceil(cols);
        let row_h = cell.y;
        let photo_h = (cell.y - label_h).max(1.0);

        let mut area = egui::ScrollArea::vertical()
            .id_salt("grid_scroll")
            .auto_shrink([false, false])
            .scroll_source(egui::containers::scroll_area::ScrollSource {
                drag: self.drag_pans(ctx),
                ..Default::default()
            });
        if self.grid_scroll_pending {
            self.grid_scroll_pending = false;
            if let Some(idx) = self.selected_index {
                let top = (idx / cols) as f32 * (row_h + GRID_GAP);
                let view_h = avail.y;
                let offset = ctx.data(|d| d.get_temp::<f32>(egui::Id::new("geeq_grid_offset"))).unwrap_or(0.0);
                if top < offset {
                    area = area.vertical_scroll_offset(top);
                } else if top + row_h > offset + view_h {
                    area = area.vertical_scroll_offset(top + row_h - view_h);
                }
            }
        }

        enum GridClick {
            Open(usize),
            Toggle(usize),
            Range { idx: usize, additive: bool },
        }

        let gen = self.thumb_gen.load(Ordering::Relaxed);
        let loads_videos = self.loads_videos();
        let show_names = self.grid_show_names;
        let is_dragging = egui::DragAndDrop::payload::<DraggedFiles>(ctx).is_some();
        let (mods, sec_pressed, interact_pos) = ui.input(|i| {
            (
                i.modifiers,
                i.pointer.button_pressed(egui::PointerButton::Secondary),
                i.pointer.interact_pos(),
            )
        });
        let mut grid_click = None;
        let mut right_open: Option<(egui::Pos2, PathBuf)> = None;
        let mut cell_hovered = false;
        let output = area.show_rows(ui, row_h, rows, |ui, range| {
            ui.spacing_mut().item_spacing = egui::vec2(GRID_GAP, GRID_GAP);
            for r in range {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(GRID_GAP, GRID_GAP);
                    for idx in (r * cols)..((r + 1) * cols).min(self.files.len()) {
                        let path = self.files[idx].clone();
                        let is_video = is_video_file(&path);
                        if !is_video || loads_videos {
                            self.request_thumbnail(path.clone(), gen);
                        }
                        let (rect, resp) = ui.allocate_exact_size(cell, egui::Sense::click_and_drag());
                        if resp.drag_started() {
                            egui::DragAndDrop::set_payload(ctx, DraggedFiles(self.drag_payload_for(&path)));
                        }
                        let painter = ui.painter_at(rect);
                        let is_focused = self.selected_index == Some(idx);
                        let is_multi = self.multi_selected.contains(&path);
                        if is_multi {
                            painter.rect_filled(rect, 3.0, Color32::from_rgba_unmultiplied(55, 130, 210, 75));
                        } else if is_focused {
                            painter.rect_filled(rect, 3.0, ui.visuals().selection.bg_fill);
                        } else if resp.hovered() {
                            painter.rect_filled(rect, 3.0, ui.visuals().widgets.hovered.weak_bg_fill);
                        }
                        let thumb_rect = egui::Rect::from_min_size(
                            rect.min,
                            egui::vec2(cell.x, photo_h),
                        )
                        .shrink(GRID_PAD);
                        match self.thumbnail_cache.get(&path) {
                            Some(texture) => {
                                let size = texture.size_vec2();
                                let scale = (thumb_rect.width() / size.x).min(thumb_rect.height() / size.y);
                                let img_rect = egui::Rect::from_center_size(thumb_rect.center(), size * scale);
                                painter.image(
                                    texture.id(),
                                    img_rect,
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            }
                            None => {
                                painter.rect_filled(thumb_rect, 2.0, ui.visuals().faint_bg_color);
                            }
                        }
                        if is_multi {
                            painter.rect_stroke(
                                rect,
                                3.0,
                                egui::Stroke::new(2.0_f32, Color32::from_rgb(95, 180, 245)),
                                egui::StrokeKind::Inside,
                            );
                            if is_focused {
                                painter.rect_stroke(
                                    rect.shrink(2.0),
                                    2.0,
                                    egui::Stroke::new(1.0_f32, Color32::from_white_alpha(190)),
                                    egui::StrokeKind::Inside,
                                );
                            }
                        } else if is_focused {
                            painter.rect_stroke(
                                rect,
                                3.0,
                                ui.visuals().selection.stroke,
                                egui::StrokeKind::Inside,
                            );
                        }

                        // Top-left selection check circle (always visible when selected, subtle on hover).
                        let check_center = thumb_rect.left_top() + egui::vec2(13.0, 13.0);
                        let check_hit = egui::Rect::from_center_size(check_center, egui::vec2(24.0, 24.0));
                        let check_hovered = resp.hover_pos().is_some_and(|p| check_hit.contains(p));
                        if is_multi {
                            painter.circle_filled(check_center, 8.5, Color32::from_rgb(55, 145, 230));
                            painter.circle_stroke(check_center, 8.5, egui::Stroke::new(1.5_f32, Color32::WHITE));
                            let p0 = check_center + egui::vec2(-3.5, 0.2);
                            let p1 = check_center + egui::vec2(-1.0, 2.8);
                            let p2 = check_center + egui::vec2(4.0, -2.8);
                            painter.line_segment([p0, p1], egui::Stroke::new(1.8_f32, Color32::WHITE));
                            painter.line_segment([p1, p2], egui::Stroke::new(1.8_f32, Color32::WHITE));
                        } else if resp.hovered() && !is_dragging {
                            painter.circle_filled(
                                check_center,
                                8.5,
                                Color32::from_black_alpha(if check_hovered { 185 } else { 115 }),
                            );
                            painter.circle_stroke(
                                check_center,
                                8.5,
                                egui::Stroke::new(
                                    1.5_f32,
                                    Color32::from_white_alpha(if check_hovered { 235 } else { 145 }),
                                ),
                            );
                        }

                        if is_video {
                            painter.text(
                                thumb_rect.left_bottom() + egui::vec2(4.0, -2.0),
                                egui::Align2::LEFT_BOTTOM,
                                "🎬",
                                egui::FontId::proportional(16.0),
                                Color32::WHITE,
                            );
                        }

                        // Color-coded label group pills along the top-right corner of the thumbnail.
                        if let Some(groups) = self.tag_lists.get(&path) {
                            let font = egui::TextStyle::Small.resolve(ui.style());
                            let mut x = thumb_rect.right() - 3.0;
                            let y = thumb_rect.top() + 3.0;
                            for &g in groups.iter().rev() {
                                let col = tag_color(g);
                                let galley = painter.layout_no_wrap(g.to_string(), font.clone(), col);
                                let pill_w = (galley.size().x + 8.0).max(16.0);
                                let pill_h = galley.size().y + 2.0;
                                let pill = egui::Rect::from_min_size(
                                    egui::pos2(x - pill_w, y),
                                    egui::vec2(pill_w, pill_h),
                                );
                                painter.rect_filled(pill, 4.0, Color32::from_rgba_unmultiplied(16, 18, 22, 215));
                                painter.rect_stroke(
                                    pill,
                                    4.0,
                                    egui::Stroke::new(1.2_f32, col),
                                    egui::StrokeKind::Inside,
                                );
                                painter.galley(
                                    egui::pos2(pill.center().x - galley.size().x * 0.5, pill.center().y - galley.size().y * 0.5),
                                    galley,
                                    col,
                                );
                                x = pill.left() - 3.0;
                            }
                        }

                        let file_name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if show_names {
                            let label_rect = egui::Rect::from_min_max(
                                egui::pos2(rect.min.x + 2.0, rect.max.y - GRID_LABEL_H),
                                egui::pos2(rect.max.x - 2.0, rect.max.y),
                            );
                            let galley = ui.painter().layout(
                                file_name,
                                egui::TextStyle::Small.resolve(ui.style()),
                                ui.visuals().text_color(),
                                label_rect.width(),
                            );
                            // Clipped to the label strip, so long names show only their first line.
                            let painter = ui.painter_at(label_rect);
                            painter.galley(
                                egui::pos2(label_rect.center().x - galley.rect.width() / 2.0, label_rect.min.y),
                                galley,
                                ui.visuals().text_color(),
                            );
                        } else {
                            resp.clone().on_hover_text(file_name);
                        }
                        if resp.clicked() {
                            let ctrl = mods.command || mods.ctrl;
                            let hit_check = resp.interact_pointer_pos().is_some_and(|p| check_hit.contains(p));
                            if mods.shift {
                                grid_click = Some(GridClick::Range { idx, additive: ctrl });
                            } else if ctrl || hit_check {
                                grid_click = Some(GridClick::Toggle(idx));
                            } else {
                                grid_click = Some(GridClick::Open(idx));
                            }
                        }
                        if resp.hovered() && sec_pressed {
                            if let Some(pos) = interact_pos {
                                right_open = Some((pos, path));
                            }
                        }
                        if resp.hovered() {
                            cell_hovered = true;
                        }
                    }
                });
            }
        });
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("geeq_grid_offset"), output.state.offset.y));

        match grid_click {
            Some(GridClick::Open(idx)) => {
                self.clear_multi_selection();
                self.selection_anchor = Some(idx);
                if self.selected_index != Some(idx) {
                    self.select_index(idx);
                }
                self.grid_mode = false;
            }
            Some(GridClick::Toggle(idx)) => {
                self.toggle_multi_select(idx, false);
            }
            Some(GridClick::Range { idx, additive }) => {
                self.select_range_to(idx, additive);
            }
            None => {}
        }
        // A right press on a cell opens the grid group/Move radial (quick click -> group 0, never Delete).
        let right_click_used = right_open.is_some() || (cell_hovered && sec_pressed);
        if let Some((pos, path)) = right_open {
            self.open_file_radial(ctx, pos, path, false);
        }
        right_click_used
    }

    /// The selected video: a contact sheet of evenly spaced frames that
    /// fill in as ffmpeg extracts them. Click a frame to view it large;
    /// Left/Right step frames there, Esc or a click goes back to the sheet.
    fn draw_video(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut load = false;
        let mut play = false;
        let Some(video) = &mut self.video else { return };
        let expected = video.expected();
        ui.horizontal(|ui| {
            let name = video.path.file_name().unwrap_or_default().to_string_lossy();
            ui.label(format_video_header(&name, video.info, &video.file_meta));
            if video.loading && video.error.is_none() && video.received < expected {
                ui.spinner();
                ui.label(format!("{}/{expected} frames", video.received));
            }
            if !video.loading && ui.button("Load preview").clicked() {
                load = true;
            }
            if ui.button("🎞 smplayer").on_hover_text("Play this video in smplayer").clicked() {
                play = true;
            }
        });
        if play {
            self.open_with("smplayer", self.video.as_ref().map(|v| v.path.clone()));
        }
        let Some(video) = &mut self.video else { return };
        ui.separator();
        if let Some(err) = &video.error {
            ui.colored_label(Color32::LIGHT_RED, err);
        }
        if !video.loading {
            ui.centered_and_justified(|ui| {
                ui.label("Video not loaded (Options → Videos, or Load preview above).");
            });
            if load {
                self.load_video_preview();
            }
            return;
        }

        let rect = ui.available_rect_before_wrap();
        let aspect = video
            .frames
            .iter()
            .flatten()
            .next()
            .map(|t| t.size_vec2())
            .filter(|s| s.y > 0.0)
            .map_or(16.0 / 9.0, |s| s.x / s.y);

        if let Some(i) = video.enlarged {
            let (left, right, esc) = ui.input(|inp| {
                (
                    inp.key_pressed(egui::Key::ArrowLeft),
                    inp.key_pressed(egui::Key::ArrowRight),
                    inp.key_pressed(egui::Key::Escape),
                )
            });
            let resp = ui.allocate_rect(rect, egui::Sense::click());
            if esc || resp.clicked() {
                video.enlarged = None;
            } else if left || right {
                let n = expected.max(1);
                video.enlarged = Some(if right { (i + 1) % n } else { (i + n - 1) % n });
            }
            if let Some(i) = video.enlarged {
                // The full-res frame, once it lands, fills the exact rect the
                // preview did, so the swap only sharpens the picture.
                let preview = video.frames[i].as_ref();
                let full = video.full.get(&i);
                if let Some(size) = preview.or(full).map(|t| t.size_vec2()) {
                    let scale = (rect.width() / size.x).min((rect.height() - 20.0) / size.y);
                    let img = egui::Rect::from_center_size(rect.center(), size * scale.max(0.01));
                    if let Some(texture) = full.or(preview) {
                        ui.painter().image(
                            texture.id(),
                            img,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                }
                let res = match full {
                    Some(t) => format!("   {}x{}", t.size()[0], t.size()[1]),
                    None if video.full_pending.contains(&i) => "   loading full res".to_string(),
                    None => String::new(),
                };
                ui.painter().text(
                    rect.left_bottom() + egui::vec2(4.0, -4.0),
                    egui::Align2::LEFT_BOTTOM,
                    format!(
                        "frame {}/{expected} @ {:.1} s{res}   ←/→ step, Esc back",
                        i + 1,
                        video.frame_time(i)
                    ),
                    egui::FontId::proportional(13.0),
                    ui.visuals().text_color(),
                );
            }
            self.request_full_frames(ctx);
            return;
        }

        // Fit the whole sheet in the pane, no scrolling.
        // Pick the column count that gives the biggest frames.
        let gap = 2.0;
        let fit = |cols: usize| {
            let rows = expected.div_ceil(cols).max(1);
            let mut cell_w = (rect.width() - gap * (cols - 1) as f32) / cols as f32;
            let mut cell_h = cell_w / aspect;
            let max_h = (rect.height() - gap * (rows - 1) as f32) / rows as f32;
            if cell_h > max_h {
                cell_h = max_h;
                cell_w = cell_h * aspect;
            }
            (rows, cell_w, cell_h)
        };
        let cols = (1..=expected.max(1))
            .max_by(|&a, &b| fit(a).1.total_cmp(&fit(b).1))
            .unwrap_or(1);
        let (rows, cell_w, cell_h) = fit(cols);
        let sheet = egui::vec2(
            cols as f32 * cell_w + gap * (cols - 1) as f32,
            rows as f32 * cell_h + gap * (rows - 1) as f32,
        );
        let sheet_rect = egui::Rect::from_min_size(
            egui::pos2(rect.center().x - sheet.x / 2.0, rect.min.y),
            sheet,
        );
        let resp = ui.allocate_rect(sheet_rect, egui::Sense::click());
        let hover = resp.hover_pos();
        let painter = ui.painter_at(rect);
        let mut hovered = None;
        for i in 0..expected {
            let (r, c) = (i / cols, i % cols);
            let cell = egui::Rect::from_min_size(
                sheet_rect.min + egui::vec2(c as f32 * (cell_w + gap), r as f32 * (cell_h + gap)),
                egui::vec2(cell_w, cell_h),
            );
            match &video.frames[i] {
                Some(texture) => painter.image(
                    texture.id(),
                    cell,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                ),
                None => painter.rect_filled(cell, 0.0, ui.visuals().faint_bg_color),
            };
            if hover.is_some_and(|p| cell.contains(p)) {
                hovered = Some(i);
                painter.rect_stroke(
                    cell,
                    0.0,
                    egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
                    egui::StrokeKind::Inside,
                );
            }
        }
        if let Some(i) = hovered {
            let t = video.frame_time(i);
            let resp = resp.on_hover_text(format!("frame {} @ {:.1} s", i + 1, t));
            if resp.clicked() && video.frames[i].is_some() {
                video.enlarged = Some(i);
                self.request_full_frames(ctx);
            }
        }
    }

    /// Pulls the enlarged frame at full resolution in the background, then
    /// its neighbours so Left/Right land on sharp frames too. Copies more
    /// than one step away are dropped to bound memory on 4K+ video.
    fn request_full_frames(&mut self, ctx: &egui::Context) {
        let Some(video) = &mut self.video else { return };
        let Some(i) = video.enlarged else { return };
        let n = video.expected().max(1);
        let near = |j: usize| {
            let d = (j + n - i) % n;
            d <= 1 || d == n - 1
        };
        video.full.retain(|&j, _| near(j));
        let max_side = ctx.input(|inp| inp.max_texture_side);
        for j in [i, (i + 1) % n, (i + n - 1) % n] {
            if video.full.contains_key(&j) || !video.full_pending.insert(j) {
                continue;
            }
            let (gen, path, secs) = (self.generation, video.path.clone(), video.frame_time(j));
            let (tx, current) = (self.video_tx.clone(), Arc::clone(&self.video_gen));
            thread::spawn(move || {
                if current.load(Ordering::Relaxed) != gen {
                    return;
                }
                if let Ok(frame) = video_frame_full(&path, secs, max_side) {
                    let _ = tx.send(VideoMsg::Full(gen, j, frame));
                }
            });
        }
    }

    /// Wheel over the viewer steps through the folder: down = next, up =
    /// previous, one file per wheel notch. Runs for every non-grid view -
    /// loading, failed to decode, or a video - so stepping never gets stuck.
    fn handle_wheel_stepping(&mut self, ui: &egui::Ui, rect: egui::Rect) {
        if !ui.rect_contains_pointer(rect) {
            self.wheel_accum = 0.0;
            return;
        }
        // Read the raw wheel events: a mouse notch arrives either as a
        // Line delta (one photo each, whatever its size) or, on
        // Wayland, as a Point delta of ~15 px; trackpads send small
        // Point deltas. Point deltas accumulate until WHEEL_STEP.
        let mut step = 0i32;
        ui.input(|i| {
            for event in &i.events {
                if let egui::Event::MouseWheel { unit, delta, modifiers } = event {
                    if modifiers.command || modifiers.ctrl || delta.y == 0.0 {
                        continue;
                    }
                    match unit {
                        egui::MouseWheelUnit::Point => {
                            // Reversing direction starts a fresh count.
                            if self.wheel_accum * delta.y < 0.0 {
                                self.wheel_accum = 0.0;
                            }
                            self.wheel_accum += delta.y;
                        }
                        _ => step -= delta.y.signum() as i32 * (delta.y.abs().round() as i32).max(1),
                    }
                }
            }
        });
        while self.wheel_accum >= WHEEL_STEP {
            self.wheel_accum -= WHEEL_STEP;
            step -= 1;
        }
        while self.wheel_accum <= -WHEEL_STEP {
            self.wheel_accum += WHEEL_STEP;
            step += 1;
        }
        if step != 0 {
            self.step_selection(step);
        }
    }

    /// Handles ArrowUp/ArrowDown for fast keyboard scrolling through the file
    /// list: an immediate step on first press, then a short delay before
    /// repeating very quickly while the key is held (geeqie-style browsing).
    /// In the thumbnail grid, Left/Right step one cell and Up/Down one row.
    fn handle_nav_keys(&mut self, ctx: &egui::Context) {
        // ArrowUp/ArrowDown and `[`/`]` are equivalent - the brackets sit
        // right next to the other hotkeys clustered at the top-right of a
        // keyboard, so they're a closer reach than the arrow cluster.
        use egui::Key;
        let row = self.grid_cols.max(1) as i32;
        let groups: Vec<(&[Key], i32)> = if self.grid_mode && !ctx.wants_keyboard_input() {
            vec![
                (&[Key::ArrowUp], -row),
                (&[Key::ArrowDown], row),
                (&[Key::ArrowLeft, Key::OpenBracket], -1),
                (&[Key::ArrowRight, Key::CloseBracket], 1),
            ]
        } else {
            vec![
                (&[Key::ArrowUp, Key::OpenBracket], -1),
                (&[Key::ArrowDown, Key::CloseBracket], 1),
            ]
        };

        let now = ctx.input(|i| i.time);
        let pressed = groups
            .iter()
            .position(|(keys, _)| ctx.input(|i| keys.iter().any(|&k| i.key_pressed(k))));

        let mut step = 0i32;
        if let Some(g) = pressed {
            step = groups[g].1;
            self.nav_held_key = Some(groups[g].0[0]);
            self.nav_next_repeat_at = now + NAV_INITIAL_DELAY;
        } else if let Some(key) = self.nav_held_key {
            let group = groups.iter().find(|(keys, _)| keys[0] == key);
            let still_held = group
                .is_some_and(|(keys, _)| ctx.input(|i| keys.iter().any(|&k| i.key_down(k))));
            if !still_held {
                self.nav_held_key = None;
            } else if now >= self.nav_next_repeat_at {
                step = group.unwrap().1;
                self.nav_next_repeat_at = now + NAV_REPEAT_INTERVAL;
            }
        }

        if step != 0 {
            let (shift, ctrl) = ctx.input(|i| (i.modifiers.shift, i.modifiers.command || i.modifiers.ctrl));
            self.step_selection_with_mods(step, shift, ctrl);
            self.grid_scroll_pending = true;
        }
        if self.nav_held_key.is_some() {
            // Keep polling every frame while a key is held so the repeat
            // timer above fires promptly instead of waiting for the next
            // externally-triggered repaint.
            ctx.request_repaint();
        }
    }

}

/// Decodes an image to RGBA8. JPEGs go through libjpeg-turbo (the same
/// SIMD-accelerated decoder gdk-pixbuf/geeqie use), which is far faster than
/// the pure-Rust decoder in the `image` crate; everything else falls back to
/// `image::open`.
fn decode_to_rgba(path: &Path) -> Result<image::RgbaImage, String> {
    if is_raw_file(path) {
        // The embedded full-size preview when the file has one (fast, and
        // the camera's own rendering), otherwise a developed raw.
        return rawler::analyze::extract_full_pixels(path, &Default::default())
            .map(|img| img.to_rgba8())
            .map_err(|e| e.to_string());
    }

    if is_pdf_file(path) {
        return render_pdf_pages(path, PDF_PREVIEW_HEIGHT);
    }

    // The format comes from the file's first bytes, not its name, so a
    // JPEG saved as .webp (Snapseed does this) still opens.
    let reader = image::ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .map_err(|e| e.to_string())?;
    if reader.format() == Some(image::ImageFormat::Jpeg) {
        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        if let Ok(rgba) = turbojpeg::decompress_image::<image::Rgba<u8>>(&bytes) {
            return Ok(rgba);
        }
    }
    reader.decode().map(|img| img.to_rgba8()).map_err(|e| e.to_string())
}

/// A PDF's document info from poppler's `pdfinfo`, laid out like EXIF: the
/// title as the headline, the main fields up front, the rest folded away.
fn pdf_info(path: &Path) -> Option<ExifInfo> {
    let out = std::process::Command::new("pdfinfo").arg(path).output().ok()?;
    let mut fields: Vec<(String, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(_, v)| !v.is_empty())
        .collect();
    let mut take = |k: &str| fields.iter().position(|f| f.0 == k).map(|i| fields.remove(i).1);
    let camera = Some(take("Title").unwrap_or_else(|| "Untitled PDF".to_string()));
    let mut key = Vec::new();
    for (k, label) in [
        ("Pages", "Pages"),
        ("Author", "Author"),
        ("Page size", "Page size"),
        ("CreationDate", "Created"),
        ("ModDate", "Modified"),
        ("PDF version", "PDF version"),
    ] {
        if let Some(v) = take(k) {
            key.push((label.to_string(), v));
        }
    }
    Some(ExifInfo { camera, key, other: fields, radial: RadialStats::default() })
}

/// Page height of the PDF preview: screen-sized, not print-sized, so it
/// renders fast and still has headroom to zoom.
const PDF_PREVIEW_HEIGHT: u32 = 1400;
/// Tallest sharp re-render when zoomed in (two pages at this height are
/// already a few hundred MB of pixels).
const PDF_MAX_HEIGHT: u32 = 5600;

/// Pages 1 and 2 of a PDF side by side, each `height` px tall (just page 1
/// for a one-page PDF). Each page is a poppler `pdftoppm` run, both at once,
/// writing PPM straight to memory.
fn render_pdf_pages(path: &Path, height: u32) -> Result<image::RgbaImage, String> {
    let render = |page: &str| {
        let out = std::process::Command::new("pdftoppm")
            .args(["-f", page, "-l", page, "-singlefile", "-scale-to-x", "-1"])
            .args(["-scale-to-y", &height.to_string()])
            .arg(path)
            .output()
            .map_err(|e| format!("pdftoppm: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        image::load_from_memory_with_format(&out.stdout, image::ImageFormat::Pnm)
            .map(|img| img.to_rgba8())
            .map_err(|e| e.to_string())
    };
    let (first, second) = thread::scope(|s| {
        let second = s.spawn(|| render("2"));
        (render("1"), second.join().unwrap())
    });
    let first = first?;
    let Ok(second) = second else { return Ok(first) };
    let gap = (height / 40).max(2);
    let mut both = image::RgbaImage::new(
        first.width() + gap + second.width(),
        first.height().max(second.height()),
    );
    image::imageops::replace(&mut both, &first, 0, 0);
    image::imageops::replace(&mut both, &second, (first.width() + gap) as i64, 0);
    Ok(both)
}

/// The frames of an animated GIF or WebP, composited to the full canvas.
/// None for other formats and for still WebPs. Goes by the file's
/// contents, like `decode_to_rgba`, not its extension.
fn anim_frames(path: &Path) -> Option<image::Frames<'static>> {
    use image::{AnimationDecoder, ImageFormat};
    let reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let format = reader.format()?;
    let file = reader.into_inner();
    match format {
        ImageFormat::Gif => Some(image::codecs::gif::GifDecoder::new(file).ok()?.into_frames()),
        ImageFormat::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(file).ok()?;
            decoder.has_animation().then(|| decoder.into_frames())
        }
        _ => None,
    }
}

/// A decoded frame and its delay in seconds.
fn frame_with_delay(frame: image::Frame) -> (image::RgbaImage, f64) {
    let (num, den) = frame.delay().numer_denom_ms();
    let ms = num as f64 / den.max(1) as f64;
    // Browsers treat 0-10 ms delays as 100 ms; match that.
    let secs = if ms <= 10.0 { 0.1 } else { ms / 1000.0 };
    (frame.into_buffer(), secs)
}

/// The first frame plus the rest, stopping at a decode error or once the
/// frames pass ANIM_BYTE_BUDGET.
fn collect_anim(
    first: (image::RgbaImage, f64),
    rest: image::Frames<'static>,
) -> Vec<(image::RgbaImage, f64)> {
    let mut bytes = first.0.as_raw().len();
    let mut out = vec![first];
    for frame in rest {
        let Ok(frame) = frame else { break };
        let frame = frame_with_delay(frame);
        bytes += frame.0.as_raw().len();
        if bytes > ANIM_BYTE_BUDGET {
            break;
        }
        out.push(frame);
    }
    out
}

/// Every frame of an animated GIF or WebP, with delays.
#[cfg(test)]
fn decode_anim_frames(path: &Path) -> Option<Vec<(image::RgbaImage, f64)>> {
    let mut frames = anim_frames(path)?;
    let first = frame_with_delay(frames.next()?.ok()?);
    Some(collect_anim(first, frames))
}

fn render_frames(frames: &[(image::RgbaImage, f64)], looks: &[looks::Look]) -> Vec<(ColorImage, f64)> {
    frames.iter().map(|(img, d)| (render_filtered(img, looks).0, *d)).collect()
}

/// The pixels as shown: the stack of looks applied to the original, plus the
/// histogram of that result.
fn render_filtered(original: &image::RgbaImage, looks: &[looks::Look]) -> (ColorImage, Histogram) {
    let scaled;
    let original = if original.width().max(original.height()) > DISPLAY_MAX_SIDE {
        let k = DISPLAY_MAX_SIDE as f32 / original.width().max(original.height()) as f32;
        let w = ((original.width() as f32 * k).round() as u32).max(1);
        let h = ((original.height() as f32 * k).round() as u32).max(1);
        scaled = image::imageops::resize(original, w, h, image::imageops::FilterType::Triangle);
        &scaled
    } else {
        original
    };
    let (w, h) = (original.width() as usize, original.height() as usize);
    if looks.is_empty() {
        let raw = original.as_raw();
        return (ColorImage::from_rgba_unmultiplied([w, h], raw), Histogram::from_rgba(raw));
    }
    let out = looks::apply_stack(original.as_raw(), w, h, looks);
    (ColorImage::from_rgba_unmultiplied([w, h], &out), Histogram::from_rgba(&out))
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

const EXIF_KEY_TAGS: &[(exif::Tag, &str)] = &[
    (exif::Tag::DateTimeOriginal, "Date Taken"),
    (exif::Tag::PhotographicSensitivity, "ISO"),
    (exif::Tag::ExposureTime, "Shutter Speed"),
    (exif::Tag::FNumber, "F-Stop"),
    (exif::Tag::FocalLength, "Focal Length"),
    (exif::Tag::LensModel, "Lens"),
];

/// Plain text of an ASCII EXIF field, without the quotes `display_value` adds.
fn exif_ascii(exif_data: &exif::Exif, tag: exif::Tag) -> Option<String> {
    let field = exif_data.get_field(tag, exif::In::PRIMARY)?;
    match &field.value {
        exif::Value::Ascii(parts) => {
            let text = parts
                .iter()
                .map(|p| String::from_utf8_lossy(p).trim_matches(char::from(0)).trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// "Make Model", dropping the make when the model already starts with it
/// (e.g. Canon writes Make "Canon", Model "Canon EOS R5").
fn camera_name(exif_data: &exif::Exif) -> Option<String> {
    let make = exif_ascii(exif_data, exif::Tag::Make);
    let model = exif_ascii(exif_data, exif::Tag::Model);
    match (make, model) {
        (Some(make), Some(model)) => {
            let make_word = make.split_whitespace().next().unwrap_or(&make).to_lowercase();
            if model.to_lowercase().starts_with(&make_word) {
                Some(model)
            } else {
                Some(format!("{make} {model}"))
            }
        }
        (make, model) => model.or(make),
    }
}

/// EXIF for camera raws whose container `kamadak-exif` can't walk (RW2, RAF,
/// CR3, ...), via rawler's own metadata decode.
fn raw_metadata(path: &Path) -> Option<rawler::decoders::RawMetadata> {
    use rawler::decoders::RawDecodeParams;
    let src = rawler::rawsource::RawSource::new(path).ok()?;
    let decoder = rawler::get_decoder(&src).ok()?;
    decoder.raw_metadata(&src, &RawDecodeParams::default()).ok()
}

fn rat_f32(r: &rawler::formats::tiff::Rational) -> Option<f32> {
    (r.d != 0).then(|| r.n as f32 / r.d as f32)
}

fn exif_info_from_raw(path: &Path) -> Option<ExifInfo> {
    let md = raw_metadata(path)?;
    let e = &md.exif;
    let focal_mm = e.focal_length.as_ref().and_then(rat_f32);
    let shutter_secs = e.exposure_time.as_ref().and_then(rat_f32);
    let fstop = e.fnumber.as_ref().and_then(rat_f32);
    let iso = e.iso_speed_ratings.map(|v| v as u32).or(e.iso_speed).map(|v| v as f32);

    let make = md.make.trim();
    let model = md.model.trim();
    let camera = match (make.is_empty(), model.is_empty()) {
        (_, true) if make.is_empty() => None,
        (_, true) => Some(make.to_string()),
        (true, false) => Some(model.to_string()),
        (false, false) if model.to_ascii_lowercase().starts_with(&make.to_ascii_lowercase()) => {
            Some(model.to_string())
        }
        (false, false) => Some(format!("{make} {model}")),
    };

    let mut key = Vec::new();
    if let Some(d) = &e.date_time_original {
        key.push(("Date Taken".to_string(), d.clone()));
    }
    if let Some(l) = e.lens_model.clone().or_else(|| md.lens.as_ref().map(|l| l.lens_name.clone())) {
        key.push(("Lens".to_string(), l));
    }
    if let Some(v) = iso {
        key.push(("ISO".to_string(), format!("{v:.0}")));
    }
    if let Some(t) = shutter_secs {
        let text = if t >= 1.0 { format!("{t:.1} s") } else { format!("1/{:.0} s", 1.0 / t) };
        key.push(("Shutter Speed".to_string(), text));
    }
    if let Some(f) = fstop {
        key.push(("F-Stop".to_string(), format!("f/{f:.1}")));
    }
    if let Some(f) = focal_mm {
        key.push(("Focal Length".to_string(), format!("{f:.1} mm")));
    }

    Some(ExifInfo {
        camera,
        key,
        other: Vec::new(),
        radial: RadialStats { focal_mm, shutter_secs, fstop, iso },
    })
}

fn read_exif(path: &Path) -> ExifInfo {
    let empty = || ExifInfo { camera: None, key: Vec::new(), other: Vec::new(), radial: RadialStats::default() };
    if is_pdf_file(path) {
        return pdf_info(path).unwrap_or_else(empty);
    }
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return empty(),
    };
    let mut bufreader = std::io::BufReader::new(file);
    let exif_reader = exif::Reader::new();
    let exif_data = match exif_reader.read_from_container(&mut bufreader) {
        Ok(d) => d,
        Err(_) if is_raw_file(path) => return exif_info_from_raw(path).unwrap_or_else(empty),
        Err(_) => return empty(),
    };

    let camera = camera_name(&exif_data);
    let mut key = Vec::new();
    let mut other = Vec::new();
    for field in exif_data.fields() {
        if camera.is_some() && matches!(field.tag, exif::Tag::Make | exif::Tag::Model) {
            continue;
        }
        let value = field.display_value().with_unit(&exif_data).to_string();
        match EXIF_KEY_TAGS.iter().find(|(tag, _)| *tag == field.tag) {
            Some((_, label)) => key.push((label.to_string(), value)),
            None => other.push((field.tag.to_string(), value)),
        }
    }

    // Plain "Date" (0x132) is a fallback for cameras that don't write
    // DateTimeOriginal.
    if !key.iter().any(|(label, _)| *label == "Date Taken") {
        if let Some(field) = exif_data.get_field(exif::Tag::DateTime, exif::In::PRIMARY) {
            let value = field.display_value().with_unit(&exif_data).to_string();
            key.push(("Date Taken".to_string(), value));
        }
    }

    let preferred_order = ["Date Taken", "Lens", "ISO", "Shutter Speed", "F-Stop", "Focal Length"];
    key.sort_by_key(|(label, _)| {
        preferred_order.iter().position(|o| o == label).unwrap_or(usize::MAX)
    });
    other.sort_by(|a, b| a.0.cmp(&b.0));

    let radial = RadialStats {
        focal_mm: exif_data
            .get_field(exif::Tag::FocalLength, exif::In::PRIMARY)
            .and_then(|f| exif_rational_f32(&f.value)),
        shutter_secs: exif_data
            .get_field(exif::Tag::ExposureTime, exif::In::PRIMARY)
            .and_then(|f| exif_rational_f32(&f.value)),
        fstop: exif_data
            .get_field(exif::Tag::FNumber, exif::In::PRIMARY)
            .and_then(|f| exif_rational_f32(&f.value)),
        iso: exif_data
            .get_field(exif::Tag::PhotographicSensitivity, exif::In::PRIMARY)
            .and_then(|f| exif_uint_f32(&f.value)),
    };

    ExifInfo { camera, key, other, radial }
}

impl eframe::App for GeeqApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if std::mem::take(&mut self.release_after_drag_out) {
            raw_input.events.push(egui::Event::PointerGone);
            raw_input.events.push(egui::Event::PointerButton {
                pos: egui::Pos2::new(-1.0, -1.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: raw_input.modifiers,
            });
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.kgallery_at_start {
            self.kgallery_at_start = false;
            self.open_kgallery(ctx);
        }
        if let Some(gallery) = self.kgallery.as_mut() {
            let mut outcome = kgallery::Outcome::Open;
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(Color32::BLACK))
                .show(ctx, |ui| outcome = gallery.ui(ui));
            if matches!(outcome, kgallery::Outcome::Closed) {
                self.kgallery = None;
            }
            return;
        }
        if self.radial.is_some()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.close_radial();
        }
        // The delete confirm owns the keyboard until answered: Enter is
        // Yes, Esc is No, and no other key reaches geeq.
        let mut confirm_keys = (false, false);
        if self.confirm_delete.is_some() {
            confirm_keys = ctx.input_mut(|i| {
                let keys = (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                );
                i.events.retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_)));
                keys
            });
        }
        self.handle_nav_keys(ctx);
        self.drain_load_messages(ctx);
        self.drain_pull();
        self.tick_animation(ctx);

        if !ctx.wants_keyboard_input() {
            let video_enlarged = self.video.as_ref().is_some_and(|v| v.enlarged.is_some());
            if !self.slideshow
                && !video_enlarged
                && !self.multi_selected.is_empty()
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.clear_multi_selection();
            }
            if !self.slideshow
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::A))
            {
                self.select_all_files();
            }
            if !self.slideshow
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
            {
                if let Some(idx) = self.selected_index {
                    self.toggle_multi_select(idx, false);
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::C)) {
                self.set_compact(!self.compact);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F)) {
                self.filter_mode = !self.filter_mode;
                self.refilter();
            }
            if !self.slideshow && ctx.input(|i| i.key_pressed(egui::Key::S)) {
                self.start_slideshow(ctx);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::K)) {
                self.open_kgallery(ctx);
            }
            if !self.slideshow && ctx.input(|i| i.key_pressed(egui::Key::G)) {
                self.grid_mode = !self.grid_mode;
                self.grid_scroll_pending = true;
            }
            if self.grid_mode && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.grid_mode = false;
            }
            // Number keys toggle looks in filter mode, label groups 0-4 otherwise
            // (acting on all multi-selected files when any are selected).
            if self.filter_mode {
                for (i, key) in DIGIT_KEYS.iter().enumerate() {
                    if ctx.input(|inp| inp.key_pressed(*key)) {
                        self.toggle_look(i);
                    }
                }
            } else {
                let targets = self.active_targets();
                if !targets.is_empty() {
                    let zoom_reset_wanted = self.zoom > ZOOM_MIN
                        && self.picture_rect.is_some_and(|r| {
                            ctx.input(|inp| inp.pointer.hover_pos().is_some_and(|p| r.contains(p)))
                        });
                    if !zoom_reset_wanted
                        && ctx.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, egui::Key::Num0))
                    {
                        self.toggle_tag_many(ctx, 0, &targets);
                    }
                    for (i, key) in DIGIT_KEYS.iter().take(TAG_COUNT - 1).enumerate() {
                        if ctx.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, *key)) {
                            self.toggle_tag_many(ctx, i + 1, &targets);
                        }
                    }
                }
            }
        }

        if ctx.input(|i| i.key_pressed(egui::Key::Backslash)) {
            let targets = self.active_targets();
            if !targets.is_empty() {
                self.toggle_tag_many(ctx, 0, &targets);
            }
        }

        if self.slideshow {
            self.run_slideshow(ctx);
            return;
        }

        if !ctx.wants_keyboard_input() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)) {
            self.undo_last(ctx);
        }

        self.drag_out(ctx);
        self.show_drop_targets(ctx);
        self.show_notice(ctx);

        // While files are being dragged, their name or count follows the pointer.
        if let Some(dragged) = egui::DragAndDrop::payload::<DraggedFiles>(ctx) {
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            if let Some(pos) = ctx.pointer_latest_pos() {
                let label = if dragged.0.len() == 1 {
                    format!("➡ {}", file_name_of(&dragged.0[0]))
                } else {
                    format!("➡ {} files", dragged.0.len())
                };
                egui::Area::new(egui::Id::new("geeq_drag_ghost"))
                    .order(egui::Order::Tooltip)
                    .fixed_pos(pos + egui::vec2(14.0, 6.0))
                    .interactable(false)
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.label(label);
                        });
                    });
            }
        }

        // Bottom bar for numbered label groups: group 0 (always on clipboard)
        // and one-click Copy buttons for groups 1-9.
        self.show_groups_bar(ctx);

        // Directory-wide displays (phase plot, sharpness histogram) span the
        // full window width, so this is registered before any SidePanel
        // claims a vertical strip - it becomes the outermost bottom panel,
        // with the nav panel and image view rendered in the space above it.
        let has_stats = !self.exposure_points.is_empty() || !self.sharpness_points.is_empty();
        egui::TopBottomPanel::bottom("dir_panel")
            .resizable(true)
            .default_height(150.0)
            .height_range(40.0..=600.0)
            .show_animated(ctx, self.show_dir_stats && has_stats && !self.is_video_only(), |ui| {
                let current_path = self.loaded.as_ref().map(|l| l.path.as_path());
                // Plots scale with the panel, so dragging its edge resizes them.
                let plot_h = (ui.available_height() - 22.0).max(20.0);
                ui.horizontal_top(|ui| {
                    if !self.exposure_points.is_empty() {
                        ui.vertical(|ui| {
                            ui.label(format!("Exposure — {} photo(s)", self.exposure_points.len()));
                            draw_phase_plot_3d(ui, &self.exposure_points, current_path, plot_h);
                        });
                        ui.separator();
                    }
                    if !self.sharpness_points.is_empty() {
                        ui.vertical(|ui| {
                            ui.label(format!("Sharpness — {} photo(s)", self.sharpness_points.len()));
                            draw_sharpness_histogram(ui, &self.sharpness_points, current_path, plot_h);
                        });
                    }
                });
            });

        // Options panel: docked to the left edge, outside (left of) the nav
        // panel, so it slides open from the screen's left edge.
        egui::SidePanel::left("options_panel")
            .resizable(false)
            .default_width(220.0)
            .show_animated(ctx, self.show_options, |ui| {
                ui.heading("Options");
                ui.separator();
                if ui.checkbox(&mut self.show_hidden_folders, "Show hidden folders").changed() {
                    save_show_hidden_folders(self.show_hidden_folders);
                    self.rescan_dir();
                }
                if ui.checkbox(&mut self.show_hidden, "Show hidden files").changed() {
                    self.rescan_dir();
                    self.spawn_dir_scans();
                }
                if ui.checkbox(&mut self.grid_mode, "Thumbnail grid (G)").changed() {
                    self.grid_scroll_pending = true;
                }

                if ui
                    .checkbox(&mut self.start_in_grid, "Start in thumbnail grid")
                    .on_hover_text("Open geeq on the folder's thumbnail grid instead of the top photo")
                    .changed()
                {
                    save_start_in_grid(self.start_in_grid);
                }
                let mut compact = self.compact;
                if ui
                    .checkbox(&mut compact, "Compact UI (C)")
                    .on_hover_text("Full-window picture; everything else in the right-click radial menu")
                    .changed()
                {
                    self.set_compact(compact);
                }

                ui.checkbox(&mut self.show_dir_stats, "Folder stats panel (bottom)");

                ui.separator();
                ui.heading("Live filters");
                if ui.checkbox(&mut self.filter_mode, "Filter mode (F)").changed() {
                    self.refilter();
                }
                ui.horizontal(|ui| {
                    if ui.button("Load looks…").clicked() {
                        if let Some(p) = rfd::FileDialog::new()
                            .set_title("snaplite looks export")
                            .add_filter("snaplite looks (json)", &["json"])
                            .pick_file()
                        {
                            self.load_looks_file(p, true);
                        }
                    }
                    if self.looks_path.is_some() && ui.button("Reload").clicked() {
                        if let Some(p) = self.looks_path.clone() {
                            let keep = self.active_looks.clone();
                            self.load_looks_file(p, false);
                            if self.looks_error.is_none() {
                                self.active_looks =
                                    keep.into_iter().filter(|&i| i < self.looks_lib.len()).collect();
                                self.refilter();
                            }
                        }
                    }
                });
                if let Some(err) = &self.looks_error {
                    ui.colored_label(Color32::LIGHT_RED, err);
                }
                if self.looks_lib.is_empty() {
                    ui.label("Export looks from snaplite (Looks > Export looks), then load the file.");
                } else {
                    let mut toggle = None;
                    for (i, look) in self.looks_lib.iter().enumerate() {
                        let on = self.active_looks.contains(&i);
                        let label = if i < 9 {
                            format!("{}  {}", i + 1, look.name)
                        } else {
                            format!("   {}", look.name)
                        };
                        if ui.selectable_label(on, label).clicked() {
                            toggle = Some(i);
                        }
                    }
                    if let Some(i) = toggle {
                        self.toggle_look(i);
                    }
                    if !self.active_looks.is_empty() && ui.button("Clear").clicked() {
                        self.active_looks.clear();
                        self.refilter();
                    }
                    ui.label("Looks stack in the order switched on.");
                }

                ui.separator();
                ui.heading("Slideshow");
                ui.add(
                    egui::Slider::new(&mut self.slideshow_interval, 3.0..=30.0)
                        .suffix(" s")
                        .text("per image"),
                );
                ui.checkbox(&mut self.slideshow_shuffle, "Shuffle");
                if ui
                    .button("Start fullscreen (S)")
                    .on_hover_text("Cycles this folder with the selected filters. Esc, S or a click exits.")
                    .clicked()
                {
                    self.start_slideshow(ctx);
                }

                ui.separator();
                ui.heading("Recent Directories");
                ui.label("Weighted by files viewed/rotated/clipped there.");
                if self.dir_activity.is_empty() {
                    ui.label("No activity recorded yet.");
                } else {
                    let mut recent: Vec<(PathBuf, u32)> =
                        self.dir_activity.iter().map(|(p, &w)| (p.clone(), w)).collect();
                    recent.sort_by(|a, b| b.1.cmp(&a.1));
                    recent.truncate(15);

                    let mut jump_to = None;
                    egui::ScrollArea::vertical()
                        .id_salt("recent_dirs_scroll")
                        .max_height(240.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for (dir, weight) in &recent {
                                let is_current = *dir == self.current_dir;
                                let label = format!("{}  ({weight})", dir.display());
                                if ui.selectable_label(is_current, label).clicked() {
                                    jump_to = Some(dir.clone());
                                }
                            }
                        });
                    if let Some(dir) = jump_to {
                        self.navigate_to(dir);
                    }
                }
            });

        egui::SidePanel::left("nav_panel")
            .resizable(true)
            .default_width(280.0)
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin { left: 8, right: 0, top: 8, bottom: 8 }),
            )
            .show_animated(ctx, self.show_nav_panel, |ui| {
                ui.horizontal(|ui| {
                    if !self.compact {
                        let toggle_label = if self.show_options { "⟨ Options" } else { "☰ Options" };
                        if ui.button(toggle_label).clicked() {
                            self.show_options = !self.show_options;
                        }
                    }
                    ui.heading("Folders");
                });

                ui.horizontal(|ui| {
                    if ui.button("Up").clicked() {
                        self.navigate_up();
                    }
                    if ui.button("Choose...").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            self.navigate_to(dir);
                        }
                    }
                });

                egui::CollapsingHeader::new("⭐ Favorites")
                    .default_open(false)
                    .show(ui, |ui| {
                        let favorites = self.compute_favorites();
                        if favorites.is_empty() {
                            ui.label("No activity recorded yet.");
                        } else {
                            let mut jump_to = None;
                            for (dir, weight, merged) in &favorites {
                                let label = if *merged > 1 {
                                    format!("{}  ({weight}, {merged} folders)", dir.display())
                                } else {
                                    format!("{}  ({weight})", dir.display())
                                };
                                let is_current = *dir == self.current_dir;
                                if ui.selectable_label(is_current, label).clicked() {
                                    jump_to = Some(dir.clone());
                                }
                            }
                            if let Some(dir) = jump_to {
                                self.navigate_to(dir);
                            }
                        }
                    });

                ui.separator();

                let path_edit = ui.add(
                    egui::TextEdit::singleline(&mut self.path_input)
                        .desired_width(ui.available_width()),
                );
                if path_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let candidate = PathBuf::from(&self.path_input);
                    if candidate.is_dir() {
                        self.navigate_to(candidate);
                    } else {
                        self.error = Some("Not a valid directory".to_string());
                    }
                }

                ui.separator();

                // Folder surfer: subdirectories of the current directory.
                // Files dragged from the list or grid drop onto these.
                let mut dropped = None;
                egui::ScrollArea::vertical()
                    .id_salt("subdirs_scroll")
                    .auto_shrink([false, false])
                    .max_height(ui.available_height() * 0.3)
                    .show(ui, |ui| {
                        ui.with_layout(
                            egui::Layout::top_down_justified(egui::Align::LEFT),
                            |ui| {
                                if ui.selectable_label(false, "📁 .").clicked() {
                                    self.rescan_dir();
                                }
                                let mut targets: Vec<(String, PathBuf)> = Vec::new();
                                if let Some(parent) = self.current_dir.parent() {
                                    targets.push(("📁 ..".to_string(), parent.to_path_buf()));
                                }
                                for dir in &self.subdirs {
                                    let name = dir
                                        .file_name()
                                        .map(|n| n.to_string_lossy().to_string())
                                        .unwrap_or_default();
                                    targets.push((format!("📁 {name}"), dir.clone()));
                                }
                                for (label, dir) in targets {
                                    let resp = ui.selectable_label(false, label);
                                    if resp.dnd_hover_payload::<DraggedFiles>().is_some() {
                                        ui.painter().rect_stroke(
                                            resp.rect,
                                            2.0,
                                            ui.visuals().selection.stroke,
                                            egui::StrokeKind::Inside,
                                        );
                                    }
                                    if let Some(dragged) = resp.dnd_release_payload::<DraggedFiles>() {
                                        dropped = Some((dragged.0.clone(), dir));
                                    } else if resp.clicked() {
                                        self.navigate_to(dir);
                                    }
                                }
                            },
                        );
                    });

                if let Some((files, dir)) = dropped {
                    self.move_files_to_dir(ctx, files, dir);
                }

                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if self.multi_selected.is_empty() {
                        ui.label(format!("Files ({})", self.files.len()));
                    } else {
                        ui.colored_label(
                            Color32::from_rgb(120, 195, 250),
                            format!("Files ({}/{})", self.multi_selected.len(), self.files.len()),
                        );
                    }
                    self.types_menu(ui);
                    if ui
                        .button(format!("⇅ {}", self.sort_by.label()))
                        .on_hover_text("Sort files: name → time (newest first) → size (largest first)")
                        .clicked()
                    {
                        self.cycle_sort();
                    }
                    let group_label = match self.group_by {
                        GroupBy::None => "⊞ Group".to_string(),
                        GroupBy::Year => "⊞ Year".to_string(),
                        GroupBy::Month => "⊞ Month".to_string(),
                    };
                    if ui
                        .add(egui::Button::new(group_label).selected(self.group_by != GroupBy::None))
                        .on_hover_text("Group files by modified date: off → year → month")
                        .clicked()
                    {
                        self.cycle_group_by();
                    }
                });

                // File list. Click to open, Ctrl+Click / Shift+Click to multi-select,
                // right-click for groups 0-4 / Delete / Move, or drag onto a folder.
                let (list_mods, list_sec_pressed, list_interact_pos) = ui.input(|i| {
                    (
                        i.modifiers,
                        i.pointer.button_pressed(egui::PointerButton::Secondary),
                        i.pointer.interact_pos(),
                    )
                });
                let font_id = egui::TextStyle::Body.resolve(ui.style());
                let text_color = ui.visuals().text_color();
                egui::ScrollArea::vertical()
                    .id_salt("files_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.with_layout(
                            egui::Layout::top_down_justified(egui::Align::LEFT),
                            |ui| {
                                if self.group_by == GroupBy::None {
                                    for (idx, file) in self.files.clone().into_iter().enumerate() {
                                        self.draw_file_row(
                                            ui,
                                            ctx,
                                            idx,
                                            file,
                                            &font_id,
                                            text_color,
                                            list_mods,
                                            list_sec_pressed,
                                            list_interact_pos,
                                        );
                                    }
                                } else {
                                    let groups = group_ranges(&self.file_groups);
                                    let files = self.files.clone();
                                    let dir_key = self.current_dir.clone();
                                    for (label, start, end) in groups {
                                        let count = end - start;
                                        egui::CollapsingHeader::new(format!("{label} ({count})"))
                                            .id_salt(("file_group", &dir_key, &label))
                                            .default_open(true)
                                            .show(ui, |ui| {
                                                for idx in start..end {
                                                    self.draw_file_row(
                                                        ui,
                                                        ctx,
                                                        idx,
                                                        files[idx].clone(),
                                                        &font_id,
                                                        text_color,
                                                        list_mods,
                                                        list_sec_pressed,
                                                        list_interact_pos,
                                                    );
                                                }
                                            });
                                    }
                                }
                            },
                        );
                    });
            });

        // Top-level (not nested in the image pane) so its edge drags like
        // the nav panel's, without the image's pan area stealing the grab.
        let show_info = self.show_info_panel
            && !self.grid_mode
            && self.video.is_none()
            && self.loaded.is_some();
        // Histogram + EXIF live in a resizable panel docked to the right
        // of the remaining central space, so the divider can be dragged.
        // It can be collapsed away entirely (sliding out to the right)
        // to give the image more room.
        egui::SidePanel::right("info_panel")
            .resizable(true)
            .default_width(260.0)
            .width_range(120.0..=700.0)
            .show_animated(ctx, show_info, |ui| {
                // Also drawn while sliding shut, after the image may be gone.
                let Some(loaded) = self.loaded.as_ref() else { return };
                // Long values truncate instead of pinning the panel wide.
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                ui.heading("Histogram");
                match &loaded.histogram {
                    Some(histogram) => draw_histogram(ui, histogram),
                    None => {
                        ui.label("Computing...");
                    }
                }

                ui.separator();
                let pdf = is_pdf_file(&loaded.path);
                ui.heading(if pdf { "Document" } else { "EXIF" });
                match &loaded.exif {
                    Some(exif) => {
                        egui::ScrollArea::vertical()
                            .id_salt("exif_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if exif.camera.is_none() && exif.key.is_empty() && exif.other.is_empty() {
                                    ui.label("No EXIF data found.");
                                    return;
                                }
                                ui.label(
                                    egui::RichText::new(
                                        exif.camera.as_deref().unwrap_or("Unknown camera"),
                                    )
                                    .size(18.0)
                                    .strong(),
                                );
                                ui.add_space(4.0);
                                if !exif.key.is_empty() {
                                    egui::Grid::new("exif_key_grid")
                                        .num_columns(2)
                                        .striped(true)
                                        .show(ui, |ui| {
                                            for (tag, value) in &exif.key {
                                                ui.label(tag);
                                                ui.label(value);
                                                ui.end_row();
                                            }
                                        });
                                }
                                if !exif.other.is_empty() {
                                    ui.add_space(4.0);
                                    egui::CollapsingHeader::new(format!(
                                        "Other {} ({})",
                                        if pdf { "fields" } else { "EXIF" },
                                        exif.other.len()
                                    ))
                                    .default_open(false)
                                    .show(ui, |ui| {
                                        egui::Grid::new("exif_other_grid")
                                            .num_columns(2)
                                            .striped(true)
                                            .show(ui, |ui| {
                                                for (tag, value) in &exif.other {
                                                    ui.label(tag);
                                                    ui.label(value);
                                                    ui.end_row();
                                                }
                                            });
                                    });
                                }
                            });
                    }
                    None => {
                        ui.label("Reading...");
                    }
                }
            });

        // The picture fills the window; everything else is reached through
        // the right-click radial menu.
        let central_frame = if self.grid_mode {
            egui::Frame::central_panel(&ctx.style()).inner_margin(egui::Margin::same(GRID_GAP as i8))
        } else if !self.compact {
            egui::Frame::central_panel(&ctx.style())
        } else {
            egui::Frame::new().fill(Color32::BLACK)
        };
        egui::CentralPanel::default().frame(central_frame).show(ctx, |ui| {
            let central_rect = ui.max_rect();
            let mut right_click_used = false;
            if let Some(err) = self.error.as_ref().filter(|_| !self.compact) {
                ui.colored_label(Color32::LIGHT_RED, err);
                ui.separator();
            }
            self.draw_central(ui, ctx, &mut right_click_used);

            if let Some(err) = self.error.as_ref().filter(|_| self.compact) {
                ui.painter().text(
                    central_rect.left_top() + egui::vec2(12.0, 10.0),
                    egui::Align2::LEFT_TOP,
                    err,
                    egui::FontId::proportional(14.0),
                    Color32::LIGHT_RED,
                );
            }

            let opens_radial = self.should_open_picture_radial(ctx, ui, central_rect, right_click_used);
            if opens_radial {
                if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                    self.close_radial();
                    self.radial = Some(pos);
                    self.radial_press_pos = pos;
                    let outer = RADIAL_RING + RADIAL_ITEM + 8.0;
                    let clamped = clamp_radial_center(pos, ctx.screen_rect(), outer);
                    self.radial_entered_center = pos.distance(clamped) <= FILE_RING_INNER;
                    self.radial_quick_eligible = false;
                    self.radial_held = true;
                    self.radial_moved = false;
                    self.radial_opened_at = ctx.input(|i| i.time);
                }
            }
        });

        self.show_radial(ctx);
        self.show_delete_confirm(ctx, confirm_keys);
    }
}

/// What a slot in the right-click radial menu does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RadialAction {
    Files,
    Info,
    Grid,
    Options,
    FullUi,
    Slideshow,
    KGallery,
    Filters,
    Rotate,
    Pause,
    KdeConnect,
    Player,
    Reader,
    Snaplite,
    /// Inner number ring: put the file in numbered group N (0-4).
    Tag(usize),
}

/// Picture radial: distance from center to the outer (Files/Info/...) ring and each slot's radius.
const RADIAL_RING: f32 = 116.0;
const RADIAL_ITEM: f32 = 33.0;
/// How far past the picture ring the far Move slot sits, and the row height of
/// the Move folder column.
const RADIAL_MOVE_GAP: f32 = 80.0;
const RADIAL_ROW: f32 = 22.0;

/// Shared inner number ring (groups 0-4) and file-list far Delete | Move ring:
/// - 0..FILE_RING_INNER: compact safe center (quick click in file list -> group 0)
/// - FILE_RING_INNER..FILE_RING_OUTER: tight inner ring with numbered groups 0-4
///   (used in both the file-list radial and inside the main image radial)
/// - FILE_FAR_INNER..FILE_FAR_OUTER: file-list far ring split Delete (left) | Move (right)
const FILE_RING_INNER: f32 = 16.0;
const FILE_TAG_RING: f32 = 46.0;
const FILE_RING_OUTER: f32 = 74.0;
const FILE_FAR_INNER: f32 = 106.0;
const FILE_FAR_OUTER: f32 = 150.0;
/// Slight overshoot allowance past the drawn far ring while dragging.
const FILE_FAR_HIT_OUTER: f32 = 186.0;
/// Pointer must move past this from press position before a hold counts as a
/// drag (keeps quick clicks and clamped edge openings from misfiring).
const RADIAL_DRAG_DEADZONE: f32 = 10.0;
/// Minimum outward horizontal drag to arm a far-ring half when the menu had
/// to clamp away from the press point and the pointer has not crossed center.
const FAR_EDGE_MIN_DRAG: f32 = 18.0;
/// Right-click press+release faster than this (without dragging) defaults to
/// toggling the file in group 0 (always loaded into the clipboard).
const QUICK_CLICK_SECS: f64 = 0.25;
/// 15-degree clearance on either side of 12 and 6 o'clock separating far
/// Delete (left) and Move (right) so vertical overshoots stay neutral.
const FAR_SPLIT_RAD: f32 = 15.0 * std::f32::consts::PI / 180.0;
const FAR_SPLIT_SLOPE: f32 = 0.267_949_2; // tan(15 deg)
/// Width of the Move folder column in file-list mode.
const FILE_MOVE_COL_W: f32 = 240.0;

/// Builds per-file group badges like `"[0]"` or `"[0,3]"` for groups 0-4.
fn format_tag_marks(tags: &[Vec<PathBuf>; TAG_COUNT]) -> HashMap<PathBuf, String> {
    let mut numbers: HashMap<&PathBuf, Vec<String>> = HashMap::new();
    for (i, list) in tags.iter().enumerate() {
        for path in list {
            numbers.entry(path).or_default().push(i.to_string());
        }
    }
    numbers
        .into_iter()
        .map(|(path, nums)| (path.clone(), format!("[{}]", nums.join(","))))
        .collect()
}

/// Builds per-file sorted group indices for color-coded UI badges.
fn format_tag_lists(tags: &[Vec<PathBuf>; TAG_COUNT]) -> HashMap<PathBuf, Vec<usize>> {
    let mut map: HashMap<PathBuf, Vec<usize>> = HashMap::new();
    for (i, list) in tags.iter().enumerate() {
        for path in list {
            map.entry(path.clone()).or_default().push(i);
        }
    }
    map
}

/// Clamps a radial menu's center so a disc of radius `outer` stays on screen.
fn clamp_radial_center(pos: egui::Pos2, screen: egui::Rect, outer: f32) -> egui::Pos2 {
    let x = if screen.width() <= 2.0 * outer {
        screen.center().x
    } else {
        pos.x.clamp(screen.left() + outer, screen.right() - outer)
    };
    let y = if screen.height() <= 2.0 * outer {
        screen.center().y
    } else {
        pos.y.clamp(screen.top() + outer, screen.bottom() - outer)
    };
    egui::pos2(x, y)
}

/// Which zone of the file-list radial menu the pointer currently targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileRadialHit {
    Center,
    Group(usize),
    Delete,
    Move,
    Outside,
}

/// Hit-tests the file-list radial's three concentric zones:
/// empty center dead zone -> middle numbered groups (0-9) -> far Delete | Move.
/// While `held`, nothing fires until the pointer actually drags past
/// `RADIAL_DRAG_DEADZONE` from `press_pos`, and if clamping shifted `center`
/// away from `press_pos` (`!entered_center`), crossing the left Delete arc
/// rightward toward the menu never arms Delete.
fn file_radial_hit(
    center: egui::Pos2,
    pointer: egui::Pos2,
    held: bool,
    press_pos: egui::Pos2,
    moved: bool,
    entered_center: bool,
) -> FileRadialHit {
    if held && !moved {
        return FileRadialHit::Center;
    }
    let d = pointer - center;
    let dist = d.length();
    if dist <= FILE_RING_INNER {
        return FileRadialHit::Center;
    }
    if dist <= FILE_RING_OUTER {
        let turn = (d.y.atan2(d.x) + std::f32::consts::FRAC_PI_2).rem_euclid(std::f32::consts::TAU);
        let group = (turn / std::f32::consts::TAU * TAG_COUNT as f32).round() as usize % TAG_COUNT;
        return FileRadialHit::Group(group);
    }
    let far_max = if held { FILE_FAR_HIT_OUTER } else { FILE_FAR_OUTER + 8.0 };
    if dist >= FILE_FAR_INNER && dist <= far_max {
        if d.x < 0.0 && -d.x >= d.y.abs() * FAR_SPLIT_SLOPE {
            if !held || entered_center || (pointer.x - press_pos.x) <= -FAR_EDGE_MIN_DRAG {
                return FileRadialHit::Delete;
            }
            return FileRadialHit::Center;
        }
        if d.x > 0.0 && d.x >= d.y.abs() * FAR_SPLIT_SLOPE {
            if !held || entered_center || (pointer.x - press_pos.x) >= FAR_EDGE_MIN_DRAG {
                return FileRadialHit::Move;
            }
            return FileRadialHit::Center;
        }
    }
    FileRadialHit::Outside
}

/// Which zone of the main image radial the pointer currently targets:
/// compact center (✕) -> inner numbered groups (0-4) -> outer Files/Info ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PictureRadialHit {
    Center,
    Group(usize),
    Outer(usize),
}

fn picture_radial_hit(
    center: egui::Pos2,
    pointer: egui::Pos2,
    held: bool,
    moved: bool,
    has_target: bool,
    outer_count: usize,
) -> PictureRadialHit {
    if held && !moved {
        return PictureRadialHit::Center;
    }
    let d = pointer - center;
    let dist = d.length();
    if dist <= FILE_RING_INNER {
        return PictureRadialHit::Center;
    }
    let turn = (d.y.atan2(d.x) + std::f32::consts::FRAC_PI_2).rem_euclid(std::f32::consts::TAU);
    if has_target && dist <= FILE_RING_OUTER {
        let group = (turn / std::f32::consts::TAU * TAG_COUNT as f32).round() as usize % TAG_COUNT;
        return PictureRadialHit::Group(group);
    }
    if outer_count > 0 {
        let slot = (turn / std::f32::consts::TAU * outer_count as f32).round() as usize % outer_count;
        return PictureRadialHit::Outer(slot);
    }
    PictureRadialHit::Center
}

/// Paints a smooth curved annular band between radii `r_in` and `r_out`,
/// spanning angles `a0..=a1` (radians, standard screen coordinates).
fn paint_arc_band(
    painter: &egui::Painter,
    center: egui::Pos2,
    r_in: f32,
    r_out: f32,
    a0: f32,
    a1: f32,
    fill: Color32,
    stroke: egui::Stroke,
) {
    const STEPS: usize = 32;
    let mut mesh = egui::Mesh::default();
    let mut outer_pts = Vec::with_capacity(STEPS + 1);
    let mut inner_pts = Vec::with_capacity(STEPS + 1);
    for k in 0..=STEPS {
        let a = a0 + (a1 - a0) * (k as f32 / STEPS as f32);
        let dir = egui::vec2(a.cos(), a.sin());
        let p_in = center + dir * r_in;
        let p_out = center + dir * r_out;
        inner_pts.push(p_in);
        outer_pts.push(p_out);
        mesh.colored_vertex(p_in, fill);
        mesh.colored_vertex(p_out, fill);
        if k > 0 {
            let base = (k as u32 - 1) * 2;
            mesh.add_triangle(base, base + 1, base + 3);
            mesh.add_triangle(base, base + 3, base + 2);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
    let mut border = outer_pts;
    border.extend(inner_pts.into_iter().rev());
    painter.add(egui::Shape::closed_line(border, stroke));
}

impl GeeqApp {
    /// Switches between the full and compact UI, resetting the panels to
    /// that mode's layout.
    fn set_compact(&mut self, compact: bool) {
        self.compact = compact;
        self.show_nav_panel = !compact;
        self.show_info_panel = !compact;
        self.close_radial();
    }

    /// The five numbered group slots (0-4) shared by the file-list/grid radial
    /// and the main image radial's inner ring.
    fn radial_tag_items(&self) -> Vec<(RadialAction, String, bool, &'static str)> {
        let targets = self.radial_targets();
        let mut items = Vec::with_capacity(TAG_COUNT);
        for (i, list) in self.tags.iter().enumerate() {
            let mem = group_membership(list, &targets);
            let on = mem == GroupMembership::All;
            let partial = if mem == GroupMembership::Some { "·" } else { "" };
            let (label, hint) = if i == 0 {
                let lbl = if list.is_empty() {
                    format!("📋0{partial}")
                } else {
                    format!("📋0{partial}\n({})", list.len())
                };
                (lbl, "Group 0 (always loaded into clipboard) — toggle target file(s)")
            } else {
                let lbl = if list.is_empty() {
                    format!("{i}{partial}")
                } else {
                    format!("{i}{partial}\n({})", list.len())
                };
                (lbl, "Toggle target file(s) in this numbered group (copy from the bottom bar)")
            };
            items.push((RadialAction::Tag(i), label, on, hint));
        }
        items
    }

    /// The radial menu's main/outer slots, clockwise from the top: action,
    /// label, whether it's currently on, and a hover hint.
    ///
    /// Grouped into panels/UI (`Files`, `Info`, `Grid`, `Options`, `Full`),
    /// modes (`Show`, `KGal`), actions on the current image (`Filters`,
    /// `Rotate`, contextual `Pause`), and contextual "open / send with other
    /// tools" (`Send` via KDE Connect, `Player`, `Reader`, `Snaplite`).
    fn radial_items(&self) -> Vec<(RadialAction, String, bool, &'static str)> {
        if self.radial_numbers {
            return self.radial_tag_items();
        }
        let mut items = vec![
            (RadialAction::Files, "◧\nFiles".to_string(), self.show_nav_panel, "Folder and file browser (left)"),
            (RadialAction::Info, "◨\nInfo".to_string(), self.show_info_panel, "Histogram and EXIF (right)"),
            (RadialAction::Grid, "▦\nGrid".to_string(), self.grid_mode, "Thumbnail grid (G)"),
            (RadialAction::Options, "⚙\nOptions".to_string(), self.show_options, "Options panel: looks, slideshow, recent folders"),
            (RadialAction::FullUi, "▣\nFull".to_string(), !self.compact, "Toggle full / compact UI (C)"),
            (RadialAction::Slideshow, "▶\nShow".to_string(), false, "Fullscreen slideshow (S)"),
            (RadialAction::KGallery, "🎬\nKGal".to_string(), false, "Looping video grid (K)"),
            (RadialAction::Filters, "✨\nFilters".to_string(), self.filter_mode, "Live looks filters (F); pick looks in Options"),
            (RadialAction::Rotate, "⟲\nRotate".to_string(), self.rotation != 0, "Rotate 90° left (display only)"),
        ];
        if let Some(anim) = self.loaded.as_ref().and_then(|l| l.anim.as_ref()) {
            let label = if anim.paused { "▶\nPlay" } else { "⏸\nPause" };
            items.push((RadialAction::Pause, label.to_string(), anim.paused, "Pause / play the animation"));
        }
        if self.selected_file.is_some() {
            items.push((RadialAction::KdeConnect, "📱\nSend".to_string(), false, "Send this file via KDE Connect"));
        }
        if self.video.is_some() {
            items.push((RadialAction::Player, "🎞\nPlayer".to_string(), false, "Play this video in smplayer"));
        }
        if self.selected_file.as_deref().is_some_and(is_pdf_file) {
            items.push((RadialAction::Reader, "📄\nReader".to_string(), false, "Open this PDF in your PDF reader"));
        }
        if self.selected_file.as_deref().is_some_and(is_snaplite_file) {
            items.push((RadialAction::Snaplite, "🎨\nSnaplite".to_string(), false, "Edit this picture in snaplite (Firefox)"));
        }
        items
    }

    /// Opens or sends a file in another app: `kdeconnect-handler` to send via
    /// KDE Connect, `smplayer` for the shown video, or the desktop's default
    /// app (`xdg-open`, e.g. the PDF reader) for the selected file. Waited on
    /// in the background so it isn't left as a zombie.
    fn open_with(&mut self, program: &str, path: Option<PathBuf>) {
        if let Some(path) = path {
            self.open_with_many(program, &[path]);
        }
    }

    fn open_with_many(&mut self, program: &str, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        match std::process::Command::new(program).args(paths).spawn() {
            Ok(mut child) => {
                thread::spawn(move || child.wait());
            }
            Err(e) => self.error = Some(format!("{program}: {e}")),
        }
    }

    /// Runs a radial menu action. Returns true if the menu should stay
    /// open (actions you'd tap repeatedly, like rotating or pausing).
    fn radial_action(&mut self, ctx: &egui::Context, action: RadialAction) -> bool {
        match action {
            RadialAction::Files => self.show_nav_panel = !self.show_nav_panel,
            RadialAction::Info => self.show_info_panel = !self.show_info_panel,
            RadialAction::Grid => {
                self.grid_mode = !self.grid_mode;
                self.grid_scroll_pending = true;
            }
            RadialAction::Options => self.show_options = !self.show_options,
            RadialAction::FullUi => self.set_compact(!self.compact),
            RadialAction::Slideshow => self.start_slideshow(ctx),
            RadialAction::KGallery => self.open_kgallery(ctx),
            RadialAction::Filters => {
                self.filter_mode = !self.filter_mode;
                self.refilter();
            }
            RadialAction::Rotate => {
                self.rotation = (self.rotation + 3) % 4;
                self.record_activity();
                return true;
            }
            RadialAction::Pause => {
                if let Some(anim) = self.loaded.as_mut().and_then(|l| l.anim.as_mut()) {
                    anim.paused = !anim.paused;
                }
                return true;
            }
            RadialAction::KdeConnect => {
                let targets = self.active_targets();
                self.open_with_many("kdeconnect-handler", &targets);
            }
            RadialAction::Player => self.open_with("smplayer", self.video.as_ref().map(|v| v.path.clone())),
            RadialAction::Reader => self.open_with("xdg-open", self.selected_file.clone()),
            RadialAction::Snaplite => {
                if let Some(path) = self.selected_file.clone() {
                    if let Err(e) = open_in_snaplite(&path) {
                        self.error = Some(e);
                    }
                }
            }
            RadialAction::Tag(i) => {
                let targets = self.radial_targets();
                if !targets.is_empty() {
                    self.toggle_tag_many(ctx, i, &targets);
                }
            }
        }
        false
    }

    /// Hands a file drag to other apps once the pointer leaves the window
    /// with the left button still held: a file from the list or grid (the
    /// one being dragged onto folders), or the picture's file when the
    /// press began on the picture. Inside the window nothing changes.
    fn drag_out(&mut self, ctx: &egui::Context) {
        // Set again below, only if the picture is drawn this frame.
        let picture_rect = self.picture_rect.take();
        let (pressed, down, origin, pos) = ctx.input(|i| {
            (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.press_origin(), i.pointer.latest_pos())
        });
        if pressed {
            self.drag_out_started = false;
            self.picture_press = match (origin, picture_rect) {
                (Some(o), Some(r)) if r.contains(o) && self.radial.is_none() => self.loaded.as_ref().map(|l| l.path.clone()),
                _ => None,
            };
        }
        if !down {
            self.picture_press = None;
            return;
        }
        let Some(pos) = pos else { return };
        // Dragging the picture (when it isn't zoomed in, so the drag
        // doesn't pan) carries its file (or multi-selection if it's part of
        // one), like a row: the folders show.
        if let (Some(path), Some(o)) = (&self.picture_press, origin) {
            if self.zoom <= ZOOM_MIN && pos.distance(o) > 12.0 && !egui::DragAndDrop::has_any_payload(ctx) && !self.drag_out_started {
                let payload = self.drag_payload_for(path);
                egui::DragAndDrop::set_payload(ctx, DraggedFiles(payload));
            }
        }
        if self.drag_out.is_none() || self.drag_out_started || ctx.screen_rect().contains(pos) {
            return;
        }
        let paths = egui::DragAndDrop::payload::<DraggedFiles>(ctx)
            .map(|d| d.0.clone())
            .or_else(|| self.picture_press.as_deref().map(|p| self.drag_payload_for(p)));
        let (Some(paths), Some(dnd)) = (paths, &self.drag_out) else { return };
        if dnd.start(&paths) {
            self.drag_out_started = true;
            self.picture_press = None;
            egui::DragAndDrop::clear_payload(ctx);
            self.release_after_drag_out = true;
            ctx.request_repaint();
        }
    }

    /// While file(s) are dragged: the folders one level up (the parent and
    /// its other subfolders) along the top of the window as drop targets,
    /// plus the subfolders when the folder panel is hidden. Dropping on one
    /// moves the file(s) there; past the window edge they still go to other
    /// apps.
    fn show_drop_targets(&mut self, ctx: &egui::Context) {
        if egui::DragAndDrop::payload::<DraggedFiles>(ctx).is_none() {
            return;
        }
        let above = self.up_folders();
        let below = if self.show_nav_panel { Vec::new() } else { self.subdirs.clone() };
        if above.is_empty() && below.is_empty() {
            return;
        }
        let parent = self.current_dir.parent().map(Path::to_path_buf);
        let screen = ctx.screen_rect();
        let mut dropped = None;
        egui::Area::new(egui::Id::new("geeq_drop_targets"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 10.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).fill(Color32::from_black_alpha(220)).show(ui, |ui| {
                    ui.set_max_width(screen.width() * 0.7);
                    egui::ScrollArea::vertical().max_height(screen.height() * 0.45).show(ui, |ui| {
                        for (title, list) in [("Drop to move up a level:", above), ("Or into a subfolder:", below)] {
                            if list.is_empty() {
                                continue;
                            }
                            ui.label(egui::RichText::new(title).small());
                            ui.horizontal_wrapped(|ui| {
                                for dir in list {
                                    let icon = if Some(&dir) == parent.as_ref() { "⬆" } else { "📁" };
                                    let resp = ui.selectable_label(false, format!("{icon} {}", file_name_of(&dir)));
                                    if resp.dnd_hover_payload::<DraggedFiles>().is_some() {
                                        ui.painter().rect_stroke(resp.rect, 2.0, ui.visuals().selection.stroke, egui::StrokeKind::Inside);
                                    }
                                    if let Some(dragged) = resp.dnd_release_payload::<DraggedFiles>() {
                                        dropped = Some((dragged.0.clone(), dir));
                                    }
                                }
                            });
                        }
                    });
                });
            });
        if let Some((files, dir)) = dropped {
            self.move_files_to_dir(ctx, files, dir);
        }
    }

    /// "Trash <file or N files>? No / Yes", opened by picking Delete. No sits
    /// under the pointer and Yes off to its right, so a stray click can't
    /// trash them. Enter is Yes; Esc, No or a click outside is No.
    fn show_delete_confirm(&mut self, ctx: &egui::Context, (enter, esc): (bool, bool)) {
        let Some((files, at)) = self.confirm_delete.clone() else { return };
        if files.is_empty() {
            self.confirm_delete = None;
            return;
        }
        let mut yes = enter;
        let mut no = esc;
        let screen = ctx.screen_rect();
        // Dim backdrop: a click on it is No.
        egui::Area::new(egui::Id::new("geeq_confirm_backdrop"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
                ui.painter().rect_filled(rect, 0.0, Color32::from_black_alpha(120));
                if resp.clicked() || resp.secondary_clicked() {
                    no = true;
                }
            });
        let single = files.len() == 1;
        let heading = if single {
            format!("Trash {}?", file_name_of(&files[0]))
        } else {
            format!("Trash {} files?", files.len())
        };
        let yes_label = if single {
            "Yes, trash it (Enter)"
        } else {
            "Yes, trash them (Enter)"
        };
        egui::Area::new(egui::Id::new("geeq_confirm_delete"))
            .order(egui::Order::Tooltip)
            .fixed_pos(at - egui::vec2(40.0, 52.0))
            .constrain(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).fill(Color32::from_rgb(40, 30, 30)).show(ui, |ui| {
                    ui.label(egui::RichText::new(heading).strong());
                    if !single {
                        ui.add_space(2.0);
                        for f in files.iter().take(5) {
                            ui.label(egui::RichText::new(format!("• {}", file_name_of(f))).small().color(Color32::LIGHT_GRAY));
                        }
                        if files.len() > 5 {
                            ui.label(egui::RichText::new(format!("  +{} more", files.len() - 5)).small().color(Color32::GRAY));
                        }
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.add_sized([70.0, 26.0], egui::Button::new("No (Esc)")).clicked() {
                            no = true;
                        }
                        ui.add_space(90.0);
                        let yes_button = egui::Button::new(egui::RichText::new(yes_label).color(Color32::WHITE))
                            .fill(Color32::from_rgb(150, 50, 45));
                        if ui.add_sized([160.0, 26.0], yes_button).clicked() {
                            yes = true;
                        }
                    });
                });
            });
        if yes {
            self.confirm_delete = None;
            self.trash_files(ctx, files);
        } else if no {
            self.confirm_delete = None;
            let what = if single {
                file_name_of(&files[0])
            } else {
                format!("{} files", files.len())
            };
            self.notice = Some(format!("Not deleted: {what}"));
            self.undo = None;
        }
    }

    fn has_groups_bar(&self) -> bool {
        !self.multi_selected.is_empty()
            || self.tags.iter().any(|t| !t.is_empty())
            || self.tag_pull.is_some()
            || !self.tag_status.is_empty()
    }

    /// Unified bottom bar:
    /// - When multiple files are selected: selection count, color-coded label
    ///   group toggles (0-4), Move…, All, and Clear (Esc).
    /// - Whenever any numbered group (0-4) has files: group 0 (always loaded
    ///   into clipboard) and groups 1-4 with Copy, Select-in-folder, Pull RAW,
    ///   and Clear.
    fn show_groups_bar(&mut self, ctx: &egui::Context) {
        if !self.has_groups_bar() {
            return;
        }
        enum SelAction {
            ToggleTag(usize),
            MoveChoose,
            SelectAll,
            ClearSelection,
        }
        let mut sel_action: Option<SelAction> = None;
        let mut action: Option<(usize, TagAction)> = None;
        let selected_ordered = self.selected_files_ordered();
        let has_multi = !selected_ordered.is_empty();
        let has_any_tag = self.tags.iter().any(|t| !t.is_empty());
        let listed_set: HashSet<&PathBuf> = if has_any_tag {
            self.files.iter().collect()
        } else {
            HashSet::new()
        };

        let bar_resp = egui::TopBottomPanel::bottom("groups_bar")
            .resizable(false)
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(8, 5)),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if has_multi {
                        let count = selected_ordered.len();
                        egui::Frame::new()
                            .fill(Color32::from_rgb(26, 42, 60))
                            .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(80, 155, 220)))
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(7, 2))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.label(
                                    egui::RichText::new(format!("{count} selected"))
                                        .strong()
                                        .color(Color32::from_rgb(150, 210, 255)),
                                );
                                ui.label(egui::RichText::new("· Label:").small().color(Color32::from_gray(185)));
                                for i in 0..TAG_COUNT {
                                    let col = tag_color(i);
                                    let mem = group_membership(&self.tags[i], &selected_ordered);
                                    let (text, fill, stroke, txt_col) = match mem {
                                        GroupMembership::All => (
                                            if i == 0 { "📋0".to_string() } else { format!("{i}") },
                                            col,
                                            egui::Stroke::new(1.0_f32, Color32::WHITE),
                                            Color32::from_rgb(14, 16, 20),
                                        ),
                                        GroupMembership::Some => (
                                            if i == 0 { "📋0·".to_string() } else { format!("{i}·") },
                                            Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 45),
                                            egui::Stroke::new(1.2_f32, col),
                                            col,
                                        ),
                                        GroupMembership::None => (
                                            if i == 0 { "📋0".to_string() } else { format!("{i}") },
                                            Color32::from_rgb(34, 42, 54),
                                            egui::Stroke::new(1.0_f32, Color32::from_gray(75)),
                                            col,
                                        ),
                                    };
                                    let btn = egui::Button::new(egui::RichText::new(text).strong().color(txt_col))
                                        .small()
                                        .fill(fill)
                                        .stroke(stroke);
                                    let tip = match mem {
                                        GroupMembership::All => format!(
                                            "Remove {count} selected file{} from group {i} (key {i})",
                                            if count == 1 { "" } else { "s" }
                                        ),
                                        GroupMembership::Some => format!(
                                            "Add remaining selected files to group {i} (key {i})"
                                        ),
                                        GroupMembership::None => format!(
                                            "Add {count} selected file{} to group {i}{} (key {i})",
                                            if count == 1 { "" } else { "s" },
                                            if i == 0 { " (clipboard)" } else { "" }
                                        ),
                                    };
                                    if ui.add(btn).on_hover_text(tip).clicked() {
                                        sel_action = Some(SelAction::ToggleTag(i));
                                    }
                                }
                                ui.add_space(2.0);
                                if ui
                                    .small_button("➡ Move…")
                                    .on_hover_text("Move selected files to a chosen folder (or drag them onto a folder)")
                                    .clicked()
                                {
                                    sel_action = Some(SelAction::MoveChoose);
                                }
                                if count < self.files.len()
                                    && ui
                                        .small_button("All")
                                        .on_hover_text("Select all listed files (Ctrl+A)")
                                        .clicked()
                                {
                                    sel_action = Some(SelAction::SelectAll);
                                }
                                if ui
                                    .small_button("×")
                                    .on_hover_text("Clear selection (Esc)")
                                    .clicked()
                                {
                                    sel_action = Some(SelAction::ClearSelection);
                                }
                            });
                    }

                    for (i, list) in self.tags.iter().enumerate() {
                        if list.is_empty() {
                            continue;
                        }
                        let in_folder = list.iter().filter(|p| listed_set.contains(p)).count();
                        let mut tip = if i == 0 {
                            format!("Group 0 ({} — always loaded into clipboard)\nClick to copy again", list.len())
                        } else {
                            format!(
                                "Copy group {i} ({} file{}) to the clipboard",
                                list.len(),
                                if list.len() == 1 { "" } else { "s" }
                            )
                        };
                        for p in list.iter().take(12) {
                            tip.push('\n');
                            tip.push_str(&file_name_of(p));
                        }
                        if list.len() > 12 {
                            tip.push_str(&format!("\n+{} more", list.len() - 12));
                        }
                        let col = tag_color(i);
                        let fill = Color32::from_rgba_unmultiplied(
                            (col.r() as u16 / 4 + 22) as u8,
                            (col.g() as u16 / 4 + 22) as u8,
                            (col.b() as u16 / 4 + 24) as u8,
                            255,
                        );
                        let stroke = egui::Stroke::new(1.0_f32, col);
                        egui::Frame::new()
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                let label = if i == 0 {
                                    format!("📋 0 ({}) · clipboard", list.len())
                                } else {
                                    format!("📋 Copy {i} ({})", list.len())
                                };
                                if ui.small_button(label).on_hover_text(&tip).clicked() {
                                    action = Some((i, TagAction::Copy));
                                }
                                if in_folder > 0
                                    && ui
                                        .small_button("Sel")
                                        .on_hover_text(format!(
                                            "Select {in_folder} file{} from group {i} in this folder",
                                            if in_folder == 1 { "" } else { "s" }
                                        ))
                                        .clicked()
                                {
                                    action = Some((i, TagAction::Select));
                                }
                                let idle = self.tag_pull.is_none();
                                if ui
                                    .add_enabled(idle, egui::Button::new("RAW").small())
                                    .on_hover_text("Copy the raw of each of these photos from the camera card to beside the photo")
                                    .clicked()
                                {
                                    action = Some((i, TagAction::Pull));
                                }
                                if ui
                                    .small_button("×")
                                    .on_hover_text(if i == 0 {
                                        "Clear group 0 (and clipboard)"
                                    } else {
                                        "Clear this group"
                                    })
                                    .clicked()
                                {
                                    action = Some((i, TagAction::Clear));
                                }
                            });
                    }
                    if let Some(pull) = &self.tag_pull {
                        ui.separator();
                        ui.spinner();
                        ui.label(format!("Pulling group {}: {}/{}", pull.tag, pull.done, pull.total));
                    }
                    if !self.tag_status.is_empty() {
                        ui.separator();
                        ui.label(egui::RichText::new(&self.tag_status).small());
                        if ui.small_button("×").clicked() {
                            action = Some((0, TagAction::Dismiss));
                        }
                    }
                });
            });

        self.groups_bar_h = bar_resp.response.rect.height();

        match sel_action {
            Some(SelAction::ToggleTag(i)) => self.toggle_tag_many(ctx, i, &selected_ordered),
            Some(SelAction::MoveChoose) => {
                if let Some(dir) = rfd::FileDialog::new().set_directory(&self.current_dir).pick_folder() {
                    self.move_files_to_dir(ctx, selected_ordered, dir);
                }
            }
            Some(SelAction::SelectAll) => self.select_all_files(),
            Some(SelAction::ClearSelection) => self.clear_multi_selection(),
            None => {}
        }
        match action {
            Some((i, TagAction::Copy)) => {
                ctx.copy_text(self.tag_text(i));
                let n = self.tags[i].len();
                self.notice = Some(format!(
                    "Copied group {i} ({n} file{}) to the clipboard",
                    if n == 1 { "" } else { "s" }
                ));
                self.undo = None;
            }
            Some((i, TagAction::Select)) => self.select_group_in_folder(i),
            Some((i, TagAction::Pull)) => self.start_pull(ctx, i),
            Some((i, TagAction::Clear)) => self.clear_tag(ctx, i),
            Some((_, TagAction::Dismiss)) => self.tag_status.clear(),
            None => {}
        }
    }

    /// The last delete/move/copy line along the bottom, with Undo.
    fn show_notice(&mut self, ctx: &egui::Context) {
        let Some(text) = self.notice.clone() else { return };
        let mut undo = false;
        let mut dismiss = false;
        let y_off = if self.has_groups_bar() { -(self.groups_bar_h + 10.0) } else { -10.0 };
        egui::Area::new(egui::Id::new("geeq_notice"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, y_off))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).fill(Color32::from_black_alpha(220)).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(&text);
                        if self.undo.is_some() && ui.button("Undo (Ctrl+Z)").clicked() {
                            undo = true;
                        }
                        if ui.small_button("×").clicked() {
                            dismiss = true;
                        }
                    });
                });
            });
        if undo {
            self.undo_last(ctx);
        } else if dismiss {
            self.notice = None;
        }
    }

    /// Whether a drag may pan the picture pane. egui pans on a drag with
    /// any button, but the right button belongs to the radial menu (and
    /// to clipping grid cells): no panning while it is down, on the frame
    /// it lets go (egui would fling the pane), or while the menu is open.
    fn drag_pans(&self, ctx: &egui::Context) -> bool {
        self.radial.is_none()
            && !ctx.input(|i| {
                i.pointer.secondary_down() || i.pointer.button_released(egui::PointerButton::Secondary)
            })
    }

    /// Shuts the radial menu and resets its modes.
    fn close_radial(&mut self) {
        self.radial = None;
        self.radial_held = false;
        self.radial_moved = false;
        self.radial_entered_center = false;
        self.radial_quick_eligible = false;
        self.radial_numbers = false;
        self.radial_allow_delete = false;
        self.radial_file = None;
        self.radial_move = None;
    }

    /// The file(s) the radial's file actions (groups, Delete, Move) act on:
    /// if a multi-selected file was right-clicked, all multi-selected files;
    /// if a non-selected file was right-clicked, just that file; otherwise
    /// `active_targets()`.
    fn radial_targets(&self) -> Vec<PathBuf> {
        if let Some(file) = &self.radial_file {
            if self.multi_selected.contains(file) {
                let ordered = self.selected_files_ordered();
                if !ordered.is_empty() {
                    return ordered;
                }
            }
            return vec![file.clone()];
        }
        self.active_targets()
    }

    /// Whether a right-press in the central pane should open the picture radial
    /// (works in both compact and full UI modes).
    fn should_open_picture_radial(
        &self,
        ctx: &egui::Context,
        ui: &egui::Ui,
        central_rect: egui::Rect,
        right_click_used: bool,
    ) -> bool {
        !right_click_used
            && ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Secondary))
            && ui
                .input(|i| i.pointer.interact_pos())
                .is_some_and(|p| central_rect.contains(p) && ctx.layer_id_at(p) == Some(ui.layer_id()))
    }

    /// Opens the file/grid radial for `file` at `pos`:
    /// empty center dead zone (quick click -> group 0 / clipboard),
    /// inner ring with numbered groups 0-4, far right Move arc, and (only when
    /// `allow_delete` is true, i.e. from the file list) far left Delete arc.
    fn open_file_radial(&mut self, ctx: &egui::Context, pos: egui::Pos2, file: PathBuf, allow_delete: bool) {
        self.close_radial();
        let outer = FILE_FAR_OUTER + 8.0;
        let clamped = clamp_radial_center(pos, ctx.screen_rect(), outer);
        self.radial = Some(clamped);
        self.radial_press_pos = pos;
        self.radial_entered_center = pos.distance(clamped) <= FILE_RING_INNER;
        self.radial_quick_eligible = true;
        // Always start held so even a same-frame press+release triggers quick click.
        self.radial_held = true;
        self.radial_moved = false;
        self.radial_numbers = true;
        self.radial_allow_delete = allow_delete;
        self.radial_file = Some(file);
        self.radial_opened_at = ctx.input(|i| i.time);
    }

    /// The right-click radial menu: kept fully on screen around where the
    /// right button went down.
    ///
    /// On the picture (`!file_mode`): a hazy ring of view actions plus a far
    /// Move slot on one side. Hold and drag to a slot and release to pick;
    /// plain right-click keeps the menu open for clicking.
    ///
    /// From the file list (`file_mode`):
    /// - Center (0..FILE_RING_INNER): empty safe dead zone. A quick right-click
    ///   (< QUICK_CLICK_SECS without dragging) toggles the file in group 0
    ///   (always loaded into the clipboard). Holding still >= QUICK_CLICK_SECS
    ///   and releasing keeps the menu open for clicking; dragging back to the
    ///   center cancels.
    /// - Middle ring (FILE_RING_INNER..FILE_RING_OUTER): numbered groups 0-9.
    /// - Far outer ring (FILE_FAR_INNER..FILE_FAR_OUTER): split Delete (left)
    ///   and Move (right). Entering Move opens a folder column to its right;
    ///   sliding back left closes the column.
    fn show_radial(&mut self, ctx: &egui::Context) {
        let Some(raw_center) = self.radial else { return };
        let targets = self.radial_targets();
        let has_target = !targets.is_empty();
        let allow_delete = self.radial_allow_delete;
        let screen = ctx.screen_rect();
        let file_mode = self.radial_numbers;
        let outer = if file_mode { FILE_FAR_OUTER + 8.0 } else { RADIAL_RING + RADIAL_ITEM + 8.0 };
        let reach = RADIAL_RING + RADIAL_ITEM + RADIAL_MOVE_GAP;
        let center = clamp_radial_center(raw_center, screen, outer);
        let move_side = if center.x + reach + 120.0 < screen.right() || center.x - reach - 120.0 < screen.left() { 1.0 } else { -1.0 };
        self.radial = Some(center);

        // Move folder column anchor and half-width.
        let (handle, move_col_half_w) = if file_mode {
            let half_w = FILE_MOVE_COL_W * 0.5;
            let ideal_x = center.x + FILE_FAR_INNER + half_w;
            let x = if ideal_x + half_w + 6.0 <= screen.right() {
                ideal_x
            } else {
                (screen.right() - half_w - 6.0).max(screen.left() + half_w + 6.0)
            };
            (egui::pos2(x, center.y), half_w)
        } else {
            (center + egui::vec2(move_side * reach, 0.0), 150.0)
        };

        let pointer = ctx.input(|i| {
            let hover = i.pointer.hover_pos();
            if self.radial_held {
                hover.or_else(|| i.pointer.latest_pos())
            } else {
                hover
            }
        });
        let now = ctx.input(|i| i.time);
        let elapsed = now - self.radial_opened_at;
        let center_r = FILE_RING_INNER;
        let in_center = pointer.is_none_or(|p| p.distance(center) <= center_r);

        if self.radial_held {
            if let Some(p) = pointer {
                if p.distance(center) <= center_r {
                    self.radial_entered_center = true;
                }
                if p.distance(self.radial_press_pos) > RADIAL_DRAG_DEADZONE {
                    self.radial_moved = true;
                }
            }
            // Repaint right when the quick-click window expires so the center
            // cue flips from "0" to "×" even if the pointer is stationary.
            if file_mode && self.radial_quick_eligible && !self.radial_moved && elapsed < QUICK_CLICK_SECS {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64((QUICK_CLICK_SECS - elapsed).max(0.01)));
            }
        }

        let file_hit = if file_mode {
            pointer.map(|p| {
                file_radial_hit(
                    center,
                    p,
                    self.radial_held,
                    self.radial_press_pos,
                    self.radial_moved,
                    self.radial_entered_center,
                )
            })
        } else {
            None
        };

        if file_mode {
            if !has_target {
                self.radial_move = None;
            } else if file_hit == Some(FileRadialHit::Move) {
                self.radial_move = Some(handle);
            } else if self.radial_move.is_some() {
                // Keep the folder column open while the pointer stays over it;
                // moving back left into the middle ring closes it cleanly.
                let stay_left = (center.x + FILE_FAR_INNER).min(handle.x - move_col_half_w) - 8.0;
                let stay = pointer.is_some_and(|p| {
                    p.x >= stay_left && p.x <= handle.x + move_col_half_w + 36.0
                });
                if !stay {
                    self.radial_move = None;
                }
            }
        } else if has_target {
            // Picture radial: far Move slot past the ring, toward the handle.
            if let Some(p) = pointer {
                let d = p - center;
                let toward = d.x * move_side > 0.0 && d.y.abs() < d.x.abs() * 0.7;
                let moved_ok = !self.radial_held || self.radial_moved;
                if self.radial_move.is_none() && moved_ok && toward && d.length() > RADIAL_RING + RADIAL_ITEM + 6.0 {
                    self.radial_move = Some(handle);
                } else if self.radial_move.is_some() && d.length() < RADIAL_RING + RADIAL_ITEM {
                    self.radial_move = None;
                }
            }
        } else {
            self.radial_move = None;
        }

        let on_delete = file_mode
            && allow_delete
            && has_target
            && self.radial_move.is_none()
            && file_hit == Some(FileRadialHit::Delete);
        let on_move = file_mode
            && has_target
            && (self.radial_move.is_some() || file_hit == Some(FileRadialHit::Move));

        let items = self.radial_items();
        let n = items.len();
        let inner_items = if !file_mode && has_target {
            self.radial_tag_items()
        } else {
            Vec::new()
        };
        let slot_angle = |i: usize, total: usize| -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * i as f32 / total as f32;
        let (highlight, inner_highlight) = if file_mode {
            if self.radial_move.is_some() {
                (None, None)
            } else if let Some(FileRadialHit::Group(g)) = file_hit {
                (Some(g), None)
            } else {
                (None, None)
            }
        } else if self.radial_move.is_some() {
            (None, None)
        } else if let Some(p) = pointer {
            match picture_radial_hit(center, p, self.radial_held, self.radial_moved, !inner_items.is_empty(), n) {
                PictureRadialHit::Center => (None, None),
                PictureRadialHit::Group(g) => (None, Some(g)),
                PictureRadialHit::Outer(i) => (Some(i), None),
            }
        } else {
            (None, None)
        };

        // The folder column of the Move picker: rows above the handle (a
        // level up) and below it (subfolders), as many as fit.
        let mut rows: Vec<(f32, String, Option<PathBuf>)> = Vec::new();
        if self.radial_move.is_some() {
            let above = self.up_folders();
            let below = self.subdirs.clone();
            let fit = |room: f32| ((room - 8.0) / RADIAL_ROW).floor().max(0.0) as usize;
            for (list, room, sign) in [(above, handle.y - screen.top() - 24.0, -1.0), (below, screen.bottom() - handle.y - 24.0, 1.0)] {
                let max = fit(room);
                let shown = if list.len() > max { max.saturating_sub(1) } else { list.len() };
                for (k, dir) in list.iter().take(shown).enumerate() {
                    let up = sign < 0.0 && k == 0 && Some(dir.as_path()) == self.current_dir.parent();
                    let name = file_name_of(dir);
                    let name = if name.chars().count() > 28 { format!("{}…", name.chars().take(27).collect::<String>()) } else { name };
                    let label = format!("{} {name}", if up { "⬆" } else { "📁" });
                    rows.push((sign * (k + 1) as f32 * RADIAL_ROW, label, Some(dir.clone())));
                }
                if list.len() > shown {
                    rows.push((sign * (shown + 1) as f32 * RADIAL_ROW, format!("+{} more: use folder chooser", list.len() - shown), None));
                }
            }
        }
        // In the picker: the row under the pointer (0.0 offset is the
        // handle itself, which opens the folder chooser).
        let move_pick: Option<Option<PathBuf>> = self.radial_move.and(pointer).and_then(|p| {
            if (p.x - handle.x).abs() > move_col_half_w + 24.0 {
                return None;
            }
            let dy = p.y - handle.y;
            if dy.abs() <= RADIAL_ROW / 2.0 {
                return Some(None);
            }
            rows.iter()
                .find(|(off, _, dir)| dir.is_some() && (dy - off).abs() <= RADIAL_ROW / 2.0)
                .map(|(_, _, dir)| dir.clone())
        });

        let in_quick_window = file_mode
            && self.radial_held
            && self.radial_quick_eligible
            && !self.radial_moved
            && elapsed < QUICK_CLICK_SECS;

        egui::Area::new(egui::Id::new("geeq_radial"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                // Swallows clicks and drags on the disc.
                ui.allocate_exact_size(screen.size(), egui::Sense::hover());
                let painter = ui.painter();

                // Hazy ring behind the main/outer slots.
                let ring_r = if file_mode { FILE_TAG_RING } else { RADIAL_RING };
                let haze = if file_mode { 24.0 } else { 34.0 };
                let mut r = ring_r - haze;
                while n > 0 && r <= ring_r + haze {
                    let t = 1.0 - ((r - ring_r).abs() / haze);
                    let alpha = (165.0 * t * t) as u8;
                    painter.circle_stroke(center, r, egui::Stroke::new(2.5_f32, Color32::from_black_alpha(alpha)));
                    r += 2.0;
                }
                // Inner hazy ring for the 0-4 number ring inside the main image radial.
                if !inner_items.is_empty() {
                    let inner_haze = 24.0;
                    let mut r = FILE_TAG_RING - inner_haze;
                    while r <= FILE_TAG_RING + inner_haze {
                        let t = 1.0 - ((r - FILE_TAG_RING).abs() / inner_haze);
                        let alpha = (165.0 * t * t) as u8;
                        painter.circle_stroke(center, r, egui::Stroke::new(2.5_f32, Color32::from_black_alpha(alpha)));
                        r += 2.0;
                    }
                }

                let label_at = |pos: egui::Pos2, text: String, color: Color32, size: f32, lit: bool| {
                    let galley = painter.layout(text, egui::FontId::proportional(size), color, f32::INFINITY);
                    let text_rect = egui::Align2::CENTER_CENTER.anchor_size(pos, galley.size());
                    if lit {
                        let box_rect = text_rect.expand2(egui::vec2(8.0, 3.0));
                        painter.rect_filled(box_rect, 6.0, Color32::from_white_alpha(32));
                        painter.rect_stroke(box_rect, 6.0, egui::Stroke::new(1.5_f32, Color32::WHITE), egui::StrokeKind::Outside);
                    }
                    // Dark outline keeps the text readable on bright photos.
                    for off in [egui::vec2(1.0, 1.0), egui::vec2(-1.0, 1.0), egui::vec2(1.0, -1.0), egui::vec2(-1.0, -1.0)] {
                        painter.galley_with_override_text_color(text_rect.min + off, galley.clone(), Color32::from_black_alpha(200));
                    }
                    painter.galley(text_rect.min, galley, color);
                };

                if file_mode || !inner_items.is_empty() {
                    // Clear boundary of the compact center and the 0-4 number ring.
                    painter.circle_stroke(
                        center,
                        FILE_RING_INNER,
                        egui::Stroke::new(1.0_f32, Color32::from_white_alpha(45)),
                    );
                    painter.circle_stroke(
                        center,
                        FILE_RING_OUTER,
                        egui::Stroke::new(1.0_f32, Color32::from_white_alpha(45)),
                    );
                }

                for (i, (_, label, on, _)) in items.iter().enumerate() {
                    let angle = slot_angle(i, n);
                    let pos = center + ring_r * egui::vec2(angle.cos(), angle.sin());
                    let color = if file_mode {
                        if *on {
                            tag_color(i)
                        } else if i == 0 {
                            Color32::from_rgb(200, 235, 255)
                        } else {
                            Color32::WHITE
                        }
                    } else if *on {
                        Color32::from_rgb(140, 205, 255)
                    } else {
                        Color32::WHITE
                    };
                    label_at(pos, label.clone(), color, 13.0, highlight == Some(i));
                }

                for (i, (_, label, on, _)) in inner_items.iter().enumerate() {
                    let angle = slot_angle(i, inner_items.len());
                    let pos = center + FILE_TAG_RING * egui::vec2(angle.cos(), angle.sin());
                    let color = if *on {
                        tag_color(i)
                    } else if i == 0 {
                        Color32::from_rgb(200, 235, 255)
                    } else {
                        Color32::WHITE
                    };
                    label_at(pos, label.clone(), color, 13.0, inner_highlight == Some(i));
                }

                // File-list/grid FAR ring: Delete (left arc, file list only) | Move (right arc).
                if file_mode && has_target {
                    let far_mid = (FILE_FAR_INNER + FILE_FAR_OUTER) * 0.5;
                    if allow_delete {
                        // Left arc: Delete (105 deg .. 255 deg).
                        let del_fill = Color32::from_rgba_unmultiplied(165, 52, 48, if on_delete { 235 } else { 145 });
                        let del_stroke = if on_delete {
                            egui::Stroke::new(2.0_f32, Color32::WHITE)
                        } else {
                            egui::Stroke::new(1.0_f32, Color32::from_white_alpha(80))
                        };
                        paint_arc_band(
                            painter,
                            center,
                            FILE_FAR_INNER,
                            FILE_FAR_OUTER,
                            std::f32::consts::FRAC_PI_2 + FAR_SPLIT_RAD,
                            3.0 * std::f32::consts::FRAC_PI_2 - FAR_SPLIT_RAD,
                            del_fill,
                            del_stroke,
                        );
                        label_at(
                            center + egui::vec2(-far_mid, 0.0),
                            "🗑\nDelete".to_string(),
                            Color32::WHITE,
                            13.0,
                            false,
                        );
                    }

                    // Right arc: Move (-75 deg .. +75 deg).
                    let mov_fill = Color32::from_rgba_unmultiplied(54, 104, 165, if on_move { 235 } else { 145 });
                    let mov_stroke = if on_move {
                        egui::Stroke::new(2.0_f32, Color32::WHITE)
                    } else {
                        egui::Stroke::new(1.0_f32, Color32::from_white_alpha(80))
                    };
                    paint_arc_band(
                        painter,
                        center,
                        FILE_FAR_INNER,
                        FILE_FAR_OUTER,
                        -std::f32::consts::FRAC_PI_2 + FAR_SPLIT_RAD,
                        std::f32::consts::FRAC_PI_2 - FAR_SPLIT_RAD,
                        mov_fill,
                        mov_stroke,
                    );
                    if self.radial_move.is_none() {
                        label_at(
                            center + egui::vec2(far_mid, 0.0),
                            "➡\nMove".to_string(),
                            Color32::WHITE,
                            13.0,
                            false,
                        );
                    }
                }

                if file_mode && self.radial_move.is_some() {
                    let top = rows.iter().map(|r| r.0).fold(0.0f32, f32::min);
                    let bottom = rows.iter().map(|r| r.0).fold(0.0f32, f32::max);
                    let band = egui::Rect::from_min_max(
                        egui::pos2(handle.x - move_col_half_w, handle.y + top - RADIAL_ROW / 2.0 - 4.0),
                        egui::pos2(handle.x + move_col_half_w, handle.y + bottom + RADIAL_ROW / 2.0 + 4.0),
                    );
                    painter.rect_filled(band, 8.0, Color32::from_black_alpha(205));
                    painter.rect_stroke(band, 8.0, egui::Stroke::new(1.0_f32, Color32::from_white_alpha(70)), egui::StrokeKind::Inside);
                    for (off, label, dir) in &rows {
                        let lit = dir.is_some() && move_pick.as_ref().is_some_and(|m| m == dir);
                        let color = if dir.is_some() { Color32::WHITE } else { Color32::GRAY };
                        label_at(handle + egui::vec2(0.0, *off), label.clone(), color, 13.0, lit);
                    }
                    label_at(handle, "📂 Choose folder…".to_string(), Color32::from_rgb(255, 210, 120), 14.0, matches!(move_pick, Some(None)));
                } else if !file_mode && has_target {
                    // A faint spoke out to the far Move slot.
                    let from = center + egui::vec2(move_side * (RADIAL_RING + RADIAL_ITEM + 4.0), 0.0);
                    let to = handle - egui::vec2(move_side * 30.0, 0.0);
                    painter.line_segment([from, to], egui::Stroke::new(2.0_f32, Color32::from_white_alpha(60)));
                    if self.radial_move.is_some() {
                        let top = rows.iter().map(|r| r.0).fold(0.0f32, f32::min);
                        let bottom = rows.iter().map(|r| r.0).fold(0.0f32, f32::max);
                        let band = egui::Rect::from_min_max(
                            egui::pos2(handle.x - 150.0, handle.y + top - RADIAL_ROW / 2.0 - 4.0),
                            egui::pos2(handle.x + 150.0, handle.y + bottom + RADIAL_ROW / 2.0 + 4.0),
                        );
                        painter.rect_filled(band, 8.0, Color32::from_black_alpha(150));
                        for (off, label, dir) in &rows {
                            let lit = dir.is_some() && move_pick.as_ref().is_some_and(|m| m == dir);
                            let color = if dir.is_some() { Color32::WHITE } else { Color32::GRAY };
                            label_at(handle + egui::vec2(0.0, *off), label.clone(), color, 13.0, lit);
                        }
                    }
                    label_at(handle, "➡ Move…".to_string(), Color32::from_rgb(255, 210, 120), 14.0, matches!(move_pick, Some(None)));
                }

                // Multi-file badge when acting on > 1 selected file.
                if targets.len() > 1 {
                    let badge_text = format!("{} files", targets.len());
                    let galley = painter.layout_no_wrap(
                        badge_text,
                        egui::FontId::proportional(11.0),
                        Color32::from_rgb(160, 220, 255),
                    );
                    let badge_y = if file_mode {
                        -(FILE_RING_OUTER + 14.0)
                    } else {
                        -(RADIAL_RING + RADIAL_ITEM + 14.0)
                    };
                    let badge_pos = center + egui::vec2(0.0, badge_y);
                    let rect = egui::Align2::CENTER_CENTER.anchor_size(badge_pos, galley.size());
                    painter.rect_filled(rect.expand2(egui::vec2(6.0, 2.0)), 8.0, Color32::from_rgba_unmultiplied(24, 46, 70, 225));
                    painter.rect_stroke(
                        rect.expand2(egui::vec2(6.0, 2.0)),
                        8.0,
                        egui::Stroke::new(1.0_f32, Color32::from_rgb(95, 180, 245)),
                        egui::StrokeKind::Inside,
                    );
                    painter.galley(rect.min, galley, Color32::from_rgb(160, 220, 255));
                }

                // Center badge: shows "0" during the quick-click window in file mode,
                // then "×" (safe neutral zone / cancel).
                if in_quick_window {
                    painter.circle_filled(center, 13.0, Color32::from_rgba_unmultiplied(35, 95, 130, 225));
                    painter.circle_stroke(center, 13.0, egui::Stroke::new(1.5_f32, Color32::from_rgb(140, 210, 255)));
                    painter.text(center, egui::Align2::CENTER_CENTER, "0", egui::FontId::proportional(13.0), Color32::WHITE);
                } else {
                    let fill = if in_center && pointer.is_some() { Color32::from_black_alpha(220) } else { Color32::from_black_alpha(160) };
                    painter.circle_filled(center, 12.0, fill);
                    painter.text(center, egui::Align2::CENTER_CENTER, "×", egui::FontId::proportional(14.0), Color32::WHITE);
                }

                // In the Move picker, its hint goes along the top, clear of
                // the folder column.
                if self.radial_move.is_some() {
                    let what = if targets.len() == 1 {
                        "the file".to_string()
                    } else {
                        format!("{} files", targets.len())
                    };
                    let galley = painter.layout_no_wrap(
                        format!("Up: folders a level up · Down: subfolders · release on one to move {what} there"),
                        egui::FontId::proportional(12.0),
                        Color32::WHITE,
                    );
                    let mut rect = egui::Align2::CENTER_TOP.anchor_size(egui::pos2(handle.x, screen.top() + 4.0), galley.size());
                    rect = rect.translate(egui::vec2((screen.right() - 6.0 - rect.right()).min(0.0), 0.0));
                    rect = rect.translate(egui::vec2((screen.left() + 6.0 - rect.left()).max(0.0), 0.0));
                    painter.rect_filled(rect.expand2(egui::vec2(6.0, 3.0)), 4.0, Color32::from_black_alpha(170));
                    painter.galley(rect.min, galley, Color32::WHITE);
                }

                // What the highlighted slot does, under (or above) the ring.
                let prefix = if targets.len() > 1 {
                    format!("{} files · ", targets.len())
                } else {
                    String::new()
                };
                let hint = match (inner_highlight, highlight) {
                    (Some(i), _) => Some(format!("{prefix}{}", inner_items[i].3)),
                    (_, Some(i)) => Some(if file_mode { format!("{prefix}{}", items[i].3) } else { items[i].3.to_string() }),
                    (None, None) if on_delete => {
                        let what = if targets.len() == 1 {
                            "this file".to_string()
                        } else {
                            format!("{} files", targets.len())
                        };
                        Some(format!("Move {what} to the trash (asks first; Undo or Ctrl+Z brings them back)"))
                    }
                    (None, None) if in_quick_window => Some(if allow_delete {
                        format!("{prefix}Quick click: group 0 (clipboard) · Drag out: groups 0-4 · Far ring: Delete | Move")
                    } else {
                        format!("{prefix}Quick click: group 0 (clipboard) · Drag out: groups 0-4 · Far right: Move")
                    }),
                    (None, None) if file_mode && self.radial_move.is_none() => Some(if allow_delete {
                        format!("{prefix}Inner ring: groups 0-4 · Far ring: Delete (left) | Move (right)")
                    } else {
                        format!("{prefix}Inner ring: groups 0-4 · Far right: Move")
                    }),
                    (None, None) => None,
                };
                if let Some(hint) = hint {
                    let below = center.y + outer + 24.0 < screen.bottom();
                    let (at, align) = if below {
                        (center + egui::vec2(0.0, outer + 4.0), egui::Align2::CENTER_TOP)
                    } else {
                        (center - egui::vec2(0.0, outer + 4.0), egui::Align2::CENTER_BOTTOM)
                    };
                    let galley = painter.layout_no_wrap(hint, egui::FontId::proportional(12.0), Color32::WHITE);
                    let mut rect = align.anchor_size(at, galley.size());
                    rect = rect.translate(egui::vec2((screen.right() - 8.0 - rect.right()).min(0.0), 0.0));
                    rect = rect.translate(egui::vec2((screen.left() + 8.0 - rect.left()).max(0.0), 0.0));
                    painter.rect_filled(rect.expand2(egui::vec2(6.0, 3.0)), 4.0, Color32::from_black_alpha(180));
                    painter.galley(rect.min, galley, Color32::WHITE);
                }
            });

        // Outside the ring and the Move picker.
        let away = |p: egui::Pos2| {
            let in_ring = p.distance(center) <= outer;
            let in_move_col = self.radial_move.is_some()
                && (p.x - handle.x).abs() <= move_col_half_w + 10.0;
            let in_pic_handle = !file_mode && has_target && p.distance(handle) <= 60.0;
            !in_ring && !in_move_col && !in_pic_handle
        };
        let (sec_released, sec_pressed, prim_clicked, pressed_outside) = ctx.input(|i| {
            (
                i.pointer.button_released(egui::PointerButton::Secondary),
                i.pointer.button_pressed(egui::PointerButton::Secondary),
                i.pointer.button_clicked(egui::PointerButton::Primary),
                i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(away),
            )
        });

        enum Pick {
            Action(RadialAction),
            MoveTo(PathBuf),
            ChooseFolder,
            Delete,
        }
        let pick = || match &move_pick {
            Some(Some(dir)) => Some(Pick::MoveTo(dir.clone())),
            Some(None) => Some(Pick::ChooseFolder),
            None if on_delete => Some(Pick::Delete),
            None => inner_highlight
                .map(|i| Pick::Action(inner_items[i].0))
                .or_else(|| highlight.map(|i| Pick::Action(items[i].0))),
        };
        let mut chosen = None;
        let mut close = !self.radial_held && pressed_outside;
        if self.radial_held {
            if sec_released && file_mode && matches!(move_pick, Some(None)) {
                // Let go on Move's "Choose folder…": keep the folder list open to pick from.
                self.radial_held = false;
            } else if sec_released {
                self.radial_held = false;
                if file_mode && self.radial_quick_eligible && !self.radial_moved && elapsed < QUICK_CLICK_SECS {
                    // Quick right-click (down+up without dragging): toggle group 0 (clipboard).
                    chosen = Some(Pick::Action(RadialAction::Tag(0)));
                } else {
                    chosen = pick();
                    // Back in the middle after moving out: cancel. Holding still
                    // >= QUICK_CLICK_SECS and releasing keeps the menu open for clicking.
                    if chosen.is_none() {
                        close = self.radial_moved;
                    }
                }
            }
        } else if sec_pressed && !pressed_outside {
            // Right press on an open menu starts a new hold (not quick-click-to-0).
            self.radial_held = true;
            self.radial_moved = false;
            self.radial_quick_eligible = false;
            self.radial_opened_at = now;
            if let Some(p) = pointer {
                self.radial_press_pos = p;
                self.radial_entered_center = p.distance(center) <= center_r;
            }
        } else if prim_clicked && !pressed_outside {
            chosen = pick();
            if chosen.is_none() {
                close = true;
            }
        }

        match chosen {
            Some(Pick::Action(action)) => {
                if !self.radial_action(ctx, action) {
                    close = true;
                }
            }
            Some(Pick::MoveTo(dir)) => {
                if !targets.is_empty() {
                    self.move_files_to_dir(ctx, targets, dir);
                }
                close = true;
            }
            Some(Pick::Delete) => {
                // Only the confirm's Yes trashes them.
                if let (false, Some(at)) = (targets.is_empty(), pointer) {
                    self.confirm_delete = Some((targets, at));
                }
                close = true;
            }
            Some(Pick::ChooseFolder) => {
                self.close_radial();
                if !targets.is_empty() {
                    if let Some(dir) = rfd::FileDialog::new().set_directory(&self.current_dir).pick_folder() {
                        self.move_files_to_dir(ctx, targets, dir);
                    }
                }
            }
            None => {}
        }
        if close {
            self.close_radial();
        }
    }

    /// The central pane: thumbnail grid, a video's frame sheet, or the
    /// current photo. `right_click_used` is set when a right-click there
    /// did something itself (clipping a grid cell), so it doesn't also
    /// open the radial menu.
    fn draw_central(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, right_click_used: &mut bool) {
        {
            if self.grid_mode {
                *right_click_used = self.draw_grid(ui, ctx);
                return;
            }
            self.handle_wheel_stepping(ui, ui.max_rect());

            if self.video.is_some() {
                self.draw_video(ui, ctx);
                return;
            }

            if self.loaded.is_none() {
                // A failed decode already shows its error.
                if self.error.is_none() {
                    ui.centered_and_justified(|ui| {
                        if self.compact {
                            ui.label(
                                egui::RichText::new("Right-click for the menu (Files opens the folder browser).")
                                    .color(Color32::GRAY),
                            );
                        } else {
                            ui.label("Select a file from the list on the left.");
                        }
                    });
                }
                return;
            }

            if !self.compact {
                let mut toggle_info_panel = false;
                let mut open_reader = false;
                {
                    let loaded = self.loaded.as_ref().unwrap();
                    ui.horizontal(|ui| {
                        let name = loaded.path.file_name().unwrap_or_default().to_string_lossy();
                        let header = if loaded.texture.is_some() {
                            // A PDF's render size changes on zoom; show its
                            // page count instead.
                            let size = loaded
                                .exif
                                .as_ref()
                                .filter(|_| is_pdf_file(&loaded.path))
                                .and_then(|e| e.key.iter().find(|(k, _)| k == "Pages"))
                                .map_or_else(
                                    || format!("{}x{}", loaded.size.x as i32, loaded.size.y as i32),
                                    |(_, n)| format!("{n} pages"),
                                );
                            format_image_header(&name, &size, &loaded.file_meta, Some(self.zoom))
                        } else {
                            format_image_header(&name, "decoding...", &loaded.file_meta, None)
                        };
                        ui.label(header);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let label = if self.show_info_panel { "Info ▶" } else { "◀ Info" };
                            if ui
                                .button(label)
                                .on_hover_text("Collapse/expand the histogram/EXIF panel")
                                .clicked()
                            {
                                toggle_info_panel = true;
                            }
                            if is_pdf_file(&loaded.path)
                                && ui.button("📄 Reader").on_hover_text("Open this PDF in your PDF reader").clicked()
                            {
                                open_reader = true;
                            }
                        });
                    });
                }
                if toggle_info_panel {
                    self.show_info_panel = !self.show_info_panel;
                }
                if open_reader {
                    self.open_with("xdg-open", self.selected_file.clone());
                }
                ui.separator();

                // A rotate bar docked to the bottom of the (remaining) image pane.
                egui::TopBottomPanel::bottom("rotate_bar")
                    .resizable(false)
                    .show_inside(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("⟲").on_hover_text("Rotate left (display only)").clicked() {
                                self.rotation = (self.rotation + 3) % 4;
                                self.record_activity();
                            }
                            if ui.button("⟳").on_hover_text("Rotate right (display only)").clicked() {
                                self.rotation = (self.rotation + 1) % 4;
                                self.record_activity();
                            }
                            ui.label(format!("{}°", self.rotation as u32 * 90));
                            if self.rotation != 0 && ui.button("Reset").clicked() {
                                self.rotation = 0;
                            }
                            if let Some(anim) = &mut self.loaded.as_mut().and_then(|l| l.anim.as_mut()) {
                                ui.separator();
                                let label = if anim.paused { "▶" } else { "⏸" };
                                if ui.button(label).on_hover_text("Pause / play the animation").clicked() {
                                    anim.paused = !anim.paused;
                                }
                                ui.label(format!("frame {}/{}", anim.index + 1, anim.frames.len()));
                            }
                            if self.filter_mode {
                                ui.separator();
                                let names: Vec<&str> = self
                                    .active_looks
                                    .iter()
                                    .filter_map(|&i| self.looks_lib.get(i))
                                    .map(|l| l.name.as_str())
                                    .collect();
                                let text = if names.is_empty() {
                                    "Filters: none selected".to_string()
                                } else {
                                    format!("Filters: {}", names.join(" → "))
                                };
                                ui.label(text);
                                if self.filtering {
                                    ui.spinner();
                                }
                            }
                        });
                    });

            }

            // Whatever space is left is the image viewer.
            let image_rect = ui.available_rect_before_wrap();
            self.picture_rect = Some(image_rect);
            // Never let a cramped pane make the fit math degenerate (a
            // zero/negative size would fall back to 1:1 and show only a corner).
            let avail = image_rect.size().max(egui::vec2(1.0, 1.0));

            let loaded = self.loaded.as_ref().unwrap();

            match &loaded.texture {
                Some(texture) => {
                    // Fit-to-window scale, preserving aspect ratio, then
                    // magnified by the zoom factor. Zooming in just enlarges
                    // the already-decoded texture with bilinear filtering
                    // (cheap, low-frequency/blurry magnification, no re-decode),
                    // so it stays instant even on large images.
                    //
                    // A 90/270 rotation swaps which axis is width vs height
                    // on screen, so the fit computation uses the *rotated*
                    // footprint, then the pre-rotation widget rect is
                    // allocated with axes swapped back so that egui's mesh
                    // rotation (which spins the rect about its own center)
                    // lands exactly on that footprint.
                    let rotated_odd = self.rotation % 2 == 1;
                    let (fit_w, fit_h) = if rotated_odd {
                        (loaded.size.y, loaded.size.x)
                    } else {
                        (loaded.size.x, loaded.size.y)
                    };
                    let fit_scale = (avail.x / fit_w).min(avail.y / fit_h);
                    let fit_scale = if fit_scale.is_finite() && fit_scale > 0.0 {
                        fit_scale
                    } else {
                        1.0
                    };

                    // The scroll wheel over the image steps through the
                    // folder's photos; Ctrl+wheel (or a pinch) zooms into the
                    // spot under the mouse cursor. '+'/'-' zoom around the
                    // viewport center regardless of which pane has focus.
                    let hovering = ui.rect_contains_pointer(image_rect);
                    let pointer_pos = ui.input(|i| i.pointer.hover_pos());
                    let zoom_factor = if hovering { ui.input(|i| i.zoom_delta()) } else { 1.0 };
                    let zoom_in = ui.input(|i| {
                        i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals)
                    });
                    let zoom_out = ui.input(|i| i.key_pressed(egui::Key::Minus));
                    let zoom_reset = hovering && ui.input(|i| i.key_pressed(egui::Key::Num0));

                    let wheel_zoom = (zoom_factor - 1.0).abs() > f32::EPSILON;
                    let mut new_zoom = self.zoom;
                    if wheel_zoom {
                        new_zoom *= zoom_factor.clamp(0.5, 2.0);
                    }
                    if zoom_in {
                        new_zoom *= ZOOM_KEY_STEP;
                    }
                    if zoom_out {
                        new_zoom /= ZOOM_KEY_STEP;
                    }
                    if zoom_reset {
                        new_zoom = ZOOM_MIN;
                    }
                    new_zoom = new_zoom.clamp(ZOOM_MIN, ZOOM_MAX);

                    let mut pending_scroll_offset = None;
                    if (new_zoom - self.zoom).abs() > f32::EPSILON {
                        let old_draw_size = egui::vec2(fit_w, fit_h) * fit_scale * self.zoom;
                        let old_offset = if self.image_scroll_reset {
                            egui::Vec2::ZERO
                        } else {
                            self.image_scroll_offset
                        };
                        let (anchor, fraction) = if wheel_zoom {
                            if let Some(pos) = pointer_pos {
                                let anchor = (pos - image_rect.min).clamp(egui::Vec2::ZERO, avail);
                                let locked = self.zoom_anchor.as_ref().filter(|z| {
                                    z.pointer.distance(pos) <= 1.0
                                        && (z.avail - avail).length() <= 1.0
                                        && z.rotation == self.rotation
                                });
                                let frac = match locked {
                                    Some(z) => z.fraction,
                                    None => {
                                        let f = zoom_point_fraction(old_offset, anchor, avail, old_draw_size);
                                        self.zoom_anchor = Some(ZoomAnchor {
                                            pointer: pos,
                                            fraction: f,
                                            avail,
                                            rotation: self.rotation,
                                        });
                                        f
                                    }
                                };
                                (anchor, frac)
                            } else {
                                self.zoom_anchor = None;
                                let anchor = avail * 0.5;
                                (anchor, zoom_point_fraction(old_offset, anchor, avail, old_draw_size))
                            }
                        } else {
                            self.zoom_anchor = None;
                            let anchor = avail * 0.5;
                            (anchor, zoom_point_fraction(old_offset, anchor, avail, old_draw_size))
                        };

                        self.zoom = new_zoom;

                        let new_draw_size = egui::vec2(fit_w, fit_h) * fit_scale * new_zoom;
                        let new_offset = zoom_offset_for_point(fraction, anchor, avail, new_draw_size);
                        pending_scroll_offset = Some(new_offset);
                        self.image_scroll_reset = false;
                        // Cancel any leftover kinetic drag momentum so it doesn't drift off the cursor.
                        if let Some(scroll_id) = self.image_scroll_id {
                            if egui::containers::scroll_area::State::load(ui.ctx(), scroll_id)
                                .is_some_and(|s| s.velocity() != egui::Vec2::ZERO)
                            {
                                let mut state = egui::containers::scroll_area::State::default();
                                state.offset = new_offset;
                                state.store(ui.ctx(), scroll_id);
                            }
                        }
                    }

                    let scale = fit_scale * self.zoom;
                    let screen_size = egui::vec2(fit_w * scale, fit_h * scale);
                    let alloc_size = if rotated_odd {
                        egui::vec2(screen_size.y, screen_size.x)
                    } else {
                        screen_size
                    };
                    let sized_texture = egui::load::SizedTexture::new(texture.id(), loaded.size);

                    let add_image = |ui: &mut egui::Ui| {
                        let mut image = egui::Image::from_texture(sized_texture)
                            .fit_to_exact_size(alloc_size);
                        if self.rotation != 0 {
                            let angle = self.rotation as f32 * std::f32::consts::FRAC_PI_2;
                            image = image.rotate(angle, egui::vec2(0.5, 0.5));
                        }
                        ui.add(image);
                    };

                    // Always go through the same ScrollArea, even when the
                    // image comfortably fits (no scrollbars appear then) -
                    // keeping one rendering path means offset (0,0) always
                    // means "centered", which is what the zoom math assumes.
                    // The wheel is reserved for photo stepping, so the image
                    // pans only by dragging or the scroll bars.
                    let mut area = egui::ScrollArea::both()
                        .id_salt("image_scroll")
                        .auto_shrink([false, false])
                        .scroll_source(egui::containers::scroll_area::ScrollSource {
                            mouse_wheel: false,
                            drag: self.drag_pans(ctx),
                            ..Default::default()
                        });
                    if let Some(offset) = pending_scroll_offset {
                        area = area.scroll_offset(offset);
                    } else if std::mem::take(&mut self.image_scroll_reset) {
                        area = area.scroll_offset(egui::Vec2::ZERO);
                    }
                    let output = area.show(ui, |ui| {
                        // Reserve max(picture, viewport) from the scroll
                        // origin and center the picture inside it by hand.
                        // A centered layout would centre an over-wide
                        // picture on the viewport instead, pushing half of
                        // the overflow left of the origin where no scroll
                        // offset can reach it ("can't move left" when
                        // zoomed). This also matches the padding assumed by
                        // `zoom_point_fraction`.
                        let region = egui::vec2(screen_size.x.max(avail.x), screen_size.y.max(avail.y));
                        let (region_rect, _) = ui.allocate_exact_size(region, egui::Sense::hover());
                        let picture_rect = egui::Rect::from_center_size(region_rect.center(), alloc_size);
                        ui.scope_builder(egui::UiBuilder::new().max_rect(picture_rect), add_image);
                    });
                    self.image_scroll_id = Some(output.id);
                    if pending_scroll_offset.is_none()
                        && (output.state.offset - self.image_scroll_offset).length() > 0.5
                    {
                        self.zoom_anchor = None;
                    }
                    self.image_scroll_offset = output.state.offset;

                    if let Some(exif) = &loaded.exif {
                        draw_radial_overlay(ui, image_rect.min, &exif.radial);
                    }
                }
                None => {
                    ui.centered_and_justified(|ui| {
                        ui.spinner();
                    });
                }
            }
            self.sharpen_pdf(ctx, avail);
            if self.compact {
                self.draw_caption(ui, image_rect);
            }
        }
    }

    /// Re-renders a zoomed-in PDF at the size it's shown once the zoom holds
    /// still for a moment, so small text is sharp instead of a magnified
    /// preview. Capped by the GPU's texture limit and PDF_MAX_HEIGHT.
    fn sharpen_pdf(&mut self, ctx: &egui::Context, avail: egui::Vec2) {
        let Some(loaded) = self.loaded.as_ref() else { return };
        if loaded.texture.is_none() || !is_pdf_file(&loaded.path) {
            return;
        }
        let (size, path) = (loaded.size, loaded.path.clone());
        let (w, h) = if self.rotation % 2 == 1 { (size.y, size.x) } else { (size.x, size.y) };
        // Screen pixels per texture pixel.
        let magnified = (avail.x / w).min(avail.y / h) * self.zoom * ctx.pixels_per_point();
        let fits = ctx.input(|i| i.max_texture_side) as f32 / size.x.max(size.y);
        let want = ((size.y * magnified.min(fits)) as u32).min(PDF_MAX_HEIGHT) / 100 * 100;
        if (want as f32) < self.pdf_height as f32 * 1.25 {
            self.pdf_want = None;
            return;
        }
        let now = ctx.input(|i| i.time);
        match self.pdf_want {
            Some((h, since)) if h == want && now - since >= 0.25 => {}
            Some((h, _)) if h == want => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            _ => {
                self.pdf_want = Some((want, now));
                ctx.request_repaint_after(std::time::Duration::from_millis(300));
                return;
            }
        }
        self.pdf_want = None;
        self.pdf_height = want;
        let (tx, gen, rev) = (self.load_tx.clone(), self.generation, self.filter_rev);
        let active = self.active_look_list();
        thread::spawn(move || {
            let Ok(rgba) = render_pdf_pages(&path, want) else { return };
            let rgba = Arc::new(rgba);
            let _ = tx.send(LoadMsg::Original(gen, rev, path.clone(), rgba.clone()));
            let (color_image, histogram) = render_filtered(&rgba, &active);
            let _ = tx.send(LoadMsg::Texture(gen, rev, path.clone(), color_image));
            let _ = tx.send(LoadMsg::Histogram(gen, rev, path, histogram));
        });
    }

    /// A faint one-line caption along the bottom of the photo: name,
    /// position in the folder, resolution/pages, file size, last modified,
    /// zoom, rotation and active filters.
    fn caption_text(&self) -> Option<String> {
        let loaded = self.loaded.as_ref()?;
        let name = loaded.path.file_name().unwrap_or_default().to_string_lossy();
        let mut text = name.to_string();
        if let Some(i) = self.selected_index {
            text += &format!("   {}/{}", i + 1, self.files.len());
        }
        // A PDF's render size means nothing (it changes on zoom); its page
        // count does.
        let pages = loaded
            .exif
            .as_ref()
            .filter(|_| is_pdf_file(&loaded.path))
            .and_then(|e| e.key.iter().find(|(k, _)| k == "Pages"));
        if let Some((_, n)) = pages {
            text += &format!("   {n} pages");
        }
        if loaded.texture.is_some() {
            if pages.is_none() {
                text += &format!("   {}x{}", loaded.size.x as i32, loaded.size.y as i32);
            }
        } else {
            text += "   decoding…";
        }
        if let Some(size) = &loaded.file_meta.size {
            text += &format!("   {size}");
        }
        if let Some(modified) = &loaded.file_meta.modified {
            text += &format!("   {modified}");
        }
        if loaded.texture.is_some() && self.zoom > ZOOM_MIN {
            text += &format!("   {:.0}%", self.zoom * 100.0);
        }
        if self.rotation != 0 {
            text += &format!("   ⟳{}°", self.rotation as u32 * 90);
        }
        if let Some(anim) = &loaded.anim {
            let state = if anim.paused { "paused" } else { "playing" };
            text += &format!("   frame {}/{} {state}", anim.index + 1, anim.frames.len());
        }
        if let Some(marks) = self.tag_marks.get(&loaded.path) {
            text += &format!("   {marks}");
        }
        if self.filter_mode {
            let names: Vec<&str> = self
                .active_looks
                .iter()
                .filter_map(|&i| self.looks_lib.get(i))
                .map(|l| l.name.as_str())
                .collect();
            text += &if names.is_empty() {
                "   filters: none".to_string()
            } else {
                format!("   filters: {}", names.join(" → "))
            };
            if self.filtering {
                text += " …";
            }
        }
        Some(text)
    }

    fn draw_caption(&self, ui: &egui::Ui, rect: egui::Rect) {
        let Some(text) = self.caption_text() else { return };
        ui.painter().text(
            rect.left_bottom() + egui::vec2(12.0, -10.0),
            egui::Align2::LEFT_BOTTOM,
            text,
            egui::FontId::proportional(13.0),
            Color32::from_white_alpha(140),
        );
    }
}

/// Where, as a 0..1 fraction of the image itself, the point at `anchor`
/// (relative to the viewport's top-left corner) currently lands.
///
/// The image sits centered inside a `max(draw_size, avail)`-sized region, so
/// on an axis where the image is smaller than the viewport there is padding
/// `(avail - draw_size) / 2` to account for - otherwise zooming visibly drifts
/// toward a corner instead of staying pinned to the spot under the cursor.
fn zoom_point_fraction(
    offset: egui::Vec2,
    anchor: egui::Vec2,
    avail: egui::Vec2,
    draw_size: egui::Vec2,
) -> egui::Vec2 {
    let content_size = egui::vec2(draw_size.x.max(avail.x), draw_size.y.max(avail.y));
    let pad = (content_size - draw_size) * 0.5;
    let raw = offset + anchor - pad;
    egui::vec2(
        if draw_size.x > 0.0 { (raw.x / draw_size.x).clamp(0.0, 1.0) } else { 0.5 },
        if draw_size.y > 0.0 { (raw.y / draw_size.y).clamp(0.0, 1.0) } else { 0.5 },
    )
}

/// Inverse of `zoom_point_fraction`: the scroll offset that puts image
/// `fraction` back at `anchor` (relative to the viewport's top-left corner),
/// clamped to `[0, max(draw_size - avail, 0)]`.
fn zoom_offset_for_point(
    fraction: egui::Vec2,
    anchor: egui::Vec2,
    avail: egui::Vec2,
    draw_size: egui::Vec2,
) -> egui::Vec2 {
    let content_size = egui::vec2(draw_size.x.max(avail.x), draw_size.y.max(avail.y));
    let pad = (content_size - draw_size) * 0.5;
    let max_offset = (content_size - avail).max(egui::Vec2::ZERO);
    let raw = fraction * draw_size + pad - anchor;
    egui::vec2(raw.x.clamp(0.0, max_offset.x), raw.y.clamp(0.0, max_offset.y))
}

/// Log-scale normalize: camera settings (shutter speed, ISO, focal length,
/// even f-stop) are perceived and used in roughly geometric steps, so a
/// linear 0..1 map would bunch everything near one end.
fn normalize_log(value: f32, min: f32, max: f32) -> f32 {
    let value = value.clamp(min, max);
    (value.log2() - min.log2()) / (max.log2() - min.log2())
}

/// A small radar-style overlay pinned to the top-left of the image pane,
/// showing the current shot's focal length, shutter speed, f-stop, and ISO
/// as four normalized spokes. Purely a HUD readout, drawn on top of
/// whatever's already rendered rather than reserving its own layout space.
fn draw_radial_overlay(ui: &egui::Ui, anchor: egui::Pos2, stats: &RadialStats) {
    if stats.focal_mm.is_none()
        && stats.shutter_secs.is_none()
        && stats.fstop.is_none()
        && stats.iso.is_none()
    {
        return;
    }

    let radius = 34.0;
    let margin = 14.0;
    let center = anchor + egui::vec2(radius + margin, radius + margin);
    let painter = ui.painter();

    painter.circle_filled(center, radius + 16.0, Color32::from_black_alpha(150));

    let axes: [(&str, Option<f32>, f32, f32); 4] = [
        ("Focal", stats.focal_mm, 10.0, 400.0),
        ("Shutter", stats.shutter_secs, 1.0 / 8000.0, 30.0),
        ("F-Stop", stats.fstop, 1.0, 22.0),
        ("ISO", stats.iso, 100.0, 12800.0),
    ];

    let mut poly = Vec::with_capacity(4);
    for (i, (label, value, min, max)) in axes.iter().enumerate() {
        let angle = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::FRAC_PI_2;
        let dir = egui::vec2(angle.cos(), angle.sin());
        painter.line_segment(
            [center, center + dir * radius],
            egui::Stroke::new(1.0, Color32::from_gray(110)),
        );
        painter.text(
            center + dir * (radius + 9.0),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(9.5),
            Color32::LIGHT_GRAY,
        );
        let norm = value.map(|v| normalize_log(v, *min, *max)).unwrap_or(0.0);
        poly.push(center + dir * (radius * norm));
    }

    painter.add(egui::Shape::convex_polygon(
        poly,
        Color32::from_rgba_unmultiplied(90, 170, 255, 90),
        egui::Stroke::new(1.5, Color32::from_rgb(120, 190, 255)),
    ));
}

/// A distinct color per point (evenly spaced hue), with a caller-chosen
/// alpha - used to make each photo's dot in the phase plot distinguishable
/// while dimming everything except whichever one is currently open.
fn point_color(index: usize, total: usize, alpha: u8) -> Color32 {
    let hue = if total > 0 { (index as f32 / total as f32).fract() } else { 0.0 };
    let rgb: Color32 = egui::ecolor::Hsva::new(hue, 0.75, 0.95, 1.0).into();
    Color32::from_rgba_unmultiplied(rgb.r(), rgb.g(), rgb.b(), alpha)
}

/// A ternary/radar-style projection of the exposure triangle (f-stop, ISO,
/// shutter speed) onto one 2D plot: three axes spaced 120 degrees apart,
/// each point placed at the vector sum of its three (log-normalized)
/// coordinates along those axes. Not a literal 3D scatter (egui_plot only
/// does 2D, and a real rotatable 3D view is a lot of machinery for a photo
/// viewer), but it shows all three variables in one picture rather than
/// three separate pairwise plots.
fn draw_phase_plot_3d(ui: &mut egui::Ui, points: &[ExposurePoint], current: Option<&Path>, size: f32) {
    let (rect, _response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, Color32::from_gray(20));

    if points.is_empty() {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "No exposure data yet",
            egui::FontId::proportional(12.0),
            Color32::GRAY,
        );
        return;
    }

    let center = rect.center();
    let radius = size * 0.36;

    let axes: [(&str, f32, f32); 3] = [
        ("F-Stop", 1.0, 22.0),
        ("ISO", 100.0, 12800.0),
        ("Shutter", 1.0 / 8000.0, 30.0),
    ];
    let dirs: [egui::Vec2; 3] = std::array::from_fn(|i| {
        let angle = -std::f32::consts::FRAC_PI_2 + i as f32 * (std::f32::consts::TAU / 3.0);
        egui::vec2(angle.cos(), angle.sin())
    });

    for (i, (label, _, _)) in axes.iter().enumerate() {
        painter.line_segment(
            [center, center + dirs[i] * radius],
            egui::Stroke::new(1.0, Color32::from_gray(90)),
        );
        painter.text(
            center + dirs[i] * (radius + 14.0),
            egui::Align2::CENTER_CENTER,
            *label,
            egui::FontId::proportional(11.0),
            Color32::LIGHT_GRAY,
        );
    }

    let n = points.len();
    for (i, p) in points.iter().enumerate() {
        let is_current = current == Some(p.path.as_path());
        let nf = normalize_log(p.fstop, axes[0].1, axes[0].2);
        let ni = normalize_log(p.iso, axes[1].1, axes[1].2);
        let ns = normalize_log(p.shutter_secs, axes[2].1, axes[2].2);
        let pos = center + dirs[0] * (nf * radius) + dirs[1] * (ni * radius) + dirs[2] * (ns * radius);

        let alpha = if is_current { 255 } else { 51 };
        let color = point_color(i, n, alpha);
        let point_radius = if is_current { 5.0 } else { 3.0 };
        painter.circle_filled(pos, point_radius, color);
        if is_current {
            painter.circle_stroke(pos, point_radius + 1.5, egui::Stroke::new(1.5, Color32::WHITE));
        }
    }
}

/// A histogram of sharpness (Laplacian variance) across every image in the
/// folder, with a marker for wherever the currently open photo falls.
fn draw_sharpness_histogram(ui: &mut egui::Ui, points: &[SharpnessPoint], current: Option<&Path>, height: f32) {
    let desired_size = egui::vec2(height * 2.3, height);
    let (rect, _response) = ui.allocate_exact_size(desired_size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, Color32::from_gray(20));

    if points.is_empty() {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "No sharpness data yet",
            egui::FontId::proportional(12.0),
            Color32::GRAY,
        );
        return;
    }

    let min = points.iter().map(|p| p.score).fold(f32::INFINITY, f32::min);
    let max = points.iter().map(|p| p.score).fold(f32::NEG_INFINITY, f32::max);
    let range = (max - min).max(1e-6);

    const BINS: usize = 40;
    let mut counts = [0u32; BINS];
    for p in points {
        let bin = (((p.score - min) / range) * (BINS as f32 - 1.0)).round() as usize;
        counts[bin.min(BINS - 1)] += 1;
    }
    let max_count = counts.iter().copied().max().unwrap_or(1).max(1);

    let bin_width = rect.width() / BINS as f32;
    for (i, &count) in counts.iter().enumerate() {
        let frac = count as f32 / max_count as f32;
        let bar_height = frac * rect.height();
        let x = rect.left() + i as f32 * bin_width;
        let top = egui::pos2(x, rect.bottom() - bar_height);
        let bottom = egui::pos2(x + bin_width.max(1.0), rect.bottom());
        painter.rect_filled(
            egui::Rect::from_min_max(top, bottom),
            0.0,
            Color32::from_rgba_unmultiplied(140, 200, 255, 210),
        );
    }

    if let Some(cur_path) = current {
        if let Some(p) = points.iter().find(|p| p.path.as_path() == cur_path) {
            let frac = ((p.score - min) / range).clamp(0.0, 1.0);
            let x = rect.left() + frac * rect.width();
            painter.line_segment(
                [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                egui::Stroke::new(2.0, Color32::from_rgb(255, 210, 90)),
            );
        }
    }

    painter.rect_stroke(
        rect,
        2.0,
        egui::Stroke::new(1.0, Color32::from_gray(80)),
        egui::StrokeKind::Inside,
    );
}

fn draw_histogram(ui: &mut egui::Ui, hist: &Histogram) {
    let desired_size = egui::vec2(ui.available_width(), 120.0);
    let (rect, _response) = ui.allocate_exact_size(desired_size, egui::Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 2.0, Color32::from_gray(20));

    let bin_width = rect.width() / 256.0;
    let channels: [(&[u32; 256], Color32); 3] = [
        (&hist.r, Color32::from_rgba_unmultiplied(255, 60, 60, 140)),
        (&hist.g, Color32::from_rgba_unmultiplied(60, 255, 60, 140)),
        (&hist.b, Color32::from_rgba_unmultiplied(80, 140, 255, 140)),
    ];

    for (values, color) in channels {
        for (i, &count) in values.iter().enumerate() {
            let frac = count as f32 / hist.max as f32;
            let bar_height = frac * rect.height();
            let x = rect.left() + i as f32 * bin_width;
            let top = egui::pos2(x, rect.bottom() - bar_height);
            let bottom = egui::pos2(x + bin_width.max(1.0), rect.bottom());
            painter.rect_filled(egui::Rect::from_min_max(top, bottom), 0.0, color);
        }
    }

    painter.rect_stroke(
        rect,
        2.0,
        egui::Stroke::new(1.0, Color32::from_gray(80)),
        egui::StrokeKind::Inside,
    );
}

fn main() -> eframe::Result<()> {
    // `--video` (or `-V`): list only videos and show their frame previews.
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The name it was started as picks the layout: geeq is compact with
    // the Files panel, cgeeq (a link to geeq) just the picture, pgeeq (a
    // link) the full photography UI with EXIF and plots. argv[0], since
    // current_exe() resolves a link back to geeq.
    let launch = std::env::args()
        .next()
        .and_then(|a| Some(Path::new(&a).file_stem()?.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let video_mode = args.iter().any(|a| a == "--video" || a == "-V");
    let start_path = args.iter().find(|a| !a.starts_with('-')).map(PathBuf::from);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1200.0, 750.0]),
        ..Default::default()
    };

    eframe::run_native(
        if video_mode { "geeq (video mode)" } else { "geeq" },
        options,
        Box::new(|cc| {
            let mut app = GeeqApp::new(start_path, video_mode, &launch);
            app.drag_out = dragout::DragOut::new(cc);
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod gif_tests {
    use super::*;

    /// A minimal PDF of `pages` blank 200x100 pt pages (poppler rebuilds
    /// the missing xref table).
    fn write_pdf(path: &Path, pages: usize) {
        let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", i + 3)).collect();
        let mut pdf = format!(
            "%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
             2 0 obj << /Type /Pages /Kids [{}] /Count {pages} >> endobj\n",
            kids.join(" ")
        );
        for i in 0..pages {
            pdf += &format!(
                "{} 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] >> endobj\n",
                i + 3
            );
        }
        pdf += "trailer << /Root 1 0 R >>\n%%EOF\n";
        fs::write(path, pdf).unwrap();
    }

    #[test]
    fn pdf_preview_shows_first_two_pages_side_by_side() {
        let dir = std::env::temp_dir();
        let three = dir.join("geeq-test-3pages.pdf");
        write_pdf(&three, 3);
        let img = render_pdf_pages(&three, 50).unwrap();
        // Two 100x50 pages and a 2 px gap; page 3 is left out.
        assert_eq!((img.width(), img.height()), (202, 50));

        let one = dir.join("geeq-test-1page.pdf");
        write_pdf(&one, 1);
        let img = render_pdf_pages(&one, 50).unwrap();
        assert_eq!((img.width(), img.height()), (100, 50));

        let info = pdf_info(&three).unwrap();
        assert_eq!(info.camera.as_deref(), Some("Untitled PDF"));
        assert!(info.key.contains(&("Pages".to_string(), "3".to_string())));
    }

    /// Set GEEQ_TEST_RAW to a camera raw/DNG path to exercise the raw decoder.
    #[test]
    fn decodes_raw_file_when_provided() {
        let Ok(p) = std::env::var("GEEQ_TEST_RAW") else { return };
        let path = Path::new(&p);
        assert!(is_image_file(path));
        let img = decode_to_rgba(path).expect("raw decode");
        eprintln!("raw decoded {}x{}", img.width(), img.height());
        assert!(img.width() > 0 && img.height() > 0);
        let exif = read_exif(path);
        eprintln!("exif camera: {:?}, key fields: {}", exif.camera, exif.key.len());
    }

    #[test]
    fn decodes_by_contents_not_extension() {
        // Snapseed saves JPEGs with a .webp name.
        let path = std::env::temp_dir().join("geeq-test-jpeg-named.webp");
        image::RgbImage::from_pixel(8, 6, image::Rgb([200, 10, 10]))
            .save_with_format(&path, image::ImageFormat::Jpeg)
            .unwrap();
        let img = decode_to_rgba(&path).unwrap();
        assert_eq!((img.width(), img.height()), (8, 6));
        assert!(anim_frames(&path).is_none());
    }

    #[test]
    fn decodes_animated_gif_frames_and_delays() {
        let path = std::env::temp_dir().join("geeq-test-anim.gif");
        {
            let mut enc = image::codecs::gif::GifEncoder::new(fs::File::create(&path).unwrap());
            for c in [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]] {
                let img = image::RgbaImage::from_pixel(8, 6, image::Rgba(c));
                let delay = image::Delay::from_numer_denom_ms(300, 1);
                enc.encode_frame(image::Frame::from_parts(img, 0, 0, delay)).unwrap();
            }
        }
        let frames = decode_anim_frames(&path).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!((frames[0].0.width(), frames[0].0.height()), (8, 6));
        assert!((frames[0].1 - 0.3).abs() < 1e-6);
        assert_ne!(frames[0].0.get_pixel(0, 0), frames[2].0.get_pixel(0, 0));
    }

    #[test]
    fn radial_menu_panels_modes_actions_and_contextual_tools() {
        let dir = std::env::temp_dir().join(format!("geeq-test-radial-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let mut app = GeeqApp::new(Some(dir.clone()), false, "geeq");
        app.selected_file = None;
        app.video = None;
        app.loaded = None;

        // No file selected: panels, modes, and image actions only; no contextual tools.
        let actions: Vec<RadialAction> = app.radial_items().into_iter().map(|(a, _, _, _)| a).collect();
        assert_eq!(
            actions,
            vec![
                RadialAction::Files,
                RadialAction::Info,
                RadialAction::Grid,
                RadialAction::Options,
                RadialAction::FullUi,
                RadialAction::Slideshow,
                RadialAction::KGallery,
                RadialAction::Filters,
                RadialAction::Rotate,
            ]
        );

        // Selecting a photo adds KDE Connect Send and Snaplite, not Player/Reader.
        app.selected_file = Some(PathBuf::from("/tmp/photo.jpg"));
        let actions: Vec<RadialAction> = app.radial_items().into_iter().map(|(a, _, _, _)| a).collect();
        assert!(actions.contains(&RadialAction::KdeConnect));
        assert!(actions.contains(&RadialAction::Snaplite));
        assert!(!actions.contains(&RadialAction::Player));
        assert!(!actions.contains(&RadialAction::Reader));

        // Selecting a PDF adds Reader alongside KDE Connect Send (no Snaplite/Player).
        app.selected_file = Some(PathBuf::from("/tmp/doc.pdf"));
        let actions: Vec<RadialAction> = app.radial_items().into_iter().map(|(a, _, _, _)| a).collect();
        assert!(actions.contains(&RadialAction::KdeConnect));
        assert!(actions.contains(&RadialAction::Reader));
        assert!(!actions.contains(&RadialAction::Snaplite));
        assert!(!actions.contains(&RadialAction::Player));

        // Our added icons must be present in egui's default proportional font.
        let ctx = egui::Context::default();
        ctx.begin_pass(egui::RawInput::default());
        let font = egui::FontId::proportional(13.0);
        assert!(ctx.fonts(|f| f.has_glyph(&font, '🎬')));
        assert!(ctx.fonts(|f| f.has_glyph(&font, '📱')));
        assert!(ctx.fonts(|f| f.has_glyph(&font, '🎨')));

        // Rotate stays open and advances CCW; KGallery closes the menu and reports empty folder.
        assert!(app.radial_action(&ctx, RadialAction::Rotate));
        assert_eq!(app.rotation, 3);
        assert!(!app.radial_action(&ctx, RadialAction::KGallery));
        assert!(app.error.as_deref().is_some_and(|e| e.starts_with("No videos in ")));

        // FullUi toggles compact <-> full, and FullUi's active state reflects !compact.
        assert!(app.compact);
        assert!(!app.radial_items().into_iter().find(|(a, _, _, _)| *a == RadialAction::FullUi).unwrap().2);
        assert!(!app.radial_action(&ctx, RadialAction::FullUi));
        assert!(!app.compact);
        assert!(app.radial_items().into_iter().find(|(a, _, _, _)| *a == RadialAction::FullUi).unwrap().2);
        assert!(!app.radial_action(&ctx, RadialAction::FullUi));
        assert!(app.compact);
        let _ = ctx.end_pass();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn radial_menu_still_opens_in_full_ui_mode() {
        let dir = std::env::temp_dir().join(format!("geeq-test-full-radial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let mut app = GeeqApp::new(Some(dir.clone()), false, "geeq");
        app.set_compact(false);
        assert!(!app.compact);

        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1200.0, 800.0));
        let click_pos = egui::pos2(700.0, 400.0);

        // Pass 1: lay out panels (including full-mode rotate bar) so layer_id_at is populated.
        let mut frame_input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
        ctx.begin_pass(frame_input.clone());
        let mut central_rect = egui::Rect::NOTHING;
        let mut central_layer = egui::LayerId::background();
        egui::SidePanel::left("nav_panel").default_width(280.0).show(&ctx, |_| {});
        egui::CentralPanel::default().show(&ctx, |ui| {
            central_rect = ui.max_rect();
            central_layer = ui.layer_id();
            egui::TopBottomPanel::bottom("rotate_bar").show_inside(ui, |ui| {
                ui.label("0°");
            });
        });
        let _ = ctx.end_pass();
        assert!(central_rect.contains(click_pos));
        assert_eq!(ctx.layer_id_at(click_pos), Some(central_layer));

        // Pass 2: secondary press in full mode triggers should_open_picture_radial.
        frame_input.events = vec![
            egui::Event::PointerMoved(click_pos),
            egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        ctx.begin_pass(frame_input);
        let mut opened = false;
        egui::SidePanel::left("nav_panel").default_width(280.0).show(&ctx, |_| {});
        egui::CentralPanel::default().show(&ctx, |ui| {
            let central_rect = ui.max_rect();
            egui::TopBottomPanel::bottom("rotate_bar").show_inside(ui, |ui| {
                ui.label("0°");
            });
            opened = app.should_open_picture_radial(&ctx, ui, central_rect, false);
        });
        let _ = ctx.end_pass();
        assert!(opened);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn grid_defaults_hide_filenames_and_layout_maximizes_space() {
        let dir = std::env::temp_dir().join(format!("geeq-test-grid-defaults-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let app = GeeqApp::new(Some(dir.clone()), false, "geeq");
        assert!(!app.grid_show_names);
        assert!((GRID_MIN_SIZE_LO..=GRID_MIN_SIZE_HI).contains(&app.grid_min_size));
        let _ = fs::remove_dir_all(&dir);

        // Large folder (100 files) fills the full width with cell_w >= min_size.
        let (cols, cell) = compute_grid_layout(1600.0, 900.0, 100, 160.0, 0.0, GRID_GAP);
        assert_eq!(cols, 9);
        assert!(cell.x >= 160.0);
        let used_w = cols as f32 * cell.x + (cols as f32 - 1.0) * GRID_GAP;
        assert!(used_w <= 1600.0 && 1600.0 - used_w < cols as f32);
        assert_eq!(cell.x, cell.y);

        // Small folder (12 files) optimizes cols x rows to fill BOTH width and height.
        let (cols, cell) = compute_grid_layout(1600.0, 900.0, 12, 160.0, 0.0, GRID_GAP);
        assert_eq!(cols, 4);
        assert!(cell.x >= 390.0 && cell.y >= 295.0);
        let rows = 12usize.div_ceil(cols);
        assert_eq!(rows, 3);
        assert!(cols as f32 * cell.x + (cols as f32 - 1.0) * GRID_GAP <= 1600.0);
        assert!(rows as f32 * cell.y + (rows as f32 - 1.0) * GRID_GAP <= 900.0);

        // Raising min_size reduces columns and keeps cell_w >= min_size.
        let (cols_lg, cell_lg) = compute_grid_layout(1600.0, 900.0, 100, 350.0, 0.0, GRID_GAP);
        assert_eq!(cols_lg, 4);
        assert!(cell_lg.x >= 350.0);
        assert!(cols_lg as f32 * cell_lg.x + (cols_lg as f32 - 1.0) * GRID_GAP <= 1600.0);
    }

    #[test]
    fn types_matrix_supports_all_four_filetypes_and_combinations() {
        let dir = std::env::temp_dir().join(format!("geeq-test-types-matrix-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let mut app = GeeqApp::new(Some(dir.clone()), false, "geeq");

        let jpg = Path::new("/tmp/a.jpg");
        let raw = Path::new("/tmp/b.arw");
        let pdf = Path::new("/tmp/c.pdf");
        let vid = Path::new("/tmp/d.mp4");

        // All four enabled (video = Load).
        app.show_images = true;
        app.show_raws = true;
        app.show_pdfs = true;
        app.video_listing = VideoListing::Load;
        assert!(app.lists_file(jpg));
        assert!(app.lists_file(raw));
        assert!(app.lists_file(pdf));
        assert!(app.lists_file(vid));
        assert!(!app.is_video_only());
        assert!(app.loads_videos());
        assert_eq!(app.types_summary(), "Types: all ⏷");

        // Custom mix: Raw + Video (list only, no previews), Images & PDF hidden.
        app.show_images = false;
        app.show_raws = true;
        app.show_pdfs = false;
        app.video_listing = VideoListing::List;
        assert!(!app.lists_file(jpg));
        assert!(app.lists_file(raw));
        assert!(!app.lists_file(pdf));
        assert!(app.lists_file(vid));
        assert!(!app.is_video_only());
        assert!(!app.loads_videos());
        assert_eq!(app.types_summary(), "Types: raw+vid* ⏷");

        // Video-only via --video CLI flag.
        let v_app = GeeqApp::new(Some(dir.clone()), true, "geeq");
        assert!(!v_app.lists_file(jpg));
        assert!(!v_app.lists_file(raw));
        assert!(!v_app.lists_file(pdf));
        assert!(v_app.lists_file(vid));
        assert!(v_app.is_video_only());
        assert!(v_app.loads_videos());
        assert_eq!(v_app.types_summary(), "Types: vid ⏷");

        // None enabled.
        app.show_raws = false;
        app.video_listing = VideoListing::Hide;
        assert!(!app.lists_file(jpg) && !app.lists_file(raw) && !app.lists_file(pdf) && !app.lists_file(vid));
        assert_eq!(app.types_summary(), "Types: none ⏷");

        let _ = fs::remove_dir_all(&dir);
    }
}


#[cfg(test)]
mod move_tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("geeq-move-test-{name}-{}", std::process::id()));
        let _ = fs::create_dir_all(dir.join("a/cur"));
        let _ = fs::create_dir_all(dir.join("a/sib"));
        let _ = fs::create_dir_all(dir.join("a/.hid"));
        let _ = fs::create_dir_all(dir.join("a/cur/sub"));
        fs::write(dir.join("a/cur/p.jpg"), b"one").unwrap();
        fs::write(dir.join("a/sib/p.jpg"), b"two").unwrap();
        dir
    }

    #[test]
    fn move_refuses_a_clash_and_keeps_both_files() {
        let dir = fixture("clash");
        let err = move_path(&dir.join("a/cur/p.jpg"), &dir.join("a/sib/p.jpg")).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(fs::read(dir.join("a/cur/p.jpg")).unwrap(), b"one");
        assert_eq!(fs::read(dir.join("a/sib/p.jpg")).unwrap(), b"two");
        move_path(&dir.join("a/cur/p.jpg"), &dir.join("a/cur/sub/p.jpg")).unwrap();
        assert!(!dir.join("a/cur/p.jpg").exists());
        assert_eq!(fs::read(dir.join("a/cur/sub/p.jpg")).unwrap(), b"one");
    }

    #[test]
    fn folders_above_are_parent_then_siblings() {
        let dir = fixture("above");
        let cur = dir.join("a/cur");
        assert_eq!(folders_above(&cur, false), vec![dir.join("a"), dir.join("a/sib")]);
        assert_eq!(folders_above(&cur, true), vec![dir.join("a"), dir.join("a/.hid"), dir.join("a/sib")]);
    }

    /// Puts a fixture file in the real freedesktop trash and restores it,
    /// so it is opt-in: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn trash_then_restore_refusing_a_clash() {
        let dir = fixture("trash");
        let file = fs::canonicalize(dir.join("a/cur/p.jpg")).unwrap();
        trash::delete(&file).unwrap();
        assert!(!file.exists());
        fs::write(&file, b"new").unwrap();
        assert!(restore_from_trash(&file).unwrap_err().contains("already exists"));
        assert_eq!(fs::read(&file).unwrap(), b"new");
        move_path(&file, &dir.join("a/new.jpg")).unwrap();
        restore_from_trash(&file).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"one");
    }
}

#[cfg(test)]
mod snaplite_tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        for (raw, enc) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(raw.as_bytes()), enc);
        }
    }

    #[test]
    fn file_url_escapes() {
        assert_eq!(file_url(Path::new("/a b/c#1.js")), "file:///a%20b/c%231.js");
    }
}

#[cfg(test)]
mod radial_tests {
    use super::*;

    #[test]
    fn clamped_stationary_click_never_triggers_delete() {
        // Right-clicking a filename on the far left (x = 30) clamps the visual
        // center rightward to x = 158, leaving press_pos visually inside the
        // left Delete arc (106..150px left of center). Before real pointer travel,
        // it must stay Center.
        let screen = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1200.0, 800.0));
        let press = egui::pos2(30.0, 400.0);
        let center = clamp_radial_center(press, screen, FILE_FAR_OUTER + 8.0);
        assert_eq!(center, egui::pos2(158.0, 400.0));
        let entered = press.distance(center) <= FILE_RING_INNER;
        assert!(!entered);

        // Stationary or tiny jitter -> still Center (never Delete).
        assert_eq!(file_radial_hit(center, press, true, press, false, entered), FileRadialHit::Center);
        assert_eq!(
            file_radial_hit(center, press + egui::vec2(-8.0, 4.0), true, press, false, entered),
            FileRadialHit::Center
        );

        // Dragging RIGHT from the left edge toward the menu (still crossing
        // the drawn Delete arc at x = 44) must NOT fire Delete either.
        assert_eq!(
            file_radial_hit(center, egui::pos2(44.0, 400.0), true, press, true, entered),
            FileRadialHit::Center
        );

        // Deliberately dragging LEFT into the Delete arc does arm Delete.
        assert_eq!(
            file_radial_hit(center, egui::pos2(10.0, 400.0), true, press, true, entered),
            FileRadialHit::Delete
        );
    }

    #[test]
    fn three_concentric_zones_match_layout() {
        let center = egui::pos2(300.0, 400.0);
        // Compact center dead zone (<= 16px).
        assert_eq!(
            file_radial_hit(center, center + egui::vec2(-12.0, 0.0), true, center, true, true),
            FileRadialHit::Center
        );
        // Short ~20px flick immediately selects a numbered group (5 groups 0-4, 72 deg apart).
        assert_eq!(
            file_radial_hit(center, center + egui::vec2(0.0, -20.0), true, center, true, true),
            FileRadialHit::Group(0)
        );
        // 72 deg clockwise from top (-18 deg): group 1; 216 deg (+126 deg): group 3.
        let a1 = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * 1.0 / 5.0;
        assert_eq!(
            file_radial_hit(center, center + 20.0 * egui::vec2(a1.cos(), a1.sin()), true, center, true, true),
            FileRadialHit::Group(1)
        );
        let a3 = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * 3.0 / 5.0;
        assert_eq!(
            file_radial_hit(center, center + FILE_TAG_RING * egui::vec2(a3.cos(), a3.sin()), true, center, true, true),
            FileRadialHit::Group(3)
        );
        // Neutral moat between number ring (74px) and far ring (106px).
        assert_eq!(
            file_radial_hit(center, center + egui::vec2(-90.0, 0.0), true, center, true, true),
            FileRadialHit::Outside
        );
        // Far outer ring split: left = Delete, right = Move.
        assert_eq!(
            file_radial_hit(center, center + egui::vec2(-128.0, 0.0), true, center, true, true),
            FileRadialHit::Delete
        );
        assert_eq!(
            file_radial_hit(center, center + egui::vec2(128.0, 0.0), true, center, true, true),
            FileRadialHit::Move
        );
        // Vertical 12/6 o'clock gap between Delete and Move stays neutral.
        assert_eq!(
            file_radial_hit(center, center + egui::vec2(0.0, -128.0), true, center, true, true),
            FileRadialHit::Outside
        );
        assert_eq!(
            file_radial_hit(center, center + egui::vec2(0.0, 128.0), true, center, true, true),
            FileRadialHit::Outside
        );
        // Way outside cancels.
        assert_eq!(
            file_radial_hit(center, center + egui::vec2(-230.0, 0.0), true, center, true, true),
            FileRadialHit::Outside
        );
    }

    #[test]
    fn open_menu_hover_hits_directly_without_hold_gate() {
        let center = egui::pos2(158.0, 400.0);
        let press = egui::pos2(30.0, 400.0);
        // When held is false (menu left open for left-clicking), hovering Delete works directly.
        assert_eq!(
            file_radial_hit(center, egui::pos2(30.0, 400.0), false, press, false, false),
            FileRadialHit::Delete
        );
        assert_eq!(
            file_radial_hit(center, egui::pos2(286.0, 400.0), false, press, false, false),
            FileRadialHit::Move
        );
    }

    #[test]
    fn picture_radial_has_inner_number_ring_inside_outer_ring() {
        let center = egui::pos2(500.0, 400.0);
        // Center stays neutral.
        assert_eq!(
            picture_radial_hit(center, center + egui::vec2(0.0, -10.0), true, true, true, 12),
            PictureRadialHit::Center
        );
        // Inner ring (16..74px) selects numbered groups 0-4 when a file is open.
        assert_eq!(
            picture_radial_hit(center, center + egui::vec2(0.0, -FILE_TAG_RING), true, true, true, 12),
            PictureRadialHit::Group(0)
        );
        let a2 = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * 2.0 / 5.0;
        assert_eq!(
            picture_radial_hit(center, center + 30.0 * egui::vec2(a2.cos(), a2.sin()), true, true, true, 12),
            PictureRadialHit::Group(2)
        );
        // Outer ring (> 74px) selects the Files/Info/... actions.
        assert_eq!(
            picture_radial_hit(center, center + egui::vec2(0.0, -RADIAL_RING), true, true, true, 12),
            PictureRadialHit::Outer(0)
        );
        // With no file open, inner distances go straight to the outer menu ring.
        assert_eq!(
            picture_radial_hit(center, center + egui::vec2(0.0, -FILE_TAG_RING), true, true, false, 12),
            PictureRadialHit::Outer(0)
        );
    }

    #[test]
    fn tag_marks_include_group_zero_through_four() {
        let mut tags: [Vec<PathBuf>; TAG_COUNT] = Default::default();
        let a = PathBuf::from("/tmp/a.jpg");
        let b = PathBuf::from("/tmp/b.jpg");
        tags[0].push(a.clone());
        tags[3].push(a.clone());
        tags[4].push(b.clone());
        let marks = format_tag_marks(&tags);
        assert_eq!(marks.get(&a).map(String::as_str), Some("[0,3]"));
        assert_eq!(marks.get(&b).map(String::as_str), Some("[4]"));
    }

    #[test]
    fn radial_rotate_goes_counter_clockwise() {
        let mut app = GeeqApp::new(None, false, "geeq");
        let ctx = egui::Context::default();
        let rotate_item = app
            .radial_items()
            .into_iter()
            .find(|(a, _, _, _)| matches!(a, RadialAction::Rotate))
            .expect("Rotate radial item");
        assert!(rotate_item.1.starts_with("⟲"));

        for expected in [3u8, 2, 1, 0] {
            assert!(app.radial_action(&ctx, RadialAction::Rotate));
            assert_eq!(app.rotation, expected);
        }
        // In egui screen coordinates (+y down), 3 * pi/2 moves top (0, -1) to left (-1, 0).
        let rot = egui::emath::Rot2::from_angle(3.0 * std::f32::consts::FRAC_PI_2);
        let top = rot * egui::vec2(0.0, -1.0);
        assert!((top.x - -1.0).abs() < 1e-5 && top.y.abs() < 1e-5, "got {top:?}");
    }
}

#[cfg(test)]
mod zoom_tests {
    use super::*;

    fn screen_pos_in_view(
        fraction: egui::Vec2,
        offset: egui::Vec2,
        avail: egui::Vec2,
        draw_size: egui::Vec2,
    ) -> egui::Vec2 {
        let content_size = egui::vec2(draw_size.x.max(avail.x), draw_size.y.max(avail.y));
        let pad = (content_size - draw_size) * 0.5;
        pad + fraction * draw_size - offset
    }

    #[test]
    fn cursor_zoom_pins_spot_under_mouse() {
        let avail = egui::vec2(1200.0, 800.0);
        let base = egui::vec2(1200.0, 800.0);
        let cursor = egui::vec2(200.0, 150.0);

        let mut zoom = 1.0_f32;
        let mut offset = egui::Vec2::ZERO;
        let target_frac = zoom_point_fraction(offset, cursor, avail, base * zoom);
        assert!((target_frac.x - 200.0 / 1200.0).abs() < 1e-5);
        assert!((target_frac.y - 150.0 / 800.0).abs() < 1e-5);

        for next_zoom in [1.25_f32, 2.0, 3.5, 5.0, 2.5, 1.2] {
            let frac = zoom_point_fraction(offset, cursor, avail, base * zoom);
            zoom = next_zoom;
            offset = zoom_offset_for_point(frac, cursor, avail, base * zoom);
            let landed = screen_pos_in_view(target_frac, offset, avail, base * zoom);
            assert!(
                (landed - cursor).length() < 1e-3,
                "at zoom {zoom}, target pixel landed at {landed:?} instead of cursor {cursor:?}"
            );
        }
    }

    #[test]
    fn cursor_zoom_letterboxed_portrait_stays_locked_to_initial_spot() {
        // Portrait 600x800 inside 1000x800 viewport (200px black pillarbox each side).
        let avail = egui::vec2(1000.0, 800.0);
        let base = egui::vec2(600.0, 800.0);
        // Point near the right edge of the photo: x = 200 + 0.9 * 600 = 740, y = 200.
        let cursor = egui::vec2(740.0, 200.0);
        let locked_frac = zoom_point_fraction(egui::Vec2::ZERO, cursor, avail, base);
        assert!((locked_frac.x - 0.9).abs() < 1e-5);
        assert!((locked_frac.y - 0.25).abs() < 1e-5);

        // At 1.5x, Y already pins to 200. At 4.0x (width 2400), only 240px of image remains
        // to the right of 0.9 while the cursor is 260px from the viewport's right edge, so X
        // clamps cleanly flush against the right edge (x = 760). At 5.0x (width 3000), both
        // X and Y pin exactly under (740, 200).
        let off_15 = zoom_offset_for_point(locked_frac, cursor, avail, base * 1.5);
        let landed_15 = screen_pos_in_view(locked_frac, off_15, avail, base * 1.5);
        assert!((landed_15.y - cursor.y).abs() < 1e-3);

        let off_40 = zoom_offset_for_point(locked_frac, cursor, avail, base * 4.0);
        let landed_40 = screen_pos_in_view(locked_frac, off_40, avail, base * 4.0);
        assert!((landed_40 - egui::vec2(760.0, 200.0)).length() < 1e-3);

        let off_50 = zoom_offset_for_point(locked_frac, cursor, avail, base * 5.0);
        let landed_50 = screen_pos_in_view(locked_frac, off_50, avail, base * 5.0);
        assert!(
            (landed_50 - cursor).length() < 1e-3,
            "at 5x, portrait spot landed at {landed_50:?} instead of {cursor:?}"
        );
    }

    #[test]
    fn headless_egui_ctrl_scroll_updates_real_scroll_area_at_cursor() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1200.0, 800.0));
        // Cursor sits in the upper-right of the central pane (past a 280px left panel).
        let pointer = egui::pos2(950.0, 180.0);
        let mut zoom = 1.0_f32;
        let mut scroll_offset = egui::Vec2::ZERO;
        let mut zoom_anchor: Option<ZoomAnchor> = None;
        let mut initial_frac: Option<egui::Vec2> = None;
        let mut last_picture_rect = egui::Rect::NOTHING;

        for frame in 0..25 {
            let mut raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(frame as f64 * (1.0 / 60.0)),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            };
            raw.events.push(egui::Event::PointerMoved(pointer));
            if frame == 2 || frame == 3 {
                raw.modifiers = egui::Modifiers::CTRL;
                raw.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0.0, 2.0),
                    modifiers: egui::Modifiers::CTRL,
                });
            }
            let _ = ctx.run(raw, |ctx| {
                egui::SidePanel::left("test_nav").exact_width(280.0).show(ctx, |ui| {
                    ui.label("files");
                });
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    let image_rect = ui.available_rect_before_wrap();
                    let avail = image_rect.size();
                    let (fit_w, fit_h) = (avail.x, avail.y);
                    let fit_scale = 1.0_f32;
                    let hovering = ui.rect_contains_pointer(image_rect);
                    let zf = if hovering { ui.input(|i| i.zoom_delta()) } else { 1.0 };
                    let mut pending = None;
                    if (zf - 1.0).abs() > f32::EPSILON {
                        let new_zoom = (zoom * zf.clamp(0.5, 2.0)).clamp(ZOOM_MIN, ZOOM_MAX);
                        let old_draw = egui::vec2(fit_w, fit_h) * fit_scale * zoom;
                        let anchor = (pointer - image_rect.min).clamp(egui::Vec2::ZERO, avail);
                        let frac = match zoom_anchor.as_ref().filter(|z| z.pointer.distance(pointer) <= 1.0) {
                            Some(z) => z.fraction,
                            None => {
                                let f = zoom_point_fraction(scroll_offset, anchor, avail, old_draw);
                                zoom_anchor = Some(ZoomAnchor { pointer, fraction: f, avail, rotation: 0 });
                                initial_frac = Some(f);
                                f
                            }
                        };
                        zoom = new_zoom;
                        let new_draw = egui::vec2(fit_w, fit_h) * fit_scale * zoom;
                        pending = Some(zoom_offset_for_point(frac, anchor, avail, new_draw));
                    }
                    let screen_size = egui::vec2(fit_w, fit_h) * fit_scale * zoom;
                    let mut area = egui::ScrollArea::both()
                        .id_salt("image_scroll")
                        .auto_shrink([false, false]);
                    if let Some(off) = pending {
                        area = area.scroll_offset(off);
                    }
                    let out = area.show(ui, |ui| {
                        let region = egui::vec2(screen_size.x.max(avail.x), screen_size.y.max(avail.y));
                        let (region_rect, _) = ui.allocate_exact_size(region, egui::Sense::hover());
                        last_picture_rect = egui::Rect::from_center_size(region_rect.center(), screen_size);
                    });
                    scroll_offset = out.state.offset;
                });
            });
        }

        assert!(zoom > 1.5, "expected Ctrl+scroll to zoom in, got {zoom}");
        assert!(scroll_offset.x > 50.0 && scroll_offset.y > 10.0, "expected real ScrollArea offset to move, got {scroll_offset:?}");
        let f = initial_frac.expect("initial fraction captured");
        let spot_on_screen = egui::pos2(
            last_picture_rect.min.x + f.x * last_picture_rect.width(),
            last_picture_rect.min.y + f.y * last_picture_rect.height(),
        );
        assert!(
            spot_on_screen.distance(pointer) < 0.5,
            "image pixel under cursor drifted from {pointer:?} to {spot_on_screen:?} (zoom={zoom}, offset={scroll_offset:?}, rect={last_picture_rect:?})"
        );
    }
}

#[cfg(test)]
mod info_band_tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn formats_human_readable_file_sizes() {
        assert_eq!(format_file_size(0), "0 B");
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(1023), "1023 B");
        assert_eq!(format_file_size(1024), "1.0 KB");
        assert_eq!(format_file_size(1536), "1.5 KB");
        assert_eq!(format_file_size(102_348), "99.9 KB");
        assert_eq!(format_file_size(102_349), "100 KB");
        assert_eq!(format_file_size(1_048_063), "1023 KB");
        assert_eq!(format_file_size(1_048_064), "1.0 MB");
        assert_eq!(format_file_size(4_521_984), "4.3 MB");
        assert_eq!(format_file_size(150_000_000), "143 MB");
        assert_eq!(format_file_size(1_500_000_000), "1.4 GB");
        assert_eq!(format_file_size(2_500_000_000_000), "2.3 TB");
    }

    #[test]
    fn converts_pre_and_post_epoch_system_times() {
        let post = UNIX_EPOCH + Duration::new(1_700_000_000, 250_000_000);
        let dt = system_time_to_utc(post).unwrap();
        assert_eq!(dt.timestamp(), 1_700_000_000);
        assert_eq!(dt.timestamp_subsec_nanos(), 250_000_000);

        let pre = UNIX_EPOCH - Duration::new(1, 250_000_000);
        let dt = system_time_to_utc(pre).unwrap();
        assert_eq!(dt.timestamp(), -2);
        assert_eq!(dt.timestamp_subsec_nanos(), 750_000_000);

        let exact_pre = UNIX_EPOCH - Duration::from_secs(60);
        let dt = system_time_to_utc(exact_pre).unwrap();
        assert_eq!(dt.timestamp(), -60);
        assert_eq!(dt.timestamp_subsec_nanos(), 0);
    }

    #[test]
    fn reads_file_meta_from_disk() {
        let path = std::env::temp_dir().join(format!("geeq-meta-test-{}.bin", std::process::id()));
        fs::write(&path, vec![0u8; 2048]).unwrap();
        let meta = FileMeta::from_path(&path);
        let _ = fs::remove_file(&path);
        assert_eq!(meta.size.as_deref(), Some("2.0 KB"));
        let modified = meta.modified.as_deref().expect("modified timestamp");
        assert_eq!(modified.len(), 16, "expected YYYY-MM-DD HH:MM, got {modified}");
        assert_eq!(&modified[4..5], "-");
        assert_eq!(&modified[7..8], "-");
        assert_eq!(&modified[10..11], " ");
        assert_eq!(&modified[13..14], ":");
    }

    #[test]
    fn formats_image_and_video_headers_with_file_meta() {
        let meta = FileMeta {
            size: Some("4.3 MB".to_string()),
            modified: Some("2026-09-09 16:01".to_string()),
        };
        assert_eq!(
            format_image_header("P1450209.JPG", "4592x3448", &meta, Some(1.0)),
            "P1450209.JPG  (4592x3448, 4.3 MB, 2026-09-09 16:01)  zoom 100%"
        );
        assert_eq!(
            format_image_header("P1450209.JPG", "decoding...", &meta, None),
            "P1450209.JPG  (decoding..., 4.3 MB, 2026-09-09 16:01)"
        );
        assert_eq!(
            format_video_header(
                "clip.mp4",
                Some(VideoInfo { duration: 12.3, width: 1920, height: 1080 }),
                &meta,
            ),
            "🎬 clip.mp4  (1920x1080, 12.3 s, 4.3 MB, 2026-09-09 16:01)"
        );
        assert_eq!(
            format_video_header("clip.mp4", None, &meta),
            "🎬 clip.mp4  (4.3 MB, 2026-09-09 16:01)"
        );
    }

    #[test]
    fn compact_caption_includes_size_and_modified() {
        let dir = std::env::temp_dir().join(format!("geeq-caption-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("photo.jpg");
        fs::write(&file, vec![0u8; 4096]).unwrap();

        let mut app = GeeqApp::new(Some(dir.clone()), false, "geeq");
        app.files = vec![file.clone()];
        app.selected_index = Some(0);
        let ctx = egui::Context::default();
        let tex = ctx.load_texture("test", ColorImage::new([4, 3], vec![Color32::WHITE; 12]), TextureOptions::LINEAR);
        app.loaded = Some(LoadedImage {
            path: file.clone(),
            file_meta: FileMeta {
                size: Some("4.0 KB".to_string()),
                modified: Some("2026-09-09 16:01".to_string()),
            },
            texture: Some(tex),
            size: egui::vec2(4592.0, 3448.0),
            exif: None,
            histogram: None,
            original: None,
            anim_src: None,
            anim: None,
        });
        assert_eq!(
            app.caption_text().as_deref(),
            Some("photo.jpg   1/1   4592x3448   4.0 KB   2026-09-09 16:01")
        );
        app.zoom = 1.5;
        assert_eq!(
            app.caption_text().as_deref(),
            Some("photo.jpg   1/1   4592x3448   4.0 KB   2026-09-09 16:01   150%")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod multiselect_tests {
    use super::*;

    fn test_app(name: &str, count: usize) -> (PathBuf, GeeqApp) {
        let dir = std::env::temp_dir().join(format!("geeq-ms-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for i in 0..count {
            fs::write(dir.join(format!("img_{i:02}.jpg")), format!("data-{i}")).unwrap();
        }
        let mut app = GeeqApp::new(Some(dir.clone()), false, "geeq");
        app.show_images = true;
        app.sort_by = SortBy::Name;
        app.rescan_dir();
        if !app.files.is_empty() {
            app.open_index(0);
        }
        (dir, app)
    }

    #[test]
    fn toggle_and_range_selection_follow_file_order() {
        let (dir, mut app) = test_app("sel", 6);
        assert_eq!(app.files.len(), 6);
        assert!(app.multi_selected.is_empty());

        // File-list Ctrl+Click (seed_current=true) seeds currently open file 0 + file 3.
        app.toggle_multi_select(3, true);
        assert_eq!(app.selected_files_ordered(), vec![app.files[0].clone(), app.files[3].clone()]);
        assert_eq!(app.selection_anchor, Some(3));

        // Unchecking file 3 leaves file 0.
        app.toggle_multi_select(3, true);
        assert_eq!(app.selected_files_ordered(), vec![app.files[0].clone()]);

        // Grid-style toggle (seed_current=false) from empty does not pull in auto-focused file 0.
        app.clear_multi_selection();
        app.open_index(0);
        app.toggle_multi_select(4, false);
        assert_eq!(app.selected_files_ordered(), vec![app.files[4].clone()]);

        // Reverse Shift+Click from anchor 4 back to 2 selects 2, 3, 4 in display order.
        app.select_range_to(2, false);
        assert_eq!(
            app.selected_files_ordered(),
            vec![app.files[2].clone(), app.files[3].clone(), app.files[4].clone()]
        );

        // Additive Shift+Ctrl+Click adds range without clearing prior selection.
        app.selection_anchor = Some(0);
        app.select_range_to(1, true);
        assert_eq!(
            app.selected_files_ordered(),
            vec![
                app.files[0].clone(),
                app.files[1].clone(),
                app.files[2].clone(),
                app.files[3].clone(),
                app.files[4].clone(),
            ]
        );

        // Ctrl+A selects all; Esc clears.
        app.select_all_files();
        assert_eq!(app.selected_files_ordered().len(), 6);
        app.clear_multi_selection();
        assert!(app.multi_selected.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shift_and_ctrl_arrow_navigation_behaves_cleanly() {
        let (dir, mut app) = test_app("nav", 5);
        app.open_index(1);
        app.selection_anchor = Some(1);

        // Shift+Down extends 1..=2 then 1..=3.
        app.step_selection_with_mods(1, true, false);
        app.step_selection_with_mods(1, true, false);
        assert_eq!(
            app.selected_files_ordered(),
            vec![app.files[1].clone(), app.files[2].clone(), app.files[3].clone()]
        );

        // Shift+Up shrinks back to 1..=2.
        app.step_selection_with_mods(-1, true, false);
        assert_eq!(
            app.selected_files_ordered(),
            vec![app.files[1].clone(), app.files[2].clone()]
        );

        // Ctrl+Down moves focus to 3 without clearing multi_selected.
        app.step_selection_with_mods(1, false, true);
        assert_eq!(app.selected_index, Some(3));
        assert_eq!(
            app.selected_files_ordered(),
            vec![app.files[1].clone(), app.files[2].clone()]
        );

        // Plain Down clears multi_selected and focuses 4.
        app.step_selection_with_mods(1, false, false);
        assert_eq!(app.selected_index, Some(4));
        assert!(app.multi_selected.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_batch_labeling_completes_partial_then_removes_all() {
        let (dir, mut app) = test_app("label", 4);
        let ctx = egui::Context::default();
        let f0 = app.files[0].clone();
        let f1 = app.files[1].clone();
        let f2 = app.files[2].clone();

        // Pre-tag f0 in group 2.
        app.toggle_tag_many(&ctx, 2, &[f0.clone()]);
        assert_eq!(group_membership(&app.tags[2], &[f0.clone(), f1.clone(), f2.clone()]), GroupMembership::Some);

        // Batch toggle [f0, f1, f2] into group 2: adds missing f1, f2 without duplicating f0.
        app.toggle_tag_many(&ctx, 2, &[f0.clone(), f1.clone(), f2.clone()]);
        assert_eq!(app.tags[2], vec![f0.clone(), f1.clone(), f2.clone()]);
        assert_eq!(group_membership(&app.tags[2], &[f0.clone(), f1.clone(), f2.clone()]), GroupMembership::All);
        assert_eq!(app.tag_lists.get(&f1), Some(&vec![2]));
        assert_eq!(app.tag_marks.get(&f1).map(String::as_str), Some("[2]"));

        // Second batch toggle removes all three cleanly.
        app.toggle_tag_many(&ctx, 2, &[f0.clone(), f1.clone(), f2.clone()]);
        assert!(app.tags[2].is_empty());
        assert_eq!(group_membership(&app.tags[2], &[f0, f1, f2]), GroupMembership::None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn radial_targets_and_grid_delete_guard() {
        let (dir, mut app) = test_app("radial", 4);
        let ctx = egui::Context::default();
        app.select_range_to(2, false); // selects 0, 1, 2

        // Right-clicking a selected file targets all 3 selected files.
        app.open_file_radial(&ctx, egui::pos2(300.0, 300.0), app.files[1].clone(), true);
        assert!(app.radial_allow_delete);
        assert_eq!(app.radial_targets(), vec![app.files[0].clone(), app.files[1].clone(), app.files[2].clone()]);

        // Right-clicking an unselected file targets ONLY that file.
        app.open_file_radial(&ctx, egui::pos2(300.0, 300.0), app.files[3].clone(), false);
        assert!(!app.radial_allow_delete);
        assert_eq!(app.radial_targets(), vec![app.files[3].clone()]);

        // Select group in folder selects only files in current folder.
        let external = PathBuf::from("/nonexistent/other.jpg");
        app.toggle_tag_many(&ctx, 1, &[app.files[1].clone(), external, app.files[3].clone()]);
        app.select_group_in_folder(1);
        assert_eq!(app.selected_files_ordered(), vec![app.files[1].clone(), app.files[3].clone()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_move_skips_clashes_updates_tags_and_undoes_whole_batch() {
        let (dir, mut app) = test_app("move", 4);
        let dest = dir.join("sub");
        fs::create_dir_all(&dest).unwrap();
        // Create a name clash for img_01.jpg in dest.
        fs::write(dest.join("img_01.jpg"), b"existing").unwrap();

        let ctx = egui::Context::default();
        let f0 = app.files[0].clone();
        let f1 = app.files[1].clone();
        let f2 = app.files[2].clone();
        app.toggle_tag_many(&ctx, 3, &[f0.clone(), f2.clone()]);
        app.select_range_to(2, false); // 0, 1, 2

        app.move_files_to_dir(&ctx, app.selected_files_ordered(), dest.clone());
        // f0 and f2 moved; f1 clashed and stayed untouched; existing file untouched.
        assert!(!f0.exists() && dest.join("img_00.jpg").exists());
        assert!(f1.exists() && fs::read(dest.join("img_01.jpg")).unwrap() == b"existing");
        assert!(!f2.exists() && dest.join("img_02.jpg").exists());
        assert_eq!(app.tags[3], vec![dest.join("img_00.jpg"), dest.join("img_02.jpg")]);
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("Moved 2 files") && n.contains("1 skipped")));

        // Single Ctrl+Z undo restores both moved files and updates group 3 back.
        app.undo_last(&ctx);
        assert!(f0.exists() && !dest.join("img_00.jpg").exists());
        assert!(f2.exists() && !dest.join("img_02.jpg").exists());
        assert_eq!(app.tags[3], vec![f0.clone(), f2.clone()]);
        assert_eq!(app.selected_files_ordered(), vec![f0, f2]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_folders_toggle_is_independent_of_hidden_files() {
        let dir = std::env::temp_dir().join(format!("geeq-hid-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".secret_dir")).unwrap();
        fs::create_dir_all(dir.join("visible_dir")).unwrap();
        fs::write(dir.join(".hidden.jpg"), b"h").unwrap();
        fs::write(dir.join("visible.jpg"), b"v").unwrap();

        let mut app = GeeqApp::new(Some(dir.clone()), false, "geeq");
        app.show_images = true;
        app.show_hidden_folders = false;
        app.show_hidden = false;
        app.rescan_dir();
        assert_eq!(app.subdirs, vec![dir.join("visible_dir")]);
        assert_eq!(app.files, vec![dir.join("visible.jpg")]);

        // Turning on hidden folders shows .secret_dir without exposing .hidden.jpg.
        app.show_hidden_folders = true;
        app.rescan_dir();
        assert_eq!(app.subdirs, vec![dir.join(".secret_dir"), dir.join("visible_dir")]);
        assert_eq!(app.files, vec![dir.join("visible.jpg")]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_by_cycles_and_builds_contiguous_ranges() {
        assert_eq!(GroupBy::None.next(), GroupBy::Year);
        assert_eq!(GroupBy::Year.next(), GroupBy::Month);
        assert_eq!(GroupBy::Month.next(), GroupBy::None);

        let labels = vec![
            "2026".to_string(),
            "2026".to_string(),
            "2025".to_string(),
            "2024".to_string(),
            "2024".to_string(),
        ];
        assert_eq!(
            group_ranges(&labels),
            vec![
                ("2026".to_string(), 0, 2),
                ("2025".to_string(), 2, 3),
                ("2024".to_string(), 3, 5),
            ]
        );

        let (dir, mut app) = test_app("grp", 3);
        app.group_by = GroupBy::Year;
        app.rescan_dir();
        assert_eq!(app.file_groups.len(), 3);
        assert_eq!(app.file_groups[0].len(), 4);

        app.group_by = GroupBy::Month;
        app.rescan_dir();
        assert_eq!(app.file_groups.len(), 3);
        assert!(app.file_groups[0].contains('-'));

        app.group_by = GroupBy::None;
        app.rescan_dir();
        assert!(app.file_groups.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
