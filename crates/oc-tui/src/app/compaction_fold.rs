//! The `compaction_fold` experiment (2.6.4, #70462; off unless `experimental.compaction_fold` is `true`): a finished
//! compaction with a summary folds to its one line, `+ Compaction`, which opens it on a click (the line lights up
//! under the mouse). "Toggle compaction summary" acts on the lowest one on screen, High verbosity opens them, and
//! Find opens one for its current match and counts its matches while it is folded.
//!
//! The transcript scrolls from the bottom, so a summary that opens or folds would move what is above the reader.
//! Instead the line at the viewport's top keeps its row: a toggle keeps the reader's place (one that ends the
//! transcript while the reader follows the bottom opens from its start), and a summary that folds around its reader
//! (it completes, verbosity drops, Find moves on, or the reader comes back to the session) leaves them on its line.

use super::App;
use crate::ui::transcript::{self, Entry, FoldCtx, Row};
use crate::ui::text::Click;

/// A fold change about to be drawn: where the reader was and what changed.
pub(super) struct FoldPlan {
    anchor: Option<(Row, usize)>,
    toggle: Option<(String, bool)>,
    /// Compactions folded since the last draw.
    closed: Vec<String>,
    /// Away from the bottom only by the blank rows a short transcript shows anyway (`navigationMessage` without
    /// `navigationSlack`): a toggle on the compaction that ends the transcript ends that navigation.
    filler: bool,
    /// The message the transcript ends with (footers aside), when it is a compaction.
    last: Option<String>,
}

/// The row holding the line `d_top` lines above the end of the transcript (1: the last line), and the line's offset
/// in the row (0: its leading blank, 1: its first line).
fn top_row(cache: &super::tcache::TranscriptCache, d_top: usize) -> Option<(Row, usize)> {
    if d_top == 0 {
        return None;
    }
    for (row, below, span) in cache.rows_from_bottom() {
        if below >= d_top {
            return None;
        }
        if span > 0 && d_top <= below + span {
            return Some((row.clone(), below + span - d_top));
        }
    }
    None
}

impl App {
    /// What folded compactions read this frame, while the experiment is on.
    pub fn fold_ctx(&self) -> Option<FoldCtx> {
        if !self.config.compaction_fold() {
            return None;
        }
        let mut ctx = FoldCtx { found: self.find.as_ref().and_then(|f| f.found.clone()), hover: self.compaction_hover.clone(), ..Default::default() };
        if self.find_pattern().is_some()
            && let Some(f) = &self.find
        {
            for m in &f.list {
                *ctx.matches.entry(m.message_id.clone()).or_default() += 1;
            }
        }
        Some(ctx)
    }

    /// `groupExpanded(id, "compaction")`: Find's message, else the reader's choice, else open at High verbosity.
    pub fn compaction_expanded(&self, sid: &str, id: &str) -> bool {
        if self.find.as_ref().is_some_and(|f| f.found.as_deref() == Some(id)) {
            return true;
        }
        let high = self.config.verbosity() == "high";
        self.views.get(sid).and_then(|v| v.expanded.get(&transcript::compaction_key(id)).copied()).unwrap_or(high)
    }

    /// `compactionFolds`: the experiment is on and the message is a finished compaction with a summary.
    pub fn compaction_folds(&self, sid: &str, id: &str) -> bool {
        self.config.compaction_fold() && self.store.messages(sid).iter().any(|m| m.id == id && transcript::compaction_foldable(m))
    }

    /// `compactionFolded`: it folds and nothing holds it open.
    pub fn compaction_folded(&self, sid: &str, id: &str) -> bool {
        self.compaction_folds(sid, id) && !self.compaction_expanded(sid, id)
    }

    /// The session's folded compactions, in transcript order.
    pub fn folded_compactions(&self, sid: &str) -> Vec<String> {
        if !self.config.compaction_fold() {
            return vec![];
        }
        self.store.messages(sid).iter().filter(|m| transcript::compaction_foldable(m) && !self.compaction_expanded(sid, &m.id)).map(|m| m.id.clone()).collect()
    }

    /// `setGroupExpanded` for a compaction: the reader's choice wins over Find's until Find comes to another match.
    pub fn set_compaction_expanded(&mut self, sid: &str, id: &str, expanded: bool) {
        if let Some(f) = self.find.as_mut()
            && f.found.as_deref() == Some(id)
        {
            f.found = None;
        }
        let v = self.view(sid);
        v.expanded.insert(transcript::compaction_key(id), expanded);
        v.fold_toggle = Some((id.to_string(), expanded));
        self.dirty = true;
    }

    /// A click on a folded compaction's line, or the command: open or close its summary.
    pub fn toggle_compaction(&mut self, sid: &str, id: &str) {
        let expanded = !self.compaction_expanded(sid, id);
        self.set_compaction_expanded(sid, id, expanded);
    }

    /// `shownCompaction`: the lowest compaction on screen with a summary to fold.
    pub fn shown_compaction(&self) -> Option<String> {
        let sid = self.session_id()?;
        if !self.config.compaction_fold() || self.tcache.sid() != sid {
            return None;
        }
        let h = self.transcript_rect.height as usize;
        let (from_bottom, slack) = self.views.get(sid).map(|v| (v.scroll_from_bottom, v.nav_slack)).unwrap_or((0, 0));
        let d_top = (h + from_bottom).saturating_sub(slack);
        let d_bottom = d_top.saturating_sub(h);
        for (row, below, span) in self.tcache.rows_from_bottom() {
            if below >= d_top {
                break;
            }
            // The row's lines (its leading blank aside) reach into the window.
            if span < 2 || below + span - 1 <= d_bottom {
                continue;
            }
            if let Row::Entry(Entry::Message(id)) = row
                && self.compaction_folds(sid, id)
            {
                return Some(id.clone());
            }
        }
        None
    }

