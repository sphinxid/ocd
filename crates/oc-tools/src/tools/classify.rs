//! `classify` (`core/src/tool/plugin/classify.ts`, 2.4.6, #68644): a Code Mode tool that asks a decision model
//! questions about content and returns probabilities. Core registers it only while a decision model is available
//! (`opencode.tool.classify`). The input is decoded as upstream's schema decodes it: a string becomes one text part,
//! an object one part (itself if it is one, else a JSON part), and a numeric choice its string; keys the schema doesn't
//! name are dropped. The answers come back keyed by question name, and a direct call shows one line per answer.

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use crate::tool::{meta, DefinitionContext, ErrorCause, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult};
use crate::validate::{Issue, PathSegment};

pub const NAME: &str = "classify";
pub const PLUGIN_ID: &str = "opencode.tool.classify";

pub const DESCRIPTION: &str = concat!(
    "A fast classifier: labels content, answers yes/no and rates on a scale, with probabilities instead of text. It can't reason or write.\n",
    "Use it instead of judging items yourself to label, filter or rate many of them, or for a calibrated yes/no.\n",
    "\"predicate\": how likely a statement is true. \"choice\": one value from a fixed set. \"score\": ordered levels, lowest first.\n",
    "Split vague judgments into small checkable ones and combine them in code: instead of \"Is this review negative?\", ask \"The reviewer asks for a refund.\", \"The reviewer mentions a defect.\" and score their tone.\n",
    "Ask every question about one input in one call; run inputs in parallel.",
);

/// `scripts/classify-schemas.ts` writes it from upstream's own `definition`, so the descriptions stripped from the
/// questions (`withoutDescriptions`) are stripped here too.
const SCHEMA: &str = include_str!("../../schemas/classify.json");
/// A failure that is not a `ToolFailure` of the tool's own.
const LEAF: &str = "Unable to classify";

const PART_MESSAGE: &str =
    "Expected { type: \"text\", text } or { type: \"json\", value }. To classify one object, pass it as input itself.";
const QUESTION_MESSAGE: &str =
    "Expected a question object, e.g. { type: \"predicate\", name: \"bug\", instructions: \"The text is a bug report.\" }";
const MIN_ONE: &str = "Expected a value with a length of at least 1";

pub struct ClassifyTool;

fn key(path: &[PathSegment], name: &str) -> Vec<PathSegment> {
    let mut out = path.to_vec();
    out.push(PathSegment::Key(name.into()));
    out
}

fn index(path: &[PathSegment], i: usize) -> Vec<PathSegment> {
    let mut out = path.to_vec();
    out.push(PathSegment::Index(i));
    out
}

/// A required string field.
fn string_field(object: &Map<String, Value>, name: &str, path: &[PathSegment], issues: &mut Vec<Issue>) {
    match object.get(name) {
        None => issues.push(Issue::new(key(path, name), "Missing key")),
        Some(Value::String(_)) => {}
        Some(_) => issues.push(Issue::new(key(path, name), "Expected string")),
    }
}

/// An optional string field.
fn optional_string(object: &Map<String, Value>, name: &str, path: &[PathSegment], issues: &mut Vec<Issue>) {
    if object.get(name).is_some_and(|v| !v.is_string()) {
        issues.push(Issue::new(key(path, name), "Expected string"));
    }
}

/// `Schema.Array(item).check(isMinLength(1))` under `name`.
fn array_field(
    object: &Map<String, Value>,
    name: &str,
    path: &[PathSegment],
    issues: &mut Vec<Issue>,
    item: &dyn Fn(&Value, &[PathSegment], &mut Vec<Issue>),
) {
    let path = key(path, name);
    match object.get(name) {
        None => issues.push(Issue::new(path, "Missing key")),
        Some(Value::Array(items)) => {
            let before = issues.len();
            for (i, value) in items.iter().enumerate() {
                item(value, &index(&path, i), issues);
            }
            if issues.len() == before && items.is_empty() {
                issues.push(Issue::new(path, MIN_ONE));
            }
        }
        Some(_) => issues.push(Issue::new(path, "Expected array")),
    }
}

