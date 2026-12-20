//! The Code Mode language as upstream 2.6.4 runs it (the `psychoscript` 0.20.0 package, TypeScript), over every
//! program recorded for earlier versions. Each file of `tests/fixtures/language-2.6.4/` holds programs with the results
//! 2.6.4's Code Mode gives; its name says where the programs come from:
//!
//! - `cases-2.3.1.json`: what 2.3.1 changed beyond its own test suite: Node's `Buffer` global (#64365), tool and
//!   extension arguments crossing as host copies (#64487, #64513), `search("text")` (#64347) and the reworded messages.
//! - `cases-2.4.3.json`: written for 2.4.1's move to the `psychoscript` 0.2.1 package (#65011, #65207): the import
//!   errors (#64587), Buffer and base64 options (#64930, #64933, #64931), V8-format error stacks (#64939), getters and
//!   setters (#64908), classes (#64965) and Intl (#64935, #64938).
//! - `psychoscript-0.3.0.json`, `-bigint.json` and `-number-format.json`: written for 2.4.3's move to `psychoscript`
//!   0.3.0 (#65990): the well-known symbols and `[object Tag]` tags, the console additions, `matchAll` as an iterator,
//!   `Array.fromAsync`, the `Uint8Array`, `TextEncoder` and `Buffer` additions; BigInt; and locale-aware number
//!   formatting.
//! - `vm-2.3.0.json`: where 2.3.0's bytecode VM differed from the 2.2 interpreter beyond upstream's own tests, run in a
//!   runtime without tools or extensions.
//! - the others: psychoscript's own language tests (upstream `packages/codemode/test/*.test.ts` before the move, #65011),
//!   collected by `tests/recorder/extract-programs.ts`, and `intl.json` (400 random date formatting calls).
//!
//! `tests/recorder/cases-2.4.6.ts` regenerates them (`vm-cases.ts` the VM programs), run against 2.6.4's
//! `packages/codemode` with `TZ=UTC`, in the runtime of `language::runtime_2_6_4`. Every result must be identical, except
//! the cases with a `gap` note, which must still differ: when one starts to match, delete its note.
//! Programs from psychoscript's tests are MIT-licensed, Copyright (c) 2026 Anomaly.

mod common;
#[path = "common/language.rs"]
mod language;

use std::sync::Arc;

use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::NoTools;

async fn check_2_6_4(file: &str) {
    language::check_in(file, language::runtime_2_6_4()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cases_2_3_1() {
    check_2_6_4("language-2.6.4/cases-2.3.1.json").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cases_2_4_3() {
    check_2_6_4("language-2.6.4/cases-2.4.3.json").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn psychoscript_0_3_0() {
    check_2_6_4("language-2.6.4/psychoscript-0.3.0.json").await;
}

/// BigInt: literals, the operators and their refusals, the size limit, `BigInt()` and its methods, the conversions,
/// JSON, the console, `Buffer`'s 64-bit methods and the refusal to cross to the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn psychoscript_0_3_0_bigint() {
    check_2_6_4("language-2.6.4/psychoscript-0.3.0-bigint.json").await;
}

/// Locale-aware number formatting: `Number`, `BigInt` and `Array` `toLocaleString` with locales and options as Bun's
/// `Intl.NumberFormat` gives them, across the locales with data, every style, notation, sign display, digit and
/// rounding option, the error texts and the order options are read in, plus 100 programs of random option sets
/// (seeded). The cases with a `gap` note format a locale ocd has no data for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn psychoscript_0_3_0_number_format() {
    check_2_6_4("language-2.6.4/psychoscript-0.3.0-number-format.json").await;
}

/// The VM programs run without tools or extensions (`tests/recorder/vm-cases.ts`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_2_3_0() {
    let runtime = CodeMode::new(
        Vec::new(),
        Arc::new(NoTools),
        Vec::new(),
        ExecutionLimits { timeout_ms: Some(5000.0), ..Default::default() },
    )
    .unwrap();
    language::check_in("language-2.6.4/vm-2.3.0.json", runtime).await;
}

/// `console.time` and `timeEnd`/`timeLog` give the wall-clock time between them as Node shows it (`label: 1.234ms`),
/// which a recording can't hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_timers_show_elapsed_milliseconds() {
    let runtime = language::runtime_2_6_4();
    let code = "console.group('g'); console.time('t'); console.timeLog('t', 1, [undefined]); console.timeEnd('t'); console.timeEnd('t'); console.time(); console.timeEnd()";
    let result = runtime.execute(code).await.to_json();
    let logs: Vec<String> =
        result["logs"].as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_string()).collect();
    assert_eq!(logs.len(), 5, "{logs:?}");
    assert_eq!(logs[0], "g");
    let elapsed = |line: &str, prefix: &str| {
        let rest = line.strip_prefix(prefix).unwrap_or_else(|| panic!("{line:?} should start with {prefix:?}"));
        let number = rest.split("ms").next().unwrap();
        assert!(rest.contains("ms"), "{line:?}");
        let (whole, fraction) = number.split_once('.').unwrap();
        assert!(whole.chars().all(|c| c.is_ascii_digit()) && fraction.len() == 3, "{line:?}");
        rest[number.len() + 2..].to_string()
    };
    assert_eq!(elapsed(&logs[1], "  t: "), " 1 [undefined]");
    assert_eq!(elapsed(&logs[2], "  t: "), "");
    assert_eq!(logs[3], "[warn]   No such label 't' for console.timeEnd()");
    assert_eq!(elapsed(&logs[4], "  default: "), "");
}

macro_rules! language_tests {
    ($($name:ident => $file:literal),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $name() {
                check_2_6_4(concat!("language-2.6.4/", $file, ".json")).await;
            }
        )*
    };
}

language_tests! {
    accessors => "accessors",
    descriptors => "descriptors",
    errors => "errors",
    buffer => "buffer",
    classes => "classes",
    intl => "intl",
    array_callbacks_test262 => "array-callbacks-test262",
    callbacks => "callbacks",
    constructor_test262 => "constructor-test262",
    date_test262 => "date-test262",
    enumeration => "enumeration",
    for_await_test262 => "for-await-test262",
    generator_test262 => "generator-test262",
    groupby_test262 => "groupby-test262",
    json_callbacks_test262 => "json-callbacks-test262",
    labeled_control_test262 => "labeled-control-test262",
    language => "language",
    lexical_test262 => "lexical-test262",
    new_expression => "new-expression",
    object_coercion_test262 => "object-coercion-test262",
    parity => "parity",
    promise => "promise",
    promise_test262 => "promise-test262",
    regexp_math_test262 => "regexp-math-test262",
    set_methods_test262 => "set-methods-test262",
    stdlib => "stdlib",
    string_date_methods_test262 => "string-date-methods-test262",
    string_regexp_test262 => "string-regexp-test262",
    var_hoisting_test262 => "var-hoisting-test262",
    web_wpt => "web-wpt",
}

/// Every file of `language-2.6.4/` is replayed by one of the tests above (`modules-2.2.7.json` by
/// `upstream_2_2_7.rs`, whose runtime depends on the case).
#[test]
fn every_recording_is_replayed() {
    let source = include_str!("language_2_6_4.rs");
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/language-2.6.4");
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let stem = name.strip_suffix(".json").unwrap();
        assert!(
            name == "modules-2.2.7.json" || source.contains(&format!("\"{stem}\"")) || source.contains(&format!("/{name}\"")),
            "{name} is not replayed"
        );
    }
}
