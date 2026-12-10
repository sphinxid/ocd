//! Captured console: every method appends one formatted line to the logs. Port of `stdlib/console.ts`.

use std::collections::{HashMap, HashSet};

use crate::data::quote_units;
use crate::interp::coerce::{coerce_to_string, obj_to_string};
use crate::interp::errors::{JsResult, Thrown};
use crate::interp::function::{method, methods, Method, NResult};
use crate::interp::limits::check_string_length;
use crate::interp::references::is_opaque;
use crate::interp::Rt;
use crate::object::{Obj, ObjKind};
use crate::value::{PropKey, Value};

const METHODS: [&str; 7] = ["log", "info", "debug", "warn", "error", "dir", "table"];

/// What `console.count`, `group` and `time` remember between calls (2.4.3, psychoscript 0.3.0).
#[derive(Default)]
pub struct ConsoleState {
    counts: HashMap<String, u64>,
    /// Each running timer's start, in milliseconds since the epoch (`Date.now()`).
    timers: HashMap<String, f64>,
    /// Two spaces per open group, put before every line of every later message.
    indent: String,
}

/// Appends one message, each of its lines indented for the open groups, after its prefix.
fn push(rt: &Rt, prefix: &str, message: &str) -> NResult {
    let indent = rt.console.borrow().indent.clone();
    rt.logs.borrow_mut().push(format!("{prefix}{}", indent_lines(message, &indent)));
    NResult::ok(Value::Undefined)
}

/// `message.replace(/^/gm, indent)`: the indent at the start and after every line terminator.
fn indent_lines(message: &str, indent: &str) -> String {
    if indent.is_empty() {
        return message.to_string();
    }
    let mut out = String::with_capacity(message.len() + indent.len());
    out.push_str(indent);
    for c in message.chars() {
        out.push(c);
        if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            out.push_str(indent);
        }
    }
    out
}

/// A count or timer label: `default`, or the value's built-in string form.
fn label(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Undefined) => "default".into(),
        Some(v) => coerce_to_string(v).to_rust(),
    }
}

/// The length of a text as JS counts it (UTF-16 code units).
fn js_len(text: &str) -> usize {
    if text.is_ascii() { text.len() } else { text.encode_utf16().count() }
}

/// Texts made one after another for one message, counted toward the string limit as they are made (2.4.5): shared
/// objects show in full wherever they recur, so a message can be exponentially longer than its values, and is refused
/// before the rest is made.
#[derive(Default)]
struct Limited(usize);

impl Limited {
    fn add(&mut self, text: String) -> JsResult<String> {
        self.0 += js_len(&text);
        check_string_length(self.0)?;
        Ok(text)
    }
}

fn format_args(args: &[Value]) -> JsResult<String> {
    let mut limited = Limited::default();
    let parts = args.iter().map(|arg| limited.add(format_value(arg)?)).collect::<JsResult<Vec<_>>>()?;
    Ok(parts.join(" "))
}

/// Appends a message made by `make`, or throws what making it threw.
fn push_made(rt: &Rt, prefix: &str, made: JsResult<String>) -> NResult {
    match made {
        Ok(message) => push(rt, prefix, &message),
        Err(e) => NResult::err(e),
    }
}

/// As Node shows a `console.time` duration.
fn format_duration(ms: f64) -> String {
    if ms < 1000.0 { format!("{ms:.3}ms") } else { format!("{:.3}s", ms / 1000.0) }
}

/// A timer's elapsed time, or a warning when there is no such timer.
fn elapsed(rt: &Rt, name: &str, method: &str) -> Option<String> {
    let start = rt.console.borrow().timers.get(name).copied();
    match start {
        Some(start) => Some(format_duration(crate::stdlib::date::now() - start)),
        None => {
            push(rt, "[warn] ", &format!("No such label '{name}' for console.{method}()"));
            None
        }
    }
}

fn group(rt: &Rt, args: &[Value]) -> NResult {
    if !args.is_empty() {
        let message = match format_args(args) {
            Ok(message) => message,
            Err(e) => return NResult::err(e),
        };
        push(rt, "", &message);
    }
    rt.console.borrow_mut().indent.push_str("  ");
    NResult::ok(Value::Undefined)
}

