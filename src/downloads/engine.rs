//! Fetching: looking at a link, and a download over several connections,
//! each on a thread of its own, writing its part straight to its place in
//! one file (nothing is held in memory). Pausing lets the threads end;
//! resuming asks for what is still missing of each part.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Storage::Streams::{DataReader, InputStreamOptions};
use windows::Web::Http::HttpResponseMessage;
use windows::core::HSTRING;

use super::{News, Part, Preflight, Trouble, name_from_disposition, name_from_url, partial_of, safe_name, split, total_from_range};
use crate::events::{AppEvent, EventSender};
use crate::log;
use crate::net::{self, Net};

/// How much is read from a connection at a time.
const PIECE: u32 = 256 * 1024;
/// Progress is told at most this often.
const TELL_EVERY: Duration = Duration::from_millis(150);
/// A connection that breaks is asked again this often before giving up.
const TRIES: u32 = 4;

fn send(tx: &EventSender, news: News) {
    tx.send(AppEvent::Download(news));
}

/// Looks at `url` on a thread: one byte is asked for, which shows the size,
/// the name and whether the server sends parts.
pub fn look(id: u64, url: String, tx: EventSender) {
    net::spawn("download look", move || {
        let answer = look_now(&url);
        send(&tx, News::Looked { id, answer });
    });
}

fn header(resp: &HttpResponseMessage, name: &str) -> Option<String> {
    let name = HSTRING::from(name);
    let from_content = resp.Content().and_then(|c| c.Headers()).and_then(|h| h.Lookup(&name));
    let v = from_content.or_else(|_| resp.Headers().and_then(|h| h.Lookup(&name))).ok()?;
    Some(v.to_string_lossy())
}

fn look_now(url: &str) -> Result<Preflight, Trouble> {
    let net = Net::new().map_err(|_| Trouble::Unreachable)?;
    let resp = net.headers(url, Some("bytes=0-0")).map_err(|e| {
        log::debug(&format!("looking at a link failed: {e}"));
        Trouble::Unreachable
    })?;
    let status = resp.StatusCode().map_or(0, |s| s.0);
    let answer = if (200..300).contains(&status) {
        let ranges = status == 206;
        let size = if ranges {
            header(&resp, "Content-Range").and_then(|v| total_from_range(&v)).unwrap_or(0)
        } else {
            header(&resp, "Content-Length").and_then(|v| v.trim().parse().ok()).unwrap_or(0)
        };
        // After redirects, the address that answered names the file better.
        let landed = resp.RequestMessage().and_then(|r| r.RequestUri()).and_then(|u| u.AbsoluteUri()).map(|u| u.to_string_lossy()).unwrap_or_else(|_| url.to_string());
        let named = header(&resp, "Content-Disposition").and_then(|v| name_from_disposition(&v)).unwrap_or_else(|| name_from_url(&landed));
        let mime = header(&resp, "Content-Type").map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase()).filter(|m| !m.is_empty());
        Ok(Preflight { url: url.to_string(), name: safe_name(&named), mime, size, ranges })
    } else {
        Err(Trouble::of_status(status))
    };
    // Without asking for a part, the whole body would come next: not read.
    let _ = resp.Close();
    answer
}

/// One part of the file: its first and last byte (`u64::MAX`: up to the end)
/// and how much of it is written.
struct Seg {
    start: u64,
    end: u64,
    done: u64,
    /// Open-ended and its stream has ended.
    ended: bool,
}

impl Seg {
    fn complete(&self) -> bool {
        if self.end == u64::MAX { self.ended } else { self.done >= self.end - self.start + 1 }
    }
}

struct Inner {
    segs: Vec<Seg>,
    /// Raised by pause, resume and cancel: threads of an older run stop.
    run: u64,
    over: bool,
    file: Option<File>,
    told: Option<Instant>,
}

struct Shared {
    id: u64,
    url: String,
    ranges: bool,
    total: u64,
    dest: PathBuf,
    partial: PathBuf,
    tx: EventSender,
    inner: Mutex<Inner>,
}

/// A download that has been started.
pub struct Job(Arc<Shared>);

impl Job {
    /// Starts fetching `pre` into `dest`.
    pub fn start(id: u64, pre: &Preflight, dest: PathBuf, tx: EventSender) -> Job {
        let segs = split(pre.size, pre.ranges).into_iter().map(|(start, end)| Seg { start, end, done: 0, ended: false }).collect();
        let shared = Arc::new(Shared {
            id,
            url: pre.url.clone(),
            ranges: pre.ranges,
            total: pre.size,
            partial: partial_of(&dest),
            dest,
            tx,
            inner: Mutex::new(Inner { segs, run: 0, over: false, file: None, told: None }),
        });
        let job = Job(shared);
        let opened = OpenOptions::new().write(true).create(true).truncate(true).open(&job.0.partial).and_then(|f| {
            if job.0.total > 0 {
                f.set_len(job.0.total)?;
            }
            Ok(f)
        });
        match opened {
            Ok(f) => {
                job.0.inner.lock().unwrap().file = Some(f);
                job.go();
            }
            Err(e) => {
                log::debug(&format!("a download's file couldn't be made: {e}"));
                job.0.inner.lock().unwrap().over = true;
                send(&job.0.tx, News::Done { id, answer: Err(Trouble::Disk) });
            }
        }
        job
    }

