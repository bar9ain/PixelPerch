//! The Downloads tab: a field for the link, and the list of downloads with
//! their bars (what is on disk), speed and time left. A pasted link starts
//! at once. Downloads go on while the island is closed; it then shows how
//! far they are, and a web link that is copied is offered there for a moment.

use std::path::{Path, PathBuf};
use std::time::Instant;

use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, w};

use super::engine::{self, Job};
use super::{LARGE, MAX_LINK, News, Preflight, Run, Stage, free_place, left_text, link, list_progress, name_from_url, place_taken, renamed, size_text, to_start};
use crate::config::{DownloadsCfg, Rgba};
use crate::events::{AppEvent, EventSender};
use crate::i18n::{tr, trf};
use crate::layout::RectF;
use crate::panels::{Ctx, Panel, PanelId, StripIndicator};
use crate::popups::PopupKind;
use crate::search::shell::show_in_folder;
use crate::ui::field::Field;
use crate::ui::hit::{Action, HitRegion};
use crate::ui::painter::{Align, Painter, TextStyle};

const BAR_H: f32 = 34.0;
const HEAD_H: f32 = 20.0;
const ROW_H: f32 = 52.0;
const GAP: f32 = 6.0;
const BUTTON: f32 = 26.0;
const RADIUS: f32 = 12.0;

const GLYPH_DOWNLOAD: char = '\u{E896}';
const GLYPH_LINK: char = '\u{E71B}';
const GLYPH_RENAME: char = '\u{E8AC}';
const GLYPH_FILE: char = '\u{E7C3}';
const GLYPH_PAUSE: char = '\u{E769}';
const GLYPH_PLAY: char = '\u{E768}';
const GLYPH_REMOVE: char = '\u{E711}';
const GLYPH_FOLDER: char = '\u{E838}';
const GLYPH_AGAIN: char = '\u{E72C}';
const GLYPH_WARN: char = '\u{E7BA}';
const GLYPH_DONE: char = '\u{E73E}';

const WARN: Rgba = Rgba(0xFF, 0xB8, 0x4D, 0xFF);
const BAD: Rgba = Rgba(0xFF, 0x70, 0x70, 0xFF);

#[derive(Clone, Debug, PartialEq)]
pub enum DownAction {
    Focus,
    /// Paste the link from the clipboard and fetch it.
    Paste,
    Add,
    Pause(u64),
    Resume(u64),
    Again(u64),
    /// Type another name for it, in the field.
    Rename(u64),
    Remove(u64),
    Open(u64),
    Show(u64),
    ClearFinished,
}

struct Item {
    id: u64,
    url: String,
    pre: Option<Preflight>,
    stage: Stage,
    /// Where the engine writes; fixed, so a rename never disturbs it.
    work: PathBuf,
    /// The name it gets once complete (and has, after).
    dest: PathBuf,
    got: u64,
    total: u64,
    runs: Vec<Run>,
    /// Bytes a second, smoothed; 0 unless running.
    speed: f64,
    sample: Option<(Instant, u64)>,
    job: Option<Job>,
}

impl Item {
    fn name(&self) -> String {
        match self.dest.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None => self.pre.as_ref().map_or_else(|| name_from_url(&self.url), |p| p.name.clone()),
        }
    }

    fn progress(&self) -> f32 {
        if self.stage == Stage::Done {
            1.0
        } else if self.total > 0 {
            (self.got as f32 / self.total as f32).min(1.0)
        } else {
            0.0
        }
    }

    /// Speed from how much came in the last half second or more, smoothed:
    /// the pieces arrive in bursts.
    fn sample(&mut self, now: Instant) {
        match self.sample {
            None => self.sample = Some((now, self.got)),
            Some((at, was)) => {
                let dt = (now - at).as_secs_f64();
                if dt >= 0.5 {
                    let fresh = self.got.saturating_sub(was) as f64 / dt;
                    self.speed = if self.speed == 0.0 { fresh } else { self.speed * 0.75 + fresh * 0.25 };
                    self.sample = Some((now, self.got));
                }
            }
        }
    }

    fn halt(&mut self) {
        self.speed = 0.0;
        self.sample = None;
    }
}

impl Drop for Item {
    /// Removed, or the tab was switched off: an unfinished file goes too.
    fn drop(&mut self) {
        if self.stage == Stage::Done {
            return;
        }
        match &self.job {
            Some(job) => job.cancel(),
            None if !self.work.as_os_str().is_empty() => engine::discard(&self.work),
            None => {}
        }
    }
}