    /// The mouse moved: light up the folded compaction line under it. True when that changed.
    pub fn compaction_hover_at(&mut self, x: u16, y: u16) -> bool {
        if !self.config.compaction_fold() && self.compaction_hover.is_none() {
            return false;
        }
        let hit = self.hits.iter().find(|(r, _)| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height);
        let hover = match hit {
            Some((_, Click::ToggleCompaction(id))) => Some(id.clone()),
            _ => None,
        };
        if hover == self.compaction_hover {
            return false;
        }
        self.compaction_hover = hover;
        self.dirty = true;
        true
    }

    /// Before the transcript syncs: whether a compaction folded or opened since the last draw, and where the reader
    /// was then. `None` when nothing moves.
    pub(super) fn fold_plan(&mut self, sid: &str, h: usize) -> Option<FoldPlan> {
        if !self.config.compaction_fold() {
            return None;
        }
        let folded = self.folded_compactions(sid);
        let seeking = self.find.as_ref().is_some_and(|f| f.seek.is_some());
        let same_cache = self.tcache.sid() == sid;
        // Blank rows a transcript shorter than the viewport shows anyway.
        let short = if same_cache && self.tcache.is_complete() { h.saturating_sub(self.tcache.len()) } else { 0 };
        let v = self.view(sid);
        let toggle = v.fold_toggle.take();
        let before = v.folded.replace(folded.clone());
        let changed = before.as_ref().is_some_and(|b| *b != folded);
        if !changed && toggle.is_none() {
            return None;
        }
        let closed: Vec<String> = folded.iter().filter(|id| before.as_ref().is_some_and(|b| !b.contains(id))).cloned().collect();
        let following = v.scroll_from_bottom == 0 && v.nav_slack == 0;
        let filler = v.scroll_from_bottom == 0 && v.nav_slack <= short;
        let d_top = (h + v.scroll_from_bottom).saturating_sub(v.nav_slack);
        let recorded = v.fold_anchor.clone();
        // Find is on its way to another match, and a reader who follows the end stays there.
        if toggle.is_none() && (following || seeking) {
            return None;
        }
        let anchor = if same_cache { top_row(&self.tcache, d_top) } else { recorded };
        let last = if same_cache {
            self.tcache.rows_from_bottom().map(|(row, _, _)| row).find(|row| !matches!(row, Row::Entry(Entry::Footer(_) | Entry::TurnUsage(_)))).and_then(|row| match row {
                Row::Entry(Entry::Message(id)) => Some(id.clone()),
                _ => None,
            })
        } else {
            None
        };
        Some(FoldPlan { anchor, toggle, closed, filler, last })
    }

    /// After the transcript synced with every row rendered: put the reader's line back on its row.
    pub(super) fn fold_apply(&mut self, sid: &str, plan: FoldPlan, h: usize) {
        let target = match &plan.toggle {
            // A compaction that ends the transcript would open off screen while the reader follows the bottom: it
            // opens from its start, and one that closes leaves the reader at the bottom. A toggle there ends a Find or
            // message jump that only left blank rows below a short transcript, as a scroll does.
            Some((id, expanded)) if plan.filler && plan.last.as_deref() == Some(id.as_str()) => {
                let v = self.view(sid);
                v.nav_slack = 0;
                v.nav_message = false;
                v.scroll_from_bottom = 0;
                self.dirty = true;
                self.redraw = true;
                if !expanded {
                    return;
                }
                (Row::Entry(Entry::Message(id.clone())), 1)
            }
            _ => {
                let Some((row, offset)) = plan.anchor else { return };
                // A reader inside a summary that folded goes back to its line.
                let moved = matches!(&row, Row::Entry(Entry::Message(id)) if plan.closed.contains(id) || plan.toggle.as_ref().is_some_and(|(t, _)| t == id));
                if moved && offset >= 2 { (row, 1) } else { (row, offset) }
            }
        };
        let (row, offset) = target;
        let Some((below, span)) = self.tcache.rows_from_bottom().find(|(r, _, _)| **r == row).map(|(_, below, span)| (below, span)) else { return };
        if span == 0 {
            return;
        }
        let d_top = below + span - offset.min(span - 1);
        let v = self.view(sid);
        v.scroll_from_bottom = (d_top + v.nav_slack).saturating_sub(h);
        // "Jump to latest" is laid out before the transcript.
        self.dirty = true;
        self.redraw = true;
    }

    /// After a draw: where the viewport's top line is, for a fold drawn when the cache holds another session.
    pub(super) fn fold_record(&mut self, sid: &str, h: usize) {
        if !self.config.compaction_fold() || self.tcache.sid() != sid {
            return;
        }
        let Some(v) = self.views.get(sid) else { return };
        let d_top = (h + v.scroll_from_bottom).saturating_sub(v.nav_slack);
        let anchor = top_row(&self.tcache, d_top);
        if let Some(v) = self.views.get_mut(sid) {
            v.fold_anchor = anchor;
        }
    }
}
