//! Undo, revert and queued undo give the prompt back (2.2.5, the on-by-default part of #60116):
//! `prompt/restore.ts` (`usePromptRestore`), `component/prompt/draft-stash.ts` (`appendToSessionPrompt`),
//! `prompt/history.tsx` (`appendPrompt`), and the `session.undo`, Revert (`dialog-message.tsx`) and
//! `queued_prompt.undo` handlers of `routes/session/index.tsx`.
//!
//! The whole projected prompt comes back (text, files, agents, skills; pasted ranges are dropped), after
//! anything already in the session's composer, or in its stashed draft when another session is routed. Files the
//! server kept as `media:` refs (`experimental.media_blob`) are read back into `data:` URIs first
//! (`App::restore_prompt`, `app/media.rs`).

use super::{App, Toast};
use crate::api::types::Message;
use crate::state::PromptInfo;
use serde_json::{Value, json};

/// `measureEditText`: the composer offset just after `text` (graphemes by display width, a newline counts 1).
pub fn measure_edit_text(text: &str) -> usize {
    crate::util::locale::graphemes(text).into_iter().map(|g| if g == "\n" { 1 } else { crate::util::locale::width(g) }).sum()
}

fn shifted(items: &[Value], by: f64) -> Vec<Value> {
    items
        .iter()
        .map(|item| {
            let mut item = item.clone();
            if by != 0.0
                && let Some(m) = item.get_mut("mention").filter(|m| m.is_object())
            {
                for k in ["start", "end"] {
                    if let Some(n) = m.get(k).and_then(|n| n.as_f64()) {
                        m[k] = json!(n + by);
                    }
                }
            }
            item
        })
        .collect()
}

/// `appendPrompt`: `following` after `prompt` and a blank line (`"\n\n"`, only when `prompt` has text). The new
/// prompt's mentions and pasted ranges move by the width of what precedes them; the existing ones keep theirs.
pub fn append_prompt(prompt: &PromptInfo, following: &PromptInfo) -> PromptInfo {
    let text = if prompt.text.is_empty() { String::new() } else { format!("{}\n\n", prompt.text) };
    let offset = measure_edit_text(&text) as f64;
    let join = |a: &[Value], b: &[Value]| -> Vec<Value> {
        let mut out = shifted(a, 0.0);
        out.extend(shifted(b, offset));
        out
    };
    let mut pasted = prompt.pasted.clone();
    pasted.extend(following.pasted.iter().map(|p| {
        let mut p = p.clone();
        p.source.start += offset;
        p.source.end += offset;
        p
    }));
    PromptInfo {
        text: text + &following.text,
        files: join(&prompt.files, &following.files),
        agents: join(&prompt.agents, &following.agents),
        skills: Some(join(prompt.skills.as_deref().unwrap_or_default(), following.skills.as_deref().unwrap_or_default())),
        pasted,
        mode: None,
    }
}

/// `promptOffsetIndex`: the byte index of the last grapheme boundary of `text` whose composer offset is at most
/// `offset`.
pub fn offset_index(text: &str, offset: usize) -> usize {
    let mut at = 0;
    let mut cells = 0;
    for g in crate::util::locale::graphemes(text) {
        cells += if g == "\n" { 1 } else { crate::util::locale::width(g) };
        if cells > offset {
            break;
        }
        at += g.len();
    }
    at
}