/// The line under a download's name, and whether it warns.
fn detail(i: &Item) -> (String, bool) {
    let of = |got: u64, total: u64| if total > 0 { trf("{} of {}", &[&size_text(got), &size_text(total)]) } else { size_text(got) };
    let pre = i.pre.as_ref();
    let runnable = pre.is_some_and(Preflight::runnable);
    match i.stage {
        Stage::Looking => (tr("Looking at the link…").into(), false),
        Stage::Queued => {
            let mut s = tr("Waiting").to_string();
            if let Some(p) = pre {
                let size = if p.size > 0 { size_text(p.size) } else { tr("Unknown size").into() };
                s = format!("{s} · {} · {size}", tr(p.kind()));
            }
            if runnable {
                s = format!("{s} · {}", tr("An app: only if you trust where it is from"));
            }
            (s, runnable)
        }
        Stage::Running if i.speed > 0.0 => {
            let mut s = format!("{} · {}/s", of(i.got, i.total), size_text(i.speed as u64));
            if i.total > i.got {
                s = format!("{s} · {}", trf("{} left", &[&left_text((i.total - i.got) as f64 / i.speed)]));
            }
            (s, false)
        }
        Stage::Running if runnable => (format!("{} · {}", of(i.got, i.total), tr("An app: only if you trust where it is from")), true),
        Stage::Running if pre.is_some_and(|p| p.size >= LARGE) => (format!("{} · {}", of(i.got, i.total), tr("A large file")), false),
        Stage::Running => (of(i.got, i.total), false),
        Stage::Paused => (format!("{} · {}", tr("Paused"), of(i.got, i.total)), false),
        Stage::Done => (format!("{} · {}", size_text(i.got.max(i.total)), tr("Done")), false),
        Stage::Failed(t) => (tr(t.words()).into(), true),
    }
}

/// What the closed island shows while files come: how far the list is.
fn countdown_text(items: &[(Stage, u64, u64)]) -> Option<String> {
    if !items.iter().any(|(s, ..)| matches!(s, Stage::Running | Stage::Queued | Stage::Looking)) {
        return None;
    }
    let pct = (list_progress(items).unwrap_or(0.0) * 100.0).floor() as u32;
    Some(format!("\u{2193} {pct}%"))
}

/// The first line of copied text, when it is a web link and nothing else.
fn copied_link(text: &str) -> Option<String> {
    let t = text.trim();
    if t.contains(['\n', '\r']) {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")).then(|| link(t)).flatten()
}

#[derive(Default)]
pub struct DownloadsPanel {
    items: Vec<Item>,
    field: Field,
    /// The field holds a new name for this one, not a link.
    renaming: Option<u64>,
    next_id: u64,
    /// One finished while the tab wasn't looked at.
    fresh: bool,
    open: bool,
    trouble: Option<&'static str>,
    scroll: f32,
    cfg: DownloadsCfg,
    popups: Vec<PopupKind>,
    /// The last link offered, so the same copy isn't offered twice.
    offered: Option<String>,
}

fn faint(c: Rgba, a: u8) -> Rgba {
    Rgba(c.0, c.1, c.2, a)
}

fn open_file(path: &Path) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(path.as_os_str()), None, None, SW_SHOWNORMAL);
    }
}

impl DownloadsPanel {
    pub fn new() -> Self {
        Self { next_id: 1, field: Field::movable(), ..Self::default() }
    }

