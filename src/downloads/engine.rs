//! Fetching: looking at a link, and a download in pieces of 16 MB that a few
//! connections work through, each on a thread of its own, writing straight to
//! its place in one file (nothing is held in memory). A connection that
//! breaks is asked again from the byte it reached. What is on disk is noted
//! in `<name>.part.json`, so a pause, a failure or trying again goes on from
//! there. A server that sends no parts gets one connection, from the start.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Storage::Streams::{DataReader, InputStreamOptions};
use windows::Web::Http::HttpResponseMessage;
use windows::core::HSTRING;

use super::{Ledger, News, Preflight, RETRIES, Trouble, hls, hls_name, is_playlist, ledger_of, name_from_disposition, name_from_url, partial_of, piece_bytes, safe_name, total_from_range, wait_to_retry};
use crate::events::{AppEvent, EventSender};
use crate::net::{self, Net};
use crate::{kept, log};

/// How much is read from a connection at a time, at most.
const PIECE: u32 = 256 * 1024;
/// Progress is told at most this often.
const TELL_EVERY: Duration = Duration::from_millis(150);
/// The ledger is written at least this often while bytes come.
const SAVE_EVERY: Duration = Duration::from_secs(2);

pub(super) fn send(tx: &EventSender, news: News) {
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

/// The file's name: the server's `Content-Disposition`, else a path that
/// names a file (with an extension), the address that answered first, then
/// the pasted one: a redirect to an opaque key keeps the pasted name.
fn file_name(disposition: Option<&str>, landed: &str, asked: &str) -> String {
    if let Some(n) = disposition.and_then(name_from_disposition) {
        return n;
    }
    let landed_name = name_from_url(landed);
    let asked_name = name_from_url(asked);
    let named = |n: &str| n.rsplit_once('.').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && b.len() <= 8);
    if named(&landed_name) {
        landed_name
    } else if named(&asked_name) || landed != asked {
        asked_name
    } else {
        landed_name
    }
}

fn look_now(url: &str) -> Result<Preflight, Trouble> {
    let net = Net::browser().map_err(|_| Trouble::Unreachable)?;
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
        let landed = resp.RequestMessage().and_then(|r| r.RequestUri()).and_then(|u| u.AbsoluteUri()).map(|u| u.to_string_lossy()).unwrap_or_else(|_| url.to_string());
        let mime = header(&resp, "Content-Type").map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase()).filter(|m| !m.is_empty());
        if is_playlist(&landed, mime.as_deref()) || is_playlist(url, None) {
            Ok(Preflight { url: url.to_string(), name: hls_name(url), mime, size: 0, ranges: false, hls: true })
        } else {
            let named = file_name(header(&resp, "Content-Disposition").as_deref(), &landed, url);
            Ok(Preflight { url: url.to_string(), name: safe_name(&named), mime, size, ranges, hls: false })
        }
    } else {
        Err(Trouble::of_status(status))
    };
    // Without asking for a part, the whole body would come next: not read.
    let _ = resp.Close();
    answer
}

/// A download that has been started: a file, or a playlist.
pub enum Job {
    File(Arc<Shared>),
    Hls(hls::HlsJob),
}

impl Job {
    /// Starts fetching `pre` into `work`, over `connections` at most; goes
    /// on from what an earlier try left there.
    pub fn start(id: u64, pre: &Preflight, work: PathBuf, connections: usize, tx: EventSender) -> Job {
        if pre.hls {
            return Job::Hls(hls::HlsJob::start(id, pre.url.clone(), work, connections, tx));
        }
        let pieces = pre.ranges && pre.size > 0;
        let shared = Arc::new(Shared {
            id,
            url: pre.url.clone(),
            length: pre.size,
            work,
            connections: connections.max(1),
            tx,
            inner: Mutex::new(Inner { ledger: None, pending: Vec::new(), run: 0, over: false, file: None, got: 0, told: None, saved: Instant::now() }),
        });
        match open(&shared, pieces) {
            Ok(()) => go(&shared),
            Err(e) => {
                log::debug(&format!("a download's file couldn't be made: {e}"));
                shared.inner.lock().unwrap().over = true;
                send(&shared.tx, News::Done { id, answer: Err(Trouble::Disk) });
            }
        }
        Job::File(shared)
    }