/// `removePrompt` (2.4.5, #68098): take back a prompt an undo or revert appended at byte `at`, leaving anything typed
/// after it. Only text still where `append_prompt` put it is removed, so an edited prompt is left alone. The blank
/// line before it goes too (a blank line rejoins the text on both sides); chips and pasted text inside the removed
/// range go with it, and later ranges shift left.
pub fn remove_prompt(prompt: &PromptInfo, removed: &PromptInfo, at: usize) -> PromptInfo {
    let end = at + removed.text.len();
    if removed.text.is_empty() || prompt.text.get(at..end) != Some(removed.text.as_str()) {
        return prompt.clone();
    }
    let start = if at >= 2 && prompt.text.get(at - 2..at) == Some("\n\n") { at - 2 } else { at };
    let (prefix, suffix) = (&prompt.text[..start], &prompt.text[end..]);
    let joiner = if !prefix.is_empty() && !suffix.is_empty() && !prefix.ends_with('\n') && !suffix.starts_with('\n') { "\n\n" } else { "" };
    let text = format!("{prefix}{joiner}{suffix}");
    let from = measure_edit_text(prefix);
    let to = measure_edit_text(&prompt.text[..end]);
    let moved = |offset: usize| {
        let old = offset_index(&prompt.text, offset);
        let index = (start + joiner.len() + old.saturating_sub(end)).min(text.len());
        measure_edit_text(text.get(..index).unwrap_or(&text))
    };
    // A range that overlaps the removed prompt belongs to it; one after it moves by the same edit.
    let shift = |s: usize, e: usize| -> Option<(usize, usize)> {
        if s < to && e > from {
            return None;
        }
        if s < from {
            return Some((s, e));
        }
        Some((moved(s), moved(e)))
    };
    let mentions = |items: &[Value]| -> Vec<Value> {
        items
            .iter()
            .filter_map(|item| {
                let Some(m) = item.get("mention").filter(|m| m.is_object()) else { return Some(item.clone()) };
                let n = |k: &str| m.get(k).and_then(Value::as_f64).unwrap_or(0.0) as usize;
                let (old_s, old_e) = (n("start"), n("end"));
                let (s, e) = shift(old_s, old_e)?;
                let mut item = item.clone();
                if (s, e) != (old_s, old_e) {
                    item["mention"]["start"] = json!(s);
                    item["mention"]["end"] = json!(e);
                }
                Some(item)
            })
            .collect()
    };
    let (files, agents, skills) = (mentions(&prompt.files), mentions(&prompt.agents), prompt.skills.as_deref().map(mentions));
    let pasted = prompt
            .pasted
            .iter()
            .filter_map(|p| {
                let (s, e) = shift(p.source.start as usize, p.source.end as usize)?;
                let mut p = p.clone();
                if (s, e) != (p.source.start as usize, p.source.end as usize) {
                    p.source.start = s as f64;
                    p.source.end = e as f64;
                }
                Some(p)
            })
            .collect();
    PromptInfo { text, files, agents, skills, pasted, mode: prompt.mode.clone() }
}

/// `usePromptRestore`: a sent prompt as the composer edits it (`projectedPromptInput`, pasted ranges dropped, mention
/// ranges in cells).
pub fn restored_prompt(m: &Message) -> PromptInfo {
    let mut p = super::go_upsell::projected_prompt(m);
    p.pasted.clear();
    mentions_to_cells(&mut p);
    p
}

/// `promptMentionsToCells` (2.4.1): the web composer stores mention ranges as string (UTF-16) indexes and the TUI as
/// cells; the two differ after a tab or a wide character. A range that does not cover its text in cells but does as
/// string indexes is converted to cells.
pub fn mentions_to_cells(p: &mut PromptInfo) {
    let units: Vec<u16> = p.text.encode_utf16().collect();
    let slice = |a: usize, b: usize| (a <= b && b <= units.len()).then(|| String::from_utf16_lossy(&units[a..b]));
    let cells = |index: usize| slice(0, index.min(units.len())).map(|s| measure_edit_text(&s)).unwrap_or(0);
    let convert = |item: &mut Value| {
        let Some(m) = item.get_mut("mention").filter(|m| m.is_object()) else { return };
        let Some(text) = m.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string) else { return };
        let (Some(start), Some(end)) = (m.get("start").and_then(Value::as_u64), m.get("end").and_then(Value::as_u64)) else { return };
        let (start, end) = (start as usize, end as usize);
        if slice(start, end).as_deref() != Some(text.as_str()) {
            return;
        }
        let needle: Vec<u16> = text.encode_utf16().collect();
        let in_cells = (0..units.len().saturating_sub(needle.len()) + 1).filter(|at| units[*at..].starts_with(&needle)).any(|at| cells(at) == start);
        if in_cells {
            return;
        }
        m["start"] = json!(cells(start));
        m["end"] = json!(cells(end));
    };
    p.files.iter_mut().for_each(convert);
    p.agents.iter_mut().for_each(convert);
    if let Some(skills) = p.skills.as_mut() {
        skills.iter_mut().for_each(convert);
    }
}

