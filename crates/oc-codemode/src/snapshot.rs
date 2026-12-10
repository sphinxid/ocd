//! Saving a session (`codemode_repl`: `session.save()` and `restore_session`) and unloading its bindings to a store
//! (`session.unload()`), in ocd's own format.
//!
//! A snapshot is a JSON document tagged with [`build_id`]: bytes another build saved are refused. It holds the
//! session's bindings and the heap they reach: objects (their prototype, properties and internal slots), scopes, the
//! session cells, shared memory, and the source of every cell whose functions are reachable. A function is saved as
//! its cell's number and where it stands in that cell's source, with its scope; restoring parses the source again.
//! Built-ins are saved by their path from the global scope (so `Math.max` stays `Math.max`), and a built-in the
//! program changed is saved as the change.
//!
//! What cannot be carried over is saved as lost (documented differences from upstream, which saves its VM's frames):
//! a suspended generator or iterator keeps its properties but no longer works, a pending promise never settles, and
//! a function the host made (or another native function made while running) throws when called.
//!
//! Unloading groups the chosen bindings into islands that share no object with each other, writes each island with
//! the same codec through the session's store, and loads an island back when a cell first reads one of its bindings.
//! An island refers to what stays in memory (session cells, cell scopes, built-ins) instead of copying it.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;

use base64::Engine;
use serde_json::{Value as Json, json};

use crate::ast::{FunctionKind, Loc};
use crate::interp::errors::{DiagnosticKind, ERROR_TYPES, ErrorType, JsResult, PendingThrow, Thrown, type_error};
use crate::interp::function::{ClassInfo, Closure, FuncImpl, FuncKind, NResult, NativeFn};
use crate::interp::iteration::{Mode, SavedCursor};
use crate::interp::runner::PState;
use crate::interp::{Binding, CellSource, CellValue, Env, Rt, SessionCell};
use crate::object::{ArrayData, Attributes, Half, MapData, Obj, ObjKind, Slot, WeakData};
use crate::session::{Driver, Entry, Island, Kind, SessionError, Summary, UnloadResult};
use crate::value::{JsStr, PropKey, Sym, Value};

const FORMAT: u32 = 1;
const BUILD: &str = concat!("ocd-codemode ", env!("CARGO_PKG_VERSION"), "+session-", "1");

/// The build snapshots are tagged with: a snapshot or island another build wrote is refused, so a host keeping
/// saved sessions can discard those whose build differs.
pub fn build_id() -> &'static str {
    BUILD
}

fn invalid(message: impl std::fmt::Display) -> SessionError {
    SessionError(format!("Invalid snapshot: {message}"))
}

fn damaged() -> SessionError {
    invalid("it refers to state it does not hold.")
}

/// Something an island refers to that stays in memory.
#[derive(Clone)]
pub enum Extern {
    Cell(Rc<SessionCell>),
    Env(Env),
    Obj(Obj),
}

/// The function and class nodes of one cell's source, by where they stand.
#[derive(Default)]
pub struct Nodes {
    functions: HashMap<(u32, u32, u8), Rc<crate::ast::Function>>,
    classes: HashMap<(u32, u32), Rc<crate::ast::Class>>,
}

fn kind_code(kind: FunctionKind) -> u8 {
    match kind {
        FunctionKind::Declaration => 0,
        FunctionKind::Expression => 1,
        FunctionKind::Arrow => 2,
    }
}

/// The nodes of cell `id`'s source (parsed again once per session).
fn nodes(shared: &crate::session::Shared, id: u32) -> Option<Rc<Nodes>> {
    if let Some(found) = shared.nodes.borrow().get(&id) {
        return Some(found.clone());
    }
    let source = shared.sources.borrow().get(&id).cloned()?;
    let (_, parsed) = crate::parser::collect_nodes(|| crate::codemode::parse_program(&source.code));
    let mut out = Nodes::default();
    for node in parsed {
        match node {
            crate::parser::Node::Function(f) => {
                out.functions.entry((f.loc.start, f.loc.end, kind_code(f.kind))).or_insert(f);
            }
            crate::parser::Node::Class(c) => {
                out.classes.entry((c.loc.start, c.loc.end)).or_insert(c);
            }
        }
    }
    let out = Rc::new(out);
    shared.nodes.borrow_mut().insert(id, out.clone());
    Some(out)
}

/// A decoded snapshot, checked against this build.
pub struct Snapshot {
    doc: Json,
}

impl Snapshot {
    pub fn decode(bytes: &[u8]) -> Result<Snapshot, SessionError> {
        let doc: Json =
            serde_json::from_slice(bytes).map_err(|e| invalid(format!("the bytes are not UTF-8 JSON ({e}).")))?;
        if !doc.is_object() {
            return Err(invalid("the snapshot is not an object."));
        }
        let build = doc["build"].as_str().unwrap_or_default();
        if doc["format"].as_u64() != Some(FORMAT as u64) || build != BUILD {
            return Err(SessionError(format!(
                "This state was saved by another ocd build ({build}); this runtime is {BUILD}, so it can't resume it."
            )));
        }
        Ok(Snapshot { doc })
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Built-ins

struct BaseEntry {
    path: Rc<str>,
    obj: Obj,
    props: Vec<(PropKey, Slot)>,
    proto: Option<Obj>,
    extensible: bool,
}

/// Every built-in object the session started with, by path, and how it was then.
pub struct Baseline {
    paths: HashMap<usize, Rc<str>>,
    by_path: HashMap<Rc<str>, Obj>,
    entries: Vec<BaseEntry>,
}

thread_local! {
    /// The built-ins of the session on this thread (islands refer to them instead of copying them).
    static BUILTINS: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
}

fn key_text(key: &PropKey) -> String {
    match key {
        PropKey::Str(s) => s.to_rust(),
        PropKey::Sym(s) => format!("[{}]", s.label()),
    }
}

impl Baseline {
    pub fn take(rt: &Rt, global: &Env) -> Baseline {
        let mut roots: Vec<(String, Obj)> = Vec::new();
        let mut names: Vec<Rc<str>> = global.vars.borrow().keys().cloned().collect();
        names.sort();
        for name in names {
            let value = global.vars.borrow().get(&name).map(|b| b.value.clone());
            if let Some(Value::Object(o)) = value {
                roots.push((name.to_string(), o));
            }
        }
        let b = &rt.builtins;
        let internal: [(&str, &Obj); 32] = [
            ("object", &b.object),
            ("function", &b.function),
            ("array", &b.array),
            ("string", &b.string),
            ("number", &b.number),
            ("bigint", &b.bigint),
            ("boolean", &b.boolean),
            ("symbol", &b.symbol),
            ("date", &b.date),
            ("regexp", &b.regexp),
            ("map", &b.map),
            ("set", &b.set),
            ("weak_map", &b.weak_map),
            ("weak_set", &b.weak_set),
            ("url", &b.url),
            ("url_search_params", &b.url_search_params),
            ("headers", &b.headers),
            ("array_buffer", &b.array_buffer),
            ("data_view", &b.data_view),
            ("uint8_array", &b.uint8_array),
            ("buffer", &b.buffer),
            ("text_encoder", &b.text_encoder),
            ("text_decoder", &b.text_decoder),
            ("promise", &b.promise),
            ("iterator", &b.iterator),
            ("iterator_helper", &b.iterator_helper),
            ("async_iterator", &b.async_iterator),
            ("generator", &b.generator),
            ("async_generator", &b.async_generator),
            ("generator_function", &b.generator_function),
            ("async_generator_function", &b.async_generator_function),
            ("async_function", &b.async_function),
        ];
        for (name, o) in internal {
            roots.push((format!("%{name}"), o.clone()));
        }
        for (t, o) in &b.errors {
            roots.push((format!("%{}", t.name()), o.clone()));
        }
        let mut baseline = Baseline { paths: HashMap::new(), by_path: HashMap::new(), entries: Vec::new() };
        let mut queue: VecDeque<(String, Obj)> = roots.into();
        while let Some((path, obj)) = queue.pop_front() {
            if baseline.paths.contains_key(&obj.addr()) {
                continue;
            }
            let path: Rc<str> = Rc::from(path.as_str());
            baseline.paths.insert(obj.addr(), path.clone());
            baseline.by_path.insert(path.clone(), obj.clone());
            let props: Vec<(PropKey, Slot)> = obj.0.props.borrow().iter().map(|(k, s)| (k.clone(), s.clone())).collect();
            for (key, slot) in &props {
                match slot {
                    Slot::Data { value: Value::Object(o), .. } => {
                        queue.push_back((format!("{path}.{}", key_text(key)), o.clone()))
                    }
                    Slot::Accessor { get, set, .. } => {
                        if let Some(Half::Program(o)) = get {
                            queue.push_back((format!("{path}.{}#get", key_text(key)), o.clone()));
                        }
                        if let Some(Half::Program(o)) = set {
                            queue.push_back((format!("{path}.{}#set", key_text(key)), o.clone()));
                        }
                    }
                    _ => {}
                }
            }
            let proto = obj.0.proto.borrow().clone();
            if let Some(p) = &proto {
                queue.push_back((format!("{path}#proto"), p.clone()));
            }
            let extensible = obj.0.extensible.get();
            baseline.entries.push(BaseEntry { path, obj, props, proto, extensible });
        }
        BUILTINS.with(|b| *b.borrow_mut() = baseline.paths.keys().copied().collect());
        baseline
    }
}

fn same_half<F: ?Sized>(a: &Option<Half<Rc<F>>>, b: &Option<Half<Rc<F>>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Half::Program(x)), Some(Half::Program(y))) => Obj::ptr_eq(x, y),
        (Some(Half::Native(x)), Some(Half::Native(y))) => Rc::ptr_eq(x, y),
        _ => false,
    }
}

