//! A one-line text field in the island: what is typed, and the keyboard,
//! which it takes when clicked and hands back when done.

use std::cell::RefCell;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{VIRTUAL_KEY, VK_DELETE, VK_END, VK_HOME, VK_LEFT, VK_RIGHT};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SetForegroundWindow};

use crate::layout::RectF;
use crate::ui::painter::{Painter, TextStyle};

pub const MAX_TEXT: usize = 64;
const CARET_H: f32 = 14.0;

/// The keyboard while something in the island is typed into.
#[derive(Default)]
pub struct Keyboard {
    active: bool,
    /// The window that had the keyboard before, and the island's own.
    prev: Option<isize>,
    own: isize,
}

impl Keyboard {
    pub fn active(&self) -> bool {
        self.active
    }

    /// Takes the keyboard for the island's window.
    pub fn focus(&mut self, hwnd: HWND) {
        if self.has_keyboard() {
            return;
        }
        self.active = true;
        self.own = hwnd.0 as isize;
        let prev = unsafe { GetForegroundWindow() };
        if prev != hwnd {
            self.prev = Some(prev.0 as isize);
        }
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
    }

    /// Whether what is typed comes here: the user may have clicked into
    /// another window since.
    pub fn has_keyboard(&self) -> bool {
        self.active && unsafe { GetForegroundWindow() }.0 as isize == self.own
    }

    /// Done, with the keyboard about to go elsewhere by itself.
    pub fn let_go(&mut self) {
        self.active = false;
        self.prev = None;
    }

    /// Gives the keyboard back to the window that had it, unless the user
    /// has already moved on to another.
    pub fn release(&mut self) {
        let ours = self.has_keyboard();
        self.active = false;
        if let Some(h) = self.prev.take().filter(|_| ours) {
            unsafe {
                let _ = SetForegroundWindow(HWND(h as *mut _));
            }
        }
    }

}

#[derive(Default)]
pub struct Field {
    pub text: String,
    keys: Keyboard,
    /// Where typing goes, in characters; `None` is the end, as for a field
    /// whose text is set from outside.
    caret: Option<usize>,
    /// Where each place between characters was last drawn, and the box:
    /// a click is matched against them.
    drawn: RefCell<Drawn>,
    /// Takes clicks and arrows for its caret (`Field::movable`).
    movable: bool,
}

#[derive(Default)]
struct Drawn {
    rect: Option<RectF>,
    places: Vec<f32>,
}

impl Field {
    /// Being typed into, for a picture: without a window.
    #[cfg(test)]
    pub fn typed(text: &str) -> Field {
        Field { text: text.into(), keys: Keyboard { active: true, ..Keyboard::default() }, ..Field::default() }
    }

    /// One whose caret is placed by a click and moved by the arrows.
    pub fn movable() -> Field {
        Field { movable: true, ..Field::default() }
    }

    /// Puts `text` in, the caret at its end.
    pub fn set(&mut self, text: String) {
        self.text = text;
        self.caret = None;
    }

    /// The caret, in characters from the start.
    pub fn caret(&self) -> usize {
        let len = self.text.chars().count();
        self.caret.map_or(len, |c| c.min(len))
    }

    /// Puts `c` where the caret is (no control characters), unless the
    /// text already has `most` characters.
    pub fn insert(&mut self, c: char, most: usize) {
        if c.is_control() || self.text.chars().count() >= most {
            return;
        }
        let at = self.caret();
        self.text.insert(byte_at(&self.text, at), c);
        self.caret = Some(at + 1);
    }

    /// Backspace: the character before the caret goes.
    pub fn back(&mut self) {
        let at = self.caret();
        if at > 0 {
            self.text.remove(byte_at(&self.text, at - 1));
            self.caret = Some(at - 1);
        }
    }

