//! The Downloads tab: a link is pasted, looked at (name, kind, size, whether
//! the server sends parts), and fetched into the Downloads folder at once.
//! A file is cut into pieces of 16 MB that several connections work through;
//! the pieces on disk are noted next to it (`.part.json`), so pausing, a
//! failure or trying again goes on from there. An HLS playlist (`.m3u8`) is
//! fetched segment by segment and joined into one MP4 by ffmpeg.
//! This file holds the decisions, without Windows; `engine.rs` and `hls.rs`
//! talk to servers and the disk, `panel.rs` draws.

pub mod engine;
pub mod hls;
pub mod panel;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Files at least this large get a word on their row.
pub const LARGE: u64 = 512 * 1024 * 1024;
/// The pieces a file is fetched in, by as many connections as there are.
pub const CHUNK: u64 = 16 * 1024 * 1024;
/// How long a typed or pasted link may be.
pub const MAX_LINK: usize = 2048;
/// How long a copied link is offered on the island.
pub const OFFER_MS: u64 = 8000;
/// A failing download is tried this many times more before it says so.
pub const RETRIES: u32 = 7;
/// The pause before each of them, in tenths of a second.
const RETRY_TENTHS: u32 = 10;

/// Waits for the next try; false when `stopped` meanwhile (paused, removed).
pub fn wait_to_retry(stopped: impl Fn() -> bool) -> bool {
    for _ in 0..RETRY_TENTHS {
        if stopped() {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    !stopped()
}
/// Some servers turn away a client that doesn't look like a browser.
pub const BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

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
    /// An HLS playlist: its segments are fetched and joined into an MP4.
    pub hls: bool,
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

    /// A plain word for what it is, never a MIME type. English: translate with `tr`.
    pub fn kind(&self) -> &'static str {
        if self.hls {
            return k!("HLS video");
        }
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
    /// Not an HLS playlist after all, or one without segments.
    BadPlaylist,
    /// Joining a playlist needs ffmpeg, which isn't on this PC.
    NoFfmpeg,
    /// ffmpeg couldn't join the segments.
    JoinFailed,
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
            Trouble::BadPlaylist => k!("The playlist can't be read"),
            Trouble::NoFfmpeg => k!("Videos from playlists need ffmpeg, e.g. winget install ffmpeg"),
            Trouble::JoinFailed => k!("The video couldn't be joined"),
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

/// A run of bytes already on disk, for the bar: where it starts and how long it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub start: u64,
    pub len: u64,
}

/// News from the threads that fetch, and for the tab.
#[derive(Debug)]
pub enum News {
    Looked { id: u64, answer: Result<Preflight, Trouble> },
    Progress { id: u64, got: u64, total: u64, runs: Vec<Run> },
    Done { id: u64, answer: Result<PathBuf, Trouble> },
    /// A copied link's offer was clicked: fetch it.
    Take(String),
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

/// How many pieces of `CHUNK` a file of `length` has.
pub fn piece_count(length: u64) -> usize {
    length.div_ceil(CHUNK) as usize
}

/// The first and last byte of piece `i`.
pub fn piece_bytes(i: usize, length: u64) -> (u64, u64) {
    let start = i as u64 * CHUNK;
    (start, (start + CHUNK).min(length) - 1)
}

/// What is on disk of a download in pieces, kept next to it as JSON so a
/// pause, a failure, trying again or even a new start of the app goes on
/// from there. Only for the same link and the same length.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    pub url: String,
    pub length: u64,
    pub chunk: u64,
    /// Pieces that are complete.
    pub done: BTreeSet<usize>,
    /// Bytes written at the start of pieces still on their way: at a slow
    /// speed a piece is minutes of work.
    pub partial: BTreeMap<usize, u64>,
}

impl Ledger {
    pub fn new(url: &str, length: u64) -> Ledger {
        Ledger { url: url.into(), length, chunk: CHUNK, ..Ledger::default() }
    }

    /// Whether a ledger read from disk belongs to this download.
    pub fn fits(&self, url: &str, length: u64) -> bool {
        self.url == url && self.length == length && self.chunk == CHUNK && self.done.iter().chain(self.partial.keys()).all(|i| *i < piece_count(length))
    }

    pub fn on_disk(&self) -> u64 {
        let whole: u64 = self.done.iter().map(|i| piece_bytes(*i, self.length)).map(|(a, b)| b - a + 1).sum();
        whole + self.partial.iter().filter(|(i, _)| !self.done.contains(i)).map(|(_, b)| *b).sum::<u64>()
    }

    /// Pieces still to fetch, first ones first.
    pub fn pending(&self) -> Vec<usize> {
        (0..piece_count(self.length)).filter(|i| !self.done.contains(i)).collect()
    }

    pub fn complete(&self) -> bool {
        self.done.len() == piece_count(self.length)
    }

    /// The bytes on disk as runs, joined where they touch.
    pub fn runs(&self) -> Vec<Run> {
        let mut out: Vec<Run> = Vec::new();
        for i in 0..piece_count(self.length) {
            let (start, end) = piece_bytes(i, self.length);
            let len = if self.done.contains(&i) { end - start + 1 } else { self.partial.get(&i).copied().unwrap_or(0) };
            if len == 0 {
                continue;
            }
            match out.last_mut() {
                Some(r) if r.start + r.len == start => r.len += len,
                _ => out.push(Run { start, len }),
            }
        }
        out
    }
}

/// Whether a link is an HLS playlist, by its address or its type.
pub fn is_playlist(url: &str, mime: Option<&str>) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("");
    path.to_ascii_lowercase().ends_with(".m3u8")
        || matches!(mime.map(str::to_ascii_lowercase).as_deref(), Some("application/vnd.apple.mpegurl" | "application/x-mpegurl" | "audio/mpegurl" | "audio/x-mpegurl"))
}

