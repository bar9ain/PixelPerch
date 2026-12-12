//! HLS playlists (`.m3u8`) into one MP4. The segments, keys and init
//! sections are fetched over several connections into a folder next to the
//! file (`<name>.hls`), the playlist is rewritten to point at them, and
//! ffmpeg joins them without encoding again (`+faststart`). A master
//! playlist is followed to its best variant. Pausing keeps the folder, so
//! going on fetches only what is missing; cancelling removes it.
//! What the local join can't take apart (audio in its own playlists, byte
//! ranges) ffmpeg reads from the server itself.

use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Foundation::Uri;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::HSTRING;

use super::engine::{free_or_same, send};
use super::{BROWSER, News, RETRIES, Trouble, wait_to_retry, workspace_of};
use crate::events::EventSender;
use crate::log;
use crate::net::{self, Net};

const TELL_EVERY: Duration = Duration::from_millis(150);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Where ffmpeg writes before the file takes its name.
pub fn partial_mp4(work: &Path) -> PathBuf {
    work.with_extension("part.mp4")
}

pub struct HlsJob(Arc<Shared>);

struct Shared {
    id: u64,
    url: String,
    work: PathBuf,
    connections: usize,
    tx: EventSender,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    run: u64,
    over: bool,
    ffmpeg: Option<Child>,
}

impl HlsJob {
    pub fn start(id: u64, url: String, work: PathBuf, connections: usize, tx: EventSender) -> HlsJob {
        let job = HlsJob(Arc::new(Shared { id, url, work, connections: connections.max(1), tx, state: Mutex::default() }));
        job.resume();
        job
    }

    pub fn resume(&self) {
        let mut st = self.0.state.lock().unwrap();
        if st.over {
            return;
        }
        st.run += 1;
        let run = st.run;
        let s = self.0.clone();
        net::spawn("download playlist", move || {
            let answer = fetch(&s, run);
            let mut st = s.state.lock().unwrap();
            if st.run != run || st.over {
                return;
            }
            if answer.is_ok() {
                st.over = true;
            }
            drop(st);
            match answer {
                Ok(path) => {
                    let _ = std::fs::remove_dir_all(workspace_of(&s.work));
                    send(&s.tx, News::Done { id: s.id, answer: Ok(path) });
                }
                Err(Some(t)) => send(&s.tx, News::Done { id: s.id, answer: Err(t) }),
                Err(None) => {}
            }
        });
    }

    pub fn pause(&self) {
        let mut st = self.0.state.lock().unwrap();
        st.run += 1;
        stop_ffmpeg(&mut st);
    }

    pub fn cancel(&self) {
        let mut st = self.0.state.lock().unwrap();
        st.over = true;
        st.run += 1;
        stop_ffmpeg(&mut st);
        drop(st);
        super::engine::discard(&self.0.work);
    }
}