    fn get(&mut self, id: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    fn add(&mut self, typed: &str, tx: &EventSender) {
        let Some(url) = link(typed) else {
            self.trouble = Some(super::Trouble::BadLink.words());
            return;
        };
        self.trouble = None;
        self.field.set(String::new());
        let id = self.next_id;
        self.next_id += 1;
        let item = Item { id, url: url.clone(), pre: None, stage: Stage::Looking, work: PathBuf::new(), dest: PathBuf::new(), got: 0, total: 0, runs: Vec::new(), speed: 0.0, sample: None, job: None };
        self.items.insert(0, item);
        self.scroll = 0.0;
        engine::look(id, url, tx.clone());
    }

    /// A place in `dir` that no file and no other download (its work or its
    /// chosen name) has.
    fn place_for(&self, id: u64, dir: &Path, name: &str) -> PathBuf {
        let theirs: Vec<&PathBuf> = self.items.iter().filter(|i| i.id != id).flat_map(|i| [&i.work, &i.dest]).collect();
        let lower = |p: &Path| p.to_string_lossy().to_lowercase();
        free_place(dir, name, |p| place_taken(p) || theirs.iter().any(|t| lower(t) == lower(p)))
    }

    /// Starts what may start now.
    fn pump(&mut self, tx: &EventSender) {
        let stages: Vec<Stage> = self.items.iter().map(|i| i.stage).collect();
        let connections = self.cfg.connections();
        for n in to_start(&stages, self.cfg.files()) {
            let i = &mut self.items[n];
            let Some(pre) = i.pre.clone() else { continue };
            i.got = 0;
            i.total = pre.size;
            i.runs.clear();
            i.halt();
            i.stage = Stage::Running;
            i.job = Some(Job::start(i.id, &pre, i.work.clone(), connections, tx.clone()));
        }
    }

    /// Out of the list; an unfinished one stops and its files go (`Drop`).
    fn remove(&mut self, id: u64) {
        if self.renaming == Some(id) {
            self.stop_renaming();
        }
        self.items.retain(|i| i.id != id);
    }

    fn stop_renaming(&mut self) {
        if self.renaming.take().is_some() {
            self.field.set(String::new());
        }
    }

    /// Gives `id` the name typed in the field. A finished file is moved now;
    /// otherwise it gets the name once it is complete.
    fn rename(&mut self, id: u64) {
        let typed = std::mem::take(&mut self.field.text);
        self.renaming = None;
        let Some(i) = self.items.iter().find(|i| i.id == id) else { return };
        let Some(name) = renamed(&typed, &i.name()) else { return };
        let dir = i.dest.parent().map(Path::to_path_buf).unwrap_or_else(engine::downloads_dir);
        let (done, from) = (i.stage == Stage::Done, i.dest.clone());
        let target = self.place_for(id, &dir, &name);
        if done && std::fs::rename(&from, &target).is_err() {
            self.trouble = Some(k!("It couldn't be renamed"));
            return;
        }
        if let Some(i) = self.get(id) {
            i.dest = target;
        }
    }

    fn summary(&self) -> String {
        let moving = self.items.iter().filter(|i| i.stage.moving() || i.stage == Stage::Paused).count();
        let done = self.items.iter().filter(|i| i.stage == Stage::Done).count();
        match (moving, done) {
            (0, d) => trf("{} done", &[&d]),
            (m, 0) => trf("{} in progress", &[&m]),
            (m, d) => format!("{} · {}", trf("{} in progress", &[&m]), trf("{} done", &[&d])),
        }
    }

    fn draw_bar(&self, p: &mut Painter, r: RectF, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let pill_st = TextStyle { size: 12.5, weight: 600, color: theme.text, align: Align::Center, ..TextStyle::default() };
        let mut right = r.x + r.w;
        let mut pill = |p: &mut Painter, label: &str, on: bool, a: DownAction| {
            let tw = p.text_width(label, &pill_st).ceil() + 1.0;
            let b = RectF { x: right - tw - 28.0, w: tw + 28.0, ..r };
            p.round_rect(b, b.h / 2.0, if on { faint(theme.accent, 0x55) } else { faint(theme.text, 0x1C) });
            p.text(label, b, &pill_st);
            hits.push(HitRegion { rect: b, action: Action::Down(a), drag: false });
            right = b.x - GAP;
        };
        let typed = !self.field.text.trim().is_empty();
        let (glyph, hint) = match self.renaming {
            Some(id) => {
                pill(p, tr("Rename"), typed, DownAction::Rename(id));
                (GLYPH_RENAME, tr("A new name, then Enter"))
            }
            None => {
                pill(p, tr("Download"), typed, DownAction::Add);
                pill(p, tr("Paste"), false, DownAction::Paste);
                (GLYPH_LINK, tr("Paste or type a link"))
            }
        };
        let field = RectF { w: right - r.x, ..r };
        p.round_rect(field, field.h / 2.0, faint(theme.text, if self.field.active() { 0x20 } else { 0x14 }));
        p.icon(glyph, RectF { x: field.x + 10.0, w: 20.0, ..field }, 14.0, theme.subtext);
        self.field.draw(p, RectF { x: field.x + 36.0, w: field.w - 48.0, ..field }, hint, 13.5);
        hits.push(HitRegion { rect: field, action: Action::Down(DownAction::Focus), drag: false });
    }

    fn draw_head(&self, p: &mut Painter, r: RectF, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let st = TextStyle { size: 12.0, weight: 600, color: theme.subtext, ..TextStyle::default() };
        let mut right = r.x + r.w;
        if self.items.iter().any(|i| i.stage.finished()) {
            let label = tr("Clear finished");
            let mid = TextStyle { color: theme.text, align: Align::Center, ..st };
            let tw = p.text_width(label, &mid).ceil() + 1.0;
            let b = RectF { x: right - tw - 20.0, w: tw + 20.0, ..r };
            p.round_rect(b, b.h / 2.0, faint(theme.text, 0x1C));
            p.text(label, b, &mid);
            hits.push(HitRegion { rect: b, action: Action::Down(DownAction::ClearFinished), drag: false });
            right = b.x - GAP;
        }
        match self.trouble {
            Some(t) => p.text(tr(t), RectF { x: r.x + 4.0, w: right - r.x - 8.0, ..r }, &TextStyle { color: BAD, ..st }),
            None => p.text(&self.summary(), RectF { x: r.x + 4.0, w: right - r.x - 8.0, ..r }, &st),
        }
    }

    /// The bar under a download: what is on disk, run by run, when it comes in pieces.
    fn draw_progress(p: &mut Painter, r: RectF, i: &Item, c: Rgba) {
        if i.runs.is_empty() || i.stage == Stage::Done {
            p.progress(r, i.progress(), c);
            return;
        }
        p.round_rect(r, r.h / 2.0, faint(c, c.3 / 4));
        let total = i.total.max(1) as f32;
        p.push_clip(r);
        for run in &i.runs {
            let x = r.x + r.w * run.start as f32 / total;
            let w = r.w * run.len as f32 / total;
            if w > 0.0 {
                p.round_rect(RectF { x, w: w.max(r.h), ..r }, r.h / 2.0, c);
            }
        }
        p.pop_clip();
    }

    fn draw_row(&self, p: &mut Painter, r: RectF, i: &Item, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let editing = self.renaming == Some(i.id);
        p.round_rect(r, RADIUS, faint(if editing { theme.accent } else { theme.text }, if editing { 0x26 } else { 0x12 }));
        let id = i.id;
        // Buttons from the right.
        let mut right = r.x + r.w - 10.0;
        let mut pushed = 0;
        let mut button = |p: &mut Painter, glyph: char, a: DownAction| {
            let b = RectF { x: right - BUTTON, y: r.y + (r.h - BUTTON) / 2.0, w: BUTTON, h: BUTTON };
            p.round_rect(b, BUTTON / 2.0, faint(theme.text, 0x1C));
            p.icon(glyph, b, 11.0, theme.text);
            hits.push(HitRegion { rect: b, action: Action::Down(a), drag: false });
            right = b.x - GAP;
            pushed += 1;
        };
        button(p, GLYPH_REMOVE, DownAction::Remove(id));
        match i.stage {
            Stage::Running => button(p, GLYPH_PAUSE, DownAction::Pause(id)),
            Stage::Paused => button(p, GLYPH_PLAY, DownAction::Resume(id)),
            Stage::Done => button(p, GLYPH_FOLDER, DownAction::Show(id)),
            Stage::Failed(_) => button(p, GLYPH_AGAIN, DownAction::Again(id)),
            Stage::Looking | Stage::Queued => {}
        }
        if i.stage != Stage::Looking {
            button(p, GLYPH_RENAME, DownAction::Rename(id));
        }
        if i.stage == Stage::Done {
            // Under the buttons: they are pushed later and win.
            let at = hits.len() - pushed;
            hits.insert(at, HitRegion { rect: r, action: Action::Down(DownAction::Open(id)), drag: false });
        }
        let (glyph, gc) = match i.stage {
            Stage::Done => (GLYPH_DONE, theme.accent),
            Stage::Failed(_) => (GLYPH_WARN, BAD),
            _ if i.pre.as_ref().is_some_and(Preflight::runnable) => (GLYPH_WARN, WARN),
            Stage::Running | Stage::Queued | Stage::Looking => (GLYPH_DOWNLOAD, theme.accent),
            Stage::Paused => (GLYPH_FILE, theme.subtext),
        };
        p.icon(glyph, RectF { x: r.x + 10.0, y: r.y, w: 24.0, h: r.h }, 16.0, gc);
        let tx = r.x + 42.0;
        let tw = (right - tx - 4.0).max(10.0);
        let name_st = TextStyle { size: 13.0, weight: 600, color: theme.text, ..TextStyle::default() };
        p.text(&i.name(), RectF { x: tx, y: r.y + 7.0, w: tw, h: 18.0 }, &name_st);
        let (words, alarm) = detail(i);
        let color = match i.stage {
            Stage::Failed(_) => BAD,
            _ if alarm => WARN,
            _ => theme.subtext,
        };
        p.text(&words, RectF { x: tx, y: r.y + 25.0, w: tw, h: 16.0 }, &TextStyle { size: 11.5, color, ..TextStyle::default() });
        if matches!(i.stage, Stage::Running | Stage::Paused) {
            let c = if i.stage == Stage::Paused { theme.subtext } else { theme.accent };
            Self::draw_progress(p, RectF { x: tx, y: r.y + r.h - 9.0, w: tw, h: 4.0 }, i, c);
        }
    }

    fn draw_list(&mut self, p: &mut Painter, r: RectF, hits: &mut Vec<HitRegion>) {
        let full = self.items.len() as f32 * (ROW_H + GAP) - GAP;
        self.scroll = self.scroll.min(full - r.h).max(0.0);
        p.push_clip(r);
        let mut mine = Vec::new();
        for (n, i) in self.items.iter().enumerate() {
            let row = RectF { x: r.x, y: r.y + n as f32 * (ROW_H + GAP) - self.scroll, w: r.w, h: ROW_H };
            if row.y + row.h > r.y && row.y < r.y + r.h {
                self.draw_row(p, row, i, &mut mine);
            }
        }
        p.pop_clip();
        // Only what can be seen can be clicked.
        hits.extend(mine.into_iter().filter_map(|h| {
            let top = h.rect.y.max(r.y);
            let low = (h.rect.y + h.rect.h).min(r.y + r.h);
            (low > top).then_some(HitRegion { rect: RectF { y: top, h: low - top, ..h.rect }, ..h })
        }));
    }

    fn type_char(&mut self, c: char) {
        match c {
            '\u{8}' => self.field.back(),
            // Names may have spaces; links never do.
            ' ' if self.renaming.is_some() => self.field.insert(' ', MAX_LINK),
            c if c.is_control() || c.is_whitespace() => {}
            c => self.field.insert(c, MAX_LINK),
        }
        self.trouble = None;
    }

    fn paste(&mut self, hwnd: windows::Win32::Foundation::HWND) -> Option<String> {
        let text = crate::clipboard::watch::read_text(hwnd)?;
        let line = text.lines().map(str::trim).find(|l| !l.is_empty())?.to_string();
        Some(line.chars().take(MAX_LINK).collect())
    }

    /// The clipboard changed: a web link is offered on the island. Copies
    /// from password managers and apps that opt out are never read.
    fn offer(&mut self, hwnd: windows::Win32::Foundation::HWND) {
        if !self.cfg.offer_links || self.open {
            return;
        }
        let Some((crate::clipboard::watch::Captured::Text(text), false)) = crate::clipboard::watch::read(hwnd, false, false) else { return };
        let Some(url) = copied_link(&text) else { return };
        if self.offered.as_deref() == Some(url.as_str()) || self.items.iter().any(|i| i.url == url && !i.stage.finished()) {
            return;
        }
        self.offered = Some(url.clone());
        self.popups.push(PopupKind::Link { url });
    }
}

impl Panel for DownloadsPanel {
    fn id(&self) -> PanelId {
        PanelId::Downloads
    }

