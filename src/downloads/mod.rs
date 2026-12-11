//! The Downloads tab: a link is pasted, looked at first (name, kind, size,
//! whether the server sends parts), then fetched into the Downloads folder
//! over several connections at once. Large, unknown and runnable files wait
//! for a click first. This file holds the decisions, without Windows;
//! `engine.rs` talks to the server and the disk, `panel.rs` draws.

pub mod engine;
pub mod panel;

use std::path::{Path, PathBuf};

/// Files this large are asked about before they are fetched.
pub const LARGE: u64 = 512 * 1024 * 1024;
/// Smaller files come in one piece: more requests would cost more than they save.
const MIN_SPLIT: u64 = 2 * 1024 * 1024;
/// How many files are fetched at the same time; the others wait.
pub const MAX_RUNNING: usize = 2;
/// How long a typed or pasted link may be.
pub const MAX_LINK: usize = 2048;

/// What looking at a link found, before any of the file was saved.
#[derive(Clone, Debug, PartialEq)]
pub struct Preflight {
    pub url: String,
    /// A name that is safe for a file.
    pub name: String,
    /// The server's content type, without parameters.
    pub mime: Option<String>,
    /// 0: the server didn't say.
    pub size: u64,
    /// The server sends parts of the file (`Range`), so it can be split.
    pub ranges: bool,
}

const RUNNABLE: [&str; 18] = ["exe", "msi", "msix", "appx", "bat", "cmd", "com", "scr", "ps1", "vbs", "js", "jar", "reg", "lnk", "hta", "cpl", "dmg", "pkg"];

impl Preflight {
    pub fn ext(&self) -> String {
        ext_of(&self.name)
    }

    /// A program or installer: worth a word before it is saved.
    pub fn runnable(&self) -> bool {
        RUNNABLE.contains(&self.ext().as_str())
            || matches!(self.mime.as_deref(), Some("application/x-msdownload" | "application/x-msdos-program" | "application/vnd.microsoft.portable-executable" | "application/x-msi"))
    }

    /// Large, of unknown size or runnable: asked about first.
    pub fn needs_asking(&self) -> bool {
        self.size == 0 || self.size >= LARGE || self.runnable()
    }

    /// A plain word for what it is, never a MIME type. English: translate with `tr`.
    pub fn kind(&self) -> &'static str {
        let ext = self.ext();
        let by_ext = match ext.as_str() {
            "zip" | "rar" | "7z" | "gz" | "tar" | "xz" | "bz2" => Some(k!("Archive")),
            "iso" | "img" | "vhd" | "vhdx" | "dmg" => Some(k!("Disk image")),
            "exe" | "com" | "scr" => Some(k!("Program")),
            "msi" | "msix" | "appx" | "pkg" => Some(k!("Installer")),
            "pdf" => Some(k!("PDF document")),
            "doc" | "docx" | "odt" | "rtf" => Some(k!("Document")),
            "xls" | "xlsx" | "ods" | "csv" => Some(k!("Spreadsheet")),
            "ppt" | "pptx" | "odp" => Some(k!("Presentation")),
            "mp4" | "mkv" | "mov" | "avi" | "webm" | "wmv" | "m4v" => Some(k!("Video")),
            "mp3" | "m4a" | "flac" | "wav" | "aac" | "ogg" | "opus" => Some(k!("Audio")),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "heic" | "bmp" | "svg" | "avif" => Some(k!("Picture")),
            "txt" | "md" | "log" => Some(k!("Text")),
            "ttf" | "otf" | "woff" | "woff2" => Some(k!("Font")),
            "apk" => Some(k!("Android app")),
            "torrent" => Some(k!("Torrent")),
            _ => None,
        };
        if let Some(k) = by_ext {
            return k;
        }
        match self.mime.as_deref() {
            Some(m) if m.starts_with("video/") => k!("Video"),
            Some(m) if m.starts_with("audio/") => k!("Audio"),
            Some(m) if m.starts_with("image/") => k!("Picture"),
            Some(m) if m.starts_with("text/") => k!("Text"),
            Some("application/pdf") => k!("PDF document"),
            Some("application/zip") => k!("Archive"),
            _ => k!("File"),
        }
    }
}

/// Why a download didn't work. English: translate with `tr`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    BadLink,
    /// No answer, or the connection broke.
    Unreachable,
    NotFound,
    /// The server said no (401, 403 and the like).
    Refused,
    ServerFailed,
    /// Writing the file failed (disk full, no access).
    Disk,
    /// The server stopped sending parts after it had said it would.
    Changed,
}