pub fn console_global(rt: &Rt) -> Value {
    let console = Obj::ordinary(&rt.builtins.object);
    let mut table: Vec<Method> = METHODS
        .iter()
        .map(|&name| method(name, 0, move |rt, _, _, args| push_made(rt, prefix_of(name), format_console_message(name, &args))))
        .collect();
    table.extend([
        method("assert", 0, |rt, _, _, args| {
            if args.first().is_some_and(|v| v.truthy()) {
                return NResult::ok(Value::Undefined);
            }
            let rest = args.get(1..).unwrap_or_default();
            let separator = if matches!(rest.first(), Some(Value::String(_))) { ": " } else { " " };
            let message = if rest.is_empty() {
                Ok("Assertion failed".to_string())
            } else {
                format_args(rest).map(|text| format!("Assertion failed{separator}{text}"))
            };
            push_made(rt, "[error] ", message)
        }),
        method("count", 0, |rt, _, _, args| {
            let name = label(args.first());
            let count = {
                let mut state = rt.console.borrow_mut();
                let count = state.counts.entry(name.clone()).or_insert(0);
                *count += 1;
                *count
            };
            push(rt, "", &format!("{name}: {count}"))
        }),
        method("countReset", 0, |rt, _, _, args| {
            let name = label(args.first());
            let known = rt.console.borrow_mut().counts.get_mut(&name).map(|count| *count = 0).is_some();
            if !known {
                return push(rt, "[warn] ", &format!("Count for '{name}' does not exist"));
            }
            NResult::ok(Value::Undefined)
        }),
        method("group", 0, |rt, _, _, args| group(rt, &args)),
        method("groupCollapsed", 0, |rt, _, _, args| group(rt, &args)),
        method("groupEnd", 0, |rt, _, _, _| {
            let mut state = rt.console.borrow_mut();
            let keep = state.indent.len().saturating_sub(2);
            state.indent.truncate(keep);
            NResult::ok(Value::Undefined)
        }),
        method("trace", 0, |rt, _, _, args| {
            let message = if args.is_empty() { Ok("Trace".to_string()) } else { format_args(&args).map(|text| format!("Trace: {text}")) };
            push_made(rt, "[error] ", message)
        }),
        method("time", 0, |rt, _, _, args| {
            let name = label(args.first());
            if rt.console.borrow().timers.contains_key(&name) {
                return push(rt, "[warn] ", &format!("Label '{name}' already exists for console.time()"));
            }
            rt.console.borrow_mut().timers.insert(name, crate::stdlib::date::now());
            NResult::ok(Value::Undefined)
        }),
        method("timeLog", 0, |rt, _, _, args| {
            let name = label(args.first());
            let Some(time) = elapsed(rt, &name, "timeLog") else { return NResult::ok(Value::Undefined) };
            let mut parts = vec![Value::str(&format!("{name}: {time}"))];
            parts.extend(args.iter().skip(1).cloned());
            push_made(rt, "", format_args(&parts))
        }),
        method("timeEnd", 0, |rt, _, _, args| {
            let name = label(args.first());
            let Some(time) = elapsed(rt, &name, "timeEnd") else { return NResult::ok(Value::Undefined) };
            rt.console.borrow_mut().timers.remove(&name);
            push(rt, "", &format!("{name}: {time}"))
        }),
    ]);
    methods(&rt.builtins.function, &console, table);
    Value::Object(console)
}

const MAX_CONSOLE_DEPTH: usize = 32;

fn prefix_of(name: &str) -> &'static str {
    match name {
        "warn" => "[warn] ",
        "error" => "[error] ",
        "debug" => "[debug] ",
        _ => "",
    }
}

fn format_console_message(name: &str, args: &[Value]) -> JsResult<String> {
    if name == "dir" {
        return if args.is_empty() { Ok("undefined".into()) } else { format_value(&args[0]) };
    }
    if name == "table" {
        return format_console_table(args.first().cloned().unwrap_or_default(), args.get(1).cloned().unwrap_or_default());
    }
    format_args(args)
}

/// One value as `console.log` shows it; a RangeError when the text would pass the string limit.
pub fn format_value(value: &Value) -> JsResult<String> {
    match value {
        Value::Undefined => Ok("undefined".into()),
        Value::String(s) => Ok(s.to_rust()),
        other => format_console_value(other, &mut HashSet::new(), 0),
    }
}