    fn on_open(&mut self, ctx: &mut Ctx) {
        self.open = true;
        self.fresh = false;
        self.cfg = ctx.cfg.downloads.clone();
    }

    fn on_close(&mut self, _ctx: &mut Ctx) {
        self.open = false;
        self.field.release();
        self.stop_renaming();
        self.trouble = None;
        self.scroll = 0.0;
    }

    fn draw(&mut self, p: &mut Painter, area: RectF, hits: &mut Vec<HitRegion>) {
        self.draw_bar(p, RectF { h: BAR_H, ..area }, hits);
        let below = RectF { y: area.y + BAR_H + 8.0, h: area.h - BAR_H - 8.0, ..area };
        if self.items.is_empty() {
            let theme = p.theme.clone();
            if let Some(t) = self.trouble {
                p.text(tr(t), RectF { h: HEAD_H, ..below }, &TextStyle { size: 12.0, weight: 600, color: BAD, ..TextStyle::default() });
            }
            let mid = below.y + below.h / 2.0;
            p.icon(GLYPH_DOWNLOAD, RectF { y: mid - 40.0, h: 30.0, ..below }, 24.0, theme.subtext);
            let st = TextStyle { size: 14.0, weight: 600, color: theme.text, align: Align::Center, ..TextStyle::default() };
            p.text(tr("Paste a link to download it"), RectF { y: mid - 4.0, h: 20.0, ..below }, &st);
            let note = tr("Files go to your Downloads folder, over several connections at once");
            p.text(note, RectF { y: mid + 17.0, h: 18.0, ..below }, &TextStyle { size: 12.0, weight: 400, color: theme.subtext, ..st });
            return;
        }
        self.draw_head(p, RectF { h: HEAD_H, ..below }, hits);
        self.draw_list(p, RectF { y: below.y + HEAD_H + 6.0, h: below.h - HEAD_H - 6.0, ..below }, hits);
    }

