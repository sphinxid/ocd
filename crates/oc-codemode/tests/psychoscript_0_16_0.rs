//! What a plain Code Mode run changed with opencode 2.5.1's move to the `psychoscript` package 0.16.0: an import or
//! `require` of a `std:<name>` specifier is a module this runtime doesn't provide (`Cannot import "std:fs": this
//! runtime doesn't provide it.`), where 0.15.0 called it a package; a bare `std:` still reads as a package. Everything
//! else a plain run goes through is unchanged: the language corpora recorded for 2.4.6 give the same results under
//! 0.16.0. The rest of 0.16.0 was the persistent session (2.5.1's REPL corpus, re-recorded for 2.6.4 in
//! `tests/repl_0_20_0.rs`).
//!
//! `tests/recorder/cases-2.4.6.ts` regenerates the recording, run against 2.5.1's `packages/codemode`, in the runtime
//! of `language::runtime`.

mod common;
#[path = "common/language.rs"]
mod language;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn results_match_psychoscript_0_16_0() {
    language::check("psychoscript-0.16.0.json").await;
}