/// `{ type: "text", text } | { type: "json", value }`: a member picked by its `type` reports its own issues; anything
/// else the union's message.
fn check_part(value: &Value, path: &[PathSegment], issues: &mut Vec<Issue>) {
    let Some(object) = value.as_object() else {
        return issues.push(Issue::new(path.to_vec(), PART_MESSAGE));
    };
    match object.get("type").and_then(Value::as_str) {
        Some("text") => string_field(object, "text", path, issues),
        Some("json") if !object.contains_key("value") => issues.push(Issue::new(key(path, "value"), "Missing key")),
        Some("json") => {}
        _ => issues.push(Issue::new(path.to_vec(), PART_MESSAGE)),
    }
}

/// `Schema.is(Part)`.
fn is_part(value: &Value) -> bool {
    let mut issues = Vec::new();
    check_part(value, &[], &mut issues);
    issues.is_empty()
}

/// A predicate, choice or score question, picked by its `type`.
fn check_question(value: &Value, path: &[PathSegment], issues: &mut Vec<Issue>) {
    let Some(object) = value.as_object() else {
        return issues.push(Issue::new(path.to_vec(), QUESTION_MESSAGE));
    };
    let kind = object.get("type").and_then(Value::as_str);
    if !matches!(kind, Some("predicate" | "choice" | "score")) {
        return issues.push(Issue::new(path.to_vec(), QUESTION_MESSAGE));
    }
    string_field(object, "name", path, issues);
    string_field(object, "instructions", path, issues);
    match kind {
        Some("predicate") => match object.get("criteria") {
            None => {}
            Some(Value::Object(criteria)) => {
                let path = key(path, "criteria");
                optional_string(criteria, "true", &path, issues);
                optional_string(criteria, "false", &path, issues);
            }
            Some(_) => issues.push(Issue::new(key(path, "criteria"), "Expected object")),
        },
        Some("choice") => array_field(object, "choices", path, issues, &|choice, path, issues| {
            let Some(choice) = choice.as_object() else {
                return issues.push(Issue::new(path.to_vec(), "Expected object"));
            };
            match choice.get("value") {
                None => issues.push(Issue::new(key(path, "value"), "Missing key")),
                Some(Value::String(_) | Value::Bool(_) | Value::Number(_)) => {}
                Some(_) => issues.push(Issue::new(key(path, "value"), "Expected Generate.ChoiceValue | number")),
            }
            optional_string(choice, "description", path, issues);
        }),
        _ => array_field(object, "levels", path, issues, &|level, path, issues| {
            let Some(level) = level.as_object() else {
                return issues.push(Issue::new(path.to_vec(), "Expected object"));
            };
            string_field(level, "label", path, issues);
            optional_string(level, "description", path, issues);
        }),
    }
}

/// The input's issues, with upstream's messages and in its order (`Input`).
pub fn issues(input: &Value) -> Vec<Issue> {
    let Some(object) = input.as_object() else {
        return vec![Issue::new(vec![], "Expected object")];
    };
    let mut issues = Vec::new();
    let root: &[PathSegment] = &[];
    match object.get("input") {
        None => issues.push(Issue::new(key(root, "input"), "Missing key")),
        Some(Value::String(_) | Value::Object(_)) => {}
        Some(Value::Array(_)) => array_field(object, "input", root, &mut issues, &check_part),
        Some(_) => issues.push(Issue::new(key(root, "input"), "Expected string | array | object")),
    }
    match object.get("questions") {
        None => issues.push(Issue::new(key(root, "questions"), "Missing key")),
        Some(_) => array_field(object, "questions", root, &mut issues, &check_question),
    }
    optional_string(object, "model", root, &mut issues);
    issues
}

/// Copies the named keys that are present, in this order (a decoded struct drops the others).
fn pick(object: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    keys.iter().filter_map(|k| object.get(*k).map(|v| ((*k).to_string(), v.clone()))).collect()
}

/// A decoded part: `{type: "text", text}` or `{type: "json", value}`.
fn part(value: &Value) -> Value {
    let object = value.as_object().cloned().unwrap_or_default();
    match object.get("type").and_then(Value::as_str) {
        Some("text") => Value::Object(pick(&object, &["type", "text"])),
        _ => Value::Object(pick(&object, &["type", "value"])),
    }
}

/// The decoded `input`: always parts.
fn decode_input(value: &Value) -> Value {
    match value {
        Value::String(text) => json!([{ "type": "text", "text": text }]),
        Value::Array(items) => Value::Array(items.iter().map(part).collect()),
        other if is_part(other) => json!([part(other)]),
        other => json!([{ "type": "json", "value": other }]),
    }
}