    fn on_action(&mut self, a: &Action, ctx: &mut Ctx) -> bool {
        let Action::Down(a) = a else { return false };
        self.cfg = ctx.cfg.downloads.clone();
        match a {
            DownAction::Focus => self.field.focus(ctx.hwnd),
            DownAction::Paste => match self.paste(ctx.hwnd) {
                Some(text) => self.add(&text, ctx.tx),
                None => self.trouble = Some(k!("There is no link to paste")),
            },
            DownAction::Add => {
                let text = self.field.text.clone();
                self.add(&text, ctx.tx);
            }
            DownAction::Pause(id) => {
                if let Some(i) = self.get(*id)
                    && i.stage == Stage::Running
                {
                    if let Some(j) = &i.job {
                        j.pause();
                    }
                    i.stage = Stage::Paused;
                    i.halt();
                }
            }
            // Asked for, so it goes on even over the limit of files at once.
            DownAction::Resume(id) => {
                if let Some(i) = self.get(*id)
                    && i.stage == Stage::Paused
                {
                    if let Some(j) = &i.job {
                        j.resume();
                    }
                    i.stage = Stage::Running;
                }
            }
            // Goes on from what is on disk.
            DownAction::Again(id) => {
                let id = *id;
                let Some(i) = self.get(id) else { return true };
                if i.pre.is_some() {
                    i.job = None;
                    i.stage = Stage::Queued;
                } else {
                    i.stage = Stage::Looking;
                    engine::look(id, i.url.clone(), ctx.tx.clone());
                }
            }
            DownAction::Rename(id) => {
                if self.renaming == Some(*id) && !self.field.text.trim().is_empty() {
                    self.rename(*id);
                } else if let Some(name) = self.items.iter().find(|i| i.id == *id).map(Item::name) {
                    self.renaming = Some(*id);
                    self.field.set(name);
                    self.trouble = None;
                    self.field.focus(ctx.hwnd);
                }
            }
            DownAction::Remove(id) => self.remove(*id),
            DownAction::Open(id) => {
                if let Some(i) = self.items.iter().find(|i| i.id == *id && i.stage == Stage::Done) {
                    open_file(&i.dest);
                    ctx.tx.send(AppEvent::CloseIsland);
                }
            }
            // The file is in hand: its row has done its job. The file stays.
            DownAction::Show(id) => {
                if let Some(i) = self.items.iter().find(|i| i.id == *id && i.stage == Stage::Done) {
                    show_in_folder(&i.dest.to_string_lossy());
                    ctx.tx.send(AppEvent::CloseIsland);
                    self.remove(*id);
                }
            }
            DownAction::ClearFinished => self.items.retain(|i| !i.stage.finished()),
        }
        self.pump(ctx.tx);
        true
    }