impl App {
    /// `appendToSessionPrompt`: append to the session's composer when its view is the routed one (normal mode),
    /// else to its stashed draft (the cursor at the end). Returns whether it wrote to the composer. Where it went is
    /// recorded so a redo can take it back (2.4.5), unless `redoable` is false: a restore that commits its revert or
    /// never staged one.
    pub fn append_to_session_prompt(&mut self, sid: &str, prompt: &PromptInfo, redoable: bool) -> bool {
        let routed = self.session_id() == Some(sid);
        let before = if routed { Some(self.editor.info()) } else { self.drafts.remove(sid) };
        let at = before.as_ref().map_or(0, |b| if b.text.is_empty() { 0 } else { b.text.len() + 2 });
        let next = match &before {
            Some(b) => append_prompt(b, prompt),
            None => prompt.clone(),
        };
        if redoable {
            self.restored_prompts.entry(sid.to_string()).or_default().push((prompt.clone(), at));
        }
        if routed {
            self.history.reset();
            self.set_editor(&next);
            self.editor.shell = false;
            self.dirty = true;
            return true;
        }
        self.drafts.insert(sid.to_string(), next);
        false
    }

    /// `forgetRestoredSessionPrompt`: a submit or clear already took the restored text back.
    pub fn forget_restored_prompt(&mut self, sid: Option<&str>) {
        if let Some(sid) = sid {
            self.restored_prompts.remove(sid);
        }
    }

    /// `clearRestoredSessionPrompt`: a redo takes back the prompts the undo or revert restored, newest first,
    /// leaving text typed after them, from the routed composer or else the session's stashed draft.
    pub fn clear_restored_prompt(&mut self, sid: &str) {
        let Some(entries) = self.restored_prompts.remove(sid) else { return };
        let clear = |current: &PromptInfo| entries.iter().rev().fold(current.clone(), |p, (removed, at)| remove_prompt(&p, removed, *at));
        if self.session_id() == Some(sid) {
            let current = self.editor.info();
            let next = clear(&current);
            if next != current {
                self.history.reset();
                self.set_editor(&next);
                self.dirty = true;
            }
            return;
        }
        if let Some(draft) = self.drafts.remove(sid) {
            let next = clear(&draft);
            self.drafts.insert(sid.to_string(), next);
        }
    }