fn same_slot(a: &Slot, b: &Slot) -> bool {
    match (a, b) {
        (Slot::Data { value: v1, attrs: a1 }, Slot::Data { value: v2, attrs: a2 }) => {
            let same = match (v1, v2) {
                (Value::Object(x), Value::Object(y)) => Obj::ptr_eq(x, y),
                _ => v1.same_value(v2),
            };
            same && attrs_bits(a1) == attrs_bits(a2)
        }
        (
            Slot::Accessor { get: g1, set: s1, enumerable: e1, configurable: c1 },
            Slot::Accessor { get: g2, set: s2, enumerable: e2, configurable: c2 },
        ) => same_half(g1, g2) && same_half(s1, s2) && e1 == e2 && c1 == c2,
        _ => false,
    }
}

/// A built-in the program changed: the properties it added, replaced or deleted, and its prototype and
/// extensibility when they changed.
struct Change {
    entry: usize,
    props: Vec<(PropKey, Option<Slot>)>,
    proto: Option<Option<Obj>>,
    extensible: Option<bool>,
}

fn changes(baseline: &Baseline) -> Vec<Change> {
    let mut out = Vec::new();
    for (index, entry) in baseline.entries.iter().enumerate() {
        let props = entry.obj.0.props.borrow();
        let mut changed: Vec<(PropKey, Option<Slot>)> = Vec::new();
        for (key, slot) in props.iter() {
            match entry.props.iter().find(|(k, _)| k == key) {
                Some((_, before)) if same_slot(before, slot) => {}
                _ => changed.push((key.clone(), Some(slot.clone()))),
            }
        }
        for (key, _) in &entry.props {
            if !props.contains_key(key) {
                changed.push((key.clone(), None));
            }
        }
        let proto = entry.obj.0.proto.borrow().clone();
        let proto_changed = match (&proto, &entry.proto) {
            (Some(a), Some(b)) => !Obj::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        let extensible = entry.obj.0.extensible.get();
        if !changed.is_empty() || proto_changed || extensible != entry.extensible {
            out.push(Change {
                entry: index,
                props: changed,
                proto: proto_changed.then_some(proto),
                extensible: (extensible != entry.extensible).then_some(extensible),
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// Encoding

fn attrs_bits(a: &Attributes) -> u8 {
    (a.writable as u8) | ((a.enumerable as u8) << 1) | ((a.configurable as u8) << 2)
}

fn bits_attrs(bits: u64) -> Attributes {
    Attributes { writable: bits & 1 != 0, enumerable: bits & 2 != 0, configurable: bits & 4 != 0 }
}

fn units_json(units: &[u16]) -> Json {
    match String::from_utf16(units) {
        Ok(s) => Json::String(s),
        Err(_) => json!(["S", units]),
    }
}

fn json_units(json: &Json) -> Vec<u16> {
    match json {
        Json::String(s) => s.encode_utf16().collect(),
        Json::Array(a) => a
            .get(1)
            .and_then(Json::as_array)
            .map(|u| u.iter().map(|x| x.as_u64().unwrap_or(0) as u16).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn loc_json(loc: Loc) -> Json {
    json!([loc.line, loc.column, loc.start, loc.end])
}

fn json_loc(json: &Json) -> Option<Loc> {
    let a = json.as_array()?;
    let n = |i: usize| a.get(i).and_then(Json::as_u64).unwrap_or(0) as u32;
    Some(Loc { line: n(0), column: n(1), start: n(2), end: n(3) })
}

fn string_pairs(json: &Json) -> Vec<(String, String)> {
    json.as_array()
        .into_iter()
        .flatten()
        .map(|p| (p[0].as_str().unwrap_or_default().to_string(), p[1].as_str().unwrap_or_default().to_string()))
        .collect()
}

fn addr<T: ?Sized>(rc: &Rc<T>) -> usize {
    Rc::as_ptr(rc) as *const u8 as usize
}

struct Enc<'a> {
    rt: &'a Rt,
    /// Built-ins by path (a save); `None` for an island, which refers to them as externs.
    baseline: Option<&'a Baseline>,
    externs: Vec<Extern>,
    extern_index: HashMap<usize, usize>,
    objs: HashMap<usize, usize>,
    obj_json: Vec<Json>,
    envs: HashMap<usize, usize>,
    env_json: Vec<Json>,
    cells: HashMap<usize, usize>,
    cell_json: Vec<Json>,
    mems: HashMap<usize, usize>,
    mem_json: Vec<Json>,
    islands: HashMap<usize, usize>,
    island_json: Vec<Json>,
    sources: BTreeSet<u32>,
    /// The key of the property being encoded (names an unnamed host function).
    hint: Option<String>,
    /// What the encoding holds on to, so no address it recorded is reused meanwhile.
    keep: Vec<Box<dyn std::any::Any>>,
}

impl<'a> Enc<'a> {
    fn new(rt: &'a Rt, baseline: Option<&'a Baseline>) -> Enc<'a> {
        Enc {
            rt,
            baseline,
            externs: Vec::new(),
            extern_index: HashMap::new(),
            objs: HashMap::new(),
            obj_json: Vec::new(),
            envs: HashMap::new(),
            env_json: Vec::new(),
            cells: HashMap::new(),
            cell_json: Vec::new(),
            mems: HashMap::new(),
            mem_json: Vec::new(),
            islands: HashMap::new(),
            island_json: Vec::new(),
            sources: BTreeSet::new(),
            hint: None,
            keep: Vec::new(),
        }
    }

    fn island(&self) -> bool {
        self.baseline.is_none()
    }

    fn external(&mut self, key: usize, make: impl FnOnce() -> Extern) -> Json {
        let index = match self.extern_index.get(&key) {
            Some(i) => *i,
            None => {
                self.externs.push(make());
                self.extern_index.insert(key, self.externs.len() - 1);
                self.externs.len() - 1
            }
        };
        json!(["x", index])
    }

    /// The objects, scopes and memory the encoding copied (what an island shares with others).
    fn reached(&self) -> HashSet<usize> {
        self.objs.keys().chain(self.envs.keys()).chain(self.mems.keys()).copied().collect()
    }

    fn number(n: f64) -> Json {
        if n.is_finite()
            && !(n == 0.0 && n.is_sign_negative())
            && let Some(json) = serde_json::Number::from_f64(n)
        {
            return Json::Number(json);
        }
        let text = if n.is_nan() {
            "NaN"
        } else if n == f64::INFINITY {
            "Infinity"
        } else if n == f64::NEG_INFINITY {
            "-Infinity"
        } else {
            "-0"
        };
        json!(["n", text])
    }

    fn value(&mut self, v: &Value) -> Json {
        match v {
            Value::Undefined => json!(["u"]),
            Value::Null => Json::Null,
            Value::Bool(b) => Json::Bool(*b),
            Value::Number(n) => Self::number(*n),
            Value::String(s) => match String::from_utf16(s.units()) {
                Ok(text) => json!(["s", text]),
                Err(_) => json!(["S", s.units()]),
            },
            Value::BigInt(b) => json!(["i", b.to_string()]),
            Value::Symbol(sym) => json!(["y", sym.label()]),
            Value::Object(o) => self.obj(o),
            Value::Tool(t) => json!(["t", t.path().iter().map(|p| p.to_string()).collect::<Vec<_>>()]),
        }
    }

    fn key(&self, key: &PropKey) -> Json {
        match key {
            PropKey::Str(s) => units_json(s.units()),
            PropKey::Sym(sym) => json!(["y", sym.label()]),
        }
    }

    fn obj(&mut self, o: &Obj) -> Json {
        if let Some(path) = self.baseline.and_then(|b| b.paths.get(&o.addr())) {
            return json!(["b", path.to_string()]);
        }
        if self.island() && BUILTINS.with(|b| b.borrow().contains(&o.addr())) {
            let o = o.clone();
            return self.external(o.addr(), || Extern::Obj(o));
        }
        if let Some(i) = self.objs.get(&o.addr()) {
            return json!(["o", i]);
        }
        let index = self.obj_json.len();
        self.objs.insert(o.addr(), index);
        self.obj_json.push(Json::Null);
        self.keep.push(Box::new(o.clone()));
        let encoded = self.object(o);
        self.obj_json[index] = encoded;
        json!(["o", index])
    }

    fn mem(&mut self, m: &crate::object::Memory) -> Json {
        let key = addr(m);
        if let Some(i) = self.mems.get(&key) {
            return json!(i);
        }
        let index = self.mem_json.len();
        self.mems.insert(key, index);
        self.keep.push(Box::new(m.clone()));
        self.mem_json.push(Json::String(base64::engine::general_purpose::STANDARD.encode(&*m.borrow())));
        json!(index)
    }

    fn env(&mut self, env: &Env) -> Json {
        let global = self.rt.global.borrow().clone();
        if global.as_ref().is_some_and(|g| Rc::ptr_eq(g, env)) {
            return json!(["g"]);
        }
        if self.island() && env.source.is_some() {
            let env = env.clone();
            return self.external(addr(&env), || Extern::Env(env));
        }
        let key = addr(env);
        if let Some(i) = self.envs.get(&key) {
            return json!(["e", i]);
        }
        let index = self.env_json.len();
        self.envs.insert(key, index);
        self.env_json.push(Json::Null);
        self.keep.push(Box::new(env.clone()));
        let parent = match &env.parent {
            Some(p) => self.env(p),
            None => Json::Null,
        };
        let source = env.source.as_ref().map(|s| {
            self.sources.insert(s.id);
            s.id
        });
        let mut vars: Vec<(Rc<str>, Binding)> = env.vars.borrow().iter().map(|(k, b)| (k.clone(), b.clone())).collect();
        vars.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = Vec::new();
        for (name, binding) in vars {
            let value = self.value(&binding.value);
            let cell = binding.cell.as_ref().map(|c| self.cell(c)).unwrap_or(Json::Null);
            out.push(json!([name.to_string(), binding.mutable, binding.initialized, value, cell]));
        }
        self.env_json[index] = json!({ "p": parent, "src": source, "v": out });
        json!(["e", index])
    }

    fn cell(&mut self, cell: &Rc<SessionCell>) -> Json {
        if self.island() {
            let cell = cell.clone();
            return self.external(addr(&cell), || Extern::Cell(cell));
        }
        let key = addr(cell);
        if let Some(i) = self.cells.get(&key) {
            return json!(["c", i]);
        }
        let index = self.cell_json.len();
        self.cells.insert(key, index);
        self.cell_json.push(Json::Null);
        self.keep.push(Box::new(cell.clone()));
        let current = cell.value.borrow().clone();
        let encoded = match current {
            CellValue::Hole => json!({ "h": true }),
            CellValue::Value(v) => json!({ "v": self.value(&v) }),
            CellValue::Unloaded(island) => json!({ "u": self.island_ref(&island) }),
        };
        self.cell_json[index] = encoded;
        json!(["c", index])
    }

    fn island_ref(&mut self, island: &Rc<Island>) -> usize {
        let key = addr(island);
        if let Some(i) = self.islands.get(&key) {
            return *i;
        }
        let index = self.island_json.len();
        self.islands.insert(key, index);
        self.island_json.push(Json::Null);
        self.keep.push(Box::new(island.clone()));
        let cells: Vec<Json> = island.cells.iter().map(|c| self.cell(c)).collect();
        let externs: Vec<Json> = island
            .externs
            .iter()
            .map(|e| match e {
                Extern::Cell(c) => self.cell(c),
                Extern::Env(env) => self.env(env),
                Extern::Obj(o) => self.obj(o),
            })
            .collect();
        let summaries: Vec<Json> = island.summaries.iter().map(|s| json!([s.type_, s.size_hint, s.preview])).collect();
        let names: Vec<String> = island.names.iter().map(|n| n.to_string()).collect();
        self.island_json[index] =
            json!({ "key": island.key, "names": names, "cells": cells, "summaries": summaries, "externs": externs });
        index
    }

    fn slot(&mut self, slot: &Slot) -> Json {
        match slot {
            Slot::Data { value, attrs } => json!(["d", self.value(value), attrs_bits(attrs)]),
            Slot::Accessor { get, set, enumerable, configurable } => {
                let get = match get {
                    Some(Half::Program(o)) => self.obj(o),
                    _ => Json::Null,
                };
                let set = match set {
                    Some(Half::Program(o)) => self.obj(o),
                    _ => Json::Null,
                };
                json!(["a", get, set, ((*enumerable as u8) << 1) | ((*configurable as u8) << 2)])
            }
        }
    }

    fn object(&mut self, o: &Obj) -> Json {
        let hint = self.hint.take();
        let proto = o.0.proto.borrow().clone();
        let proto = match &proto {
            Some(p) => self.obj(p),
            None => Json::Null,
        };
        let entries: Vec<(PropKey, Slot)> = o.0.props.borrow().iter().map(|(k, s)| (k.clone(), s.clone())).collect();
        let props: Vec<Json> = entries
            .iter()
            .map(|(k, s)| {
                self.hint = Some(key_text(k));
                let slot = self.slot(s);
                self.hint = None;
                json!([self.key(k), slot])
            })
            .collect();
        let mut out = json!({ "p": proto, "x": o.0.extensible.get(), "props": props });
        let kind = match o.kind() {
            ObjKind::Ordinary => json!({ "k": "O" }),
            ObjKind::Arguments => json!({ "k": "A" }),
            ObjKind::Array(a) => {
                let (items, bits) = {
                    let a = a.borrow();
                    (a.items.clone(), attrs_bits(&a.elements))
                };
                let items: Vec<Json> =
                    items.iter().map(|i| i.as_ref().map(|v| self.value(v)).unwrap_or(json!(["h"]))).collect();
                json!({ "k": "a", "items": items, "el": bits })
            }
            ObjKind::Error(host, stack) => {
                let host = host.borrow().clone().map(|p| {
                    json!({
                        "t": p.error_type.name(),
                        "m": p.message,
                        "kd": p.kind.as_str(),
                        "n": p.node.borrow().map(loc_json),
                        "u": p.unlocated,
                        "tr": p.trace.borrow().clone(),
                        "sg": p.suggestions,
                    })
                });
                json!({ "k": "e", "host": host, "stack": stack.borrow().clone() })
            }
            ObjKind::Function(f) => self.function(o, f, hint),
            ObjKind::Promise(p) => {
                let (s, v) = match p.state() {
                    PState::Pending => ("p", Json::Null),
                    PState::Fulfilled => {
                        let v = match crate::interp::runner::settled_result(p) {
                            Some(Ok(v)) => v,
                            _ => Value::Undefined,
                        };
                        ("f", self.value(&v))
                    }
                    PState::Rejected => {
                        let v = match crate::interp::runner::settled_result(p) {
                            Some(Err(e)) => crate::interp::eval::materialize(self.rt, &e),
                            _ => Value::Undefined,
                        };
                        ("r", self.value(&v))
                    }
                };
                json!({ "k": "P", "s": s, "v": v })
            }
            ObjKind::Iterator(cursor) => match cursor.saved() {
                Some(saved) => self.cursor(saved),
                // Lost: a helper's walk cannot be carried over.
                None => json!({ "k": "O" }),
            },
            // Lost: a suspended body cannot be carried over.
            ObjKind::Generator(_) => json!({ "k": "O" }),
            ObjKind::WeakMap(w) | ObjKind::WeakSet(w) => {
                let set = matches!(o.kind(), ObjKind::WeakSet(_));
                let live: Vec<(Obj, Value)> = w
                    .borrow()
                    .entries
                    .values()
                    .filter_map(|(k, v)| k.upgrade().map(|k| (Obj(k), v.clone())))
                    .collect();
                let entries: Vec<Json> = live.iter().map(|(k, v)| json!([self.obj(k), self.value(v)])).collect();
                json!({ "k": if set { "WS" } else { "W" }, "entries": entries })
            }
            ObjKind::Date(t) => json!({ "k": "D", "t": Self::number(t.get()) }),
            ObjKind::RegExp(r) => {
                json!({ "k": "R", "src": r.source, "fl": r.flags, "li": Self::number(r.last_index()) })
            }
            ObjKind::Map(m) | ObjKind::Set(m) => {
                let is_map = matches!(o.kind(), ObjKind::Map(_));
                let entries: Vec<(Value, Value)> = m.borrow().entries.iter().flatten().cloned().collect();
                let entries: Vec<Json> = entries.iter().map(|(k, v)| json!([self.value(k), self.value(v)])).collect();
                json!({ "k": if is_map { "M" } else { "St" }, "entries": entries })
            }
            ObjKind::URLSearchParams(p) => json!({ "k": "Q", "list": p.list.borrow().clone() }),
            ObjKind::Headers(h) => {
                let (map, cookies) = h.borrow().parts();
                json!({ "k": "Hd", "map": map, "cookies": cookies })
            }
            ObjKind::URL(_) => {
                let (href, params) = crate::stdlib::url::url_parts(o).unwrap_or_default();
                let params = params.map(|p| self.obj(&p)).unwrap_or(Json::Null);
                json!({ "k": "U", "href": href, "params": params })
            }
            ObjKind::Bytes(b) => {
                let ab = b.array_buffer.borrow().clone();
                let ab = ab.map(|a| self.obj(&a)).unwrap_or(Json::Null);
                json!({ "k": "u8", "mem": self.mem(&b.buffer), "off": b.offset, "len": b.length, "node": b.node, "ab": ab })
            }
            ObjKind::ArrayBuffer(m) => json!({ "k": "ab", "mem": self.mem(m) }),
            ObjKind::DataView(d) => {
                let buffer = self.obj(&d.buffer);
                json!({ "k": "dv", "buf": buffer, "mem": self.mem(&d.memory), "off": d.offset, "len": d.length })
            }
        };
        if let (Json::Object(out), Json::Object(kind)) = (&mut out, kind) {
            out.extend(kind);
        }
        out
    }

    fn cursor(&mut self, saved: SavedCursor) -> Json {
        let mode = |m: Mode| match m {
            Mode::Keys => 0,
            Mode::Values => 1,
            Mode::Entries => 2,
        };
        match saved {
            SavedCursor::Array { target, index, mode: m } => {
                let target = target.map(|t| self.obj(&t)).unwrap_or(Json::Null);
                json!({ "k": "I", "c": "a", "t": target, "i": index, "m": mode(m) })
            }
            SavedCursor::Map { target, index, mode: m, tag } => {
                let target = target.map(|t| self.obj(&t)).unwrap_or(Json::Null);
                json!({ "k": "I", "c": "m", "t": target, "i": index, "m": mode(m), "tag": tag })
            }
            SavedCursor::List { items, tag } => {
                let items: Vec<Json> = items.iter().map(|v| self.value(v)).collect();
                json!({ "k": "I", "c": "l", "items": items, "tag": tag })
            }
        }
    }

    fn function(&mut self, o: &Obj, f: &FuncKind, hint: Option<String>) -> Json {
        match &f.imp {
            FuncImpl::Closure(c) => {
                let env = c.env.borrow().clone();
                let class = c.class.borrow().clone();
                let scope = env.clone().or_else(|| class.as_ref().map(|i| i.env.clone()));
                let src = scope.and_then(|e| e.cell_source()).map(|s| s.id);
                if let Some(id) = src {
                    self.sources.insert(id);
                }
                let env_json = env.as_ref().map(|e| self.env(e)).unwrap_or(Json::Null);
                let home = c.home.borrow().clone();
                let home = home.map(|h| self.obj(&h)).unwrap_or(Json::Null);
                let class = class.map(|info| {
                    let fields: Vec<Json> = info.fields.iter().map(|(k, i)| json!([self.key(k), i])).collect();
                    json!({
                        "d": info.derived,
                        "loc": loc_json(info.node.loc),
                        "env": self.env(&info.env),
                        "proto": self.obj(&info.proto),
                        "fields": fields,
                    })
                });
                json!({
                    "k": "f",
                    "len": f.length,
                    "src": src,
                    "loc": loc_json(c.func.loc),
                    "fk": kind_code(c.func.kind),
                    "env": env_json,
                    "home": home,
                    "class": class,
                    "text": c.text.get().map(loc_json),
                })
            }
            FuncImpl::Native(_) => {
                let bound = self.rt.bound.borrow().get(&o.addr()).cloned();
                if let Some(parts) = bound {
                    let (target, this, args) = parts.borrow().clone();
                    let args: Vec<Json> = args.iter().map(|a| self.value(a)).collect();
                    let target = self.value(&target);
                    let this = self.value(&this);
                    return json!({ "k": "B", "len": f.length, "target": target, "this": this, "args": args });
                }
                let hosted = self.rt.hosted.borrow().get(&o.addr()).map(|(_, h)| h.name().to_string());
                let mut name = hosted.unwrap_or_else(|| match crate::object::peek(o, &PropKey::str("name")) {
                    Value::String(s) => s.to_rust(),
                    _ => String::new(),
                });
                if name.is_empty() {
                    name = hint.unwrap_or_else(|| "anonymous".into());
                }
                json!({ "k": "N", "len": f.length, "name": name })
            }
        }
    }

    fn heap(&mut self) -> Json {
        json!({
            "objs": std::mem::take(&mut self.obj_json),
            "envs": std::mem::take(&mut self.env_json),
            "cells": std::mem::take(&mut self.cell_json),
            "mems": std::mem::take(&mut self.mem_json),
        })
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Decoding

/// A function that was lost with the run: calling it throws upstream's error.
fn lost_function(name: String) -> NativeFn {
    NativeFn {
        call: Rc::new(move |_, _, _, _| {
            NResult::err(type_error(format!(
                "The function {name} came from the host and was lost when the run was suspended; get it again after resuming."
            )))
        }),
        construct: None,
        callback: true,
    }
}

struct Dec<'a> {
    rt: &'a Rt,
    shared: &'a crate::session::Shared,
    baseline: Option<&'a Baseline>,
    externs: Vec<Extern>,
    heap: &'a Json,
    objs: Vec<Option<Obj>>,
    envs: Vec<Option<Env>>,
    cells: Vec<Option<Rc<SessionCell>>>,
    mems: Vec<crate::object::Memory>,
    slots: Vec<crate::object::BufferSlot>,
}

fn array<'j>(json: &'j Json, what: &str) -> Result<&'j Vec<Json>, SessionError> {
    json.as_array().ok_or_else(|| invalid(format!("{what} is not a list.")))
}

impl<'a> Dec<'a> {
    fn new(
        rt: &'a Rt,
        shared: &'a crate::session::Shared,
        baseline: Option<&'a Baseline>,
        externs: Vec<Extern>,
        heap: &'a Json,
    ) -> Dec<'a> {
        let count = |k: &str| heap[k].as_array().map(|a| a.len()).unwrap_or(0);
        let mems: Vec<crate::object::Memory> = heap["mems"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| {
                let bytes =
                    base64::engine::general_purpose::STANDARD.decode(m.as_str().unwrap_or_default()).unwrap_or_default();
                Rc::new(RefCell::new(bytes))
            })
            .collect();
        let slots = mems.iter().map(|_| Rc::new(RefCell::new(None))).collect();
        Dec {
            rt,
            shared,
            baseline,
            externs,
            heap,
            objs: vec![None; count("objs")],
            envs: vec![None; count("envs")],
            cells: vec![None; count("cells")],
            mems,
            slots,
        }
    }

    fn cell(&mut self, i: usize) -> Option<Rc<SessionCell>> {
        let slot = self.cells.get_mut(i)?;
        Some(slot.get_or_insert_with(|| SessionCell::new(CellValue::Hole, 0)).clone())
    }

    fn cell_ref(&mut self, r: &Json) -> Option<Rc<SessionCell>> {
        let i = r.get(1)?.as_u64()? as usize;
        match r[0].as_str()? {
            "c" => self.cell(i),
            "x" => match self.externs.get(i)? {
                Extern::Cell(c) => Some(c.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    fn env(&mut self, r: &Json) -> Option<Env> {
        match r[0].as_str()? {
            "g" => self.rt.global.borrow().clone(),
            "x" => match self.externs.get(r[1].as_u64()? as usize)? {
                Extern::Env(e) => Some(e.clone()),
                _ => None,
            },
            "e" => {
                let i = r[1].as_u64()? as usize;
                if let Some(e) = self.envs.get(i)? {
                    return Some(e.clone());
                }
                let json = &self.heap["envs"][i];
                let parent = if json["p"].is_null() { None } else { Some(self.env(&json["p"])?) };
                let env = match json["src"].as_u64() {
                    Some(id) => {
                        let source = self.shared.sources.borrow().get(&(id as u32)).cloned()?;
                        crate::interp::new_cell_env(parent.as_ref(), source)
                    }
                    None => crate::interp::new_env(parent.as_ref()),
                };
                self.envs[i] = Some(env.clone());
                Some(env)
            }
            _ => None,
        }
    }

    fn obj(&mut self, r: &Json) -> Option<Obj> {
        match r[0].as_str()? {
            "b" => {
                let path = r[1].as_str()?;
                match self.baseline.and_then(|b| b.by_path.get(path).cloned()) {
                    Some(o) => Some(o),
                    // A built-in this runtime lacks (an extension's global it no longer has): lost.
                    None => {
                        let name = path.split(['.', '#']).next().unwrap_or_default().to_string();
                        Some(crate::interp::function::native(
                            &self.rt.builtins.function,
                            &name,
                            0,
                            lost_function(name.clone()),
                        ))
                    }
                }
            }
            "x" => match self.externs.get(r[1].as_u64()? as usize)? {
                Extern::Obj(o) => Some(o.clone()),
                _ => None,
            },
            "o" => self.alloc(r[1].as_u64()? as usize),
            _ => None,
        }
    }

    /// Makes object `i` with its kind and what the kind needs at once; its properties are filled later.
    fn alloc(&mut self, i: usize) -> Option<Obj> {
        if let Some(o) = self.objs.get(i)? {
            return Some(o.clone());
        }
        let heap = self.heap;
        let json = &heap["objs"][i];
        let rt = self.rt;
        let length = || json["len"].as_u64().unwrap_or(0) as usize;
        let obj = match json["k"].as_str()? {
            "O" => Obj::new(None, ObjKind::Ordinary),
            "A" => Obj::new(None, ObjKind::Arguments),
            "a" => Obj::new(
                None,
                ObjKind::Array(RefCell::new(ArrayData {
                    items: Vec::new(),
                    elements: bits_attrs(json["el"].as_u64().unwrap_or(7)),
                })),
            ),
            "e" => Obj::new(
                None,
                ObjKind::Error(RefCell::new(None), RefCell::new(json["stack"].as_str().map(String::from))),
            ),
            "f" => {
                let src = json["src"].as_u64()? as u32;
                let loc = json_loc(&json["loc"])?;
                let nodes = nodes(self.shared, src)?;
                let func = nodes.functions.get(&(loc.start, loc.end, json["fk"].as_u64()? as u8))?.clone();
                let env = if json["env"].is_null() { None } else { Some(self.env(&json["env"])?) };
                let closure = Rc::new(Closure::new(func, env));
                closure.text.set(json_loc(&json["text"]));
                Obj::new(None, ObjKind::Function(FuncKind { length: length(), imp: FuncImpl::Closure(closure) }))
            }
            "B" => {
                let parts: crate::interp::BoundParts =
                    Rc::new(RefCell::new((Value::Undefined, Value::Undefined, Vec::new())));
                let native = crate::interp::bound_native(parts.clone());
                let o = Obj::new(None, ObjKind::Function(FuncKind::native(native, length())));
                rt.bound.borrow_mut().insert(o.addr(), parts);
                o
            }
            "N" => {
                let name = json["name"].as_str().unwrap_or_default().to_string();
                Obj::new(None, ObjKind::Function(FuncKind::native(lost_function(name), length())))
            }
            "P" => rt.runner.new_promise(rt).ok()?,
            "D" => Obj::new(None, ObjKind::Date(Cell::new(number(&json["t"])))),
            "R" => {
                let flags: Vec<u16> = json["fl"].as_str()?.encode_utf16().collect();
                let data = crate::stdlib::regexp::RegExpData::new(&JsStr::from(json["src"].as_str()?), &flags).ok()?;
                data.set_last_index(number(&json["li"]));
                Obj::new(None, ObjKind::RegExp(data))
            }
            "I" => {
                let mode = match json["m"].as_u64() {
                    Some(0) => Mode::Keys,
                    Some(2) => Mode::Entries,
                    _ => Mode::Values,
                };
                let tag = match json["tag"].as_str() {
                    Some("Set Iterator") => "Set Iterator",
                    Some("Map Iterator") => "Map Iterator",
                    Some("Array Iterator") => "Array Iterator",
                    Some("String Iterator") => "String Iterator",
                    Some("URLSearchParams Iterator") => "URLSearchParams Iterator",
                    Some("Headers Iterator") => "Headers Iterator",
                    _ => "Iterator",
                };
                let target = if json["t"].is_null() { None } else { Some(self.obj(&json["t"])?) };
                let index = json["i"].as_u64().unwrap_or(0) as usize;
                let saved = match json["c"].as_str()? {
                    "a" => SavedCursor::Array { target, index, mode },
                    "m" => SavedCursor::Map { target, index, mode, tag },
                    _ => {
                        let mut items = Vec::new();
                        for v in json["items"].as_array()? {
                            items.push(self.value(v)?);
                        }
                        SavedCursor::List { items, tag }
                    }
                };
                Obj::new(None, ObjKind::Iterator(crate::interp::iteration::restore_cursor(rt, saved)))
            }
            "M" => Obj::new(None, ObjKind::Map(RefCell::new(MapData::default()))),
            "St" => Obj::new(None, ObjKind::Set(RefCell::new(MapData::default()))),
            "W" => Obj::new(None, ObjKind::WeakMap(RefCell::new(WeakData::default()))),
            "WS" => Obj::new(None, ObjKind::WeakSet(RefCell::new(WeakData::default()))),
            "Q" => Obj::new(
                None,
                ObjKind::URLSearchParams(crate::stdlib::url::SearchParams::new(string_pairs(&json["list"]))),
            ),
            "Hd" => {
                let cookies =
                    json["cookies"].as_array().into_iter().flatten().filter_map(|c| c.as_str().map(String::from)).collect();
                let data = crate::stdlib::headers::HeadersData::from_parts(string_pairs(&json["map"]), cookies);
                Obj::new(None, ObjKind::Headers(RefCell::new(data)))
            }
            "U" => {
                let href = json["href"].as_str()?;
                let (url, params) = crate::stdlib::url::restore_url(rt, rt.builtins.object.clone(), href)?;
                // The URL's own search params object stands for the one saved.
                if let (Some(p), Some(at)) = (params, json["params"][1].as_u64())
                    && let Some(slot) = self.objs.get_mut(at as usize)
                {
                    *slot = Some(p);
                }
                url
            }
            "u8" => {
                let m = json["mem"].as_u64()? as usize;
                Obj::new(
                    None,
                    ObjKind::Bytes(crate::object::BytesData {
                        buffer: self.mems.get(m)?.clone(),
                        offset: json["off"].as_u64()? as usize,
                        length: json["len"].as_u64()? as usize,
                        node: json["node"].as_bool().unwrap_or(false),
                        array_buffer: self.slots[m].clone(),
                    }),
                )
            }
            "ab" => {
                let m = json["mem"].as_u64()? as usize;
                let o = Obj::new(None, ObjKind::ArrayBuffer(self.mems.get(m)?.clone()));
                *self.slots[m].borrow_mut() = Some(o.clone());
                o
            }
            "dv" => {
                let buffer = self.obj(&json["buf"])?;
                let m = json["mem"].as_u64()? as usize;
                Obj::new(
                    None,
                    ObjKind::DataView(crate::object::DataViewData {
                        buffer,
                        memory: self.mems.get(m)?.clone(),
                        offset: json["off"].as_u64()? as usize,
                        length: json["len"].as_u64()? as usize,
                    }),
                )
            }
            _ => return None,
        };
        self.objs[i] = Some(obj.clone());
        Some(obj)
    }

    fn value(&mut self, json: &Json) -> Option<Value> {
        Some(match json {
            Json::Null => Value::Null,
            Json::Bool(b) => Value::Bool(*b),
            Json::Number(n) => Value::Number(n.as_f64()?),
            Json::Array(a) => match a.first()?.as_str()? {
                "u" => Value::Undefined,
                "n" => Value::Number(number(json)),
                "s" => Value::String(JsStr::from(a.get(1)?.as_str()?)),
                "S" => Value::String(JsStr::from_units(json_units(json))),
                "i" => Value::BigInt(Rc::new(a.get(1)?.as_str()?.parse::<num_bigint::BigInt>().ok()?)),
                "y" => Value::Symbol(symbol(a.get(1)?)?),
                "t" => Value::Tool(crate::value::ToolRef::new(
                    a.get(1)?.as_array()?.iter().filter_map(|p| p.as_str().map(Rc::from)).collect(),
                )),
                _ => Value::Object(self.obj(json)?),
            },
            _ => return None,
        })
    }

    fn slot(&mut self, json: &Json) -> Option<Slot> {
        match json[0].as_str()? {
            "d" => Some(Slot::Data { value: self.value(&json[1])?, attrs: bits_attrs(json[2].as_u64().unwrap_or(7)) }),
            "a" => {
                let get = if json[1].is_null() { None } else { Some(Half::Program(self.obj(&json[1])?)) };
                let set = if json[2].is_null() { None } else { Some(Half::Program(self.obj(&json[2])?)) };
                let flags = json[3].as_u64().unwrap_or(0);
                Some(Slot::Accessor { get, set, enumerable: flags & 2 != 0, configurable: flags & 4 != 0 })
            }
            _ => None,
        }
    }

    /// Makes every scope and object the heap holds, then fills them.
    fn build(&mut self) -> Result<(), SessionError> {
        for i in 0..self.envs.len() {
            self.env(&json!(["e", i])).ok_or_else(damaged)?;
        }
        for i in 0..self.objs.len() {
            self.alloc(i).ok_or_else(damaged)?;
        }
        let heap = self.heap;
        for i in 0..self.objs.len() {
            let obj = self.objs[i].clone().ok_or_else(damaged)?;
            self.fill_object(&obj, &heap["objs"][i]).ok_or_else(damaged)?;
        }
        for i in 0..self.envs.len() {
            let env = self.envs[i].clone().ok_or_else(damaged)?;
            for var in array(&heap["envs"][i]["v"], "a scope's bindings")? {
                let cell = if var[4].is_null() { None } else { Some(self.cell_ref(&var[4]).ok_or_else(damaged)?) };
                let value = self.value(&var[3]).ok_or_else(damaged)?;
                let binding = Binding {
                    mutable: var[1].as_bool().unwrap_or(true),
                    value,
                    initialized: var[2].as_bool().unwrap_or(true),
                    cell,
                };
                env.set_binding(Rc::from(var[0].as_str().ok_or_else(damaged)?), binding);
            }
        }
        Ok(())
    }

    fn fill_object(&mut self, obj: &Obj, json: &Json) -> Option<()> {
        let proto = if json["p"].is_null() { None } else { Some(self.obj(&json["p"])?) };
        *obj.0.proto.borrow_mut() = proto;
        let mut props = indexmap::IndexMap::new();
        for pair in json["props"].as_array()? {
            let key = prop_key(&pair[0])?;
            props.insert(key, self.slot(&pair[1])?);
        }
        *obj.0.props.borrow_mut() = props;
        obj.0.extensible.set(json["x"].as_bool().unwrap_or(true));
        match obj.kind() {
            ObjKind::Array(a) => {
                let mut items = Vec::new();
                for v in json["items"].as_array()? {
                    items.push(if v == &json!(["h"]) { None } else { Some(self.value(v)?) });
                }
                a.borrow_mut().items = items;
            }
            ObjKind::Error(host, _) => {
                let h = &json["host"];
                if !h.is_null() {
                    let error_type = ERROR_TYPES
                        .iter()
                        .find(|t| Some(t.name()) == h["t"].as_str())
                        .copied()
                        .unwrap_or(ErrorType::Error);
                    let kind = ALL_KINDS
                        .iter()
                        .find(|k| Some(k.as_str()) == h["kd"].as_str())
                        .copied()
                        .unwrap_or(DiagnosticKind::ExecutionFailure);
                    *host.borrow_mut() = Some(Rc::new(PendingThrow {
                        error_type,
                        message: h["m"].as_str().unwrap_or_default().to_string(),
                        node: RefCell::new(json_loc(&h["n"])),
                        kind,
                        suggestions: h["sg"]
                            .as_array()
                            .map(|s| s.iter().filter_map(|x| x.as_str().map(String::from)).collect()),
                        value: RefCell::new(Some(obj.clone())),
                        unlocated: h["u"].as_bool().unwrap_or(false),
                        trace: RefCell::new(h["tr"].as_str().map(String::from)),
                    }));
                }
            }
            ObjKind::Function(f) => match &f.imp {
                FuncImpl::Closure(c) => {
                    if !json["home"].is_null() {
                        *c.home.borrow_mut() = Some(self.obj(&json["home"])?);
                    }
                    let class = &json["class"];
                    if !class.is_null() {
                        let env = self.env(&class["env"])?;
                        let loc = json_loc(&class["loc"])?;
                        let src = json["src"].as_u64()? as u32;
                        let node = nodes(self.shared, src)?.classes.get(&(loc.start, loc.end))?.clone();
                        let mut fields = Vec::new();
                        for p in class["fields"].as_array()? {
                            fields.push((prop_key(&p[0])?, p[1].as_u64()? as usize));
                        }
                        let proto = self.obj(&class["proto"])?;
                        let derived = class["d"].as_bool().unwrap_or(false);
                        *c.class.borrow_mut() = Some(Rc::new(ClassInfo { derived, node, env, proto, fields }));
                    }
                }
                FuncImpl::Native(_) => {
                    if json["k"] == "B" {
                        let target = self.value(&json["target"])?;
                        let this = self.value(&json["this"])?;
                        let mut args = Vec::new();
                        for a in json["args"].as_array()? {
                            args.push(self.value(a)?);
                        }
                        let parts = self.rt.bound.borrow().get(&obj.addr()).cloned()?;
                        *parts.borrow_mut() = (target, this, args);
                    }
                }
            },
            ObjKind::Promise(_) => {
                // A rejection was reported when its cell ended, if it was ever unhandled.
                crate::interp::runner::mark_handled(obj);
                match json["s"].as_str() {
                    Some("f") => {
                        let value = self.value(&json["v"])?;
                        self.rt.runner.settle(self.rt, obj, Ok(value));
                    }
                    Some("r") => {
                        let value = self.value(&json["v"])?;
                        self.rt.runner.settle(self.rt, obj, Err(Thrown::value(value)));
                    }
                    _ => {}
                }
            }
            ObjKind::Map(m) | ObjKind::Set(m) => {
                for pair in json["entries"].as_array()? {
                    let (k, v) = (self.value(&pair[0])?, self.value(&pair[1])?);
                    m.borrow_mut().set(k, v);
                }
            }
            ObjKind::WeakMap(w) | ObjKind::WeakSet(w) => {
                for pair in json["entries"].as_array()? {
                    let k = self.obj(&pair[0])?;
                    let v = self.value(&pair[1])?;
                    w.borrow_mut().entries.insert(k.addr(), (Rc::downgrade(&k.0), v));
                }
            }
            _ => {}
        }
        Some(())
    }
}

fn number(json: &Json) -> f64 {
    match json {
        Json::Number(n) => n.as_f64().unwrap_or(0.0),
        Json::Array(a) => match a.get(1).and_then(Json::as_str) {
            Some("NaN") => f64::NAN,
            Some("Infinity") => f64::INFINITY,
            Some("-Infinity") => f64::NEG_INFINITY,
            Some("-0") => -0.0,
            _ => 0.0,
        },
        _ => 0.0,
    }
}

fn symbol(label: &Json) -> Option<Sym> {
    Sym::ALL.iter().find(|s| Some(s.label()) == label.as_str()).copied()
}

fn prop_key(json: &Json) -> Option<PropKey> {
    match json {
        Json::Array(a) if a.first().and_then(Json::as_str) == Some("y") => Some(PropKey::Sym(symbol(a.get(1)?)?)),
        Json::String(_) | Json::Array(_) => Some(PropKey::Str(JsStr::from_units(json_units(json)))),
        _ => None,
    }
}

const ALL_KINDS: [DiagnosticKind; 11] = [
    DiagnosticKind::ParseError,
    DiagnosticKind::UnsupportedSyntax,
    DiagnosticKind::UnknownTool,
    DiagnosticKind::InvalidToolInput,
    DiagnosticKind::InvalidToolOutput,
    DiagnosticKind::InvalidDataValue,
    DiagnosticKind::ToolCallLimitExceeded,
    DiagnosticKind::TimeoutExceeded,
    DiagnosticKind::ToolFailure,
    DiagnosticKind::ExecutionFailure,
    DiagnosticKind::Truncated,
];

// ---------------------------------------------------------------------------------------------------------------
// Save and restore

pub(crate) fn save(d: &mut Driver, max_bytes: Option<usize>) -> Result<Vec<u8>, SessionError> {
    let rt = d.rt.clone();
    let mut enc = Enc::new(&rt, Some(&d.baseline));
    let entries: Vec<(Rc<str>, Entry)> = d.shared.bindings.borrow().iter().map(|(k, e)| (k.clone(), e.clone())).collect();
    let bindings: Vec<Json> = entries
        .iter()
        .map(|(name, e)| json!([name.to_string(), e.kind.name(), enc.cell(&e.cell), e.cell_id, e.last_cell]))
        .collect();
    let orphans: Vec<(Rc<str>, Kind, Rc<SessionCell>)> = d.shared.orphans.borrow().clone();
    let orphans: Vec<Json> = orphans.iter().map(|(n, k, c)| json!([n.to_string(), k.name(), enc.cell(c)])).collect();
    let changed: Vec<Json> = changes(&d.baseline)
        .into_iter()
        .map(|change| {
            let entry = &d.baseline.entries[change.entry];
            let props: Vec<Json> = change
                .props
                .iter()
                .map(|(k, s)| json!([enc.key(k), s.as_ref().map(|s| enc.slot(s)).unwrap_or(Json::Null)]))
                .collect();
            let proto = change.proto.map(|p| json!([p.map(|p| enc.obj(&p)).unwrap_or(Json::Null)]));
            json!({ "path": entry.path.to_string(), "props": props, "proto": proto, "x": change.extensible })
        })
        .collect();
    let heap = enc.heap();
    let sources: Vec<Json> =
        enc.sources.iter().filter_map(|id| d.shared.sources.borrow().get(id).map(|s| json!([id, s.code]))).collect();
    let doc = json!({
        "format": FORMAT,
        "build": BUILD,
        "counter": d.shared.counter.get(),
        "sources": sources,
        "bindings": bindings,
        "orphans": orphans,
        "islands": std::mem::take(&mut enc.island_json),
        "changed": changed,
        "console": d.rt.console.borrow().snapshot(),
        "heap": heap,
    });
    let bytes =
        serde_json::to_vec(&doc).map_err(|e| SessionError(format!("The session's state couldn't be saved: {e}")))?;
    if let Some(max) = max_bytes
        && bytes.len() > max
    {
        return Err(SessionError(format!(
            "The session's state takes {} bytes, more than the {max}-byte limit, so it couldn't be saved.",
            bytes.len()
        )));
    }
    Ok(bytes)
}

pub(crate) fn restore(d: &mut Driver, snapshot: Snapshot) -> Result<(), SessionError> {
    let doc = snapshot.doc;
    let rt = d.rt.clone();
    let shared = d.shared.clone();
    shared.counter.set(doc["counter"].as_u64().unwrap_or(0) as u32);
    for source in array(&doc["sources"], "sources")? {
        let id = source[0].as_u64().ok_or_else(damaged)? as u32;
        let code = source[1].as_str().ok_or_else(damaged)?.to_string();
        let program = crate::codemode::parse_program(&code)
            .map_err(|e| invalid(format!("a cell's source no longer parses ({}).", e.message)))?;
        let source = CellSource { id, text: code.encode_utf16().collect(), code, program: Rc::new(program) };
        shared.sources.borrow_mut().insert(id, Rc::new(source));
    }
    let heap = &doc["heap"];
    let mut dec = Dec::new(&rt, &shared, Some(&d.baseline), Vec::new(), heap);
    dec.build()?;
    let mut islands: Vec<Rc<Island>> = Vec::new();
    for island in array(&doc["islands"], "islands")? {
        let mut externs = Vec::new();
        for r in array(&island["externs"], "an island's references")? {
            let e = match r[0].as_str() {
                Some("c") => Extern::Cell(dec.cell_ref(r).ok_or_else(damaged)?),
                Some("e") | Some("g") => Extern::Env(dec.env(r).ok_or_else(damaged)?),
                _ => Extern::Obj(dec.obj(r).ok_or_else(damaged)?),
            };
            externs.push(e);
        }
        let mut cells = Vec::new();
        for r in array(&island["cells"], "an island's cells")? {
            cells.push(dec.cell_ref(r).ok_or_else(damaged)?);
        }
        let summaries = array(&island["summaries"], "an island's summaries")?
            .iter()
            .map(|s| Summary {
                type_: s[0].as_str().unwrap_or_default().to_string(),
                size_hint: s[1].as_f64().unwrap_or(0.0),
                preview: s[2].as_str().unwrap_or_default().to_string(),
            })
            .collect();
        let names =
            array(&island["names"], "an island's names")?.iter().filter_map(|n| n.as_str().map(Rc::from)).collect();
        islands.push(Rc::new(Island {
            key: island["key"].as_str().unwrap_or_default().to_string(),
            names,
            cells,
            summaries,
            externs,
        }));
    }
    for (i, json) in array(&heap["cells"], "cells")?.iter().enumerate() {
        let cell = dec.cell(i).ok_or_else(damaged)?;
        let value = if json["h"].as_bool() == Some(true) {
            CellValue::Hole
        } else if let Some(island) = json["u"].as_u64() {
            CellValue::Unloaded(islands.get(island as usize).cloned().ok_or_else(damaged)?)
        } else {
            CellValue::Value(dec.value(&json["v"]).ok_or_else(damaged)?)
        };
        *cell.value.borrow_mut() = value;
    }
    for b in array(&doc["bindings"], "bindings")? {
        let kind = Kind::from_name(b[1].as_str().unwrap_or_default()).ok_or_else(damaged)?;
        let cell = dec.cell_ref(&b[2]).ok_or_else(damaged)?;
        let entry = Entry {
            kind,
            cell,
            cell_id: b[3].as_u64().unwrap_or(0) as u32,
            last_cell: b[4].as_u64().unwrap_or(0) as u32,
        };
        shared.bindings.borrow_mut().insert(Rc::from(b[0].as_str().ok_or_else(damaged)?), entry);
    }
    for o in array(&doc["orphans"], "orphans")? {
        let kind = Kind::from_name(o[1].as_str().unwrap_or_default()).ok_or_else(damaged)?;
        let cell = dec.cell_ref(&o[2]).ok_or_else(damaged)?;
        shared.orphans.borrow_mut().push((Rc::from(o[0].as_str().unwrap_or_default()), kind, cell));
    }
    // Built-ins the program had changed (a built-in this runtime lacks is skipped).
    for change in array(&doc["changed"], "changed built-ins")? {
        let Some(target) = d.baseline.by_path.get(change["path"].as_str().unwrap_or_default()).cloned() else {
            continue;
        };
        for pair in array(&change["props"], "a built-in's changes")? {
            let key = prop_key(&pair[0]).ok_or_else(damaged)?;
            if pair[1].is_null() {
                target.0.props.borrow_mut().shift_remove(&key);
            } else {
                let slot = dec.slot(&pair[1]).ok_or_else(damaged)?;
                target.0.props.borrow_mut().insert(key, slot);
            }
        }
        if let Some(proto) = change["proto"].as_array() {
            let proto = if proto[0].is_null() { None } else { Some(dec.obj(&proto[0]).ok_or_else(damaged)?) };
            *target.0.proto.borrow_mut() = proto;
        }
        if let Some(x) = change["x"].as_bool() {
            target.0.extensible.set(x);
        }
    }
    *rt.console.borrow_mut() = crate::stdlib::console::ConsoleState::restore(&doc["console"]);
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Unload and fault

fn failed_unload(reason: impl std::fmt::Display) -> SessionError {
    SessionError(format!("Failed to unload session bindings: {reason}"))
}

pub(crate) fn unload(d: &mut Driver, names: Option<Vec<String>>) -> Result<UnloadResult, SessionError> {
    let rt = d.rt.clone();
    let store = d
        .shared
        .store
        .clone()
        .ok_or_else(|| SessionError("The session has no store configured for unloading bindings.".into()))?;
    let entries: Vec<(Rc<str>, Entry)> = d.shared.bindings.borrow().iter().map(|(k, e)| (k.clone(), e.clone())).collect();
    let loaded: Vec<(Rc<str>, Rc<SessionCell>, Value)> =
        entries.iter().filter_map(|(n, e)| e.cell.loaded().map(|v| (n.clone(), e.cell.clone(), v))).collect();
    let wanted = |name: &str| names.as_ref().is_none_or(|n| n.iter().any(|w| w == name));
    // What each loaded binding would copy into its island.
    let reaches: Vec<HashSet<usize>> = loaded
        .iter()
        .map(|(_, _, v)| {
            let mut enc = Enc::new(&rt, None);
            enc.value(v);
            enc.reached()
        })
        .collect();
    let mut changed_reach: HashSet<usize> = HashSet::new();
    for change in changes(&d.baseline) {
        let mut enc = Enc::new(&rt, None);
        for slot in change.props.iter().filter_map(|(_, s)| s.as_ref()) {
            enc.slot(slot);
        }
        if let Some(Some(proto)) = &change.proto {
            enc.obj(proto);
        }
        changed_reach.extend(enc.reached());
    }
    let targets: Vec<usize> = (0..loaded.len()).filter(|i| wanted(&loaded[*i].0)).collect();
    // Targets that share anything go to one island.
    let mut group: Vec<usize> = (0..loaded.len()).collect();
    fn root(group: &mut [usize], i: usize) -> usize {
        let mut r = i;
        while group[r] != r {
            r = group[r];
        }
        group[i] = r;
        r
    }
    for (a, &i) in targets.iter().enumerate() {
        for &j in &targets[a + 1..] {
            if !reaches[i].is_disjoint(&reaches[j]) {
                let (ri, rj) = (root(&mut group, i), root(&mut group, j));
                group[ri.max(rj)] = ri.min(rj);
            }
        }
    }
    // A group sharing with a binding that stays loaded, or with a changed built-in, stays loaded.
    let mut skipped: HashSet<usize> = HashSet::new();
    for &i in &targets {
        let with_loaded = (0..loaded.len()).any(|j| !wanted(&loaded[j].0) && !reaches[i].is_disjoint(&reaches[j]));
        if with_loaded || !reaches[i].is_disjoint(&changed_reach) {
            skipped.insert(root(&mut group, i));
        }
    }
    let mut result = UnloadResult::default();
    let mut islands: Vec<Vec<usize>> = Vec::new();
    // Primitives first, each alone; then objects by group, in binding order.
    for &i in &targets {
        if !matches!(loaded[i].2, Value::Object(_)) && !skipped.contains(&root(&mut group, i)) {
            islands.push(vec![i]);
        }
    }
    let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
    for &i in &targets {
        let r = root(&mut group, i);
        if skipped.contains(&r) {
            result.skipped.push(loaded[i].0.to_string());
            continue;
        }
        if !matches!(loaded[i].2, Value::Object(_)) {
            continue;
        }
        match groups.iter_mut().find(|(g, _)| *g == r) {
            Some((_, members)) => members.push(i),
            None => groups.push((r, vec![i])),
        }
    }
    islands.extend(groups.into_iter().map(|(_, m)| m));
    for members in islands {
        let mut enc = Enc::new(&rt, None);
        let values: Vec<Json> = members.iter().map(|&i| enc.value(&loaded[i].2)).collect();
        let heap = enc.heap();
        let doc = json!({ "format": FORMAT, "build": BUILD, "values": values, "heap": heap });
        let bytes = serde_json::to_vec(&doc).map_err(failed_unload)?;
        let key = d
            .block_on(store.put(bytes))
            .ok_or_else(|| failed_unload("the session was stopped."))?
            .map_err(failed_unload)?;
        if key.is_empty() {
            return Err(SessionError("SessionStore.put() must return a non-empty string key.".into()));
        }
        let island = Rc::new(Island {
            key: key.clone(),
            names: members.iter().map(|&i| loaded[i].0.clone()).collect(),
            cells: members.iter().map(|&i| loaded[i].1.clone()).collect(),
            summaries: members.iter().map(|&i| crate::session::summarize(&loaded[i].2)).collect(),
            externs: std::mem::take(&mut enc.externs),
        });
        for &i in &members {
            *loaded[i].1.value.borrow_mut() = CellValue::Unloaded(island.clone());
            result.unloaded.push(loaded[i].0.to_string());
        }
        result.keys.push(key);
    }
    Ok(result)
}

/// A cell scope an island refers to, as it is now: each top-level name resolves to the session's current binding
/// of that name (so a closure loaded back after its name was declared again sees the new binding, as upstream's
/// islands do).
fn relink(shared: &crate::session::Shared, env: &Env) -> Env {
    let Some(source) = env.source.clone() else { return env.clone() };
    let bindings = shared.bindings.borrow();
    let stale = env.vars.borrow().iter().any(|(name, b)| match (&b.cell, bindings.get(name)) {
        (Some(cell), Some(entry)) => !Rc::ptr_eq(cell, &entry.cell),
        _ => false,
    });
    if !stale {
        return env.clone();
    }
    let fresh = crate::interp::new_cell_env(env.parent.as_ref(), source);
    for (name, binding) in env.vars.borrow().iter() {
        let mut binding = binding.clone();
        if binding.cell.is_some()
            && let Some(entry) = bindings.get(name)
        {
            binding.cell = Some(entry.cell.clone());
            binding.mutable = entry.kind != Kind::Const;
        }
        fresh.set_binding(name.clone(), binding);
    }
    fresh
}

/// Loads an unloaded island back: every binding of it still unloaded gets its value again.
pub fn fault(rt: &Rt, island: &Rc<Island>) -> JsResult<()> {
    let missing = || type_error("Unloaded session binding cannot be read without a store.");
    let shared = rt.session.clone().ok_or_else(missing)?;
    let store = shared.store.clone().ok_or_else(missing)?;
    let bytes = rt
        .runner
        .block_on(rt, store.get(&island.key))?
        .map_err(|e| type_error(format!("Failed to load session bindings: {e}")))?;
    // A concurrent cell may have loaded it meanwhile.
    let unloaded = |cell: &Rc<SessionCell>| matches!(&*cell.value.borrow(), CellValue::Unloaded(i) if Rc::ptr_eq(i, island));
    if !island.cells.iter().any(unloaded) {
        return Ok(());
    }
    let doc: Json = serde_json::from_slice(&bytes)
        .map_err(|_| type_error(format!("SessionStore.get({:?}) did not return a Uint8Array.", island.key)))?;
    if doc["build"].as_str() != Some(BUILD) {
        return Err(type_error(format!(
            "Island was saved by another ocd build ({}).",
            doc["build"].as_str().unwrap_or_default()
        )));
    }
    let externs: Vec<Extern> = island
        .externs
        .iter()
        .map(|e| match e {
            Extern::Env(env) => Extern::Env(relink(&shared, env)),
            other => other.clone(),
        })
        .collect();
    let heap = &doc["heap"];
    let mut dec = Dec::new(rt, &shared, None, externs, heap);
    dec.build().map_err(|e| type_error(e.0))?;
    let mut values = Vec::new();
    for v in doc["values"].as_array().into_iter().flatten() {
        values.push(dec.value(v).ok_or_else(|| type_error(damaged().0))?);
    }
    let current = crate::interp::runner::tag();
    let mut bindings = shared.bindings.borrow_mut();
    for (index, cell) in island.cells.iter().enumerate() {
        if unloaded(cell) {
            *cell.value.borrow_mut() = CellValue::Value(values.get(index).cloned().unwrap_or_default());
        }
        if current != 0
            && let Some(entry) = bindings.get_mut(&island.names[index])
            && Rc::ptr_eq(&entry.cell, cell)
        {
            entry.last_cell = entry.last_cell.max(current);
        }
    }
    shared.changed.set(true);
    Ok(())
}