impl Trouble {
    pub fn words(self) -> &'static str {
        match self {
            Trouble::BadLink => k!("That is not a web link"),
            Trouble::Unreachable => k!("The server can't be reached"),
            Trouble::NotFound => k!("The file isn't there"),
            Trouble::Refused => k!("The server doesn't allow it"),
            Trouble::ServerFailed => k!("The server had a problem"),
            Trouble::Disk => k!("The file couldn't be saved"),
            Trouble::Changed => k!("The file changed on the server"),
        }
    }

    pub fn of_status(code: i32) -> Trouble {
        match code {
            404 | 410 => Trouble::NotFound,
            400..=499 => Trouble::Refused,
            _ => Trouble::ServerFailed,
        }
    }
}

/// One connection's part of the file, for the bar: where it starts, how long
/// it is (0: unknown) and how much has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    pub start: u64,
    pub len: u64,
    pub done: u64,
}

/// News from the threads that fetch.
#[derive(Debug)]
pub enum News {
    Looked { id: u64, answer: Result<Preflight, Trouble> },
    Progress { id: u64, got: u64, total: u64, parts: Vec<Part> },
    Done { id: u64, answer: Result<PathBuf, Trouble> },
}

/// The link as a full http(s) address, or `None`. A bare `example.com/x`
/// gets `https://`.
pub fn link(typed: &str) -> Option<String> {
    let s = typed.trim();
    if s.is_empty() || s.len() > MAX_LINK || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let full = if lower.starts_with("http://") || lower.starts_with("https://") {
        s.to_string()
    } else if lower.contains("://") {
        return None;
    } else {
        format!("https://{s}")
    };
    let rest = &full[full.find("://")? + 3..];
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or("");
    let name = host.split(':').next().unwrap_or("");
    // A host has a dot (or is localhost, or an IPv6 address in brackets).
    (!name.is_empty() && (name.contains('.') || name == "localhost" || host.starts_with('['))).then_some(full)
}

fn ext_of(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 8 => ext.to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// `%41` and the like decoded; what isn't valid UTF-8 afterwards stays as it was.
pub fn percent_decoded(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// The file name a `Content-Disposition` header gives, `filename*=` first.
pub fn name_from_disposition(value: &str) -> Option<String> {
    let parts: Vec<&str> = value.split(';').map(str::trim).collect();
    for p in &parts {
        if let Some((key, v)) = p.split_once('=')
            && key.trim().eq_ignore_ascii_case("filename*")
        {
            // UTF-8''name%20here
            let v = v.trim().trim_matches('"');
            let coded = v.rsplit_once("''").map_or(v, |(_, n)| n);
            let name = percent_decoded(coded);
            if !name.trim().is_empty() {
                return Some(name);
            }
        }
    }
    for p in &parts {
        if let Some((key, v)) = p.split_once('=')
            && key.trim().eq_ignore_ascii_case("filename")
        {
            let name = v.trim().trim_matches('"').to_string();
            if !name.trim().is_empty() {
                return Some(name);
            }
        }
    }
    None
}

/// The last part of the address's path, decoded; else its host.
pub fn name_from_url(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let last = path.rsplit('/').find(|s| !s.is_empty()).map(percent_decoded);
    last.unwrap_or_else(|| host.rsplit('@').next().unwrap_or("").split(':').next().unwrap_or("").to_string())
}

/// `name` made fit for a file in Windows: no folders, no forbidden
/// characters, not a reserved device name, not too long.
pub fn safe_name(name: &str) -> String {
    // Only the name itself, never a folder from the server.
    let name = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = name.chars().map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c }).collect();
    s = s.trim().trim_end_matches(['.', ' ']).trim_start_matches('.').to_string();
    if s.is_empty() {
        return "download".into();
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    const RESERVED: [&str; 22] = ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9"];
    if RESERVED.contains(&stem.as_str()) {
        s = format!("_{s}");
    }
    if s.chars().count() > 150 {
        let ext = ext_of(&s);
        let keep = 150 - ext.len().min(20) - 1;
        let stem: String = s.chars().take(keep).collect();
        s = if ext.is_empty() { stem } else { format!("{}.{ext}", stem.trim_end()) };
    }
    s
}

/// The total of a `Content-Range: bytes 0-0/12345` header.
pub fn total_from_range(value: &str) -> Option<u64> {
    value.rsplit_once('/')?.1.trim().parse().ok()
}

/// How many connections a file of `size` gets: more for larger files.
pub fn connections(size: u64) -> usize {
    match size {
        s if s < MIN_SPLIT => 1,
        s if s < 50 * 1024 * 1024 => 2,
        s if s < 500 * 1024 * 1024 => 4,
        _ => 6,
    }
}

/// The parts (first and last byte) a file is fetched in. Of unknown size, or
/// from a server that sends no parts: one, open-ended (`u64::MAX`).
pub fn split(size: u64, ranges: bool) -> Vec<(u64, u64)> {
    let n = connections(size) as u64;
    if size == 0 {
        return vec![(0, u64::MAX)];
    }
    if !ranges || n == 1 {
        return vec![(0, size - 1)];
    }
    let chunk = size / n;
    (0..n).map(|i| (i * chunk, if i == n - 1 { size - 1 } else { (i + 1) * chunk - 1 })).collect()
}

/// A place in `dir` for `name` that `taken` doesn't know: `name`,
/// `name (1)`, `name (2)`… as Windows itself numbers copies.
pub fn free_place(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let ext = ext_of(name);
    let stem = if ext.is_empty() { name } else { &name[..name.len() - ext.len() - 1] };
    (0..)
        .map(|i| {
            let s = if i == 0 { stem.to_string() } else { format!("{stem} ({i})") };
            dir.join(if ext.is_empty() { s } else { format!("{s}.{}", &name[name.len() - ext.len()..]) })
        })
        .find(|p| !taken(p))
        .expect("a free name")
}

/// Where a file is written until it is complete.
pub fn partial_of(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".pixelperch-part");
    PathBuf::from(s)
}

