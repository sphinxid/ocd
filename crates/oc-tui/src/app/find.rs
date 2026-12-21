//! Find in session (`routes/session/index.tsx` and `find-view.tsx`, the `session-find` experiment, 2.4.3): `/find`,
//! `<leader>f` or `super+f` open a bar in the prompt's place (the prompt keeps its draft underneath). Typing searches
//! the loaded prompts, assistant text and compaction summaries; `enter`/`↓` go to the next match, `shift+enter`/`↑`
//! to the previous one, and `esc` closes the bar. The current match is centred in the transcript.
//!
//! A new query selects the first match; a selected match that goes away falls back to it. Parts count the matches
//! they show once they render (see [`crate::ui::find`]), which can change the current match without a key press:
//! the transcript then follows it.

use super::App;
use crate::keymap::Stroke;
use crate::theme::Theme;
use crate::ui::find::{FindCtx, FindMatch, FindPattern, find_matches, find_pattern};
use crate::ui::text::*;
use crate::util::locale::{self, width as sw};
use ratatui::style::Style;

/// The open bar.
#[derive(Clone, Debug, Default)]
pub struct FindState {
    pub query: String,
    /// Byte offset of the cursor in `query`.
    pub cursor: usize,
    /// The match the user moved to (`findSelected`), if any.
    pub selected: Option<FindMatch>,
    /// Every match as of the last transcript sync, and the current one's index in it.
    pub list: Vec<FindMatch>,
    pub index: usize,
    /// The current match the transcript paints (`findCurrent`).
    pub current: Option<FindMatch>,
    /// The match a reveal waits for (`findSeek`), and whether the next sync reveals whatever is current.
    pub seek: Option<FindMatch>,
    pub reveal: bool,
    /// The message of the match last revealed (`foundMessage`): a folded compaction shows its summary for it
    /// (`compaction_fold`), until the reader toggles it or Find moves to another message.
    pub found: Option<String>,
}

impl FindState {
    fn pattern(&self) -> Option<FindPattern> {
        find_pattern(&self.query)
    }
}

impl App {
    /// `findEnabled() && !!prompt()`: the experiment is on and the session shows its prompt (a permission, form,
    /// composer or missing location replaces it).
    pub fn find_available(&self) -> bool {
        self.config.session_find()
            && self.session_id().is_some()
            && !self.composer_open()
            && self.active_permission().is_none()
            && self.active_form().is_none()
            && self.location_missing().is_none()
    }

    /// `session.find`: open the bar, or keep it (the field keeps the focus).
    pub fn find_open(&mut self) {
        self.dialogs.clear();
        if self.find.is_none() {
            self.find = Some(FindState::default());
        }
        self.dirty = true;
    }

    /// Close the bar; the prompt comes back with its draft. A summary that only Find held open stays open, so its
    /// match stays on screen.
    pub fn find_close(&mut self) {
        if let Some(f) = self.find.take() {
            if let (Some(found), Some(sid)) = (f.found, self.session_id().map(str::to_string))
                && self.compaction_folded(&sid, &found)
            {
                self.view(&sid).expanded.insert(crate::ui::transcript::compaction_key(&found), true);
            }
            self.dirty = true;
            self.redraw = true;
        }
    }

    /// `findActivePattern`: the pattern while the bar is open with a query.
    pub fn find_pattern(&self) -> Option<FindPattern> {
        self.find.as_ref().and_then(|f| f.pattern())
    }

    /// What the transcript renderers paint with, while a query is active.
    pub fn find_ctx(&self) -> Option<FindCtx> {
        let f = self.find.as_ref()?;
        Some(FindCtx::new(f.pattern()?, f.current.clone(), self.theme().find))
    }

    /// The pattern's source and the current match, as rows depend on them.
    pub(super) fn find_dep(&self) -> Option<(String, Option<FindMatch>)> {
        let f = self.find.as_ref()?;
        Some((f.pattern()?.source, f.current.clone()))
    }

    /// `searchFind`: a new pattern selects its first match; whitespace or case changes keep the current one.
    pub fn find_search(&mut self, value: String) {
        let Some(f) = self.find.as_mut() else { return };
        let previous = f.pattern().map(|p| p.source);
        f.query = value;
        f.cursor = f.cursor.min(f.query.len());
        if f.pattern().map(|p| p.source) == previous {
            return;
        }
        f.selected = None;
        f.current = None;
        f.found = None;
        f.list.clear();
        f.index = 0;
        f.reveal = true;
        self.dirty = true;
    }