/// `<name>.mp4` for a playlist. Players call theirs `index.m3u8`,
/// `master.m3u8` and the like, so those take their folder's name.
pub fn hls_name(url: &str) -> String {
    const PLAIN: [&str; 8] = ["index", "master", "playlist", "prog_index", "chunklist", "video", "main", "mono"];
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let parts: Vec<String> = path.split('/').filter(|s| !s.is_empty()).map(percent_decoded).collect();
    let stem = |s: &str| s.rsplit_once('.').map_or(s.to_string(), |(a, _)| a.to_string());
    let mut base = parts.last().map(|s| stem(s)).unwrap_or_default();
    if (base.is_empty() || PLAIN.contains(&base.to_ascii_lowercase().as_str())) && parts.len() >= 2 {
        base = parts[parts.len() - 2].clone();
    }
    if base.is_empty() {
        base = host.split(':').next().unwrap_or("video").to_string();
    }
    safe_name(&format!("{base}.mp4"))
}

/// The name a download is given when it is renamed to `typed`: made safe,
/// with the old extension when none was typed. `None`: nothing to do.
pub fn renamed(typed: &str, current: &str) -> Option<String> {
    let t = typed.trim();
    if t.is_empty() || t.starts_with('.') {
        return None;
    }
    let mut name = safe_name(&t.replace(['/', '\\'], "-"));
    let ext = ext_of(current);
    if ext_of(&name).is_empty() && !ext.is_empty() {
        name = format!("{name}.{}", &current[current.len() - ext.len()..]);
    }
    (name != current).then_some(name)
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

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Where a file is written until it is complete.
pub fn partial_of(dest: &Path) -> PathBuf {
    with_suffix(dest, ".part")
}

/// Where the pieces on disk are noted.
pub fn ledger_of(dest: &Path) -> PathBuf {
    with_suffix(dest, ".part.json")
}

/// Where a playlist's segments wait until they are joined.
pub fn workspace_of(dest: &Path) -> PathBuf {
    with_suffix(dest, ".hls")
}

/// Whether anything of ours already uses `dest`'s place.
pub fn place_taken(dest: &Path) -> bool {
    dest.exists() || partial_of(dest).exists() || ledger_of(dest).exists() || workspace_of(dest).exists()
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

/// Which waiting downloads to start now (indexes), so that at most `most`
/// run; those added first go first. The list has the newest on top. A lower
/// limit lets running ones finish.
pub fn to_start(stages: &[Stage], most: usize) -> Vec<usize> {
    let running = stages.iter().filter(|s| **s == Stage::Running).count();
    let free = most.saturating_sub(running);
    stages.iter().enumerate().rev().filter(|(_, s)| **s == Stage::Queued).map(|(i, _)| i).take(free).collect()
}

/// How far the list is, from 0 to 1: the mean of each download's own part,
/// finished ones as whole. Failed ones don't count.
pub fn list_progress(items: &[(Stage, u64, u64)]) -> Option<f32> {
    let counted: Vec<f32> = items
        .iter()
        .filter(|(s, ..)| !matches!(s, Stage::Failed(_)))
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
        Preflight { url: "https://example.com/x".into(), name: name.into(), mime: None, size, ranges: true, hls: false }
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
    fn apps_and_installers_are_pointed_out() {
        assert!(!pre("photo.jpg", 3_000_000).runnable());
        assert!(pre("setup.EXE", 1000).runnable());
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
    fn pieces_cover_every_byte_once() {
        assert_eq!(piece_count(1), 1);
        assert_eq!(piece_count(CHUNK), 1);
        assert_eq!(piece_count(CHUNK + 1), 2);
        let len = 3 * CHUNK + 5;
        assert_eq!(piece_bytes(0, len), (0, CHUNK - 1));
        assert_eq!(piece_bytes(3, len), (3 * CHUNK, len - 1));
    }

    #[test]
    fn the_ledger_counts_what_is_on_disk_and_what_is_left() {
        let len = 3 * CHUNK + 5;
        let mut l = Ledger::new("https://a/b", len);
        assert!(l.fits("https://a/b", len) && !l.fits("https://a/c", len) && !l.fits("https://a/b", len + 1));
        l.done.insert(0);
        l.done.insert(3);
        l.partial.insert(1, 100);
        assert_eq!(l.on_disk(), CHUNK + 5 + 100);
        assert_eq!(l.pending(), vec![1, 2]);
        assert!(!l.complete());
        assert_eq!(l.runs(), vec![Run { start: 0, len: CHUNK + 100 }, Run { start: 3 * CHUNK, len: 5 }]);
        let back: Ledger = serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
        assert_eq!(back, l, "kept as JSON");
        l.done.insert(9);
        assert!(!l.fits("https://a/b", len), "a piece that can't be there");
    }

    #[test]
    fn playlists_are_known_by_address_or_type_and_named_after_their_folder() {
        assert!(is_playlist("https://cdn.example.com/v/abc/index.M3U8?token=1", None));
        assert!(is_playlist("https://cdn.example.com/stream", Some("application/vnd.apple.mpegurl")));
        assert!(!is_playlist("https://example.com/a.mp4", Some("video/mp4")));
        assert_eq!(hls_name("https://cdn.example.com/films/My%20Film/master.m3u8"), "My Film.mp4");
        assert_eq!(hls_name("https://cdn.example.com/episode-3.m3u8"), "episode-3.mp4");
        assert_eq!(hls_name("https://cdn.example.com/index.m3u8"), "index.mp4");
    }

    #[test]
    fn a_rename_keeps_the_extension_when_none_is_typed() {
        assert_eq!(renamed("Holiday", "IMG_1234.mp4"), Some("Holiday.mp4".into()));
        assert_eq!(renamed("notes.txt", "a.pdf"), Some("notes.txt".into()));
        assert_eq!(renamed("a/b", "x.zip"), Some("a-b.zip".into()));
        assert_eq!(renamed("  ", "x.zip"), None);
        assert_eq!(renamed(".hidden", "x.zip"), None);
        assert_eq!(renamed("x", "x.zip"), None, "unchanged");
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
    fn at_most_the_limit_run_and_the_oldest_waiting_goes_first() {
        use Stage::*;
        // Newest on top.
        assert_eq!(to_start(&[Queued, Queued, Queued], 2), vec![2, 1]);
        assert_eq!(to_start(&[Queued, Running, Queued], 2), vec![2]);
        assert_eq!(to_start(&[Queued, Running, Running], 2), Vec::<usize>::new());
        assert_eq!(to_start(&[Queued, Running, Running], 1), Vec::<usize>::new(), "a lower limit lets them finish");
        assert_eq!(to_start(&[Queued, Queued, Running], 5), vec![1, 0]);
        assert_eq!(to_start(&[Queued, Paused, Done], 2), vec![0], "paused ones don't hold a place");
    }

    #[test]
    fn the_list_progress_counts_finished_files_as_whole() {
        use Stage::*;
        assert_eq!(list_progress(&[]), None);
        assert_eq!(list_progress(&[(Failed(Trouble::Disk), 0, 0)]), None);
        assert_eq!(list_progress(&[(Done, 0, 0), (Running, 50, 100)]), Some(0.75));
        assert_eq!(list_progress(&[(Running, 10, 0)]), Some(0.0), "unknown size");
    }
}