    /// Moves the caret, or deletes after it, for the keys that do that;
    /// false for any other key.
    pub fn key(&mut self, key: VIRTUAL_KEY) -> bool {
        let len = self.text.chars().count();
        let at = self.caret();
        let to = match key {
            VK_LEFT => at.saturating_sub(1),
            VK_RIGHT => (at + 1).min(len),
            VK_HOME => 0,
            VK_END => len,
            VK_DELETE => {
                if at < len {
                    self.text.remove(byte_at(&self.text, at));
                }
                at
            }
            _ => return false,
        };
        self.caret = Some(to);
        true
    }

    /// A press at `x`, `y`: inside the box, the caret goes to the nearest
    /// place between characters. False when it was outside.
    pub fn press(&mut self, x: f32, y: f32) -> bool {
        let to = {
            let drawn = self.drawn.borrow();
            if !drawn.rect.is_some_and(|r| r.contains(x, y)) {
                return false;
            }
            nearest(&drawn.places, x).unwrap_or(0)
        };
        self.caret = Some(to);
        true
    }

    pub fn active(&self) -> bool {
        self.keys.active()
    }

    pub fn focus(&mut self, hwnd: HWND) {
        self.keys.focus(hwnd);
    }

    pub fn has_keyboard(&self) -> bool {
        self.keys.has_keyboard()
    }

    pub fn let_go(&mut self) {
        self.keys.let_go();
    }

    pub fn release(&mut self) {
        self.keys.release();
    }

    pub fn type_char(&mut self, c: char) {
        self.text = edited(&self.text, c);
    }

    /// The text (or `hint` while empty and unused) in `r`, with a caret.
    pub fn draw(&self, p: &mut Painter, r: RectF, hint: &str, size: f32) {
        let hinting = self.text.is_empty() && !self.active();
        let (text, color) = if hinting { (hint, p.theme.subtext) } else { (self.text.as_str(), p.theme.text) };
        let st = TextStyle { size, color, ..TextStyle::default() };
        let tw = p.text_width(text, &st).ceil();
        // Only a field whose caret was moved measures every place.
        let at = if hinting { 0 } else { self.caret() };
        let caret_w = match self.caret {
            Some(_) if !hinting => p.text_width(&self.text[..byte_at(&self.text, at)], &st).ceil(),
            _ if hinting => 0.0,
            _ => tw,
        };
        // Too long while typing: the caret stays in sight, at the end at first.
        let over = if self.active() { (caret_w + 3.0 - r.w).max(0.0) } else { 0.0 };
        if over > 0.0 {
            p.push_clip(r);
            p.text(text, RectF { x: r.x - over, w: tw + 2.0, ..r }, &st);
            p.pop_clip();
        } else {
            p.text(text, r, &st);
        }
        if self.movable {
            let mut drawn = self.drawn.borrow_mut();
            drawn.rect = Some(r);
            drawn.places = if hinting { vec![r.x] } else { places(p, &self.text, &st, r.x - over) };
        }
        if self.active() {
            // A drawn caret, centred in the box (a typed "|" sits low).
            let x = caret_x(r.x, r.w, caret_w - over);
            let caret = RectF { x, y: r.y + (r.h - CARET_H) / 2.0, w: 1.5, h: CARET_H };
            let c = p.theme.text;
            p.round_rect(caret, 0.75, c);
        }
    }
}

/// `text` after typing `c` (Backspace deletes, Esc clears; other control
/// characters are ignored). At most `MAX_TEXT` characters.
fn edited(text: &str, c: char) -> String {
    match c {
        '\u{8}' => {
            let mut s = text.to_string();
            s.pop();
            s
        }
        '\u{1b}' => String::new(),
        c if c.is_control() || text.chars().count() >= MAX_TEXT => text.to_string(),
        c => format!("{text}{c}"),
    }
}

/// The byte where character `at` starts (the end past the last).
fn byte_at(text: &str, at: usize) -> usize {
    text.char_indices().nth(at).map_or(text.len(), |(b, _)| b)
}