fn json_string(s: &crate::value::JsStr) -> String {
    let mut out = String::new();
    quote_units(s.units(), &mut out);
    out
}

fn format_console_value(value: &Value, seen: &mut HashSet<usize>, depth: usize) -> JsResult<String> {
    let o = match value {
        Value::Null => return Ok("null".into()),
        // 2.4.3: a nested `undefined` shows as itself.
        Value::Undefined => return Ok("undefined".into()),
        Value::String(s) => return Ok(json_string(s)),
        Value::Tool(_) => return Ok("[opaque reference]".into()),
        // 2.4.3: a BigInt shows as its literal.
        Value::BigInt(n) => return Ok(format!("{n}n")),
        Value::Object(o) => o.clone(),
        other => return Ok(coerce_to_string(other).to_rust()),
    };
    if depth > MAX_CONSOLE_DEPTH {
        return Ok("...".into());
    }
    if !seen.insert(o.addr()) {
        return Ok("[Circular]".into());
    }
    // 2.4.5: an object's parts count toward the string limit as they are made; once one fails the rest are skipped.
    let mut limited = Limited::default();
    let mut failed: Option<Thrown> = None;
    let out = inspect(
        &o,
        &mut |v: &Value, seen: &mut HashSet<usize>| {
            if failed.is_some() {
                return String::new();
            }
            match format_console_value(v, seen, depth + 1).and_then(|text| limited.add(text)) {
                Ok(text) => text,
                Err(e) => {
                    failed = Some(e);
                    String::new()
                }
            }
        },
        seen,
    );
    seen.remove(&o.addr());
    match failed {
        Some(e) => Err(e),
        None => Ok(out),
    }
}

fn inspect(o: &Obj, item: &mut dyn FnMut(&Value, &mut HashSet<usize>) -> String, seen: &mut HashSet<usize>) -> String {
    match o.kind() {
        ObjKind::Array(a) => {
            let items = a.borrow().items.clone();
            let parts: Vec<String> = items.iter().map(|v| v.as_ref().map(|v| item(v, seen)).unwrap_or_default()).collect();
            format!("[{}]", parts.join(","))
        }
        ObjKind::Error(..) => obj_to_string(o).to_rust(),
        ObjKind::Promise(_) => "[Promise (await it to get its value)]".into(),
        ObjKind::Function(_) if class_info(o).is_some() => {
            let name = own_name(o);
            let name = if name.is_empty() { "(anonymous)".to_string() } else { name };
            let parent = match (class_info(o), o.proto()) {
                (Some(true), Some(p)) if p.is_callable() => own_name(&p),
                _ => String::new(),
            };
            if parent.is_empty() { format!("[class {name}]") } else { format!("[class {name} extends {parent}]") }
        }
        ObjKind::Function(_) | ObjKind::Generator(_) | ObjKind::Iterator(_) => "[opaque reference]".into(),
        ObjKind::Map(m) => {
            let entries: Vec<(Value, Value)> = m.borrow().iter().cloned().collect();
            let parts: Vec<String> = entries.iter().map(|(k, v)| format!("[{},{}]", item(k, seen), item(v, seen))).collect();
            format!("Map({}) [{}]", entries.len(), parts.join(","))
        }
        ObjKind::Set(s) => {
            let values: Vec<Value> = s.borrow().iter().map(|(k, _)| k.clone()).collect();
            let parts: Vec<String> = values.iter().map(|v| item(v, seen)).collect();
            format!("Set({}) [{}]", values.len(), parts.join(","))
        }
        ObjKind::WeakMap(_) => "WeakMap { <items unknown> }".into(),
        ObjKind::WeakSet(_) => "WeakSet { <items unknown> }".into(),
        ObjKind::Headers(h) => {
            let mut map = serde_json::Map::new();
            for (k, v) in h.borrow().combined() {
                map.insert(k, serde_json::Value::String(v));
            }
            format!("Headers {}", crate::data::stringify(&serde_json::Value::Object(map), ""))
        }
        ObjKind::Bytes(b) if b.node => crate::stdlib::buffer::inspect(&b.to_vec()),
        ObjKind::Bytes(b) => {
            let bytes = b.to_vec();
            format!("Uint8Array({}) [{}]", bytes.len(), bytes.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","))
        }
        ObjKind::ArrayBuffer(_) | ObjKind::DataView(_) => crate::stdlib::typed_array::inspect(o).unwrap_or_default(),
        ObjKind::Date(_) | ObjKind::RegExp(_) | ObjKind::URLSearchParams(_) | ObjKind::URL(_) => obj_to_string(o).to_rust(),
        ObjKind::Ordinary | ObjKind::Arguments => {
            // A program accessor shows as `[Getter]`, `[Setter]` or `[Getter/Setter]`; display never calls it.
            let list = crate::object::shown_entries(o);
            let parts: Vec<String> = list
                .iter()
                .map(|(k, v)| {
                    let shown = match v {
                        Ok(v) => item(v, seen),
                        Err(label) => label.to_string(),
                    };
                    format!("{}:{}", json_string(k), shown)
                })
                .collect();
            let shown = format!("{{{}}}", parts.join(","));
            match instance_class_name(o) {
                Some(name) => format!("{name} {shown}"),
                None => shown,
            }
        }
    }
}