    /// `/redo` and the revert banner's redo: clear the revert, then take back the prompt the undo restored.
    pub fn redo(&mut self, sid: String) {
        let c = self.client.clone();
        let s2 = sid.clone();
        self.spawn(async move { c.revert_clear(&s2).await }, move |app, r| match r {
            Ok(()) => app.clear_restored_prompt(&sid),
            Err(e) => app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000)),
        });
    }

    /// `undoPending`: cancel a pending inbox prompt and give it back. Single-flight per inbox item
    /// (`runPendingAction`). The cancel releases blobs nothing else references, so media refs load into the draft
    /// first; a failed read toasts `error` (`(title, duration)`) and cancels nothing. `done` runs only once the
    /// prompt is back, with whether the composer took it.
    fn undo_pending(
        &mut self,
        sid: &str,
        inbox: &str,
        message: Message,
        failure: &'static str,
        error: (Option<&'static str>, Option<u64>),
        done: impl FnOnce(&mut App, bool) + Send + 'static,
    ) {
        if !self.pending_actions.insert(inbox.to_string()) {
            return;
        }
        let (sid, inbox) = (sid.to_string(), inbox.to_string());
        self.restore_prompt(&message, true, move |app, r| match r {
            Ok(prompt) => app.cancel_pending(sid, inbox, prompt, failure, done),
            Err(e) => {
                app.pending_actions.remove(&inbox);
                let mut toast = Toast::new("error", crate::api::error_message(&e));
                if let Some(title) = error.0 {
                    toast = toast.title(title);
                }
                if let Some(ms) = error.1 {
                    toast = toast.duration(ms);
                }
                app.toast(toast);
            }
        });
    }

    fn cancel_pending(&mut self, sid: String, inbox: String, prompt: PromptInfo, failure: &'static str, done: impl FnOnce(&mut App, bool) + Send + 'static) {
        let c = self.client.clone();
        let (s2, i2) = (sid.clone(), inbox.clone());
        self.spawn(async move { c.inbox_cancel(&s2, &i2).await }, move |app, r| {
            app.pending_actions.remove(&inbox);
            match r {
                Ok(()) => {
                    let composer = app.append_to_session_prompt(&sid, &prompt, false);
                    done(app, composer);
                }
                Err(e) => {
                    app.toast(Toast::new("error", crate::api::error_message(&e)).title(format!("Failed to {failure} pending prompt")));
                }
            }
        });
    }

    /// `session.undo`: the last user message before the revert boundary with text. A pending delivery is
    /// cancelled; otherwise the session is interrupted, waited for and reverted to it. Then its prompt comes back.
    pub fn undo(&mut self) {
        let Some(sid) = self.session_id().map(|s| s.to_string()) else { return };
        let boundary = self.session().and_then(|s| s.revert.as_ref().map(|r| r.message_id.clone()));
        let list = self.store.messages(&sid);
        let end = boundary.and_then(|b| list.iter().position(|m| m.id == b)).unwrap_or(list.len());
        let target = list[..end].iter().rev().find(|m| m.kind == "user" && !m.text_str().trim().is_empty()).cloned();
        let Some(target) = target else {
            self.toast(Toast::new("error", "Nothing to undo").duration(3000));
            self.dialogs.clear();
            return;
        };
        let pending = self.store.pending.get(&sid).is_some_and(|p| p.iter().any(|i| i.kind == "user" && i.id == target.id));
        if pending {
            let id = target.id.clone();
            self.undo_pending(&sid, &id, target, "delete", (None, Some(5000)), |_, _| {});
        } else {
            let mid = target.id.clone();
            self.restore_prompt(&target, true, move |app, r| {
                let restored = match r {
                    Ok(p) => p,
                    Err(e) => return app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000)),
                };
                let c = app.client.clone();
                let s2 = sid.clone();
                app.spawn(
                    async move {
                        c.interrupt(&s2, false).await?;
                        c.wait(&s2).await?;
                        c.revert_stage(&s2, &mid).await
                    },
                    move |app, r| match r {
                        Ok(_) => {
                            app.append_to_session_prompt(&sid, &restored, true);
                        }
                        Err(e) => app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000)),
                    },
                );
            });
        }
        self.dialogs.clear();
    }

    /// The prompt's `interrupt` (2.4.3, #65505): interrupting before the model has answered with text or a tool call
    /// takes the prompt back, as `/undo` does, since the likeliest reason to stop that early is to reword it. A draft
    /// or a pending prompt means the user has moved on, so those keep the plain interrupt. A repeated press finds the
    /// execution already stopping and reports nothing interrupted.
    pub fn interrupt_session(&mut self, sid: String) {
        let take_back = self.editor.text.trim().is_empty() && self.store.pending.get(&sid).is_none_or(|p| p.is_empty());
        let c = self.client.clone();
        let s2 = sid.clone();
        let error = |app: &mut App, e: anyhow::Error| app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000));
        self.spawn(
            async move {
                let interrupted = c.interrupt(&s2, true).await?;
                if !take_back || !interrupted {
                    return Ok(false);
                }
                c.wait(&s2).await?;
                Ok(true)
            },
            move |app, r| match r {
                Ok(true) => app.take_back_interrupted(sid),
                Ok(false) => {}
                Err(e) => error(app, e),
            },
        );
    }

    /// The last user prompt, back in the composer, when the run just stopped had answered it with neither text nor
    /// a tool call. The revert keeps the files (the model called no tool, so a change is the user's own edit) and is
    /// committed at once: nothing of an answer is lost, so no "reverted" notice is left to redo from.
    fn take_back_interrupted(&mut self, sid: String) {
        let messages = self.store.messages(&sid);
        let Some(index) = messages.iter().rposition(|m| m.kind == "user") else { return };
        // A shell command, a compaction and a synthetic prompt each start a run of their own, so the one just
        // stopped wasn't this prompt's.
        let answered = messages[index + 1..].iter().any(|m| match m.kind.as_str() {
            "shell" | "compaction" | "synthetic" => true,
            "assistant" => m.content.iter().any(|c| match c {
                crate::api::types::Content::Tool(_) => true,
                crate::api::types::Content::Text { text, .. } => !text.trim().is_empty(),
                _ => false,
            }),
            _ => false,
        });
        if answered {
            return;
        }
        let message = messages[index].clone();
        let mid = message.id.clone();
        self.restore_prompt(&message, true, move |app, r| {
            let restored = match r {
                Ok(p) => p,
                Err(e) => return app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000)),
            };
            let c = app.client.clone();
            let s2 = sid.clone();
            app.spawn(
                async move {
                    c.revert_stage_with(&s2, &mid, Some(false)).await?;
                    c.revert_commit(&s2).await
                },
                move |app, r| match r {
                    Ok(()) => {
                        app.append_to_session_prompt(&sid, &restored, false);
                    }
                    Err(e) => app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000)),
                },
            );
        });
    }

    /// Revert (`DialogMessage`): stage the revert first; the composer changes only once it is staged, so a failed
    /// revert leaves the draft alone.
    pub fn revert_message(&mut self, sid: &str, mid: &str) {
        let message = self.store.messages(sid).iter().find(|m| m.id == mid && m.kind == "user").cloned();
        let (sid, mid) = (sid.to_string(), mid.to_string());
        let stage = move |app: &mut App, restored: Option<PromptInfo>| {
            let c = app.client.clone();
            let s2 = sid.clone();
            app.spawn(async move { c.revert_stage(&s2, &mid).await }, move |app, r| match r {
                Ok(_) => {
                    if let Some(p) = restored {
                        app.append_to_session_prompt(&sid, &p, true);
                    }
                }
                Err(e) => app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000)),
            });
        };
        match message {
            Some(message) => self.restore_prompt(&message, true, move |app, r| match r {
                Ok(p) => stage(app, Some(p)),
                Err(e) => app.toast(Toast::new("error", crate::api::error_message(&e)).duration(5000)),
            }),
            None => stage(self, None),
        }
        self.dialogs.clear();
    }

    /// `queued_prompt.undo`: take a queued prompt back into the composer (not while a shell command is typed).
    pub fn undo_queued(&mut self, inbox: &str) {
        let Some(sid) = self.session_id().map(|s| s.to_string()) else { return };
        let Some(queued) = self.queued_prompts().into_iter().find(|i| i.id == inbox) else { return };
        if self.editor.shell && !self.editor.text.is_empty() {
            self.toast(Toast::new("error", "Leave shell mode before undoing a queued prompt"));
            return;
        }
        let mut payload = queued.payload.as_object().cloned().unwrap_or_default();
        payload.insert("id".into(), json!(queued.id));
        payload.insert("type".into(), json!("user"));
        payload.insert("time".into(), json!({ "created": queued.time.created }));
        let message = Message::from_value(Value::Object(payload)).unwrap_or_else(|| {
            let mut m = Message::from_value(json!({ "id": queued.id, "type": "user", "time": { "created": 0 }, "text": "" })).expect("user message");
            m.text = Some(queued.payload.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string());
            m
        });
        self.undo_pending(&sid, inbox, message, "undo", (Some("Failed to undo pending prompt"), None), |app, _composer| {
            app.dialogs.clear();
            app.right_focus = false;
            app.dirty = true;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{PastedSource, PastedText};

    fn info(text: &str) -> PromptInfo {
        let mut p = PromptInfo::empty();
        p.text = text.into();
        p
    }

    // history.test (appendPrompt): the second prompt's mentions and pasted ranges move past the first and the
    // blank line; the first keeps its own.
    #[test]
    fn appends_after_a_blank_line_and_shifts_the_new_ranges() {
        let mut a = info("fix @a.ts");
        a.files.push(json!({ "uri": "file:///w/a.ts", "name": "a.ts", "mention": { "start": 4, "end": 9, "text": "@a.ts" } }));
        let mut b = info("see @b.ts 漢");
        b.files.push(json!({ "uri": "file:///w/b.ts", "name": "b.ts", "mention": { "start": 4, "end": 9, "text": "@b.ts" } }));
        b.agents.push(json!({ "name": "explore", "mention": { "start": 0, "end": 3, "text": "see" } }));
        b.pasted.push(PastedText { text: "x".into(), source: PastedSource { start: 10.0, end: 12.0, text: "漢".into() } });
        let out = append_prompt(&a, &b);
        assert_eq!(out.text, "fix @a.ts\n\nsee @b.ts 漢");
        assert_eq!(out.files[0]["mention"], json!({ "start": 4, "end": 9, "text": "@a.ts" }));
        assert_eq!(out.files[1]["mention"], json!({ "start": 15.0, "end": 20.0, "text": "@b.ts" }));
        assert_eq!(out.agents[0]["mention"]["start"], json!(11.0));
        assert_eq!((out.pasted[0].source.start, out.pasted[0].source.end), (21.0, 23.0));
        assert_eq!(out.mode, None);
        // An empty composer takes the prompt as it is.
        let out = append_prompt(&PromptInfo::empty(), &b);
        assert_eq!(out.text, b.text);
        assert_eq!(out.files[0]["mention"], json!({ "start": 4, "end": 9, "text": "@b.ts" }));
        // Wide characters count by display width.
        assert_eq!(measure_edit_text("漢字\n\n"), 6);
    }

    /// `mention.test.ts` "promptMentionsToCells": a web composer's string-index range becomes cells; a range already
    /// in cells, or one that does not cover its text, stays.
    #[test]
    fn web_mention_ranges_become_cells() {
        let mut p = PromptInfo { text: "中文 @a.ts and \t@b.ts".into(), ..Default::default() };
        p.files = vec![json!({"mention": {"start": 3, "end": 8, "text": "@a.ts"}}), json!({"mention": {"start": 14, "end": 19, "text": "@b.ts"}})];
        p.agents = vec![json!({"mention": {"start": 5, "end": 10, "text": "@a.ts"}}), json!({"mention": {"start": 0, "end": 2, "text": "@x"}})];
        mentions_to_cells(&mut p);
        let at = |v: &Value| (v["mention"]["start"].as_u64().unwrap(), v["mention"]["end"].as_u64().unwrap());
        assert_eq!(at(&p.files[0]), (5, 10));
        let tab = measure_edit_text("中文 @a.ts and \t") as u64;
        assert_eq!(at(&p.files[1]), (tab, tab + 5));
        assert_eq!(at(&p.agents[0]), (5, 10));
        assert_eq!(at(&p.agents[1]), (0, 2));
    }
}