fn stop_ffmpeg(st: &mut State) {
    if let Some(mut c) = st.ffmpeg.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn stale(s: &Shared, run: u64) -> bool {
    let st = s.state.lock().unwrap();
    st.run != run || st.over
}

/// `None` as the trouble: this run was stopped on purpose.
type Answer = Result<PathBuf, Option<Trouble>>;

fn resolve(base: &str, rel: &str) -> Option<String> {
    Uri::CreateWithRelativeUri(&HSTRING::from(base), &HSTRING::from(rel)).and_then(|u| u.AbsoluteUri()).ok().map(|u| u.to_string_lossy())
}

/// The bytes at `url`, asked for `RETRIES` times more when that fails,
/// unless `stopped` meanwhile.
fn get(net: &Net, url: &str, stopped: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    for attempt in 0..=RETRIES {
        if attempt > 0 && !wait_to_retry(stopped) {
            return None;
        }
        match net.bytes(url) {
            Ok(Some(b)) if !b.is_empty() => return Some(b),
            Ok(_) => {}
            Err(e) => log::debug(&format!("a segment failed: {e}")),
        }
    }
    None
}

fn fetch(s: &Shared, run: u64) -> Answer {
    let net = Net::browser().map_err(|_| Some(Trouble::Unreachable))?;
    let (url, text) = match media_playlist(&net, &s.url, 3, &|| stale(s, run))? {
        Playlist::Media(url, text) => (url, text),
        Playlist::Separate => return join_remote(s, run, &s.url),
    };
    if text.contains("BYTERANGE") {
        return join_remote(s, run, &url);
    }
    let (lines, resources) = rewrite(&text, |r| resolve(&url, r)).ok_or(Some(Trouble::BadPlaylist))?;
    let segments = resources.iter().filter(|r| r.segment).count();
    if segments == 0 {
        return Err(Some(Trouble::BadPlaylist));
    }
    let dir = workspace_of(&s.work);
    std::fs::create_dir_all(&dir).map_err(|_| Some(Trouble::Disk))?;
    let local = dir.join("local.m3u8");
    std::fs::write(&local, lines.join("\n")).map_err(|_| Some(Trouble::Disk))?;

    // What is on disk already counts; a file is there only once whole.
    let tally = Tally::new(segments);
    let mut pending = Vec::new();
    for r in resources {
        match std::fs::metadata(dir.join(&r.file)) {
            Ok(m) if r.segment => tally.add(m.len()),
            Ok(_) => {}
            Err(_) => pending.push(r),
        }
    }
    pending.reverse();
    let queue = Mutex::new(pending);
    let trouble: Mutex<Option<Trouble>> = Mutex::new(None);
    let told = Mutex::new(Instant::now() - TELL_EVERY);
    tell(s, &tally);
    std::thread::scope(|scope| {
        for _ in 0..s.connections {
            scope.spawn(|| {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let Ok(net) = Net::browser() else { return };
                let stopped = || stale(s, run) || trouble.lock().unwrap().is_some();
                loop {
                    if stopped() {
                        return;
                    }
                    let Some(r) = queue.lock().unwrap().pop() else { return };
                    let Some(bytes) = get(&net, &r.remote, &stopped) else {
                        trouble.lock().unwrap().get_or_insert(Trouble::Unreachable);
                        return;
                    };
                    let bytes = if r.segment { unwrap_ts(&bytes) } else { &bytes[..] };
                    let tmp = dir.join(format!("{}.tmp", r.file));
                    if std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, dir.join(&r.file))).is_err() {
                        *trouble.lock().unwrap() = Some(Trouble::Disk);
                        return;
                    }
                    if r.segment {
                        tally.add(bytes.len() as u64);
                        let mut t = told.lock().unwrap();
                        if t.elapsed() >= TELL_EVERY {
                            *t = Instant::now();
                            tell(s, &tally);
                        }
                    }
                }
            });
        }
    });
    if stale(s, run) {
        return Err(None);
    }
    if let Some(t) = trouble.into_inner().unwrap() {
        return Err(Some(t));
    }
    tell(s, &tally);
    join(s, run, Source::Local(&local))
}

fn tell(s: &Shared, t: &Tally) {
    let (got, total) = t.now();
    send(&s.tx, News::Progress { id: s.id, got, total, runs: Vec::new() });
}