/// `Some(derived)` for a class constructor.
fn class_info(o: &Obj) -> Option<bool> {
    o.closure().and_then(|c| c.class.borrow().as_ref().map(|i| i.derived))
}

/// A function's own `name` when it is a string, without running program code.
fn own_name(o: &Obj) -> String {
    match crate::object::own(o, &PropKey::str("name")) {
        Some(crate::object::Slot::Data { value: Value::String(s), .. }) => s.to_rust(),
        _ => String::new(),
    }
}

/// The class an instance was made by, read from its prototype's own `constructor` without running program code.
fn instance_class_name(o: &Obj) -> Option<String> {
    let proto = o.proto()?;
    let Some(crate::object::Slot::Data { value: Value::Object(ctor), .. }) =
        crate::object::own(&proto, &PropKey::str("constructor"))
    else {
        return None;
    };
    class_info(&ctor)?;
    let name = own_name(&ctor);
    (!name.is_empty()).then_some(name)
}

fn format_console_table(value: Value, columns_argument: Value) -> JsResult<String> {
    if value.is_undefined() {
        return Ok("undefined".into());
    }
    // 2.4.3: an opaque value is shown as `console.log` shows it; one inside the data is a cell like any other.
    if is_opaque(&value) {
        return format_value(&value);
    }
    let columns: Option<Vec<String>> = match &columns_argument {
        Value::Object(o) if o.is_array() => Some(o.array_values().iter().map(|v| coerce_to_string(v).to_rust()).collect()),
        _ => None,
    };
    let entries = table_entries(&value);
    let (keys, rows): (Vec<String>, Vec<(String, Vec<Value>)>) = match columns {
        Some(columns) => {
            // 2.4.5: a table has a cell per row and column, each at least a tab: refused before that many are made.
            check_string_length(entries.len().saturating_mul(columns.len()))?;
            // The cells are read straight from each row, a column named twice giving the same cell twice.
            let props: Vec<PropKey> = columns.iter().map(|c| PropKey::str(c)).collect();
            let rows = entries
                .into_iter()
                .map(|(index, item)| {
                    let cells = match &item {
                        Value::Object(o) if !o.is_array() => props.iter().map(|key| shown_property(o, key)).collect(),
                        other => columns
                            .iter()
                            .map(|c| if c == "Value" { other.clone() } else { Value::Undefined })
                            .collect(),
                    };
                    (index, cells)
                })
                .collect();
            (columns, rows)
        }
        None => {
            // An object in several rows is read once: the console calls no getter, so it reads the same each time.
            let mut read: HashMap<usize, usize> = HashMap::new();
            let mut distinct: Vec<Vec<(String, Value)>> = Vec::new();
            let mut rows: Vec<(String, usize)> = Vec::new();
            for (index, item) in entries {
                let at = match &item {
                    Value::Object(o) => *read.entry(o.addr()).or_insert_with(|| {
                        distinct.push(table_values(&item));
                        distinct.len() - 1
                    }),
                    _ => {
                        distinct.push(table_values(&item));
                        distinct.len() - 1
                    }
                };
                rows.push((index, at));
            }
            let mut keys: Vec<String> = Vec::new();
            let mut column: HashMap<String, usize> = HashMap::new();
            for values in &distinct {
                for (k, _) in values {
                    if !column.contains_key(k) {
                        column.insert(k.clone(), keys.len());
                        keys.push(k.clone());
                    }
                }
            }
            check_string_length(rows.len().saturating_mul(keys.len()))?;
            let rows = rows
                .into_iter()
                .map(|(index, at)| {
                    let mut cells = vec![Value::Undefined; keys.len()];
                    for (k, v) in &distinct[at] {
                        cells[column[k]] = v.clone();
                    }
                    (index, cells)
                })
                .collect();
            (keys, rows)
        }
    };
    let mut limited = Limited::default();
    let mut out = std::iter::once("(index)").chain(keys.iter().map(String::as_str)).collect::<Vec<_>>().join("\t");
    for (index, values) in rows {
        out.push('\n');
        out.push_str(&index);
        for v in &values {
            out.push('\t');
            match v {
                Value::Undefined => {}
                Value::String(s) => out.push_str(&limited.add(s.to_rust())?),
                other => out.push_str(&limited.add(format_console_value(other, &mut HashSet::new(), 0)?)?),
            }
        }
    }
    Ok(out)
}

