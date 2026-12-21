//! `CodeModeAgents.output` / `check` (2.4.5, #67874) against what upstream itself answers: the fixture was recorded by
//! running upstream's `codemode/agents.ts` under Bun over each schema and value (schemas a script passes to `agent()`,
//! `w.ask()` or `llm()`), and holds the normalized schema, the compile failure, or each check's value or lines.
//! Recorded from 2.4.5; 2.6.4 gives the same results (`tests/recorder/agents-schemas.ts` re-runs them).

use oc_core::codemode_schema::{check, output};
use serde_json::Value;

#[test]
fn every_recorded_schema_compiles_and_checks_as_upstream_does() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/codemode-agents/schemas.json")).unwrap();
    let mut failures = Vec::new();
    for case in &cases {
        let schema = &case["schema"];
        match output(schema) {
            Err(error) => {
                if case["error"].as_str() != Some(error.as_str()) {
                    failures.push(format!("{schema}\n  compile: got {error:?}, expected {}", case["error"]));
                }
            }
            Ok(out) => {
                if let Some(expected) = case["error"].as_str() {
                    failures.push(format!("{schema}\n  compile: compiled, expected {expected:?}"));
                    continue;
                }
                if out.json != case["json"] || out.wrapped != case["wrapped"].as_bool().unwrap() {
                    failures.push(format!("{schema}\n  json: got {} wrapped {}", out.json, out.wrapped));
                }
                for c in case["checks"].as_array().unwrap() {
                    let got = check(&out, &c["value"]);
                    let ok = match (&got, c.get("ok"), c.get("error")) {
                        (Ok(v), Some(expected), _) => v == expected,
                        (Err(e), _, Some(expected)) => expected.as_str() == Some(e.as_str()),
                        _ => false,
                    };
                    if !ok {
                        failures.push(format!("{schema}\n  value {}: got {got:?}, expected {}", c["value"], c.get("ok").or(c.get("error")).unwrap()));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{} of {} cases differ:\n{}", failures.len(), cases.len(), failures.join("\n"));
}