/// Where each place between characters of `text` is, drawn from `x`.
/// Long text (a link) is measured every few characters and filled in
/// between, as measuring each one would cost too much.
fn places(p: &mut Painter, text: &str, st: &TextStyle, x: f32) -> Vec<f32> {
    let ends: Vec<usize> = text.char_indices().map(|(b, _)| b).skip(1).chain(std::iter::once(text.len())).collect();
    let step = (ends.len() / 96).max(1);
    let mut out = vec![x];
    let mut last = (0usize, 0.0f32);
    for (i, end) in ends.iter().enumerate() {
        let n = i + 1;
        if n % step == 0 || n == ends.len() {
            let w = p.text_width(&text[..*end], st);
            let (from, at) = last;
            for k in from + 1..=n {
                out.push(x + at + (w - at) * (k - from) as f32 / (n - from) as f32);
            }
            last = (n, w);
        }
    }
    out
}

/// The place nearest to `x`.
fn nearest(places: &[f32], x: f32) -> Option<usize> {
    places.iter().enumerate().min_by(|a, b| (a.1 - x).abs().total_cmp(&(b.1 - x).abs())).map(|(i, _)| i)
}

/// Where the caret goes: just after the typed text, never past the field's end.
fn caret_x(field_x: f32, field_w: f32, text_w: f32) -> f32 {
    field_x + text_w.min(field_w - 2.0) + 1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caret_sits_after_the_text_and_never_past_the_field() {
        assert_eq!(caret_x(100.0, 80.0, 0.0), 101.0);
        assert_eq!(caret_x(100.0, 80.0, 30.0), 131.0);
        assert_eq!(caret_x(100.0, 80.0, 500.0), 179.0);
    }

    #[test]
    fn the_caret_moves_and_typing_goes_where_it_is() {
        let mut f = Field::default();
        f.set("héllo".into());
        assert_eq!(f.caret(), 5, "at the end at first");
        assert!(f.key(VK_HOME) && f.key(VK_RIGHT) && f.key(VK_RIGHT));
        f.insert('X', 64);
        assert_eq!((f.text.as_str(), f.caret()), ("héXllo", 3));
        f.back();
        f.back();
        assert_eq!((f.text.as_str(), f.caret()), ("hllo", 1));
        assert!(f.key(VK_DELETE));
        assert_eq!((f.text.as_str(), f.caret()), ("hlo", 1));
        assert!(f.key(VK_LEFT) && f.key(VK_LEFT));
        assert_eq!(f.caret(), 0, "never before the start");
        assert!(f.key(VK_END) && f.key(VK_RIGHT));
        assert_eq!(f.caret(), 3, "never past the end");
        f.insert('!', 3);
        assert_eq!(f.text, "hlo", "full");
        assert!(!f.key(VIRTUAL_KEY(0x41)));
        f.text = "set from outside, shorter".into();
        f.text.truncate(2);
        assert_eq!(f.caret(), 2);
    }

    #[test]
    fn a_click_finds_the_nearest_place() {
        let places = [10.0, 17.0, 25.0, 31.0];
        assert_eq!(nearest(&places, 0.0), Some(0));
        assert_eq!(nearest(&places, 22.0), Some(2));
        assert_eq!(nearest(&places, 99.0), Some(3));
        assert_eq!(nearest(&[], 5.0), None);
    }

    #[test]
    fn typing_edits_the_text() {
        assert_eq!(edited("ab", 'c'), "abc");
        assert_eq!(edited("abc", '\u{8}'), "ab");
        assert_eq!(edited("", '\u{8}'), "");
        assert_eq!(edited("abc", '\u{1b}'), "");
        assert_eq!(edited("ab", '\r'), "ab");
        assert_eq!(edited("ab", 'é'), "abé");
        let long = "x".repeat(MAX_TEXT);
        assert_eq!(edited(&long, 'y'), long);
    }
}