/// The table's rows before their cells are read: an array's items, an object's shown entries, or the value itself.
fn table_entries(data: &Value) -> Vec<(String, Value)> {
    match data {
        Value::Object(o) if o.is_array() => {
            o.array_values().into_iter().enumerate().map(|(i, item)| (i.to_string(), item)).collect()
        }
        Value::Object(o) => crate::object::shown_entries(o).into_iter().map(|(k, v)| (k.to_rust(), shown(v))).collect(),
        other => vec![("0".into(), other.clone())],
    }
}

/// A displayed value: a program accessor's label in place of its value.
fn shown(value: Result<Value, &'static str>) -> Value {
    value.unwrap_or_else(Value::str)
}

/// A column of a row, read through the chain without calling a program getter.
fn shown_property(o: &crate::object::Obj, key: &PropKey) -> Value {
    match crate::object::lookup(o, key) {
        Some(slot) if slot.is_program_accessor() => Value::str(slot.accessor_label()),
        Some(slot) => crate::object::read(slot, &Value::Object(o.clone())).unwrap_or_default(),
        None => Value::Undefined,
    }
}

/// A row's cells by column when no columns are given: an object's shown entries (integer-like keys first), or the
/// value itself under `Value`.
fn table_values(value: &Value) -> Vec<(String, Value)> {
    match value {
        Value::Object(o) if !o.is_array() => {
            let (mut ints, rest): (Vec<_>, Vec<_>) = crate::object::shown_entries(o)
                .into_iter()
                .partition(|(k, _)| crate::object::parse_array_index(k).is_some());
            ints.sort_by_key(|(k, _)| crate::object::parse_array_index(k).unwrap_or(0));
            ints.into_iter().chain(rest).map(|(k, v)| (k.to_rust(), shown(v))).collect()
        }
        other => vec![("Value".into(), other.clone())],
    }
}

impl ConsoleState {
    /// What a session snapshot keeps: the counters, the running timers and the group indent.
    pub(crate) fn snapshot(&self) -> serde_json::Value {
        let mut counts: Vec<_> = self.counts.iter().collect();
        counts.sort();
        let mut timers: Vec<_> = self.timers.iter().collect();
        timers.sort_by(|a, b| a.0.cmp(b.0));
        serde_json::json!({ "counts": counts, "timers": timers, "indent": self.indent })
    }

    pub(crate) fn restore(json: &serde_json::Value) -> ConsoleState {
        let mut state = ConsoleState::default();
        for pair in json["counts"].as_array().into_iter().flatten() {
            state.counts.insert(pair[0].as_str().unwrap_or_default().to_string(), pair[1].as_u64().unwrap_or(0));
        }
        for pair in json["timers"].as_array().into_iter().flatten() {
            state.timers.insert(pair[0].as_str().unwrap_or_default().to_string(), pair[1].as_f64().unwrap_or(0.0));
        }
        state.indent = json["indent"].as_str().unwrap_or_default().to_string();
        state
    }
}
