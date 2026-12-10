//! Persistent sessions (`codemode_repl`) as upstream 2.4.6 runs them (psychoscript 0.15.0's `CellSession`): every
//! script of `tests/fixtures/repl-0.15.0.json` is a sequence of cells, concurrent cells, `bindings()`, saves,
//! restores and unloads with the results upstream gave. `tests/recorder/repl-cases.ts` regenerates them, run against
//! 2.4.6's `packages/codemode` with `TZ=UTC` and Bun 1.4.4, in the runtime of `repl::runtime`.
//!
//! Every result must be identical, except a save's size (ocd's snapshot format is its own) and the scripts listed
//! below, where ocd differs on purpose.

mod common;
#[path = "common/repl.rs"]
mod repl;

/// Scripts ocd differs on, and why.
const SKIPS: &[(&str, &str)] = &[];

#[tokio::test(flavor = "current_thread")]
async fn repl_0_15_0() {
    repl::check("repl-0.15.0.json", SKIPS).await;
}