    fn on_event(&mut self, e: &AppEvent, ctx: &mut Ctx) -> bool {
        if matches!(e, AppEvent::ConfigChanged) {
            self.cfg = ctx.cfg.downloads.clone();
            self.pump(ctx.tx);
            return false;
        }
        if matches!(e, AppEvent::ClipboardChanged) {
            self.cfg = ctx.cfg.downloads.clone();
            self.offer(ctx.hwnd);
            return false;
        }
        let AppEvent::Download(news) = e else { return false };
        match news {
            News::Take(url) => {
                self.offered = Some(url.clone());
                self.add(url, ctx.tx);
            }
            News::Looked { id, answer } => {
                let id = *id;
                match answer {
                    Ok(pre) => {
                        let work = self.place_for(id, &engine::downloads_dir(), &pre.name);
                        let Some(i) = self.get(id) else { return false };
                        if i.stage != Stage::Looking {
                            return false;
                        }
                        // A paste is the go-ahead: it queues at once.
                        i.stage = Stage::Queued;
                        i.total = pre.size;
                        i.pre = Some(pre.clone());
                        if i.work.as_os_str().is_empty() {
                            i.dest = work.clone();
                            i.work = work;
                        }
                    }
                    Err(t) => {
                        let Some(i) = self.get(id) else { return false };
                        i.stage = Stage::Failed(*t);
                    }
                }
            }
            News::Progress { id, got, total, runs } => {
                let Some(i) = self.get(*id) else { return false };
                if i.stage != Stage::Running {
                    return false;
                }
                i.got = *got;
                if *total > 0 {
                    i.total = *total;
                }
                i.runs = runs.clone();
                i.sample(Instant::now());
            }
            News::Done { id, answer } => {
                let open = self.open;
                let Some(i) = self.get(*id) else { return false };
                if i.stage.finished() {
                    return false;
                }
                i.halt();
                i.job = None;
                match answer {
                    Ok(at) => {
                        // A name chosen while it came is given now; if that
                        // fails, it keeps the one it has.
                        let chosen = if i.dest == i.work { at.clone() } else { i.dest.clone() };
                        i.dest = engine::move_to(at, &chosen).unwrap_or_else(|_| at.clone());
                        i.got = i.got.max(i.total);
                        i.stage = Stage::Done;
                        let name = i.dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        self.fresh |= !open;
                        // Seen in the list already when the tab is open.
                        if !open {
                            self.popups.push(PopupKind::Downloaded { name });
                        }
                    }
                    Err(t) => i.stage = Stage::Failed(*t),
                }
            }
        }
        self.pump(ctx.tx);
        true
    }

