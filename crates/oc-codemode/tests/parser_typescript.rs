//! Compares the parser's TypeScript mode, and the diagnostics a program's parse fails with, against psychoscript
//! 0.20.0 (opencode 2.6.4's language).
//!
//! `tests/fixtures/parser/typescript-0.20.0.json` holds what `parseProgram(code, { typescript: true })` gives for each
//! program of `snippets.js` (the JavaScript corpus) and `ts-snippets.js`: the erased ESTree, or the diagnostic with its
//! code frame. `tests/recorder/estree-ts.ts` records it (see its header).
//!
//! `tests/fixtures/typescript-2.6.4.json` holds TypeScript programs and parse errors with what 2.6.4's Code Mode gives
//! for them: the `execute` result and what `CodeMode.compile` says (`tests/recorder/ts-cases.ts` records it). Among
//! them, codemode.test.ts "erases type-only syntax in programs, sessions and compiled scripts" (its program part; the
//! session part is the REPL's) and "CodeMode.compile matches execute diagnostics without running the program".

use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::NoTools;
use oc_codemode::parser::{parse_typescript, to_estree_full};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

const STACK: usize = 256 << 20;

/// What 2.6.4 makes of a program: `{"ast": ...}`, or `{"error": <diagnostic>}`.
fn run(src: &str) -> Value {
    match oc_codemode::codemode::compile(src) {
        Err(diagnostic) => json!({ "error": diagnostic }),
        Ok(()) => match parse_typescript(src) {
            Ok(program) => json!({ "ast": to_estree_full(&program) }),
            Err(e) => json!({ "parse error": e.message }),
        },
    }
}

#[test]
fn typescript_corpus_matches_psychoscript_0_20_0() {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(|| {
            let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/parser/typescript-0.20.0.json");
            let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
            assert!(cases.len() > 2000, "the corpus is missing programs");
            let mut failures = Vec::new();
            for case in &cases {
                let src = case["src"].as_str().unwrap();
                let got = run(src);
                if got != case["expected"] {
                    failures.push(format!(
                        "{}\n  expected: {}\n  got:      {}",
                        serde_json::to_string(src).unwrap(),
                        short(&case["expected"]),
                        short(&got)
                    ));
                }
            }
            assert!(
                failures.is_empty(),
                "{} of {} programs differ:\n{}",
                failures.len(),
                cases.len(),
                failures.iter().take(40).cloned().collect::<Vec<_>>().join("\n")
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

fn short(v: &Value) -> String {
    let text = v.to_string();
    match text.char_indices().nth(600) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

#[test]
fn typescript_programs_match_2_6_4() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/typescript-2.6.4.json");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let limits = ExecutionLimits { timeout_ms: Some(5000.0), ..Default::default() };
    let runtime = CodeMode::new(Vec::new(), Arc::new(NoTools), Vec::new(), limits).unwrap();
    let mut failures = Vec::new();
    for case in &cases {
        let code = case["code"].as_str().unwrap();
        let result = runtime.execute_blocking(code).to_json();
        if result != case["result"] {
            failures.push(format!("{code:?}\n  expected {}\n  actual   {result}", case["result"]));
        }
        let compiled = match oc_codemode::codemode::compile(code) {
            Ok(()) => json!("ok"),
            Err(diagnostic) => json!(diagnostic),
        };
        if compiled != case["compile"] {
            failures.push(format!("compile {code:?}\n  expected {}\n  actual   {compiled}", case["compile"]));
        }
    }
    assert!(cases.len() >= 40);
    assert!(failures.is_empty(), "{} differ:\n{}", failures.len(), failures.join("\n"));
}

/// The older runtimes' JavaScript: a runtime made without TypeScript refuses annotations as before 2.6.4.
#[test]
fn javascript_runtimes_refuse_annotations() {
    let runtime = CodeMode::new(Vec::new(), Arc::new(NoTools), Vec::new(), ExecutionLimits::default())
        .unwrap()
        .with_typescript(false);
    let result = runtime.execute_blocking("const x: number = 1\nreturn x").to_json();
    assert_eq!(result["error"]["kind"], json!("ParseError"));
    assert_eq!(
        result["error"]["message"],
        json!(
            "SyntaxError: Unexpected token ':'. Code must be plain JavaScript written as a program body.\n    at <program>:1:8\n\n> 1 | const x: number = 1\n    |        ^"
        )
    );
}
