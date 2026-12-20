//! What a Code Mode run changed with opencode 2.6.4's move to the `psychoscript` package 0.20.0, beyond TypeScript
//! (`tests/parser_typescript.rs`):
//!
//! - typed arrays of every kind (`Int8Array` to `BigUint64Array`, `Uint8ClampedArray` and `Float16Array`), with
//!   `Uint8Array`'s methods, element conversions, views over a shared `ArrayBuffer`, `set` between kinds, sorting,
//!   searching, `structuredClone`, `crypto.getRandomValues`, `Buffer.copyBytesFrom`, and the console's view of them;
//! - the boundaries: a typed array of another kind than Uint8Array crosses to a host function as a copy of its kind,
//!   but neither as a tool's argument nor as a result; an ArrayBuffer crosses as an ArrayBuffer
//!   (`arrayBuffers: "preserve"`) and comes back as one;
//! - TypeScript programs and refusals, and parse errors with their code frames and token names.
//!
//! `tests/recorder/cases-2.4.6.ts` regenerates the recording, run against 2.6.4's `packages/codemode` with `TZ=UTC`,
//! in the runtime of `language::runtime_2_6_4`. Every result must be identical, except the cases with a `gap` note.

mod common;
#[path = "common/language.rs"]
mod language;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn results_match_psychoscript_0_20_0() {
    language::check_in("psychoscript-0.20.0.json", language::runtime_2_6_4()).await;
}