    /// `moveFind`: the next or previous match, wrapping around.
    pub fn find_move(&mut self, delta: isize) {
        let Some(f) = self.find.as_mut() else { return };
        if f.list.is_empty() {
            return;
        }
        let n = f.list.len() as isize;
        let next = f.list[((f.index as isize + delta + n) % n) as usize].clone();
        f.index = ((f.index as isize + delta + n) % n) as usize;
        f.selected = Some(next.clone());
        f.current = Some(next.clone());
        f.found = Some(next.message_id.clone());
        f.seek = Some(next);
        f.reveal = false;
        self.dirty = true;
    }

    /// After the transcript synced: count the matches, follow the current one and centre a match being revealed.
    pub(super) fn find_after_sync(&mut self, sid: &str) {
        let Some(pattern) = self.find_pattern() else { return };
        let parts = self.tcache.find_parts(self.store.messages(sid));
        let list = find_matches(&parts.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(), Some(&pattern), |part| {
            parts.iter().find(|(p, _)| p.message_id == part.message_id && p.part_id == part.part_id).and_then(|(_, shown)| *shown)
        });
        let Some(f) = self.find.as_mut() else { return };
        let index = f.selected.as_ref().and_then(|s| list.iter().position(|m| m == s)).unwrap_or(0);
        let current = list.get(index).cloned();
        // The counter is laid out before the transcript syncs: a change draws again.
        let mut dirty = f.list != list || f.index != index;
        f.list = list;
        f.index = index;
        if current != f.current {
            // Parts recount once they render: follow the match that is now current.
            if !f.reveal && current.is_some() && current != f.seek {
                f.seek = current.clone();
                f.found = current.as_ref().map(|m| m.message_id.clone());
            }
            f.current = current;
            dirty = true;
        }
        if f.reveal {
            f.reveal = false;
            f.seek = f.current.clone();
            let found = f.current.as_ref().map(|m| m.message_id.clone());
            // A summary that opens for its match lays out again.
            dirty |= found != f.found;
            f.found = found;
        }
        let seek = f.seek.clone();
        let ready = seek.is_some() && f.current == seek;
        self.dirty |= dirty;
        self.redraw |= dirty;
        let Some(seek) = seek.filter(|_| ready && self.tcache.is_complete()) else { return };
        // Where the match's block painted it; until then, bring its part on screen.
        if let Some(line) = self.tcache.find_line(&seek) {
            if let Some(f) = self.find.as_mut() {
                f.seek = None;
            }
            self.find_center(sid, line);
            return;
        }
        if let Some(line) = self.tcache.part_line(&seek.message_id, &seek.part_id) {
            let h = self.transcript_rect.height as usize;
            let total = self.tcache.len();
            let from_bottom = self.views.get(sid).map(|v| v.scroll_from_bottom).unwrap_or(0);
            let top = total.saturating_sub(h).saturating_sub(from_bottom);
            if !(line >= top && line < top + h) {
                self.find_center(sid, line);
            }
        }
    }

    /// `centerFind`: put transcript line `line` in the middle of the viewport, as far as the transcript reaches.
    fn find_center(&mut self, sid: &str, line: usize) {
        let h = self.transcript_rect.height as usize;
        let lines = self.tcache.len();
        let top = line.saturating_sub(h / 2).min(lines.saturating_sub(h));
        // `alignMessage`: navigation slack below a transcript shorter than the window, so "Jump to latest" shows.
        let slack = (top + h).saturating_sub(lines);
        let v = self.view(sid);
        v.nav_slack = slack;
        v.nav_message = true;
        v.scroll_from_bottom = (lines + slack - h) - top;
        self.dirty = true;
        self.redraw = true;
    }

    /// Keys while the bar is open (the `find` keymap mode and the field's own editing keys). False for a key the bar
    /// leaves to the global bindings.
    pub(super) fn find_key(&mut self, s: &Stroke) -> bool {
        let Some((mut query, mut cursor)) = self.find.as_ref().map(|f| (f.query.clone(), f.cursor)) else { return false };
        let plain = !(s.ctrl || s.meta || s.super_ || s.hyper);
        match s.name.as_str() {
            "return" | "kpenter" | "enter" if plain && s.shift => self.find_move(-1),
            "return" | "kpenter" | "enter" | "down" if plain && !s.shift => self.find_move(1),
            "up" if plain && !s.shift => self.find_move(-1),
            "escape" if plain => self.find_close(),
            _ => {
                if !edit_line(&mut query, &mut cursor, s) {
                    return false;
                }
                self.find_search(query);
                if let Some(f) = self.find.as_mut() {
                    f.cursor = cursor.min(f.query.len());
                }
                self.dirty = true;
            }
        }
        true
    }