    fn on_char(&mut self, c: char, ctx: &mut Ctx) -> bool {
        match c {
            '\r' => match self.renaming {
                Some(id) => self.rename(id),
                None => {
                    let text = self.field.text.clone();
                    self.add(&text, ctx.tx);
                    self.pump(ctx.tx);
                }
            },
            // Ctrl+V
            '\u{16}' => {
                if let Some(text) = self.paste(ctx.hwnd) {
                    self.field.set(text);
                    self.trouble = None;
                }
            }
            '\u{1b}' if self.renaming.is_some() => self.stop_renaming(),
            '\u{1b}' if self.field.text.is_empty() => ctx.tx.send(AppEvent::CloseIsland),
            '\u{1b}' => self.field.set(String::new()),
            c => self.type_char(c),
        }
        true
    }

    fn on_key(&mut self, key: VIRTUAL_KEY, _ctx: &mut Ctx) -> bool {
        self.field.active() && self.field.key(key)
    }

    /// A press in the field puts its caret there; the click that follows
    /// gives it the keyboard.
    fn on_press(&mut self, x: f32, y: f32, _ctx: &mut Ctx) -> bool {
        self.field.press(x, y);
        false
    }

    fn holds_open(&self) -> bool {
        self.field.has_keyboard()
    }

    fn on_wheel(&mut self, delta: i32) -> bool {
        self.scroll -= delta as f32 / 120.0 * (ROW_H + GAP);
        true
    }

    fn take_popups(&mut self) -> Vec<PopupKind> {
        std::mem::take(&mut self.popups)
    }

    fn countdown(&self) -> Option<String> {
        let items: Vec<(Stage, u64, u64)> = self.items.iter().map(|i| (i.stage, i.got, i.total)).collect();
        countdown_text(&items)
    }