    pub fn pause(&self) {
        match self {
            Job::File(s) => {
                let mut inner = s.inner.lock().unwrap();
                inner.run += 1;
                save(s, &mut inner);
            }
            Job::Hls(h) => h.pause(),
        }
    }

    pub fn resume(&self) {
        match self {
            Job::File(s) => go(s),
            Job::Hls(h) => h.resume(),
        }
    }

    /// Stops for good and removes what was fetched.
    pub fn cancel(&self) {
        match self {
            Job::File(s) => {
                let mut inner = s.inner.lock().unwrap();
                inner.over = true;
                inner.run += 1;
                inner.file = None;
                drop(inner);
                discard(&s.work);
            }
            Job::Hls(h) => h.cancel(),
        }
    }
}

/// Removes what an unfinished download left at `work`.
pub fn discard(work: &Path) {
    for p in [partial_of(work), ledger_of(work), hls::partial_mp4(work)] {
        let _ = std::fs::remove_file(p);
    }
    let _ = std::fs::remove_dir_all(super::workspace_of(work));
}

pub struct Shared {
    id: u64,
    url: String,
    length: u64,
    work: PathBuf,
    connections: usize,
    tx: EventSender,
    inner: Mutex<Inner>,
}

struct Inner {
    /// For a download in pieces.
    ledger: Option<Ledger>,
    /// Pieces no connection has taken yet in this run, last first.
    pending: Vec<usize>,
    /// Raised by pause, resume and cancel: threads of an older run stop.
    run: u64,
    over: bool,
    file: Option<File>,
    /// Bytes on disk.
    got: u64,
    told: Option<Instant>,
    saved: Instant,
}

/// Opens the partial file: as left by an earlier try when its ledger fits,
/// otherwise new and at its full size, so every connection can write at its
/// own place.
fn open(s: &Shared, pieces: bool) -> std::io::Result<()> {
    let part = partial_of(&s.work);
    let mut inner = s.inner.lock().unwrap();
    if pieces {
        let kept: Ledger = kept::load(&ledger_of(&s.work));
        let earlier = Some(kept).filter(|l| l.fits(&s.url, s.length) && part.metadata().is_ok_and(|m| m.len() == s.length));
        let file = OpenOptions::new().write(true).create(true).truncate(earlier.is_none()).open(&part)?;
        let ledger = match earlier {
            Some(l) => l,
            None => {
                file.set_len(s.length)?;
                Ledger::new(&s.url, s.length)
            }
        };
        inner.got = ledger.on_disk();
        inner.ledger = Some(ledger);
        inner.file = Some(file);
        // Written before any data: a stop in the first seconds still leaves something.
        save(s, &mut inner);
    } else {
        inner.file = Some(OpenOptions::new().write(true).create(true).truncate(true).open(&part)?);
    }
    Ok(())
}

fn save(s: &Shared, inner: &mut Inner) {
    inner.saved = Instant::now();
    if let Some(l) = &inner.ledger
        && !inner.over
        && let Err(e) = kept::save(&ledger_of(&s.work), l)
    {
        log::debug(&format!("noting a download's pieces failed: {e}"));
    }
}

