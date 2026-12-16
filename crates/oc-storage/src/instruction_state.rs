//! The stored side of `core/session/instruction-state.ts` (2.5.1, #69000): the state at any message, and the
//! epoch a fork or a committed revert starts from.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};

/// `Instruction.removed`: a delta entry for a source that no longer applies.
const REMOVED: &str = "removed";

/// The instruction state the model was given through a message (`InstructionState.at`).
#[derive(Debug, Clone, PartialEq)]
pub struct At {
    pub epoch_start: i64,
    pub through_seq: i64,
    pub initial: Map<String, Value>,
    pub current: Map<String, Value>,
}

struct Row {
    epoch_start: i64,
    through_seq: i64,
    initial: Map<String, Value>,
    current: Map<String, Value>,
}

fn find(c: &Connection, session: &str) -> anyhow::Result<Option<Row>> {
    let row: Option<(i64, i64, String, String)> = c
        .query_row(
            "SELECT epoch_start, through_seq, initial_values, current_values FROM instruction_state WHERE session_id = ?",
            [session],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    Ok(row.map(|(epoch_start, through_seq, initial, current)| Row {
        epoch_start,
        through_seq,
        initial: serde_json::from_str(&initial).unwrap_or_default(),
        current: serde_json::from_str(&current).unwrap_or_default(),
    }))
}

/// `Instructions.Delta`: every value an `Instruction.Hash` (64 lowercase hex digits) or `"removed"`.
fn decode_delta(v: Option<&Value>) -> Option<&Map<String, Value>> {
    let delta = v?.as_object()?;
    let valid = |s: &str| s == REMOVED || (s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    delta.values().all(|v| v.as_str().is_some_and(valid)).then_some(delta)
}

/// `Instructions.applyHashDelta`.
pub fn apply_hash_delta(values: &Map<String, Value>, delta: &Map<String, Value>) -> Map<String, Value> {
    let mut out = values.clone();
    for (k, v) in delta {
        if v.as_str() == Some(REMOVED) {
            out.shift_remove(k);
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// `InstructionState.at`: the state the model was given through message `seq`, the epoch baseline plus the deltas
/// of the update notices up to it. `None` when `seq` is before the epoch start or a notice predates recorded deltas.
pub fn at(c: &Connection, session: &str, seq: i64) -> anyhow::Result<Option<At>> {
    let Some(state) = find(c, session)? else { return Ok(None) };
    if seq < state.epoch_start {
        return Ok(None);
    }
    if seq >= state.through_seq {
        return Ok(Some(At {
            epoch_start: state.epoch_start,
            through_seq: state.through_seq,
            initial: state.initial,
            current: state.current,
        }));
    }
    let notices: Vec<(i64, String)> = {
        let mut s = c.prepare(
            "SELECT seq, data FROM session_message WHERE session_id = ? AND type = 'system' AND seq >= ? AND seq <= ?
             AND json_extract(data, '$.metadata.notice') = 'instructions' ORDER BY seq ASC",
        )?;
        let rows = s.query_map(params![session, state.epoch_start, seq], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut current = state.initial.clone();
    for (_, data) in &notices {
        let data: Value = serde_json::from_str(data).unwrap_or(Value::Null);
        let Some(delta) = decode_delta(data.get("metadata").and_then(|m| m.get("instructionDelta"))) else {
            return Ok(None);
        };
        current = apply_hash_delta(&current, delta);
    }
    Ok(Some(At {
        epoch_start: state.epoch_start,
        through_seq: notices.last().map(|(s, _)| *s).unwrap_or(state.epoch_start),
        initial: state.initial,
        current,
    }))
}

/// `InstructionState.initialize`: starts an epoch at `seq` with `values` as its baseline, already advanced to
/// `folded` (through seq, current values) when given.
pub fn initialize(
    c: &Connection,
    session: &str,
    seq: i64,
    values: &Map<String, Value>,
    folded: Option<(i64, &Map<String, Value>)>,
) -> anyhow::Result<()> {
    let initial = Value::Object(values.clone()).to_string();
    let (through, current) = match folded {
        Some((through, current)) => (through, Value::Object(current.clone()).to_string()),
        None => (seq, initial.clone()),
    };
    c.execute(
        "INSERT INTO instruction_state (session_id, epoch_start, through_seq, initial_values, current_values) VALUES (?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
        params![session, seq, through, initial, current],
    )?;
    Ok(())
}

/// `InstructionState.rewind`: after a committed revert removed the messages from `boundary` on, folds only the
/// surviving updates, keeping the baseline and so the prompt cache. Clears the state when the revert removed the
/// epoch start or the surviving updates can't be rebuilt, so the next step starts a fresh baseline.
pub fn rewind(c: &Connection, session: &str, boundary: i64) -> anyhow::Result<()> {
    let Some(state) = find(c, session)? else { return Ok(()) };
    if state.through_seq < boundary {
        return Ok(());
    }
    match at(c, session, boundary - 1)? {
        None => {
            c.execute("DELETE FROM instruction_state WHERE session_id = ?", [session])?;
        }
        Some(kept) => {
            c.execute(
                "UPDATE instruction_state SET through_seq = ?, current_values = ? WHERE session_id = ?",
                params![kept.through_seq, Value::Object(kept.current).to_string(), session],
            )?;
        }
    }
    Ok(())
}