/// A size as people read it: `950 KB`, `12.4 MB`, `1.25 GB`.
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    match u {
        0 => format!("{bytes} B"),
        _ if v >= 100.0 => format!("{v:.0} {}", UNITS[u]),
        _ if v >= 10.0 => format!("{v:.1} {}", UNITS[u]),
        _ => format!("{v:.2} {}", UNITS[u]),
    }
}

/// Time left, short: `45 s`, `3 min`, `1 h 20 min`.
pub fn left_text(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

/// Where each download is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The link is being looked at.
    Looking,
    /// Waiting for a click: large, unknown or runnable.
    Asking,
    /// Waiting for a free place.
    Queued,
    Running,
    Paused,
    Done,
    Failed(Trouble),
}

impl Stage {
    pub fn finished(self) -> bool {
        matches!(self, Stage::Done | Stage::Failed(_))
    }

    /// On its way without the user.
    pub fn moving(self) -> bool {
        matches!(self, Stage::Looking | Stage::Queued | Stage::Running)
    }
}

/// Which waiting downloads to start now (indexes), so that at most
/// `MAX_RUNNING` run; those added first go first. The list has the newest on top.
pub fn to_start(stages: &[Stage]) -> Vec<usize> {
    let running = stages.iter().filter(|s| **s == Stage::Running).count();
    let free = MAX_RUNNING.saturating_sub(running);
    stages.iter().enumerate().rev().filter(|(_, s)| **s == Stage::Queued).map(|(i, _)| i).take(free).collect()
}