/// A decoded question: its schema's keys only, and a numeric choice as its string.
fn decode_question(value: &Value) -> Value {
    let object = value.as_object().cloned().unwrap_or_default();
    let mut out = pick(&object, &["type", "name", "instructions"]);
    match object.get("type").and_then(Value::as_str) {
        Some("predicate") => {
            if let Some(Value::Object(criteria)) = object.get("criteria") {
                out.insert("criteria".into(), Value::Object(pick(criteria, &["true", "false"])));
            }
        }
        Some("choice") => {
            let choices = object.get("choices").and_then(Value::as_array).into_iter().flatten().map(|choice| {
                let choice = choice.as_object().cloned().unwrap_or_default();
                let mut out = pick(&choice, &["value", "description"]);
                if let Some(Value::Number(n)) = out.get("value") {
                    let text = number_text(n.as_f64().unwrap_or(f64::NAN));
                    out.insert("value".into(), Value::String(text));
                }
                Value::Object(out)
            });
            out.insert("choices".into(), Value::Array(choices.collect()));
        }
        _ => {
            let levels = object
                .get("levels")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|level| Value::Object(pick(level.as_object().unwrap_or(&Map::new()), &["label", "description"])));
            out.insert("levels".into(), Value::Array(levels.collect()));
        }
    }
    Value::Object(out)
}

/// `String(number)`.
pub fn number_text(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value == 0.0 {
        return "0".into();
    }
    let magnitude = value.abs();
    if !(1e-6..1e21).contains(&magnitude) {
        // Shortest round-trip digits, as JavaScript writes them: `1e-7`, `1.5e+21`.
        let text = format!("{value:e}");
        return match text.split_once('e') {
            Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
            _ => text,
        };
    }
    if value == value.trunc() {
        return format!("{}", value as i128);
    }
    format!("{value}")
}

/// `Number(value.toFixed(2))`: rounded to two decimals, an exact tie upward, as `toFixed` picks the larger candidate.
fn two_places(value: f64) -> f64 {
    let scaled = value * 100.0;
    // A tie at the third decimal is a multiple of 1/8, which `* 100` keeps exact; anything else rounds one way.
    if (value * 8.0).fract() == 0.0 && scaled.fract().abs() == 0.5 {
        return (scaled + 0.5).floor() / 100.0;
    }
    format!("{value:.2}").parse::<f64>().unwrap_or(value)
}

fn probability_text(value: f64) -> String {
    number_text(two_places(value))
}

/// A choice value or score as `String()` writes it.
fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(n) => number_text(n.as_f64().unwrap_or(f64::NAN)),
        other => other.to_string(),
    }
}

/// `line(answer)`: one line per answer, with other options only when they're close: `area: payments 0.94 (ui 0.31)`.
pub fn line(answer: &Value) -> String {
    let name = answer["name"].as_str().unwrap_or_default();
    let number = |key: &str| answer[key].as_f64().unwrap_or(f64::NAN);
    match answer["type"].as_str() {
        Some("error") => {
            let message = answer["message"].as_str().filter(|m| !m.is_empty()).map(|m| format!(": {m}")).unwrap_or_default();
            format!("{name}: error {}{message}", answer["reason"].as_str().unwrap_or_default())
        }
        Some("predicate") => {
            let probability = number("probability");
            format!("{name}: {} {}", probability >= 0.5, probability_text(probability.max(1.0 - probability)))
        }
        kind => {
            let options: Vec<(String, f64)> = answer["probabilities"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|option| {
                    let label = match option.get("label") {
                        Some(label) => value_text(label),
                        None => value_text(&option["value"]),
                    };
                    (label, option["probability"].as_f64().unwrap_or(f64::NAN))
                })
                .collect();
            // The first option with the highest probability.
            let top = options.iter().enumerate().fold(None::<usize>, |best, (i, option)| match best {
                Some(b) if !(option.1 > options[b].1) => Some(b),
                _ => Some(i),
            });
            let (label, probability) = match top {
                Some(i) => options[i].clone(),
                None => {
                    let value = if kind == Some("choice") { &answer["choice"] } else { &answer["score"] };
                    (value_text(value), number("confidence"))
                }
            };
            let mut close: Vec<&(String, f64)> =
                options.iter().enumerate().filter(|(i, option)| Some(*i) != top && option.1 >= 0.1).map(|(_, o)| o).collect();
            close.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            let close: Vec<String> = close.iter().map(|(label, p)| format!("{label} {}", probability_text(*p))).collect();
            let suffix = if close.is_empty() { String::new() } else { format!(" ({})", close.join(", ")) };
            format!("{name}: {label} {}{suffix}", probability_text(probability))
        }
    }
}