    /// Text pasted while the bar is open goes into its field without its newlines (OpenTUI's `Input`).
    pub(super) fn find_paste(&mut self, text: &str) {
        let Some(f) = self.find.as_ref() else { return };
        let line = text.replace(['\r', '\n'], "");
        let mut query = f.query.clone();
        query.insert_str(f.cursor, &line);
        let cursor = f.cursor + line.len();
        self.find_search(query);
        if let Some(f) = self.find.as_mut() {
            f.cursor = cursor;
        }
    }

    /// `FindBar`: the bar in the prompt's shape. The query on the input row, the counter where the agent and model go
    /// and the keys in the footer. Returns the lines and the cursor.
    pub(super) fn find_lines(&self, t: &Theme, width: usize) -> (Vec<SLine>, Option<(u16, u16)>) {
        let f = self.find.clone().unwrap_or_default();
        let term_w = self.size.0 as usize;
        let background = t.dec(t.background.raised.base);
        let bg = background.tui();
        let padx = if term_w < 44 { 1 } else { 2 };
        let inner = width.saturating_sub(1 + padx * 2).max(1);
        let bar = Seg::new("┃", Style::default().fg(t.border.tui()).bg(t.background.base.tui_or_reset()));
        let line = |segs: Vec<Seg>| {
            let mut l = vec![bar.clone()];
            l.extend(segs);
            SLine::new(l).with_bg(Some(bg))
        };
        let mut out = vec![line(vec![])];
        let cursor = if f.query.is_empty() {
            out.push(line(vec![pad(padx), Seg::new(locale::take_width("Find in session...", inner), fg(t.text.muted))]));
            Some(((1 + padx) as u16, 1))
        } else {
            // The field scrolls to keep the cursor in view.
            let before = sw(&f.query[..f.cursor]);
            let skip = before.saturating_sub(inner.saturating_sub(1));
            let mut shown = String::new();
            let mut at = 0;
            for c in f.query.chars() {
                let w = sw(&c.to_string());
                if at >= skip {
                    shown.push(c);
                }
                at += w;
            }
            out.push(line(vec![pad(padx), Seg::new(locale::take_width(&shown, inner), fg(t.text.base))]));
            Some(((1 + padx + (before - skip).min(inner)) as u16, 1))
        };
        out.push(line(vec![]));
        let mut counter = vec![pad(padx), Seg::new("Find", fg(t.text.base))];
        if !f.query.is_empty() {
            let count = if f.list.is_empty() { "No matches".to_string() } else { format!("{} of {}", f.index + 1, f.list.len()) };
            counter.push(Seg::new(format!(" · {count}"), fg(t.text.muted)));
        }
        out.push(line(clip(&counter, inner + padx)));
        // The cap: `╹` then `▀` in the bar's background.
        let cap = if background.a != 0 { "▀" } else { " " };
        out.push(SLine::new(vec![
            Seg::new(if background.a != 0 { "╹" } else { " " }, fg(t.border)),
            Seg::new(cap.repeat(width.saturating_sub(1)), fg(background)),
        ]));
        // The keys, where the prompt's footer shows its shortcuts (gap 2, flush right).
        let mut keys: Vec<Vec<Seg>> = Vec::new();
        if term_w >= 50 {
            keys.push(vec![Seg::new("enter ", fg(t.text.base)), Seg::new("next", fg(t.text.muted))]);
            keys.push(vec![Seg::new("shift+enter ", fg(t.text.base)), Seg::new("previous", fg(t.text.muted))]);
        }
        keys.push(vec![Seg::new("esc ", fg(t.text.base)), Seg::new("close", fg(t.text.muted))]);
        let mut footer: Vec<Seg> = Vec::new();
        for (i, k) in keys.into_iter().enumerate() {
            if i > 0 {
                footer.push(pad(2));
            }
            footer.extend(k);
        }
        let used: usize = footer.iter().map(|s| s.width()).sum();
        let mut row = vec![pad(width.saturating_sub(used))];
        row.extend(footer);
        out.push(SLine::new(row));
        (out, cursor)
    }
}