/// How far the list is, from 0 to 1: the mean of each download's own part,
/// finished ones as whole. Those still asked about don't count.
pub fn list_progress(items: &[(Stage, u64, u64)]) -> Option<f32> {
    let counted: Vec<f32> = items
        .iter()
        .filter(|(s, ..)| !matches!(s, Stage::Asking | Stage::Failed(_)))
        .map(|(s, got, total)| match s {
            Stage::Done => 1.0,
            _ if *total > 0 => (*got as f32 / *total as f32).min(1.0),
            _ => 0.0,
        })
        .collect();
    (!counted.is_empty()).then(|| counted.iter().sum::<f32>() / counted.len() as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pre(name: &str, size: u64) -> Preflight {
        Preflight { url: "https://example.com/x".into(), name: name.into(), mime: None, size, ranges: true }
    }

    #[test]
    fn links_need_a_web_address_and_a_bare_host_gets_https() {
        assert_eq!(link(" https://example.com/a.zip "), Some("https://example.com/a.zip".into()));
        assert_eq!(link("example.com/a.zip"), Some("https://example.com/a.zip".into()));
        assert_eq!(link("HTTP://localhost:8080/f"), Some("HTTP://localhost:8080/f".into()));
        assert_eq!(link("ftp://example.com/a"), None);
        assert_eq!(link("hello there"), None);
        assert_eq!(link("notalink"), None);
        assert_eq!(link(""), None);
    }

    #[test]
    fn large_unknown_and_runnable_files_are_asked_about_first() {
        assert!(!pre("photo.jpg", 3_000_000).needs_asking());
        assert!(pre("photo.jpg", 0).needs_asking(), "unknown size");
        assert!(pre("film.mkv", LARGE).needs_asking());
        assert!(pre("setup.EXE", 1000).needs_asking());
        let mut p = pre("download", 1000);
        p.mime = Some("application/x-msdownload".into());
        assert!(p.runnable());
    }

    #[test]
    fn kinds_are_words_not_mime_types() {
        assert_eq!(pre("a.ZIP", 1).kind(), "Archive");
        let mut p = pre("stream", 1);
        p.mime = Some("video/mp4".into());
        assert_eq!(p.kind(), "Video");
        p.mime = Some("application/octet-stream".into());
        assert_eq!(p.kind(), "File");
    }

    #[test]
    fn names_come_from_the_header_then_the_address() {
        assert_eq!(name_from_disposition("attachment; filename=\"report.pdf\""), Some("report.pdf".into()));
        assert_eq!(name_from_disposition("attachment; filename=\"a.pdf\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"), Some("résumé.pdf".into()));
        assert_eq!(name_from_disposition("inline"), None);
        assert_eq!(name_from_url("https://example.com/files/My%20Song.mp3?sig=1#x"), "My Song.mp3");
        assert_eq!(name_from_url("https://example.com/dir/"), "dir");
        assert_eq!(name_from_url("https://user@example.com:8443"), "example.com");
    }

    #[test]
    fn names_are_made_safe_for_windows() {
        assert_eq!(safe_name("..\\..\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(safe_name("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(safe_name("con.txt"), "_con.txt");
        assert_eq!(safe_name(" . "), "download");
        assert_eq!(safe_name("name. "), "name");
        let long = format!("{}.zip", "x".repeat(400));
        let s = safe_name(&long);
        assert!(s.chars().count() <= 150 && s.ends_with(".zip"), "{s}");
    }

    #[test]
    fn the_total_is_read_from_content_range() {
        assert_eq!(total_from_range("bytes 0-0/12345"), Some(12345));
        assert_eq!(total_from_range("bytes 0-0/*"), None);
    }

    #[test]
    fn larger_files_get_more_connections_and_parts_cover_every_byte() {
        assert_eq!(split(1000, true), vec![(0, 999)]);
        assert_eq!(split(0, true), vec![(0, u64::MAX)]);
        assert_eq!(split(100 * 1024 * 1024, false).len(), 1);
        for size in [MIN_SPLIT, 10 * 1024 * 1024 + 3, 600 * 1024 * 1024 + 7] {
            let parts = split(size, true);
            assert_eq!(parts.len(), connections(size));
            assert_eq!(parts[0].0, 0);
            assert_eq!(parts.last().unwrap().1, size - 1);
            for w in parts.windows(2) {
                assert_eq!(w[0].1 + 1, w[1].0, "no gap, no overlap");
            }
        }
        assert!(connections(1024 * 1024 * 1024) <= 6);
    }

    #[test]
    fn a_taken_name_is_numbered_as_windows_does() {
        let dir = Path::new("D:/Downloads");
        let taken = [dir.join("a.zip"), dir.join("a (1).zip"), dir.join("README")];
        assert_eq!(free_place(dir, "a.zip", |p| taken.iter().any(|t| t == p)), dir.join("a (2).zip"));
        assert_eq!(free_place(dir, "README", |p| taken.iter().any(|t| t == p)), dir.join("README (1)"));
        assert_eq!(free_place(dir, "b.tar.gz", |_| false), dir.join("b.tar.gz"));
    }

    #[test]
    fn sizes_and_times_read_short() {
        assert_eq!(size_text(512), "512 B");
        assert_eq!(size_text(950 * 1024), "950 KB");
        assert_eq!(size_text(12_400_000), "11.8 MB");
        assert_eq!(size_text(1_342_177_280), "1.25 GB");
        assert_eq!(left_text(44.6), "45 s");
        assert_eq!(left_text(150.0), "3 min");
        assert_eq!(left_text(4800.0), "1 h 20 min");
    }

    #[test]
    fn at_most_two_run_and_the_oldest_waiting_goes_first() {
        use Stage::*;
        // Newest on top.
        assert_eq!(to_start(&[Queued, Queued, Queued]), vec![2, 1]);
        assert_eq!(to_start(&[Queued, Running, Queued]), vec![2]);
        assert_eq!(to_start(&[Queued, Running, Running]), Vec::<usize>::new());
        assert_eq!(to_start(&[Queued, Paused, Done, Asking]), vec![0], "paused ones don't hold a place");
    }

    #[test]
    fn the_list_progress_counts_finished_files_as_whole() {
        use Stage::*;
        assert_eq!(list_progress(&[]), None);
        assert_eq!(list_progress(&[(Asking, 0, 0)]), None);
        assert_eq!(list_progress(&[(Done, 0, 0), (Running, 50, 100)]), Some(0.75));
        assert_eq!(list_progress(&[(Running, 10, 0)]), Some(0.0), "unknown size");
    }
}