/// A new run: connections for the pieces still missing, or one stream.
fn go(s: &Arc<Shared>) {
    let mut inner = s.inner.lock().unwrap();
    if inner.over {
        return;
    }
    inner.run += 1;
    let run = inner.run;
    let workers = match &inner.ledger {
        Some(l) => {
            let mut pending = l.pending();
            pending.reverse();
            let n = s.connections.min(pending.len());
            inner.pending = pending;
            n
        }
        None => {
            // From the start: a server without parts can't go on.
            inner.got = 0;
            1
        }
    };
    tell(s, &inner);
    drop(inner);
    for _ in 0..workers {
        let s = s.clone();
        if s.inner.lock().unwrap().ledger.is_some() {
            net::spawn("download pieces", move || work_pieces(&s, run));
        } else {
            net::spawn("download stream", move || stream(&s, run));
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

fn stale(s: &Shared, run: u64) -> bool {
    let inner = s.inner.lock().unwrap();
    inner.run != run || inner.over
}

/// One connection: takes pieces until none are left.
fn work_pieces(s: &Arc<Shared>, run: u64) {
    loop {
        let (i, from, to) = {
            let mut inner = s.inner.lock().unwrap();
            if inner.run != run || inner.over {
                return;
            }
            let Some(i) = inner.pending.pop() else { return };
            let (start, end) = piece_bytes(i, s.length);
            let done = inner.ledger.as_ref().and_then(|l| l.partial.get(&i).copied()).unwrap_or(0);
            (i, start + done, end)
        };
        match fetch_piece(s, run, i, from, to) {
            Ok(()) => complete(s, run, i),
            Err(Stop::Quiet) => return,
            Err(Stop::Again(t) | Stop::Fail(t)) => return fail(s, run, t),
        }
    }
}

/// Piece `i` from byte `from` to `to`. A broken connection is asked again
/// from the byte it reached; it is given up after `RETRIES` more tries in a
/// row that brought nothing.
fn fetch_piece(s: &Shared, run: u64, i: usize, mut from: u64, to: u64) -> Result<(), Stop> {
    let mut failures = 0;
    while from <= to {
        let before = from;
        let mut trouble = Trouble::Unreachable;
        let got = ask(s, run, Some(&format!("bytes={from}-{to}")), |piece| {
            let room = (to + 1 - from).min(piece.len() as u64) as usize;
            write(s, run, Some(i), from, &piece[..room])?;
            from += room as u64;
            Ok(from <= to)
        });
        match got {
            Ok(()) if from > to => return Ok(()),
            // The connection ended early.
            Ok(()) => {}
            Err(Stop::Again(t)) => {
                log::debug(&format!("a download's connection broke ({t:?}), asking again"));
                trouble = t;
            }
            Err(e) => return Err(e),
        }
        if from > before {
            failures = 0;
        }
        failures += 1;
        if failures > RETRIES {
            return Err(Stop::Fail(trouble));
        }
        if !wait_to_retry(|| stale(s, run)) {
            return Err(Stop::Quiet);
        }
    }
    Ok(())
}

/// Asks for the file (or `range` of it) and gives what comes to `take`
/// until it says stop or the answer ends. Only a 206 is the part asked for:
/// a 200 would be the whole file, written in the wrong place.
fn ask(s: &Shared, run: u64, range: Option<&str>, mut take: impl FnMut(&[u8]) -> Result<bool, Stop>) -> Result<(), Stop> {
    if stale(s, run) {
        return Err(Stop::Quiet);
    }
    let net = Net::browser().map_err(|_| Stop::Fail(Trouble::Unreachable))?;
    let resp = net.headers(&s.url, range).map_err(|_| Stop::Again(Trouble::Unreachable))?;
    let status = resp.StatusCode().map_or(0, |c| c.0);
    match status {
        206 if range.is_some() => {}
        200..=299 if range.is_none() => {}
        200 => return Err(Stop::Fail(Trouble::Changed)),
        // Even a refusal may pass: busy servers answer 403 or 404 at times.
        _ => return Err(Stop::Again(Trouble::of_status(status))),
    }
    let stream = resp.Content().and_then(|c| c.ReadAsInputStreamAsync()).and_then(|op| op.join()).map_err(|_| Stop::Again(Trouble::Unreachable))?;
    let reader = DataReader::CreateDataReader(&stream).map_err(|_| Stop::Fail(Trouble::Unreachable))?;
    let _ = reader.SetInputStreamOptions(InputStreamOptions::Partial);
    let mut buf = Vec::new();
    let out = loop {
        let n = match reader.LoadAsync(PIECE).and_then(|op| op.join()) {
            Ok(n) => n,
            Err(_) => break Err(Stop::Again(Trouble::Unreachable)),
        };
        if n == 0 {
            break Ok(());
        }
        buf.resize(n as usize, 0);
        if reader.ReadBytes(&mut buf).is_err() {
            break Err(Stop::Again(Trouble::Unreachable));
        }
        match take(&buf) {
            Ok(true) => {}
            Ok(false) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    let _ = resp.Close();
    out
}

/// Writes `bytes` at `at`, for piece `i` (or the one stream).
fn write(s: &Shared, run: u64, i: Option<usize>, at: u64, bytes: &[u8]) -> Result<(), Stop> {
    let mut inner = s.inner.lock().unwrap();
    if inner.run != run || inner.over {
        return Err(Stop::Quiet);
    }
    if bytes.is_empty() {
        return Ok(());
    }
    let Some(file) = &inner.file else { return Err(Stop::Quiet) };
    if let Err(e) = write_all_at(file, bytes, at) {
        log::debug(&format!("writing a download failed: {e}"));
        return Err(Stop::Fail(Trouble::Disk));
    }
    let n = bytes.len() as u64;
    inner.got += n;
    if let (Some(i), Some(l)) = (i, inner.ledger.as_mut()) {
        *l.partial.entry(i).or_insert(0) += n;
    }
    if inner.saved.elapsed() >= SAVE_EVERY {
        save(s, &mut inner);
    }
    let now = Instant::now();
    if inner.told.is_none_or(|t| now - t >= TELL_EVERY) {
        inner.told = Some(now);
        tell(s, &inner);
    }
    Ok(())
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

fn tell(s: &Shared, inner: &Inner) {
    let runs = inner.ledger.as_ref().filter(|l| l.length > super::CHUNK).map(Ledger::runs).unwrap_or_default();
    send(&s.tx, News::Progress { id: s.id, got: inner.got, total: s.length, runs });
}

fn complete(s: &Shared, run: u64, i: usize) {
    let mut inner = s.inner.lock().unwrap();
    if inner.run != run || inner.over {
        return;
    }
    let Some(l) = inner.ledger.as_mut() else { return };
    l.done.insert(i);
    l.partial.remove(&i);
    let all = l.complete();
    save(s, &mut inner);
    if all {
        inner.over = true;
        inner.file = None;
        drop(inner);
        finish(s);
    }
}

/// A server without parts: one connection, start to end. One that breaks
/// begins again at the start, `RETRIES` times at most: progress doesn't
/// count here, or a server that always breaks off would be asked for ever.
fn stream(s: &Shared, run: u64) {
    let mut failures = 0;
    let got = loop {
        let mut at = 0;
        let got = ask(s, run, None, |piece| {
            write(s, run, None, at, piece)?;
            at += piece.len() as u64;
            Ok(true)
        });
        let trouble = match got {
            Ok(()) if s.length > 0 && at < s.length => Trouble::Unreachable,
            Err(Stop::Again(t)) => t,
            got => break got,
        };
        log::debug(&format!("a download broke ({trouble:?}), beginning again"));
        failures += 1;
        if failures > RETRIES {
            break Err(Stop::Fail(trouble));
        }
        if !wait_to_retry(|| stale(s, run)) {
            break Err(Stop::Quiet);
        }
        if let Err(e) = begin_again(s, run) {
            break Err(e);
        }
    };
    match got {
        Ok(()) => {
            {
                let mut inner = s.inner.lock().unwrap();
                if inner.run != run || inner.over {
                    return;
                }
                inner.over = true;
                inner.file = None;
            }
            finish(s);
        }
        Err(Stop::Quiet) => {}
        Err(Stop::Again(t) | Stop::Fail(t)) => fail(s, run, t),
    }
}

/// Empties the file of a stream that broke.
fn begin_again(s: &Shared, run: u64) -> Result<(), Stop> {
    let mut inner = s.inner.lock().unwrap();
    if inner.run != run || inner.over {
        return Err(Stop::Quiet);
    }
    if let Some(Err(e)) = inner.file.as_ref().map(|f| f.set_len(0)) {
        log::debug(&format!("emptying a download failed: {e}"));
        return Err(Stop::Fail(Trouble::Disk));
    }
    inner.got = 0;
    Ok(())
}

/// Stops this run with `t`. What is on disk stays for trying again.
fn fail(s: &Shared, run: u64, t: Trouble) {
    {
        let mut inner = s.inner.lock().unwrap();
        if inner.run != run || inner.over {
            return;
        }
        inner.run += 1;
        save(s, &mut inner);
    }
    send(&s.tx, News::Done { id: s.id, answer: Err(t) });
}

/// The file is complete: it takes its name, or another one should that have
/// been taken meanwhile.
fn finish(s: &Shared) {
    let dest = free_or_same(&s.work);
    let answer = match std::fs::rename(partial_of(&s.work), &dest) {
        Ok(()) => Ok(dest),
        Err(e) => {
            log::debug(&format!("naming a download failed: {e}"));
            Err(Trouble::Disk)
        }
    };
    let _ = std::fs::remove_file(ledger_of(&s.work));
    send(&s.tx, News::Done { id: s.id, answer });
}

/// `dest`, or the next free name beside it when a file is there now.
pub(super) fn free_or_same(dest: &Path) -> PathBuf {
    if !dest.exists() {
        return dest.to_path_buf();
    }
    let dir = dest.parent().unwrap_or(Path::new("."));
    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    super::free_place(dir, &name, Path::exists)
}

/// Gives the finished file at `from` the name chosen while it came.
pub fn move_to(from: &Path, to: &Path) -> std::io::Result<PathBuf> {
    if from == to {
        return Ok(to.to_path_buf());
    }
    let to = free_or_same(to);
    std::fs::rename(from, &to)?;
    Ok(to)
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

    fn com() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
    }

    #[test]
    fn the_name_comes_from_the_header_then_a_path_with_an_extension() {
        assert_eq!(file_name(Some("attachment; filename=\"r.pdf\""), "https://cdn/x", "https://a/b.zip"), "r.pdf");
        assert_eq!(file_name(None, "https://cdn/obj/8f3a2c", "https://site/files/movie.mkv"), "movie.mkv", "an opaque redirect keeps the pasted name");
        assert_eq!(file_name(None, "https://cdn/real.iso", "https://site/get?id=4"), "real.iso");
        assert_eq!(file_name(None, "https://cdn/obj/8f3a", "https://site/download"), "download", "no extension anywhere: the pasted one");
        assert_eq!(file_name(None, "https://site/download", "https://site/download"), "download");
    }

    /// A server on this PC that answers 503 to the first `bad` requests and
    /// then sends `body`, whole or the part asked for. Counts the requests.
    fn failing_server(bad: usize, body: &'static [u8], ranges: bool) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file.bin", listener.local_addr().unwrap());
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = count.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let asked = BufReader::new(&conn).lines().map_while(Result::ok).take_while(|l| !l.is_empty()).count();
                if asked == 0 {
                    continue;
                }
                let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (status, body) = if n < bad { ("503 Busy", &b""[..]) } else if ranges { ("206 Partial Content", body) } else { ("200 OK", body) };
                let eol = char::from(13).to_string() + "\n";
                let head = [format!("HTTP/1.1 {status}"), format!("Content-Length: {}", body.len()), "Connection: close".into(), String::new(), String::new()].join(&eol);
                let _ = conn.write_all(head.as_bytes()).and_then(|()| conn.write_all(body));
            }
        });
        (url, count)
    }

    /// What comes of a download from `failing_server`, how often it was
    /// asked, and how long that took.
    fn from_failing(name: &str, bad: usize, ranges: bool, hls: bool) -> (Result<Vec<u8>, Trouble>, usize, Duration) {
        com();
        let body = b"all of the file";
        let (url, count) = failing_server(bad, body, ranges);
        let work = std::env::temp_dir().join(format!("pixelperch-test-{name}"));
        discard(&work);
        let _ = std::fs::remove_file(&work);
        let pre = Preflight { url, name: name.into(), mime: None, size: body.len() as u64, ranges, hls };
        let (tx, rx) = EventSender::new(windows::Win32::Foundation::HWND(std::ptr::null_mut()));
        let since = Instant::now();
        let _job = Job::start(1, &pre, work.clone(), 1, tx);
        let answer = loop {
            if let AppEvent::Download(News::Done { answer, .. }) = rx.recv_timeout(Duration::from_secs(60)).expect("news") {
                break answer;
            }
        };
        let took = since.elapsed();
        let got = answer.map(|p| {
            let bytes = std::fs::read(&p).unwrap();
            std::fs::remove_file(p).unwrap();
            bytes
        });
        discard(&work);
        (got, count.load(std::sync::atomic::Ordering::SeqCst), took)
    }

    #[test]
    #[ignore = "waits half a minute"]
    fn a_failing_server_is_asked_seven_more_times() {
        for (name, ranges, hls) in [("pieces.bin", true, false), ("stream.bin", false, false), ("list.mp4", false, true)] {
            let (got, asked, took) = from_failing(name, usize::MAX, ranges, hls);
            assert!(got.is_err(), "{name}");
            assert_eq!(asked, 8, "{name}: once, and seven times more");
            assert!((7..10).contains(&took.as_secs()), "{name}: a second between them, took {took:?}");
        }
    }

    #[test]
    #[ignore = "waits a quarter of a minute"]
    fn a_server_back_at_the_last_try_still_gives_the_file() {
        for (name, ranges) in [("pieces-back.bin", true), ("stream-back.bin", false)] {
            let (got, asked, _) = from_failing(name, 7, ranges, false);
            assert_eq!((got.unwrap().as_slice(), asked), (&b"all of the file"[..], 8), "{name}");
        }
    }

    /// Live check (run with --ignored): a real server is looked at. Nothing is saved.
    #[test]
    #[ignore = "goes online"]
    fn a_real_link_is_looked_at() {
        com();
        let pre = look_now("https://proof.ovh.net/files/10Mb.dat").unwrap();
        assert!(pre.size > 0 && pre.ranges && !pre.hls, "{pre:?}");
    }

    /// Live check (run with --ignored): a test file comes whole over several
    /// connections, paused, resumed, and once given up and started again
    /// from its ledger, into the temp folder.
    #[test]
    #[ignore = "goes online"]
    fn a_real_file_comes_whole() {
        com();
        let url = std::env::var("NP_DOWNLOAD").unwrap_or_else(|_| "https://proof.ovh.net/files/100Mb.dat".into());
        let pre = look_now(&url).unwrap();
        assert!(pre.ranges && pre.size > 2 * super::super::CHUNK, "{pre:?}");
        let work = std::env::temp_dir().join(format!("pixelperch-test-{}", pre.name));
        discard(&work);
        let _ = std::fs::remove_file(&work);
        let (tx, rx) = EventSender::new(windows::Win32::Foundation::HWND(std::ptr::null_mut()));
        let mut job = Job::start(1, &pre, work.clone(), 8, tx.clone());
        let mut step = 0;
        let got = loop {
            match rx.recv_timeout(Duration::from_secs(180)).expect("news") {
                AppEvent::Download(News::Progress { got, .. }) if step == 0 && got > 4 * 1024 * 1024 => {
                    step = 1;
                    job.pause();
                    std::thread::sleep(Duration::from_millis(800));
                    job.resume();
                }
                AppEvent::Download(News::Progress { got, .. }) if step == 1 && got > 20 * 1024 * 1024 => {
                    step = 2;
                    // As after a failure: a new job goes on from the ledger.
                    job.pause();
                    std::thread::sleep(Duration::from_millis(500));
                    job = Job::start(1, &pre, work.clone(), 8, tx.clone());
                }
                AppEvent::Download(News::Progress { got, .. }) if step == 2 => {
                    assert!(got > 20 * 1024 * 1024, "went on from what was there");
                    step = 3;
                }
                AppEvent::Download(News::Done { answer, .. }) => break answer,
                _ => {}
            }
        };
        let path = got.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), pre.size);
        assert!(!partial_of(&work).exists() && !ledger_of(&work).exists());
        // NP_DOWNLOAD_KEEP leaves the file, to be compared with its source.
        if std::env::var_os("NP_DOWNLOAD_KEEP").is_none() {
            std::fs::remove_file(path).unwrap();
        }
    }
}