impl ClassifyTool {
    /// `resolveModel`: the named decision model, else the session provider's first, else the first available.
    async fn resolve_model(&self, ctx: &ToolContext, input: Option<&str>) -> Result<crate::host::ModelSummary, ToolError> {
        let available = ctx.host.models_list(&["decision".to_string()]).await.map_err(|m| ToolError::caused_by(LEAF, m))?;
        let Some(input) = input else {
            let session = ctx.host.session_get(&ctx.session_id).await.map_err(|m| ToolError::caused_by(LEAF, m))?;
            let provider_id = session.model.map(|m| m.provider_id);
            let model = available.iter().find(|m| Some(&m.provider_id) == provider_id.as_ref()).or(available.first());
            return model.cloned().ok_or_else(|| ToolError::new("No decision model is available."));
        };
        let Some((provider_id, id)) = super::video_generate::parse_ref(input) else {
            return Err(ToolError::new(format!("Invalid model \"{input}\". Use \"providerID/modelID\".")));
        };
        available.iter().find(|m| m.provider_id == provider_id && m.id == id).cloned().ok_or_else(|| {
            ToolError::new(format!(
                "Model \"{provider_id}/{id}\" is not an available decision model. Use the models tool with type: \"decision\" to see what is available."
            ))
        })
    }
}

#[async_trait]
impl Tool for ClassifyTool {
    fn name(&self) -> &str {
        NAME
    }

    fn options(&self) -> ToolOptions {
        ToolOptions { codemode: true, ..ToolOptions::default() }
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        super::definition(NAME, DESCRIPTION, SCHEMA)
    }

    fn validate(&self, input: &Value) -> Vec<Issue> {
        issues(input)
    }