fn pad(n: usize) -> Seg {
    Seg::new(" ".repeat(n), Style::default())
}

/// A single-line text field's editing keys (OpenTUI's `InputRenderable` defaults). False for a key it ignores.
fn edit_line(text: &mut String, cursor: &mut usize, s: &Stroke) -> bool {
    let prev = |t: &str, c: usize| t[..c].char_indices().last().map(|(i, _)| i).unwrap_or(0);
    let next = |t: &str, c: usize| t[c..].char_indices().nth(1).map(|(i, _)| c + i).unwrap_or(t.len());
    let word_back = |t: &str, c: usize| {
        let head = t[..c].trim_end();
        head.char_indices().rev().find(|(_, ch)| ch.is_whitespace()).map(|(i, ch)| i + ch.len_utf8()).unwrap_or(0)
    };
    let word_forward = |t: &str, c: usize| {
        let tail = &t[c..];
        let start = tail.len() - tail.trim_start().len();
        tail[start..].char_indices().find(|(_, ch)| ch.is_whitespace()).map(|(i, _)| c + start + i).unwrap_or(t.len())
    };
    let alt = s.meta;
    match s.name.as_str() {
        "backspace" if s.ctrl || alt => {
            let to = word_back(text, *cursor);
            text.replace_range(to..*cursor, "");
            *cursor = to;
        }
        "backspace" => {
            if *cursor > 0 {
                let to = prev(text, *cursor);
                text.replace_range(to..*cursor, "");
                *cursor = to;
            }
        }
        "delete" if s.ctrl || alt => {
            let to = word_forward(text, *cursor);
            text.replace_range(*cursor..to, "");
        }
        "delete" | "d" if s.name == "delete" || s.ctrl => {
            if *cursor < text.len() {
                let to = next(text, *cursor);
                text.replace_range(*cursor..to, "");
            }
        }
        "left" if s.ctrl || alt => *cursor = word_back(text, *cursor),
        "right" if s.ctrl || alt => *cursor = word_forward(text, *cursor),
        "left" | "b" if s.name == "left" || s.ctrl => *cursor = prev(text, *cursor),
        "right" | "f" if s.name == "right" || s.ctrl => *cursor = next(text, *cursor),
        "home" | "kphome" => *cursor = 0,
        "end" | "kpend" => *cursor = text.len(),
        "a" if s.ctrl => *cursor = 0,
        "e" if s.ctrl => *cursor = text.len(),
        "u" if s.ctrl => {
            text.replace_range(..*cursor, "");
            *cursor = 0;
        }
        "k" if s.ctrl => text.truncate(*cursor),
        "w" if s.ctrl => {
            let to = word_back(text, *cursor);
            text.replace_range(to..*cursor, "");
            *cursor = to;
        }
        _ => {
            let Some(c) = s.is_char() else { return false };
            if s.hyper {
                return false;
            }
            text.insert(*cursor, c);
            *cursor += c.len_utf8();
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::edit_line;
    use crate::keymap::Stroke;

    #[test]
    fn edits_one_line() {
        let (mut text, mut cursor) = (String::new(), 0);
        for c in "needle in".chars() {
            assert!(edit_line(&mut text, &mut cursor, &Stroke::key(&c.to_string().replace(' ', "space"))));
        }
        assert_eq!((text.as_str(), cursor), ("needle in", 9));
        edit_line(&mut text, &mut cursor, &Stroke::ctrl("w"));
        assert_eq!((text.as_str(), cursor), ("needle ", 7));
        edit_line(&mut text, &mut cursor, &Stroke::key("backspace"));
        edit_line(&mut text, &mut cursor, &Stroke::key("home"));
        edit_line(&mut text, &mut cursor, &Stroke::key("delete"));
        assert_eq!((text.as_str(), cursor), ("eedle", 0));
        edit_line(&mut text, &mut cursor, &Stroke::ctrl("e"));
        edit_line(&mut text, &mut cursor, &Stroke::key("left"));
        edit_line(&mut text, &mut cursor, &Stroke::ctrl("k"));
        assert_eq!((text.as_str(), cursor), ("eedl", 4));
        assert!(!edit_line(&mut text, &mut cursor, &Stroke::ctrl("x")));
        assert!(!edit_line(&mut text, &mut cursor, &Stroke::key("tab")));
    }
}