    /// A new run: a thread for every part that isn't complete.
    fn go(&self) {
        let mut inner = self.0.inner.lock().unwrap();
        if inner.over {
            return;
        }
        inner.run += 1;
        let run = inner.run;
        for (i, s) in inner.segs.iter().enumerate() {
            if !s.complete() {
                let shared = self.0.clone();
                net::spawn("download part", move || fetch(&shared, i, run));
            }
        }
    }

    pub fn pause(&self) {
        self.0.inner.lock().unwrap().run += 1;
    }

    pub fn resume(&self) {
        self.go();
    }

    /// Stops for good and removes the unfinished file.
    pub fn cancel(&self) {
        let mut inner = self.0.inner.lock().unwrap();
        let was_over = inner.over;
        inner.over = true;
        inner.run += 1;
        inner.file = None;
        if !was_over {
            let _ = std::fs::remove_file(&self.0.partial);
        }
    }
}

/// Why a connection stopped.
enum Stop {
    /// Its run is over (paused, cancelled, finished elsewhere).
    Quiet,
    /// It may work when asked again.
    Again(Trouble),
    Fail(Trouble),
}

fn fetch(shared: &Arc<Shared>, i: usize, run: u64) {
    let mut tries = 0;
    loop {
        match fetch_once(shared, i, run) {
            Ok(()) | Err(Stop::Quiet) => return,
            Err(Stop::Again(t)) if shared.ranges && tries + 1 < TRIES => {
                tries += 1;
                log::debug(&format!("a download's connection broke ({t:?}), asking again"));
                std::thread::sleep(Duration::from_millis(500 * u64::from(tries)));
            }
            Err(Stop::Again(t) | Stop::Fail(t)) => return fail(shared, run, t),
        }
    }
}

fn fetch_once(shared: &Arc<Shared>, i: usize, run: u64) -> Result<(), Stop> {
    let range = {
        let mut inner = shared.inner.lock().unwrap();
        if inner.run != run || inner.over {
            return Err(Stop::Quiet);
        }
        let s = &mut inner.segs[i];
        if shared.ranges {
            let end = if s.end == u64::MAX { String::new() } else { s.end.to_string() };
            Some(format!("bytes={}-{end}", s.start + s.done))
        } else {
            // A server without parts can only start over.
            s.done = 0;
            None
        }
    };
    let net = Net::new().map_err(|_| Stop::Fail(Trouble::Unreachable))?;
    let resp = net.headers(&shared.url, range.as_deref()).map_err(|_| Stop::Again(Trouble::Unreachable))?;
    let status = resp.StatusCode().map_or(0, |s| s.0);
    match status {
        206 if shared.ranges => {}
        200 if !shared.ranges => {}
        // Whole file instead of a part: the part would be written in the wrong place.
        200 => return Err(Stop::Fail(Trouble::Changed)),
        500.. => return Err(Stop::Again(Trouble::of_status(status))),
        _ => return Err(Stop::Fail(Trouble::of_status(status))),
    }
    let stream = resp.Content().and_then(|c| c.ReadAsInputStreamAsync()).and_then(|op| op.join()).map_err(|_| Stop::Again(Trouble::Unreachable))?;
    let reader = DataReader::CreateDataReader(&stream).map_err(|_| Stop::Fail(Trouble::Unreachable))?;
    let _ = reader.SetInputStreamOptions(InputStreamOptions::Partial);
    let mut buf = Vec::new();
    loop {
        let n = reader.LoadAsync(PIECE).and_then(|op| op.join()).map_err(|_| Stop::Again(Trouble::Unreachable))?;
        buf.resize(n as usize, 0);
        if n > 0 {
            reader.ReadBytes(&mut buf).map_err(|_| Stop::Again(Trouble::Unreachable))?;
        }
        if !write(shared, i, run, &buf)? {
            let _ = resp.Close();
            return Ok(());
        }
    }
}

