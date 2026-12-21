//! Persistent sessions (`codemode_repl`) as upstream 2.6.4 runs them (psychoscript 0.20.0's `CellSession`): every
//! script of `tests/fixtures/repl-0.20.0.json` is a sequence of cells, concurrent cells, `bindings()`, saves (with the
//! store keys each snapshot refers to), restores, unloads and trims with the results upstream gave. Cells are
//! TypeScript and each session has a `globalThis` of its own (the `cell-0` binding every `bindings()` lists first).
//! `tests/recorder/repl-cases.ts` regenerates them, run against 2.6.4's `packages/codemode` with `TZ=UTC` and Bun
//! 1.4.4, in the runtime of `repl::runtime`.
//!
//! Every result must be identical, except a save's size and the size of a group `trim` wrote (ocd's snapshot format is
//! its own) and the scripts listed below, where ocd differs on purpose.

mod common;
#[path = "common/repl.rs"]
mod repl;

/// Scripts ocd differs on, and why.
const SKIPS: &[(&str, &str)] = &[(
    "an unloaded 2.5.1-style globalThis that isn't a plain object fails the cell that loads it",
    "upstream's cell rejects with the SnapshotError itself; ocd's fails with it as a located TypeError, same words",
)];

#[tokio::test(flavor = "current_thread")]
async fn repl_0_20_0() {
    repl::check("repl-0.20.0.json", SKIPS).await;
}