    async fn execute(&self, raw: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let model = self.resolve_model(&ctx, raw.get("model").and_then(Value::as_str)).await?;
        let reference = format!("{}/{}", model.provider_id, model.id);
        let questions: Vec<Value> = raw["questions"].as_array().into_iter().flatten().map(decode_question).collect();
        let request = json!({
            "model": { "providerID": model.provider_id, "id": model.id },
            "input": decode_input(&raw["input"]),
            "questions": questions,
        });
        let result = ctx.host.generate_decisions(request).await.map_err(|m| ToolError::with_cause(LEAF, ErrorCause::Error(m)))?;
        let answers: Vec<Value> = result["answers"].as_array().cloned().unwrap_or_default();
        let output: Map<String, Value> = answers
            .iter()
            .map(|answer| {
                let mut rest = answer.as_object().cloned().unwrap_or_default();
                let name = rest.shift_remove("name").and_then(|n| n.as_str().map(String::from)).unwrap_or_default();
                (name, Value::Object(rest))
            })
            .collect();
        // Code Mode scripts get the structured output; a direct call shows the model this text instead.
        let content = answers.iter().map(line).collect::<Vec<_>>().join("\n");
        let mut metadata = vec![("model", json!(reference))];
        if let Some(cost) = result.get("cost").filter(|c| !c.is_null()) {
            metadata.push(("cost", cost.clone()));
        }
        if let Some(tokens) = result.get("tokens").filter(|t| !t.is_null()) {
            metadata.push(("tokens", tokens.clone()));
        }
        Ok(ToolResult::text(content).with_output(Value::Object(output)).with_metadata(meta(metadata)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{ModelSummary, PermissionError, PermissionRequest, SessionSummary, ToolHost};
    use parking_lot::Mutex;
    use std::sync::Arc;

    /// Inputs decoded and answers written by upstream 2.4.6 (`scripts/classify-cases.ts`).
    fn recorded() -> Value {
        serde_json::from_str(include_str!("../../tests/fixtures/classify-2.4.6.json")).unwrap()
    }

    #[derive(Default)]
    struct Fake {
        models: Mutex<Vec<ModelSummary>>,
        session_provider: Mutex<Option<String>>,
        decisions: Mutex<Vec<Value>>,
        reject: Mutex<Option<String>>,
    }

    #[async_trait]
    impl ToolHost for Fake {
        async fn ask_permission(&self, _request: PermissionRequest) -> Result<(), PermissionError> {
            Ok(())
        }
        async fn models_list(&self, types: &[String]) -> Result<Vec<ModelSummary>, String> {
            assert_eq!(types, ["decision".to_string()]);
            Ok(self.models.lock().clone())
        }
        async fn session_get(&self, session_id: &str) -> Result<SessionSummary, String> {
            let model = self.session_provider.lock().clone().map(|p| oc_schema::ModelRef { id: "chat".into(), provider_id: p, variant: None });
            Ok(SessionSummary { id: session_id.into(), parent_id: None, agent: None, model, directory: String::new() })
        }
        // tool-video-generate.test.ts's fixture: a choice answers its first value with certainty, anything else is a
        // predicate at 0.9.
        async fn generate_decisions(&self, request: Value) -> Result<Value, String> {
            if let Some(message) = self.reject.lock().clone() {
                return Err(message);
            }
            self.decisions.lock().push(request.clone());
            let answers: Vec<Value> = request["questions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|q| match q["type"].as_str() {
                    Some("choice") => {
                        let value = q["choices"][0]["value"].clone();
                        json!({ "type": "choice", "name": q["name"], "choice": value, "probabilities": [{ "value": value, "probability": 1 }], "confidence": 1 })
                    }
                    _ => json!({ "type": "predicate", "name": q["name"], "probability": 0.9 }),
                })
                .collect();
            Ok(json!({ "answers": answers, "cost": 0.002, "tokens": { "input": 12, "output": 1 } }))
        }
    }

    fn model(provider: &str, id: &str) -> ModelSummary {
        ModelSummary {
            provider_id: provider.into(),
            id: id.into(),
            name: id.into(),
            family: None,
            released: 0.0,
            variants: vec![],
            cost: json!([]),
            status: "active".into(),
            input: vec!["text".into()],
        }
    }

    fn setup(fake: Arc<Fake>) -> ToolContext {
        ToolContext {
            codemode: true,
            parent_call_id: None,
            calls: None,
            session_id: "ses_test".into(),
            message_id: "msg_test".into(),
            call_id: "call_1".into(),
            agent: "build".into(),
            directory: std::env::temp_dir(),
            worktree: std::env::temp_dir(),
            project_id: "prj".into(),
            workspace_id: None,
            global: Arc::new(oc_util::Global::resolve()),
            cancel: tokio_util::sync::CancellationToken::new(),
            stop: Default::default(),
            progress: Arc::new(|_| {}),
            config: Arc::new(crate::tool::ToolConfig::default()),
            host: fake,
        }
    }

    async fn run(ctx: &ToolContext, input: Value) -> Result<ToolResult, ToolError> {
        crate::registry::execute_tool(&ClassifyTool, NAME, input, ctx.clone(), &crate::registry::NoHooks).await
    }

    #[test]
    fn decodes_and_rejects_inputs_as_upstream() {
        for case in recorded()["decode"].as_array().unwrap() {
            let input = &case["input"];
            let found = issues(input);
            match case.get("ok") {
                Some(ok) => {
                    assert!(found.is_empty(), "{input}: {found:?}");
                    let mut decoded = Map::new();
                    decoded.insert("input".into(), decode_input(&input["input"]));
                    let questions = input["questions"].as_array().unwrap().iter().map(decode_question).collect();
                    decoded.insert("questions".into(), Value::Array(questions));
                    if let Some(model) = input.get("model") {
                        decoded.insert("model".into(), model.clone());
                    }
                    assert_eq!(Value::Object(decoded), *ok, "{input}");
                }
                None => assert_eq!(
                    crate::validate::format_input_issues(NAME, &found, input),
                    case["error"].as_str().unwrap(),
                    "{input}"
                ),
            }
        }
    }

    #[test]
    fn writes_one_line_per_answer_as_upstream() {
        for case in recorded()["lines"].as_array().unwrap() {
            assert_eq!(line(&case["answer"]), case["line"].as_str().unwrap(), "{}", case["answer"]);
        }
    }

    // tool-video-generate.test.ts "classify: registers once a decision model is available and returns answers by name"
    // (the tool's half; core registers it while a decision model is available).
    #[tokio::test]
    async fn returns_answers_by_name() {
        let fake = Arc::new(Fake::default());
        *fake.models.lock() = vec![model("test", "judge")];
        let ctx = setup(fake.clone());
        let result = run(
            &ctx,
            json!({
                "input": "Sorry about that, refunding you now.",
                "questions": [{ "type": "predicate", "name": "apology", "instructions": "The reply apologizes." }],
            }),
        )
        .await
        .unwrap();
        assert_eq!(result.output, Some(json!({ "apology": { "type": "predicate", "probability": 0.9 } })));
        assert_eq!(serde_json::to_value(&result.content).unwrap(), json!([{ "type": "text", "text": "apology: true 0.9" }]));
        let metadata = result.metadata.unwrap();
        assert_eq!(metadata.get("model"), Some(&json!("test/judge")));
        assert_eq!(metadata.get("cost"), Some(&json!(0.002)));
        assert_eq!(metadata.get("tokens"), Some(&json!({ "input": 12, "output": 1 })));
        assert_eq!(
            fake.decisions.lock()[0],
            json!({
                "model": { "providerID": "test", "id": "judge" },
                "input": [{ "type": "text", "text": "Sorry about that, refunding you now." }],
                "questions": [{ "type": "predicate", "name": "apology", "instructions": "The reply apologizes." }],
            })
        );

        // Loose input: one object becomes a JSON part, and numeric choices are sent and answered as strings.
        let rating = run(
            &ctx,
            json!({
                "input": { "stars": 5, "text": "Great" },
                "questions": [{ "type": "choice", "name": "rating", "instructions": "The rating.", "choices": [{ "value": 5 }, { "value": 1 }] }],
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            rating.output,
            Some(json!({ "rating": { "type": "choice", "choice": "5", "probabilities": [{ "value": "5", "probability": 1 }], "confidence": 1 } }))
        );
        let sent = fake.decisions.lock()[1].clone();
        assert_eq!(sent["input"], json!([{ "type": "json", "value": { "stars": 5, "text": "Great" } }]));
        assert_eq!(sent["questions"][0]["choices"], json!([{ "value": "5" }, { "value": "1" }]));
        let refused = run(&ctx, json!({ "input": "x", "questions": ["Is it a bug?"] })).await.unwrap_err();
        assert!(
            refused.message.contains("questions[0]: Expected a question object, e.g. { type: \"predicate\""),
            "{}",
            refused.message
        );
    }

    // The three model errors, the session provider's model first, and a failed request.
    #[tokio::test]
    async fn picks_and_checks_the_model() {
        let fake = Arc::new(Fake::default());
        let ctx = setup(fake.clone());
        let input = |model: Option<&str>| {
            let mut input = json!({ "input": "x", "questions": [{ "type": "predicate", "name": "a", "instructions": "i" }] });
            if let Some(model) = model {
                input["model"] = json!(model);
            }
            input
        };
        assert_eq!(run(&ctx, input(None)).await.unwrap_err().message, "No decision model is available.");
        *fake.models.lock() = vec![model("other", "judge"), model("mine", "judge"), model("mine", "second")];
        assert_eq!(run(&ctx, input(Some("judge"))).await.unwrap_err().message, "Invalid model \"judge\". Use \"providerID/modelID\".");
        assert_eq!(
            run(&ctx, input(Some("mine/nope"))).await.unwrap_err().message,
            "Model \"mine/nope\" is not an available decision model. Use the models tool with type: \"decision\" to see what is available."
        );
        let first = run(&ctx, input(None)).await.unwrap();
        assert_eq!(first.metadata.unwrap().get("model"), Some(&json!("other/judge")));
        *fake.session_provider.lock() = Some("mine".into());
        let own = run(&ctx, input(None)).await.unwrap();
        assert_eq!(own.metadata.unwrap().get("model"), Some(&json!("mine/judge")));
        let named = run(&ctx, input(Some("mine/second"))).await.unwrap();
        assert_eq!(named.metadata.unwrap().get("model"), Some(&json!("mine/second")));
        *fake.reject.lock() = Some("Model not found: mine/judge".into());
        assert_eq!(run(&ctx, input(None)).await.unwrap_err().message, LEAF);
    }

    #[test]
    fn numbers_print_as_javascript_does() {
        for (value, text) in [(5.0, "5"), (-0.0, "0"), (0.1, "0.1"), (1e21, "1e+21"), (1.5e-7, "1.5e-7"), (123.456, "123.456"), (1e-6, "0.000001")] {
            assert_eq!(number_text(value), text);
        }
    }
}
