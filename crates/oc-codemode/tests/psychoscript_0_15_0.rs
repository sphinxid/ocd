//! What the Code Mode language changed with the `psychoscript` package since 0.3.0, in programs written for it (the
//! package ships no tests), with the results upstream 2.4.6's Code Mode (`psychoscript` 0.15.0) gives.
//!
//! opencode 2.4.5's move to 0.11.0: failures read like a JavaScript stack (`Type: message` and
//! `    at name (<program>:L:C)` lines, with `at async` frames for the awaiting callers), tool and host failures as
//! `Error: message` at the call that made them, thrown non-Errors as `Uncaught <value>`, and parse and scan errors
//! located the same way; the value depth of 256; the default `sort()` ordering numbers by value and refusing plain
//! objects; `copyWithin` by the specification; `JSON.parse` of a parsed value; the BigInt size limit of 2^20 - 64
//! bits; the iterator tags; `Set.prototype.keys` as `values`; and `Function.prototype.toString` giving a function's
//! source text (`tests/fixtures/psychoscript-0.15.0.json`, and `-binary.json` and `-limits.json` for ArrayBuffer and
//! DataView, and the string limit).
//!
//! opencode 2.4.6's move to 0.15.0: a function converts to a string as its source text wherever a string is made
//! from it (`String(fn)`, a template, `join`, an Error's message, a computed key), a built-in, host or bound function
//! as `function name() { [native code] }`, and a program's own `toString` on a function is still ignored
//! (`psychoscript-0.15.0-function-source.json`). The rest of 0.15.0 is the persistent session (`tests/repl_*.rs`).
//!
//! `tests/recorder/cases-2.4.6.ts` regenerates the recordings, run against 2.4.6's `packages/codemode`, in the
//! runtime of `language::runtime`. Every result must be identical, except the cases with a `gap` note, which must
//! still differ.

mod common;
#[path = "common/language.rs"]
mod language;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn results_match_psychoscript_0_15_0() {
    language::check("psychoscript-0.15.0.json").await;
}

/// A function made into a string: arrows, async and generator functions, classes, methods, accessors and computed
/// methods give their source; built-ins, extension globals and bound functions `function name() { [native code] }`;
/// tool references stay `[object Object]`; an own `toString`, `valueOf` or `Symbol.toPrimitive` is ignored; and the
/// binary operators still refuse a function.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn functions_convert_to_their_source() {
    language::check("psychoscript-0.15.0-function-source.json").await;
}

/// `ArrayBuffer` and `DataView`, Uint8Array and Buffer views over an ArrayBuffer, a view's `buffer`, and how they
/// decode, clone, cross to the host and show in the console (psychoscript's `stdlib/typed-array.js`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_data_matches_psychoscript_0_15_0() {
    language::check("psychoscript-0.15.0-binary.json").await;
}

/// The string limit (`Invalid string length`) checked as text is built: an array's `join` and `toString` over shared
/// sub-arrays (a nested array counting as one character), each `console` argument and the parts of a shown object, and
/// `console.table`'s cells.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn string_limits_match_psychoscript_0_15_0() {
    language::check("psychoscript-0.15.0-limits.json").await;
}

/// Console output just under the string limit is still shown, whole. The logs are too long to keep in the recording,
/// so they are built here; the results are 2.4.5's, and 2.4.6 gives the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_output_under_the_string_limit_is_shown() {
    let runtime = language::runtime();
    let s = "x".repeat(5_000_000);
    let header: Vec<String> = std::iter::once("(index)".to_string()).chain((0..4000).map(|i| format!("c{i}"))).collect();
    let table: Vec<String> =
        std::iter::once(header.join("\t")).chain((0..4000).map(|i| format!("{i}{}", "\t".repeat(4000)))).collect();
    let cases = [
        ("console.log(s, s, s)", [s.as_str(), &s, &s].join(" ")),
        ("console.log(s, s, s, 'x'.repeat(1_777_216))", [s.as_str(), &s, &s, &"x".repeat(1_777_216)].join(" ")),
        ("console.log(s, s, s, 'x'.repeat(1_777_213))", [s.as_str(), &s, &s, &"x".repeat(1_777_213)].join(" ")),
        ("console.table([{ a: s, b: s, c: s }])", format!("(index)\ta\tb\tc\n0\t{}", [s.as_str(), &s, &s].join("\t"))),
        (
            "const rows = Array.from({ length: 4000 }, () => ({})); const cols = Array.from({ length: 4000 }, (_, i) => 'c' + i); console.table(rows, cols)",
            table.join("\n"),
        ),
    ];
    for (code, log) in cases {
        let program = format!("try {{ const s = 'x'.repeat(5_000_000); {code}; return 1 }} catch (e) {{ return [e.name, e.message] }}");
        let result = runtime.execute(&program).await.to_json();
        assert_eq!(result["value"], serde_json::json!(1), "{code}");
        let logs = result["logs"].as_array().expect("logs");
        assert_eq!(logs.len(), 1, "{code}");
        let shown = logs[0].as_str().expect("a log line");
        assert_eq!(shown.len(), log.len(), "{code}");
        assert!(shown == log, "{code}");
    }
}

/// A BigInt literal past 2^20 - 64 bits fails the program before it runs, as a `ParseError` located at the literal
/// (even one in a function never called), as 2.4.5 and 2.4.6 give it. The programs are too long to keep in the recording, so
/// they are built here; the results are 2.4.5's, and 2.4.6 gives the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bigint_literals_past_the_size_limit_fail_the_program() {
    let runtime = language::runtime();
    let exceeded = |column: u32| {
        serde_json::json!({
            "ok": false,
            "error": {
                "kind": "ParseError",
                "message": format!("RangeError: Maximum BigInt size exceeded\n    at <program>:2:{column}"),
                "location": { "line": 2, "column": column },
            },
            "toolCalls": [],
        })
    };
    let value = |v: &str| serde_json::json!({ "ok": true, "value": v, "toolCalls": [] });
    let cases = [
        (format!("const a = 1;\nreturn String(0x{}n > 0n)", "f".repeat(262128)), value("true")),
        (format!("const a = 1;\nreturn String(0x1{}n > 0n)", "0".repeat(262128)), exceeded(15)),
        (format!("const a = 1;\nreturn String(0x{}n > 0n)", "f".repeat(262144)), exceeded(15)),
        (format!("const a = 1;\nreturn String({}n > 0n)", "9".repeat(315634)), exceeded(15)),
        (format!("const a = 1;\nreturn String({}n > 0n)", "9".repeat(315633)), value("true")),
        (format!("const a = 1;\nreturn [1, 2].map(() => 0b1{}n)", "0".repeat(1048512)), exceeded(25)),
        (format!("const a = 1;\nreturn typeof (() => 0o1{}n)", "0".repeat(349526)), exceeded(22)),
    ];
    for (code, expected) in cases {
        let mut result = runtime.execute(&code).await.to_json();
        // 2.6.4 adds the code frame, which these long lines would make long.
        if let Some(message) = result["error"]["message"].as_str() {
            result["error"]["message"] = serde_json::json!(common::before_2_6_4(message));
        }
        assert_eq!(result, expected, "{}...", &code[..40]);
    }
}