    fn strip_indicator(&self) -> Option<StripIndicator> {
        self.fresh.then_some(StripIndicator { glyph: GLYPH_DOWNLOAD, color: Rgba(0x2B, 0xE4, 0xEA, 0xFF) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::painter::shot;

    fn item(id: u64, name: &str, stage: Stage, got: u64, total: u64) -> Item {
        let pre = Preflight { url: format!("https://example.com/{name}"), name: name.into(), mime: None, size: total, ranges: true, hls: false };
        // No place on disk: dropping it touches nothing.
        Item { id, url: pre.url.clone(), pre: Some(pre), stage, work: PathBuf::new(), dest: PathBuf::from(name), got, total, runs: Vec::new(), speed: 0.0, sample: None, job: None }
    }

    #[test]
    fn the_closed_island_shows_progress_only_while_files_come() {
        assert_eq!(countdown_text(&[]), None);
        assert_eq!(countdown_text(&[(Stage::Done, 10, 10)]), None);
        assert_eq!(countdown_text(&[(Stage::Paused, 5, 10)]), None);
        assert_eq!(countdown_text(&[(Stage::Running, 25, 100), (Stage::Done, 1, 1)]), Some("\u{2193} 62%".into()));
    }

    #[test]
    fn the_line_under_a_download_says_how_far_and_how_fast() {
        let mut i = item(1, "a.zip", Stage::Running, 50 * 1024 * 1024, 100 * 1024 * 1024);
        i.speed = 5.0 * 1024.0 * 1024.0;
        assert_eq!(detail(&i).0, "50.0 MB of 100 MB · 5.00 MB/s · 10 s left");
        let mut setup = item(2, "setup.exe", Stage::Queued, 0, 3_000_000);
        assert!(detail(&setup).1, "an app is pointed out");
        setup.stage = Stage::Failed(super::super::Trouble::NotFound);
        assert_eq!(detail(&setup), ("The file isn't there".into(), true));
    }

    #[test]
    fn only_a_copied_web_link_is_offered() {
        assert_eq!(copied_link("  https://example.com/a.zip \n"), Some("https://example.com/a.zip".into()));
        assert_eq!(copied_link("example.com/a.zip"), None, "a bare host may be any text");
        assert_eq!(copied_link("https://a.com/x\nhttps://b.com/y"), None);
        assert_eq!(copied_link("see https://a.com"), None);
    }

    #[test]
    fn typing_a_link_skips_spaces_but_a_name_keeps_them() {
        let mut d = DownloadsPanel::default();
        for c in "https://example.com/a b".chars() {
            d.type_char(c);
        }
        assert_eq!(d.field.text, "https://example.com/ab");
        d.type_char('\u{8}');
        assert_eq!(d.field.text, "https://example.com/a");
        d.field.text = "x".repeat(MAX_LINK);
        d.type_char('y');
        assert_eq!(d.field.text.len(), MAX_LINK);
        d.renaming = Some(1);
        d.field.text = "My".into();
        d.type_char(' ');
        d.type_char('f');
        assert_eq!(d.field.text, "My f");
    }

    #[test]
    fn a_rename_while_it_comes_waits_for_the_end() {
        let mut d = DownloadsPanel::default();
        d.items.push(item(1, "D:/nowhere-pixelperch-test/IMG_1.mp4", Stage::Running, 1, 10));
        d.renaming = Some(1);
        d.field.text = "Holiday".into();
        d.rename(1);
        assert_eq!(d.items[0].dest, Path::new("D:/nowhere-pixelperch-test/Holiday.mp4"));
        assert_eq!(d.renaming, None);
        assert!(d.field.text.is_empty());
    }

    fn filled() -> DownloadsPanel {
        let mb = 1024 * 1024;
        let mut film = item(1, "Holiday film 4K.mkv", Stage::Running, 820 * mb, 1900 * mb);
        film.speed = 23.4 * mb as f64;
        film.runs = vec![Run { start: 0, len: 420 * mb }, Run { start: 480 * mb, len: 200 * mb }, Run { start: 900 * mb, len: 100 * mb }, Run { start: 1300 * mb, len: 100 * mb }];
        let mut paused = item(2, "Linux distribution.iso", Stage::Paused, 1200 * mb, 4300 * mb);
        paused.runs = vec![Run { start: 0, len: 1200 * mb }];
        let items = vec![
            item(5, "Setup tool.exe", Stage::Queued, 0, 48 * mb),
            film,
            paused,
            item(3, "Report 2026.pdf", Stage::Done, 3 * mb, 3 * mb),
            item(4, "missing.zip", Stage::Failed(super::super::Trouble::NotFound), 0, 0),
        ];
        DownloadsPanel { items, next_id: 6, ..DownloadsPanel::default() }
    }

    #[test]
    #[ignore = "a picture for the README"]
    fn picture_downloads() {
        let mut d = filled();
        shot::tab(PanelId::Downloads, |p, area, hits| d.draw(p, area, hits));
    }

    /// Its other looks: empty with a link being typed, and a rename.
    #[test]
    #[ignore = "pictures to look at"]
    fn look_downloads() {
        let mut d = DownloadsPanel { field: Field::typed("https://example.com/files/a-very-long-name-of-a-file-to-download.zip"), ..DownloadsPanel::default() };
        shot::tab_as("look-downloads-empty", PanelId::Downloads, |p, area, hits| d.draw(p, area, hits));
        let mut r = filled();
        r.renaming = Some(1);
        r.field = Field::typed("Holiday film");
        // The caret moved back into the name.
        for _ in 0..4 {
            r.field.key(windows::Win32::UI::Input::KeyboardAndMouse::VK_LEFT);
        }
        shot::tab_as("look-downloads-rename", PanelId::Downloads, |p, area, hits| r.draw(p, area, hits));
    }
}