enum Source<'a> {
    Local(&'a Path),
    Remote(&'a str),
}

/// `join` from the server itself: a failure may be the connection's, so it
/// is tried again as well, from the start.
fn join_remote(s: &Shared, run: u64, url: &str) -> Answer {
    let mut tries = 0;
    loop {
        let answer = join(s, run, Source::Remote(url));
        if !matches!(answer, Err(Some(Trouble::JoinFailed))) || tries == RETRIES {
            return answer;
        }
        tries += 1;
        if !wait_to_retry(|| stale(s, run)) {
            return Err(None);
        }
    }
}

/// ffmpeg joins into one MP4, the index up front, nothing encoded again.
fn join(s: &Shared, run: u64, from: Source) -> Answer {
    let ffmpeg = find_ffmpeg().ok_or(Some(Trouble::NoFfmpeg))?;
    let part = partial_mp4(&s.work);
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-y", "-loglevel", "error"]);
    match from {
        Source::Local(p) => {
            cmd.args(["-allowed_extensions", "ALL", "-protocol_whitelist", "file,crypto,data", "-i"]).arg(p);
        }
        Source::Remote(u) => {
            cmd.args(["-user_agent", BROWSER, "-i", u]);
        }
    }
    cmd.args(["-c", "copy", "-movflags", "+faststart", "-f", "mp4"]).arg(&part);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW);
    {
        let mut st = s.state.lock().unwrap();
        if st.run != run || st.over {
            return Err(None);
        }
        let child = cmd.spawn().map_err(|e| {
            log::debug(&format!("ffmpeg didn't start: {e}"));
            Some(Trouble::NoFfmpeg)
        })?;
        st.ffmpeg = Some(child);
    }
    // Waited for without holding the lock, so a pause can end it.
    let status = loop {
        let mut st = s.state.lock().unwrap();
        let Some(child) = st.ffmpeg.as_mut() else { return Err(None) };
        match child.try_wait() {
            Ok(Some(status)) => {
                st.ffmpeg = None;
                break status;
            }
            Ok(None) => {}
            Err(_) => {
                st.ffmpeg = None;
                return Err(Some(Trouble::JoinFailed));
            }
        }
        drop(st);
        std::thread::sleep(Duration::from_millis(200));
    };
    if stale(s, run) {
        return Err(None);
    }
    if !status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(Some(Trouble::JoinFailed));
    }
    let dest = free_or_same(&s.work);
    std::fs::rename(&part, &dest).map_err(|_| Some(Trouble::Disk))?;
    if let Ok(m) = std::fs::metadata(&dest) {
        send(&s.tx, News::Progress { id: s.id, got: m.len(), total: m.len(), runs: Vec::new() });
    }
    Ok(dest)
}

/// ffmpeg on `PATH`, or where winget, Scoop and Chocolatey put it.
pub fn find_ffmpeg() -> Option<PathBuf> {
    let mut places: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        places.push(PathBuf::from(local).join(r"Microsoft\WinGet\Links"));
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        places.push(PathBuf::from(home).join(r"scoop\shims"));
    }
    places.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin"));
    places.push(PathBuf::from(r"C:\ffmpeg\bin"));
    places.into_iter().map(|d| d.join("ffmpeg.exe")).find(|p| p.is_file())
}

enum Playlist {
    Media(String, String),
    /// A master whose audio is in playlists of its own: one variant alone
    /// would be silent.
    Separate,
}

/// The media playlist behind `url`, following a master to its best variant.
fn media_playlist(net: &Net, url: &str, depth: u32, stopped: &dyn Fn() -> bool) -> Result<Playlist, Option<Trouble>> {
    let bytes = get(net, url, stopped).ok_or(Some(Trouble::Unreachable))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if !text.contains("#EXTM3U") {
        return Err(Some(Trouble::BadPlaylist));
    }
    if !text.contains("#EXT-X-STREAM-INF") {
        return Ok(Playlist::Media(url.to_string(), text));
    }
    if separate_audio(&text) {
        return Ok(Playlist::Separate);
    }
    if depth == 0 {
        return Err(Some(Trouble::BadPlaylist));
    }
    let best = best_variant(&text).and_then(|v| resolve(url, &v)).ok_or(Some(Trouble::BadPlaylist))?;
    media_playlist(net, &best, depth - 1, stopped)
}

fn separate_audio(text: &str) -> bool {
    text.lines().any(|l| l.starts_with("#EXT-X-MEDIA:") && l.contains("TYPE=AUDIO") && l.contains("URI="))
}

/// The variant with the highest `BANDWIDTH`; the last one when none says.
fn best_variant(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let mut best: Option<(u64, String)> = None;
    for (i, line) in lines.iter().enumerate() {
        let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") else { continue };
        let Some(uri) = lines[i + 1..].iter().find(|l| !l.is_empty()).filter(|l| !l.starts_with('#')) else { continue };
        let bandwidth = attribute(attrs, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0);
        if best.as_ref().is_none_or(|(b, _)| bandwidth >= *b) {
            best = Some((bandwidth, uri.to_string()));
        }
    }
    best.map(|(_, u)| u)
}

