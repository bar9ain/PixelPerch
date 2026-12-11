//! The Downloads tab: a field for the link, and the list of downloads with
//! their bars (one stripe per connection), speed and time left. Downloads
//! go on while the island is closed; it then shows how far they are.

use std::path::{Path, PathBuf};
use std::time::Instant;

use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, w};

use super::engine::{self, Job};
use super::{MAX_LINK, News, Part, Preflight, Stage, Trouble, free_place, left_text, link, list_progress, name_from_url, partial_of, size_text, to_start};
use crate::config::Rgba;
use crate::events::{AppEvent, EventSender};
use crate::i18n::{tr, trf};
use crate::layout::RectF;
use crate::panels::{Ctx, Panel, PanelId, StripIndicator};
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
    /// Fetch one that was asked about.
    Confirm(u64),
    Pause(u64),
    Resume(u64),
    Again(u64),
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
    dest: PathBuf,
    got: u64,
    total: u64,
    parts: Vec<Part>,
    /// Bytes a second, smoothed; 0 unless running.
    speed: f64,
    sample: Option<(Instant, u64)>,
    job: Option<Job>,
}

impl Item {
    fn name(&self) -> String {
        match (&self.pre, self.stage) {
            (_, Stage::Done) => self.dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            (Some(p), _) => p.name.clone(),
            (None, _) => name_from_url(&self.url),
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
    /// the parts arrive in bursts.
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

/// The line under a download's name.
fn detail(i: &Item) -> (String, bool) {
    let of = |got: u64, total: u64| if total > 0 { trf("{} of {}", &[&size_text(got), &size_text(total)]) } else { size_text(got) };
    match i.stage {
        Stage::Looking => (tr("Looking at the link…").into(), false),
        Stage::Asking => {
            let pre = i.pre.as_ref();
            let kind = pre.map_or("File", |p| p.kind());
            let size = pre.filter(|p| p.size > 0).map_or_else(|| tr("Unknown size").to_string(), |p| size_text(p.size));
            let mut s = format!("{} · {size}", tr(kind));
            if pre.is_some_and(Preflight::runnable) {
                s = format!("{s} · {}", tr("An app: only if you trust where it is from"));
            } else if pre.is_some_and(|p| p.size >= super::LARGE) {
                s = format!("{s} · {}", tr("A large file"));
            }
            (s, pre.is_some_and(Preflight::runnable))
        }
        Stage::Queued => (tr("Waiting").into(), false),
        Stage::Running if i.speed > 0.0 => {
            let mut s = format!("{} · {}/s", of(i.got, i.total), size_text(i.speed as u64));
            if i.total > i.got {
                s = format!("{s} · {}", trf("{} left", &[&left_text((i.total - i.got) as f64 / i.speed)]));
            }
            (s, false)
        }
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

#[derive(Default)]
pub struct DownloadsPanel {
    items: Vec<Item>,
    field: Field,
    next_id: u64,
    /// One finished while the tab wasn't looked at.
    fresh: bool,
    open: bool,
    trouble: Option<&'static str>,
    scroll: f32,
    tx: Option<EventSender>,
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
    pub fn new(tx: &EventSender) -> Self {
        Self { tx: Some(tx.clone()), next_id: 1, ..Self::default() }
    }

    fn get(&mut self, id: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    fn add(&mut self, typed: &str, tx: &EventSender) {
        let Some(url) = link(typed) else {
            self.trouble = Some(Trouble::BadLink.words());
            return;
        };
        self.trouble = None;
        self.field.text.clear();
        let id = self.next_id;
        self.next_id += 1;
        let item = Item { id, url: url.clone(), pre: None, stage: Stage::Looking, dest: PathBuf::new(), got: 0, total: 0, parts: Vec::new(), speed: 0.0, sample: None, job: None };
        self.items.insert(0, item);
        self.scroll = 0.0;
        engine::look(id, url, tx.clone());
    }

    /// A place in the Downloads folder that no file and no other download has.
    fn place_for(&self, id: u64, name: &str) -> PathBuf {
        let theirs: Vec<&PathBuf> = self.items.iter().filter(|i| i.id != id && !i.stage.finished()).map(|i| &i.dest).collect();
        free_place(&engine::downloads_dir(), name, |p| p.exists() || partial_of(p).exists() || theirs.contains(&&p.to_path_buf()))
    }

    /// Starts what may start now.
    fn pump(&mut self, tx: &EventSender) {
        let stages: Vec<Stage> = self.items.iter().map(|i| i.stage).collect();
        for n in to_start(&stages) {
            let i = &mut self.items[n];
            let Some(pre) = i.pre.clone() else { continue };
            i.got = 0;
            i.total = pre.size;
            i.parts.clear();
            i.halt();
            i.stage = Stage::Running;
            i.job = Some(Job::start(i.id, &pre, i.dest.clone(), tx.clone()));
        }
    }

    /// Out of the list; an unfinished one stops and its file goes (`Drop`).
    fn remove(&mut self, id: u64) {
        self.items.retain(|i| i.id != id);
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
        pill(p, tr("Download"), !self.field.text.trim().is_empty(), DownAction::Add);
        pill(p, tr("Paste"), false, DownAction::Paste);
        let field = RectF { w: right - r.x, ..r };
        p.round_rect(field, field.h / 2.0, faint(theme.text, if self.field.active() { 0x20 } else { 0x14 }));
        p.icon(GLYPH_LINK, RectF { x: field.x + 10.0, w: 20.0, ..field }, 14.0, theme.subtext);
        self.field.draw(p, RectF { x: field.x + 36.0, w: field.w - 48.0, ..field }, tr("Paste or type a link"), 13.5);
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

    /// The bar under a download: one stripe per connection when there are several.
    fn draw_progress(p: &mut Painter, r: RectF, i: &Item, c: Rgba) {
        if i.parts.is_empty() || i.stage == Stage::Done {
            p.progress(r, i.progress(), c);
            return;
        }
        p.round_rect(r, r.h / 2.0, faint(c, c.3 / 4));
        let total = i.total.max(1) as f32;
        p.push_clip(r);
        for part in &i.parts {
            let x = r.x + r.w * part.start as f32 / total;
            let w = r.w * part.done.min(part.len) as f32 / total;
            if w > 0.0 {
                p.round_rect(RectF { x, w: w.max(r.h), ..r }, r.h / 2.0, c);
            }
        }
        p.pop_clip();
    }

    fn draw_row(&self, p: &mut Painter, r: RectF, i: &Item, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        p.round_rect(r, RADIUS, faint(theme.text, 0x12));
        let id = i.id;
        // Buttons from the right.
        let mut right = r.x + r.w - 10.0;
        let mut button = |p: &mut Painter, glyph: char, a: DownAction| {
            let b = RectF { x: right - BUTTON, y: r.y + (r.h - BUTTON) / 2.0, w: BUTTON, h: BUTTON };
            p.round_rect(b, BUTTON / 2.0, faint(theme.text, 0x1C));
            p.icon(glyph, b, 11.0, theme.text);
            hits.push(HitRegion { rect: b, action: Action::Down(a), drag: false });
            right = b.x - GAP;
        };
        let pill_st = TextStyle { size: 12.0, weight: 600, color: theme.text, align: Align::Center, ..TextStyle::default() };
        let mut row_action = None;
        match i.stage {
            Stage::Asking => {
                for (label, on, a) in [(tr("Cancel"), false, DownAction::Remove(id)), (tr("Download"), true, DownAction::Confirm(id))] {
                    let tw = p.text_width(label, &pill_st).ceil() + 1.0;
                    let b = RectF { x: right - tw - 24.0, y: r.y + (r.h - BUTTON) / 2.0, w: tw + 24.0, h: BUTTON };
                    p.round_rect(b, b.h / 2.0, if on { faint(theme.accent, 0x55) } else { faint(theme.text, 0x1C) });
                    p.text(label, b, &pill_st);
                    hits.push(HitRegion { rect: b, action: Action::Down(a), drag: false });
                    right = b.x - GAP;
                }
            }
            Stage::Running => {
                button(p, GLYPH_REMOVE, DownAction::Remove(id));
                button(p, GLYPH_PAUSE, DownAction::Pause(id));
            }
            Stage::Paused => {
                button(p, GLYPH_REMOVE, DownAction::Remove(id));
                button(p, GLYPH_PLAY, DownAction::Resume(id));
            }
            Stage::Done => {
                button(p, GLYPH_REMOVE, DownAction::Remove(id));
                button(p, GLYPH_FOLDER, DownAction::Show(id));
                row_action = Some(DownAction::Open(id));
            }
            Stage::Failed(_) => {
                button(p, GLYPH_REMOVE, DownAction::Remove(id));
                button(p, GLYPH_AGAIN, DownAction::Again(id));
            }
            Stage::Looking | Stage::Queued => button(p, GLYPH_REMOVE, DownAction::Remove(id)),
        }
        if let Some(a) = row_action {
            // Under the buttons: they are pushed later and win.
            hits.insert(hits.len().saturating_sub(2), HitRegion { rect: r, action: Action::Down(a), drag: false });
        }
        let (glyph, gc) = match i.stage {
            Stage::Done => (GLYPH_DONE, theme.accent),
            Stage::Failed(_) => (GLYPH_WARN, BAD),
            Stage::Asking if i.pre.as_ref().is_some_and(Preflight::runnable) => (GLYPH_WARN, WARN),
            Stage::Running | Stage::Queued | Stage::Looking => (GLYPH_DOWNLOAD, theme.accent),
            _ => (GLYPH_FILE, theme.subtext),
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
            '\u{8}' => {
                self.field.text.pop();
            }
            c if c.is_control() || c.is_whitespace() => {}
            c if self.field.text.len() < MAX_LINK => self.field.text.push(c),
            _ => {}
        }
        self.trouble = None;
    }

    fn paste(&mut self, ctx: &mut Ctx) -> Option<String> {
        let text = crate::clipboard::watch::read_text(ctx.hwnd)?;
        let line = text.lines().map(str::trim).find(|l| !l.is_empty())?.to_string();
        Some(line.chars().take(MAX_LINK).collect())
    }
}

impl Drop for Item {
    /// Removed, or the tab was switched off: an unfinished file goes too.
    fn drop(&mut self) {
        if let Some(job) = &self.job
            && !self.stage.finished()
        {
            job.cancel();
        }
    }
}

impl Panel for DownloadsPanel {
    fn id(&self) -> PanelId {
        PanelId::Downloads
    }

    fn on_open(&mut self, ctx: &mut Ctx) {
        self.open = true;
        self.fresh = false;
        if self.tx.is_none() {
            self.tx = Some(ctx.tx.clone());
        }
    }

    fn on_close(&mut self, _ctx: &mut Ctx) {
        self.open = false;
        self.field.release();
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
        match a {
            DownAction::Focus => self.field.focus(ctx.hwnd),
            DownAction::Paste => match self.paste(ctx) {
                Some(text) => self.add(&text, ctx.tx),
                None => self.trouble = Some(k!("There is no link to paste")),
            },
            DownAction::Add => {
                let text = self.field.text.clone();
                self.add(&text, ctx.tx);
            }
            DownAction::Confirm(id) => {
                if let Some(i) = self.get(*id)
                    && i.stage == Stage::Asking
                {
                    i.stage = Stage::Queued;
                }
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
            // Asked for, so it goes on even when two others run: waiting
            // instead would lose what has come.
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
            DownAction::Again(id) => {
                let id = *id;
                let Some(i) = self.items.iter().find(|i| i.id == id) else { return true };
                match i.pre.clone() {
                    Some(pre) => {
                        let dest = self.place_for(id, &pre.name);
                        if let Some(i) = self.get(id) {
                            i.dest = dest;
                            i.job = None;
                            i.stage = Stage::Queued;
                        }
                    }
                    None => {
                        let url = i.url.clone();
                        if let Some(i) = self.get(id) {
                            i.stage = Stage::Looking;
                        }
                        engine::look(id, url, ctx.tx.clone());
                    }
                }
            }
            DownAction::Remove(id) => self.remove(*id),
            DownAction::Open(id) => {
                if let Some(i) = self.items.iter().find(|i| i.id == *id && i.stage == Stage::Done) {
                    open_file(&i.dest);
                    ctx.tx.send(AppEvent::CloseIsland);
                }
            }
            DownAction::Show(id) => {
                if let Some(i) = self.items.iter().find(|i| i.id == *id && i.stage == Stage::Done) {
                    show_in_folder(&i.dest.to_string_lossy());
                    ctx.tx.send(AppEvent::CloseIsland);
                }
            }
            DownAction::ClearFinished => self.items.retain(|i| !i.stage.finished()),
        }
        self.pump(ctx.tx);
        true
    }

    fn on_event(&mut self, e: &AppEvent, ctx: &mut Ctx) -> bool {
        let AppEvent::Download(news) = e else { return false };
        match news {
            News::Looked { id, answer } => {
                let id = *id;
                match answer {
                    Ok(pre) => {
                        let dest = self.place_for(id, &pre.name);
                        let Some(i) = self.get(id) else { return false };
                        if i.stage != Stage::Looking {
                            return false;
                        }
                        i.stage = if pre.needs_asking() { Stage::Asking } else { Stage::Queued };
                        i.total = pre.size;
                        i.pre = Some(pre.clone());
                        i.dest = dest;
                    }
                    Err(t) => {
                        let Some(i) = self.get(id) else { return false };
                        i.stage = Stage::Failed(*t);
                    }
                }
            }
            News::Progress { id, got, total, parts } => {
                let Some(i) = self.get(*id) else { return false };
                if !matches!(i.stage, Stage::Running | Stage::Paused) {
                    return false;
                }
                i.got = *got;
                if *total > 0 {
                    i.total = *total;
                }
                i.parts = parts.clone();
                if i.stage == Stage::Running {
                    i.sample(Instant::now());
                }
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
                    Ok(path) => {
                        i.dest = path.clone();
                        i.got = i.got.max(i.total);
                        i.stage = Stage::Done;
                        self.fresh |= !open;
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
            '\r' => {
                let text = self.field.text.clone();
                self.add(&text, ctx.tx);
                self.pump(ctx.tx);
            }
            // Ctrl+V
            '\u{16}' => {
                if let Some(text) = self.paste(ctx) {
                    self.field.text = text;
                    self.trouble = None;
                }
            }
            '\u{1b}' if self.field.text.is_empty() => ctx.tx.send(AppEvent::CloseIsland),
            '\u{1b}' => self.field.text.clear(),
            c => self.type_char(c),
        }
        true
    }

    fn on_key(&mut self, _key: VIRTUAL_KEY, _ctx: &mut Ctx) -> bool {
        false
    }

    fn holds_open(&self) -> bool {
        self.field.has_keyboard()
    }

    fn on_wheel(&mut self, delta: i32) -> bool {
        self.scroll -= delta as f32 / 120.0 * (ROW_H + GAP);
        true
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
        let pre = Preflight { url: format!("https://example.com/{name}"), name: name.into(), mime: None, size: total, ranges: true };
        Item { id, url: pre.url.clone(), pre: Some(pre), stage, dest: PathBuf::from(format!("D:/Downloads/{name}")), got, total, parts: Vec::new(), speed: 0.0, sample: None, job: None }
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
        let mut setup = item(2, "setup.exe", Stage::Asking, 0, 3_000_000);
        assert!(detail(&setup).1, "an app is pointed out");
        setup.stage = Stage::Failed(Trouble::NotFound);
        assert_eq!(detail(&setup), ("The file isn't there".into(), true));
    }

    #[test]
    fn typing_a_link_keeps_it_whole_and_skips_spaces() {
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
    }

    fn filled() -> DownloadsPanel {
        let mb = 1024 * 1024;
        let mut film = item(1, "Holiday film 4K.mkv", Stage::Running, 820 * mb, 1900 * mb);
        film.speed = 23.4 * mb as f64;
        let seg = 1900 * mb / 6;
        film.parts = (0..6).map(|n| Part { start: n * seg, len: seg, done: [seg, seg * 3 / 4, seg / 2, seg / 3, seg / 2, seg / 5][n as usize] }).collect();
        let mut paused = item(2, "Linux distribution.iso", Stage::Paused, 1200 * mb, 4300 * mb);
        paused.parts = vec![Part { start: 0, len: 2150 * mb, done: 700 * mb }, Part { start: 2150 * mb, len: 2150 * mb, done: 500 * mb }];
        let items = vec![
            item(5, "Setup tool.exe", Stage::Asking, 0, 48 * mb),
            film,
            paused,
            item(3, "Report 2026.pdf", Stage::Done, 3 * mb, 3 * mb),
            item(4, "missing.zip", Stage::Failed(Trouble::NotFound), 0, 0),
        ];
        DownloadsPanel { items, next_id: 6, ..DownloadsPanel::default() }
    }

    #[test]
    #[ignore = "a picture for the README"]
    fn picture_downloads() {
        let mut d = filled();
        shot::tab(PanelId::Downloads, |p, area, hits| d.draw(p, area, hits));
    }

    /// Its other looks: empty with a link being typed.
    #[test]
    #[ignore = "pictures to look at"]
    fn look_downloads() {
        let mut d = DownloadsPanel { field: Field::typed("https://example.com/files/a-very-long-name-of-a-file-to-download.zip"), ..DownloadsPanel::default() };
        shot::tab_as("look-downloads-empty", PanelId::Downloads, |p, area, hits| d.draw(p, area, hits));
    }
}
