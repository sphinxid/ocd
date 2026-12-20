//! The Code Mode cases upstream added in 2.2.6–2.2.7 (`packages/codemode/test`, v2.2.7): programs `import` and
//! `require` built-in globals by Node module name (#61151), and a top-level export is a parse error.
//!
//! `tests/fixtures/language-2.4.6/modules-2.2.7.json` holds the programs written for 2.2.7 with the results upstream
//! 2.4.6's Code Mode gives (`tests/recorder/modules-cases.ts` regenerates them): plain runtimes, or one with a `files`
//! extension whose globals are `readFile(path)` (returns `text of <path>`) and async `stat(path)` (returns
//! `{path, size: 3}`). Every recorded result must be identical.

mod common;

use std::sync::Arc;

use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::{
    Extension, HostCall, HostFunction, HostValue, NoTools, SimpleExtension, host_fn, host_fn_async,
};
use serde_json::{Value as Json, json};

/// The modules corpus was recorded from Code Mode before 2.6.4, which ran plain JavaScript (2.6.4 refuses an import
/// below the top level, as TypeScript does).
fn plain() -> CodeMode {
    CodeMode::new(Vec::new(), Arc::new(NoTools), Vec::new(), ExecutionLimits::default()).unwrap().with_typescript(false)
}

fn with_files() -> CodeMode {
    let string_of = |args: &[HostValue]| match args.first() {
        Some(HostValue::String(s)) => s.clone(),
        _ => "undefined".to_string(),
    };
    let HostValue::Function(read_file) = host_fn("readFile", 1, move |args| {
        HostCall::Ready(Ok(HostValue::String(format!("text of {}", string_of(&args)))))
    }) else {
        unreachable!()
    };
    let HostValue::Function(stat) = host_fn_async("stat", 1, move |args| {
        let path = string_of(&args);
        HostCall::Pending(Box::pin(async move {
            Ok(HostValue::Object(vec![
                ("path".into(), HostValue::String(path)),
                ("size".into(), HostValue::Number(3.0)),
            ]))
        }))
    }) else {
        unreachable!()
    };
    let extension: Arc<dyn Extension> = Arc::new(SimpleExtension {
        name: "files".into(),
        globals: vec![
            ("readFile".into(), read_file as Arc<dyn HostFunction>),
            ("stat".into(), stat as Arc<dyn HostFunction>),
        ],
    });
    CodeMode::new(Vec::new(), Arc::new(NoTools), vec![extension], ExecutionLimits::default()).unwrap().with_typescript(false)
}

#[test]
fn imports_and_require_match_upstream() {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/language-2.4.6/modules-2.2.7.json");
    let cases: Vec<Json> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let (plain, files) = (plain(), with_files());
    let mut failures = Vec::new();
    for case in &cases {
        let code = case["code"].as_str().unwrap();
        let runtime = if case["extension"] == json!(true) { &files } else { &plain };
        let actual = runtime.execute_blocking(code).to_json();
        if !common::json_eq_strict(&actual, &case["result"]) {
            failures.push(format!("{code}\n  expected {}\n  actual   {actual}", case["result"]));
        }
    }
    assert!(cases.len() >= 80);
    assert!(failures.is_empty(), "{} of {} differ:\n{}", failures.len(), cases.len(), failures.join("\n"));
}

/// errors.test.ts "explains that exports aren't available".
#[test]
fn explains_that_exports_are_not_available() {
    let result = plain().execute_blocking("const x = 1\nexport { x }").to_json();
    assert_eq!(
        result["error"],
        json!({
            "kind": "ParseError",
            // 2.6.4 adds the code frame.
            "message": "SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:2:1\n\n  1 | const x = 1\n> 2 | export { x }\n    | ^",
            "location": { "line": 2, "column": 1 },
        })
    );
}

/// extensions.test.ts "a module that isn't provided, or a missing export, fails at the import" (the parts that use
/// built-in globals; upstream's object-valued `fs` extension global is not supported here).
#[test]
fn a_missing_module_or_export_fails_at_the_import() {
    let runtime = plain();
    let message =
        |code: &str| runtime.execute_blocking(code).to_json()["error"]["message"].as_str().unwrap().to_string();
    // Reworded in 2.4.1 (#64587).
    assert!(message(r#"import yaml from "yaml""#).starts_with(r#"Error: Cannot import "yaml": packages can't be installed here."#));
    let caught =
        runtime.execute_blocking(r#"try { await import("child_process") } catch (e) { return e.message }"#).to_json();
    assert!(caught["value"].as_str().unwrap().starts_with(r#"Cannot import "child_process""#));
    assert!(
        message(r#"import { writeFile } from "url""#)
            .starts_with(r#"SyntaxError: "url" has no export named "writeFile"."#)
    );
    assert!(message(r#"require("fs")"#).starts_with(r#"Error: Cannot import "fs""#));
}

/// `scanTools` parses like `execute`: imports parse, a top-level export is the same `ParseError`, a `tools`
/// reference in an import binding is not a static call, and (2.3.1) loading `tools` as a module, or a module whose
/// name is computed, is refused.
#[test]
fn scan_tools_parses_modules() {
    use oc_codemode::scan::scan_tools;
    // Results of upstream 2.4.1's `scanTools` for the same programs (2.3.1's but for the namespace import), as 2.6.4
    // gives them: with the code frame, and an export below the top level refused as TypeScript does.
    let _alias = "Automation code must call tools directly as tools.<name>(...), not alias or pass the tools object.";
    let loaded = "Automation code must call tools directly as tools.<name>(...), not import or require them.";
    let cases: [(&str, Result<Vec<&str>, String>); 9] = [
        ("import { URL } from \"url\"\nawait tools.a.b({})", Ok(vec!["a.b"])),
        (
            "export const x = tools.a.b()",
            Err("SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:1:1\n\n> 1 | export const x = tools.a.b()\n    | ^".into()),
        ),
        ("import tools from \"tools\"", Err(format!("{loaded}\n    at <program>:1:1"))),
        (
            "{ export const x = tools.a.b() }",
            Err("SyntaxError: 'import' and 'export' may only appear at the top level. Code must be plain JavaScript written as a program body.\n    at <program>:1:3\n\n> 1 | { export const x = tools.a.b() }\n    |   ^".into()),
        ),
        ("const m = await import(tools.a.b())", Err(format!("{loaded}\n    at <program>:1:17"))),
        // 2.4.1: an import's bindings shadow `tools` (2.3.1 refused the namespace import as an alias).
        ("import * as tools from \"url\"\ntools.x()", Ok(vec![])),
        ("const t = require(\"node:tools\"); await t.slack.post({})", Err(format!("{loaded}\n    at <program>:1:11"))),
        ("const fs = require(\"fs\"); return await tools.slack.read_thread({})", Ok(vec!["slack.read_thread"])),
        ("require()", Ok(vec![])),
    ];
    for (code, expected) in cases {
        let actual = scan_tools(code).map_err(|d| d.message);
        let expected = expected.map(|v| v.into_iter().map(String::from).collect::<Vec<_>>());
        assert_eq!(actual, expected, "{code}");
    }
}
