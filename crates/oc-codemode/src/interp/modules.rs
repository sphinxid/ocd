//! What `import` and `require` load: a global, by the Node module name that provides it (upstream
//! `interpreter/modules.ts` and `Interpreter.module`/`namespace`).
//!
//! `fs` loads the `fs` global and `crypto` the `crypto` global; `fs/promises`, `url`, `util` and `buffer` come from
//! globals with other names, and a module that would be empty isn't available. Modules and namespaces are cached per
//! execution, so every import of a module sees the same value.

use super::Rt;
use super::errors::{ErrorType, JsResult, error_at};
use crate::ast::Loc;
use crate::object::{DATA, Obj, ObjKind, define, get};
use crate::value::Value;

/// `node:fs` names the same module as `fs`.
pub fn module_name(specifier: &str) -> &str {
    specifier.strip_prefix("node:").unwrap_or(specifier)
}

/// A global binding's value, or `undefined` when there is none.
fn global(rt: &Rt, name: &str) -> Value {
    let Some(env) = rt.global.borrow().clone() else { return Value::Undefined };
    let vars = env.vars.borrow();
    vars.get(name).map(|b| b.value.clone()).unwrap_or(Value::Undefined)
}

fn pick(rt: &Rt, names: &[&str]) -> Value {
    let found: Vec<(&str, Value)> = names
        .iter()
        .filter_map(|name| Some((*name, global(rt, name))).filter(|(_, v)| !matches!(v, Value::Undefined)))
        .collect();
    if found.is_empty() {
        return Value::Undefined;
    }
    let module = Obj::new(None, ObjKind::Ordinary);
    for (name, value) in found {
        define(&module, name, value, DATA);
    }
    Value::Object(module)
}

/// The global a run's extensions name for a module (`{ bun: "Bun" }`); a later extension's name wins over an
/// earlier one's (upstream 2.3.2 `Object.assign({}, ...picked.map((e) => e.modules ?? {}))`).
fn hosted(rt: &Rt, name: &str) -> Option<String> {
    rt.extensions.iter().rev().find_map(|extension| extension.modules().into_iter().find(|(module, _)| module == name).map(|(_, global)| global))
}

/// `resolveModule`: the global of that name, else the global an extension names for it, else one of the aliases;
/// `undefined` when there is none.
fn resolve_module(rt: &Rt, specifier: &str) -> JsResult<Value> {
    let name = module_name(specifier);
    let value = global(rt, name);
    // `global(name) ?? (named === undefined ? undefined : global(named)) ?? aliases[name]?.(global)`
    if !matches!(value, Value::Undefined | Value::Null) {
        return Ok(value);
    }
    if let Some(named) = hosted(rt, name) {
        let value = global(rt, &named);
        if !matches!(value, Value::Undefined | Value::Null) {
            return Ok(value);
        }
    }
    Ok(match name {
        "fs/promises" => match global(rt, "fs") {
            Value::Object(fs) => get(&fs, &"promises".into())?,
            _ => Value::Undefined,
        },
        "url" => pick(rt, &["URL", "URLSearchParams"]),
        "util" => pick(rt, &["TextEncoder", "TextDecoder"]),
        "buffer" => pick(rt, &["Buffer", "atob", "btoa"]),
        _ => Value::Undefined,
    })
}

/// A module, as `require` returns it and a default import binds it: a global, by its Node module name.
pub fn module(rt: &Rt, specifier: &str, site: Option<Loc>) -> JsResult<Value> {
    let name = module_name(specifier);
    if let Some(cached) = rt.modules.borrow().get(name) {
        return Ok(cached.clone());
    }
    let module = resolve_module(rt, name)?;
    if matches!(module, Value::Undefined) {
        return Err(error_at(ErrorType::Error, cannot_import(specifier), site));
    }
    rt.modules.borrow_mut().insert(name.to_string(), module.clone());
    Ok(module)
}

/// What `import * as` and `import()` see: the module's own enumerable properties, and the module itself as
/// `default`, the way Node presents a CommonJS module.
pub fn namespace(rt: &Rt, specifier: &str, site: Option<Loc>) -> JsResult<Obj> {
    let module = module(rt, specifier, site)?;
    let name = module_name(specifier);
    if let Some(cached) = rt.namespaces.borrow().get(name) {
        return Ok(cached.clone());
    }
    let namespace = Obj::new(None, ObjKind::Ordinary);
    if let Value::Object(source) = &module {
        // The module's enumerable keys with their values as display reads them: a program getter is not run.
        for key in crate::object::keys(source) {
            let value = crate::object::peek(source, &crate::value::PropKey::Str(key.clone()));
            define(&namespace, key, value, DATA);
        }
    }
    define(&namespace, "default", module, DATA);
    rt.namespaces.borrow_mut().insert(name.to_string(), namespace.clone());
    Ok(namespace)
}

// Node's core modules, fixed so every host gives the same answer (Bun's `isBuiltin` also claims `ws` and `undici`).
const CORE_MODULES: &[&str] = &[
    "assert", "async_hooks", "buffer", "child_process", "cluster", "console", "constants", "crypto", "dgram",
    "diagnostics_channel", "dns", "domain", "events", "fs", "http", "http2", "https", "inspector", "module", "net",
    "os", "path", "perf_hooks", "process", "punycode", "querystring", "readline", "repl", "stream", "string_decoder",
    "sys", "timers", "tls", "trace_events", "tty", "url", "util", "v8", "vm", "wasi", "worker_threads", "zlib",
];

/// Whether a specifier names a module a runtime provides, as Node's, Bun's and `std:*` modules are, rather than a
/// package (psychoscript's `isRuntimeModule`, 2.4.1 #64587; `std:` since psychoscript 0.16.0, 2.5.1).
pub fn is_runtime_module(specifier: &str) -> bool {
    specifier.starts_with("node:")
        || specifier == "bun"
        || specifier.starts_with("bun:")
        // "std:" alone names no module, so it falls through as a package (a length in UTF-16 units, as upstream's).
        || (specifier.starts_with("std:") && specifier.encode_utf16().count() > 4)
        || CORE_MODULES.contains(&specifier.split('/').next().unwrap_or(""))
}

/// Why `specifier` can't be loaded, naming the kind of import that failed (2.4.1, #64587).
fn cannot_import(specifier: &str) -> String {
    if specifier.starts_with('.') || specifier.starts_with('/') || specifier.starts_with("file:") {
        return format!("Cannot import \"{specifier}\": local files can't be imported.");
    }
    if is_runtime_module(specifier) {
        return format!("Cannot import \"{specifier}\": this runtime doesn't provide it.");
    }
    format!("Cannot import \"{specifier}\": packages can't be installed here.")
}