/// An attribute of a tag's list (`NAME=value`, `NAME="value"`), not one
/// that only ends with the name (`AVERAGE-BANDWIDTH`).
fn attribute(attrs: &str, name: &str) -> Option<String> {
    let mut rest = attrs;
    while !rest.is_empty() {
        let (key, after) = rest.split_once('=')?;
        let (value, next) = if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"')?;
            (&q[..end], q[end + 1..].trim_start_matches(','))
        } else {
            after.split_once(',').unwrap_or((after, ""))
        };
        if key.trim() == name {
            return Some(value.to_string());
        }
        rest = next;
    }
    None
}

/// A file the local playlist points at, and where it comes from.
#[derive(Debug, PartialEq)]
struct Resource {
    remote: String,
    file: String,
    segment: bool,
}

/// The playlist with local names, and what to fetch for them. Keys and
/// init sections (`URI="…"`) are fetched once each; `data:` stays as it is.
fn rewrite(text: &str, resolve: impl Fn(&str) -> Option<String>) -> Option<(Vec<String>, Vec<Resource>)> {
    let mut lines = Vec::new();
    let mut out: Vec<Resource> = Vec::new();
    let mut named: HashMap<String, String> = HashMap::new();
    let mut segments = 0;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("#EXT-X-KEY") || t.starts_with("#EXT-X-MAP") {
            let Some(at) = t.find("URI=\"") else {
                lines.push(t.to_string());
                continue;
            };
            let from = at + 5;
            let end = from + t[from..].find('"')?;
            let raw = &t[from..end];
            if raw.starts_with("data:") {
                lines.push(t.to_string());
                continue;
            }
            let remote = resolve(raw)?;
            let file = match named.get(&remote) {
                Some(f) => f.clone(),
                None => {
                    let f = format!("res_{:03}.bin", named.len());
                    named.insert(remote.clone(), f.clone());
                    out.push(Resource { remote, file: f.clone(), segment: false });
                    f
                }
            };
            lines.push(format!("{}{file}{}", &t[..from], &t[end..]));
        } else if !t.is_empty() && !t.starts_with('#') {
            let file = format!("seg_{segments:06}.ts");
            segments += 1;
            out.push(Resource { remote: resolve(t)?, file: file.clone(), segment: true });
            lines.push(file);
        } else {
            lines.push(line.to_string());
        }
    }
    Some((lines, out))
}

/// Some servers dress segments up as pictures: the stream starts where the
/// 0x47 sync byte comes back every 188 bytes. fMP4 segments stay as they are.
fn unwrap_ts(data: &[u8]) -> &[u8] {
    const PACKET: usize = 188;
    const RUN: usize = 5;
    if data.len() < PACKET * RUN {
        return data;
    }
    let starts = |at: usize| (0..RUN).all(|k| data[at + k * PACKET] == 0x47);
    if starts(0) {
        return data;
    }
    (1..=data.len() - PACKET * RUN).find(|&at| data[at] == 0x47 && starts(at)).map_or(data, |at| &data[at..])
}

/// Segment bytes so far, and the total they suggest.
struct Tally {
    segments: usize,
    done: AtomicUsize,
    bytes: AtomicU64,
}

impl Tally {
    fn new(segments: usize) -> Tally {
        Tally { segments, done: AtomicUsize::new(0), bytes: AtomicU64::new(0) }
    }

    fn add(&self, n: u64) {
        self.done.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(n, Ordering::Relaxed);
    }

    fn now(&self) -> (u64, u64) {
        estimate(self.done.load(Ordering::Relaxed), self.segments, self.bytes.load(Ordering::Relaxed))
    }
}