/// Writes `piece` to part `i`'s place; an empty one ends the stream.
/// False: this part is done.
fn write(shared: &Arc<Shared>, i: usize, run: u64, piece: &[u8]) -> Result<bool, Stop> {
    let mut inner = shared.inner.lock().unwrap();
    if inner.run != run || inner.over {
        return Err(Stop::Quiet);
    }
    let s = &inner.segs[i];
    let at = s.start + s.done;
    // Never past this part's end, should the server send more.
    let room = if s.end == u64::MAX { u64::MAX } else { s.end + 1 - at };
    let piece = &piece[..piece.len().min(room.min(usize::MAX as u64) as usize)];
    if !piece.is_empty() {
        let Some(file) = &inner.file else { return Err(Stop::Quiet) };
        if let Err(e) = write_all_at(file, piece, at) {
            log::debug(&format!("writing a download failed: {e}"));
            return Err(Stop::Fail(Trouble::Disk));
        }
        inner.segs[i].done += piece.len() as u64;
    }
    let seg = &mut inner.segs[i];
    if piece.is_empty() {
        if seg.end != u64::MAX && !seg.complete() {
            // The connection ended early.
            return Err(Stop::Again(Trouble::Unreachable));
        }
        seg.ended = true;
    }
    let complete = seg.complete();
    let all = inner.segs.iter().all(Seg::complete);
    if all {
        inner.over = true;
        inner.file = None;
        drop(inner);
        finish(shared);
        return Ok(false);
    }
    let now = Instant::now();
    if inner.told.is_none_or(|t| now - t >= TELL_EVERY) {
        inner.told = Some(now);
        tell(shared, &inner);
    }
    Ok(!complete)
}

fn write_all_at(file: &File, mut buf: &[u8], mut at: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = file.seek_write(buf, at)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        at += n as u64;
    }
    Ok(())
}

fn tell(shared: &Shared, inner: &Inner) {
    let got = inner.segs.iter().map(|s| s.done).sum();
    let parts = if inner.segs.len() > 1 {
        inner.segs.iter().map(|s| Part { start: s.start, len: s.end - s.start + 1, done: s.done }).collect()
    } else {
        Vec::new()
    };
    send(&shared.tx, News::Progress { id: shared.id, got, total: shared.total, parts });
}

fn fail(shared: &Shared, run: u64, t: Trouble) {
    {
        let mut inner = shared.inner.lock().unwrap();
        if inner.run != run || inner.over {
            return;
        }
        inner.over = true;
        inner.run += 1;
        inner.file = None;
    }
    let _ = std::fs::remove_file(&shared.partial);
    send(&shared.tx, News::Done { id: shared.id, answer: Err(t) });
}

/// The file is complete: it takes its name (another one, should that have
/// been taken meanwhile).
fn finish(shared: &Shared) {
    let dest = if shared.dest.exists() { other_place(&shared.dest) } else { shared.dest.clone() };
    let answer = match std::fs::rename(&shared.partial, &dest) {
        Ok(()) => Ok(dest),
        Err(e) => {
            log::debug(&format!("naming a download failed: {e}"));
            Err(Trouble::Disk)
        }
    };
    send(&shared.tx, News::Done { id: shared.id, answer });
}

fn other_place(dest: &Path) -> PathBuf {
    let dir = dest.parent().unwrap_or(Path::new("."));
    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    super::free_place(dir, &name, |p| p.exists() || partial_of(p).exists())
}

/// Windows' Downloads folder.
pub fn downloads_dir() -> PathBuf {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    let known = unsafe {
        SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None).ok().and_then(|p| {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        })
    };
    known.map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Downloads"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live check (run with --ignored): a real server is looked at. Nothing is saved.
    #[test]
    #[ignore = "goes online"]
    fn a_real_link_is_looked_at() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let pre = look_now("https://speed.hetzner.de/100MB.bin").or_else(|_| look_now("https://proof.ovh.net/files/10Mb.dat")).unwrap();
        assert!(pre.size > 0 && pre.ranges, "{pre:?}");
    }

    /// Live check (run with --ignored): a test file comes whole over several
    /// connections, paused and resumed on the way, into the temp folder.
    #[test]
    #[ignore = "goes online"]
    fn a_real_file_comes_whole() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let url = std::env::var("NP_DOWNLOAD").unwrap_or_else(|_| "https://proof.ovh.net/files/10Mb.dat".into());
        let pre = look_now(&url).unwrap();
        assert!(pre.ranges && pre.size > 2 * 1024 * 1024, "{pre:?}");
        let dest = std::env::temp_dir().join(format!("pixelperch-test-{}", pre.name));
        let _ = std::fs::remove_file(&dest);
        let (tx, rx) = EventSender::new(windows::Win32::Foundation::HWND(std::ptr::null_mut()));
        let job = Job::start(1, &pre, dest.clone(), tx);
        let mut paused = false;
        let got = loop {
            match rx.recv_timeout(Duration::from_secs(120)).expect("news") {
                AppEvent::Download(News::Progress { got, parts, .. }) if !paused && got > 0 => {
                    assert!(parts.len() > 1, "split into parts");
                    paused = true;
                    job.pause();
                    std::thread::sleep(Duration::from_millis(800));
                    job.resume();
                }
                AppEvent::Download(News::Done { answer, .. }) => break answer,
                _ => {}
            }
        };
        let path = got.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), pre.size);
        assert!(!partial_of(&dest).exists());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_part_is_complete_when_all_its_bytes_are_there() {
        let s = Seg { start: 10, end: 19, done: 10, ended: false };
        assert!(s.complete());
        assert!(!Seg { done: 9, ..s }.complete());
        let open = Seg { start: 0, end: u64::MAX, done: 500, ended: false };
        assert!(!open.complete());
        assert!(Seg { ended: true, ..open }.complete());
    }
}