/// (bytes, total) after `done` of `segments`: the mean so far for the rest.
/// Just under 100% until the join is done.
fn estimate(done: usize, segments: usize, bytes: u64) -> (u64, u64) {
    match done {
        0 => (0, 0),
        d if d >= segments => (bytes, bytes + 1),
        d => (bytes, bytes * segments as u64 / d as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_variant_is_the_highest_bandwidth() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=9000000,BANDWIDTH=800000,RESOLUTION=640x360\nlow/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,CODECS=\"avc1.640028,mp4a.40.2\"\n\nhigh/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\nmid/index.m3u8\n";
        assert_eq!(best_variant(master).as_deref(), Some("high/index.m3u8"));
        assert!(!separate_audio(master));
        assert!(separate_audio("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",URI=\"audio.m3u8\"\n"));
        assert_eq!(attribute("CODECS=\"a,b\",BANDWIDTH=7", "BANDWIDTH").as_deref(), Some("7"));
    }

    #[test]
    fn a_playlist_is_rewritten_to_local_files() {
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x1\n#EXT-X-MAP:URI=\"data:abc\"\n#EXTINF:6,\na.ts\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:6,\nhttps://other/b.ts?x=1\n#EXT-X-ENDLIST";
        let (lines, res) = rewrite(text, |r| Some(if r.starts_with("http") { r.to_string() } else { format!("https://h/p/{r}") })).unwrap();
        assert_eq!(lines[1], "#EXT-X-KEY:METHOD=AES-128,URI=\"res_000.bin\",IV=0x1");
        assert_eq!(lines[2], "#EXT-X-MAP:URI=\"data:abc\"", "data stays");
        assert_eq!(lines[4], "seg_000000.ts");
        assert_eq!(lines[5], "#EXT-X-KEY:METHOD=AES-128,URI=\"res_000.bin\"", "one key, fetched once");
        assert_eq!(lines[7], "seg_000001.ts");
        assert_eq!(res.len(), 3);
        assert_eq!(res[0], Resource { remote: "https://h/p/key.bin".into(), file: "res_000.bin".into(), segment: false });
        assert_eq!(res[2].remote, "https://other/b.ts?x=1");
    }

    #[test]
    fn a_stream_dressed_as_a_picture_is_unwrapped() {
        let mut ts = vec![0u8; 188 * 6];
        for k in 0..6 {
            ts[k * 188] = 0x47;
        }
        assert_eq!(unwrap_ts(&ts).len(), ts.len());
        let mut dressed = b"\x89PNG\r\n\x1a\nfake".to_vec();
        dressed.extend_from_slice(&ts);
        assert_eq!(unwrap_ts(&dressed), &ts[..]);
        let fmp4 = vec![1u8; 2000];
        assert_eq!(unwrap_ts(&fmp4).len(), 2000);
    }

    #[test]
    fn the_total_is_guessed_from_the_segments_so_far() {
        assert_eq!(estimate(0, 10, 0), (0, 0));
        assert_eq!(estimate(2, 10, 200), (200, 1000));
        assert_eq!(estimate(10, 10, 950), (950, 951));
    }

    /// Live check (run with --ignored, a playlist's address in `NP_HLS`):
    /// paused and resumed while its segments come, then joined into an MP4
    /// in the temp folder. Needs ffmpeg.
    #[test]
    #[ignore = "needs a playlist and ffmpeg"]
    fn a_real_playlist_becomes_one_video() {
        let Ok(url) = std::env::var("NP_HLS") else { return };
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let work = std::env::temp_dir().join(format!("pixelperch-test-{}", super::super::hls_name(&url)));
        super::super::engine::discard(&work);
        let _ = std::fs::remove_file(&work);
        let (tx, rx) = EventSender::new(windows::Win32::Foundation::HWND(std::ptr::null_mut()));
        let job = HlsJob::start(1, url, work.clone(), 4, tx);
        let mut paused = false;
        let path = loop {
            match rx.recv_timeout(Duration::from_secs(120)).expect("news") {
                crate::events::AppEvent::Download(News::Progress { got, .. }) if !paused && got > 0 => {
                    paused = true;
                    job.pause();
                    std::thread::sleep(Duration::from_millis(500));
                    job.resume();
                }
                crate::events::AppEvent::Download(News::Done { answer, .. }) => break answer.unwrap(),
                _ => {}
            }
        };
        let head = std::fs::read(&path).unwrap();
        assert_eq!(&head[4..8], b"ftyp", "an MP4");
        assert!(!workspace_of(&work).exists() && !partial_mp4(&work).exists());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn the_partial_video_sits_beside_its_file() {
        assert_eq!(partial_mp4(Path::new("D:/Downloads/Film.mp4")), Path::new("D:/Downloads/Film.part.mp4"));
    }
}
