//! The global table, error constructors and normalization, and `Function`/`Symbol`. Port of
//! `interpreter/globals.ts` and `interpreter/errors.ts`.

use std::cell::RefCell;
use std::rc::Rc;

use super::coerce::{coerce_to_integer, coerce_to_string, to_primitive_string};
use super::errors::*;
use super::eval::call_value;
use super::function::{arg, constants, constructor, fn_, method, methods, native, prototype_from, receiver, NResult, NativeFn};
use super::iteration;
use super::limits::check_array_length;
use super::references::contains_runtime_reference;
use super::{Rt, Site};
use crate::object::{define, get, get_str, has, Obj, ObjKind, HIDDEN};
use crate::stdlib;
use crate::value::{PropKey, Sym, ToolRef, Value};

pub fn create_error_value(prototype: &Obj, message: Option<&str>) -> Obj {
    create_traced_error(prototype, message, String::new())
}

/// A new error whose `stack` is `name: message` as of its first read, then `trace`, the `    at` lines where it was
/// made (2.4.1, #64939): an own, non-enumerable data property.
pub fn create_traced_error(prototype: &Obj, message: Option<&str>, trace: String) -> Obj {
    let value =
        Obj::new(Some(prototype.clone()), ObjKind::Error(std::cell::RefCell::new(None), std::cell::RefCell::new(None)));
    if let Some(m) = message {
        define(&value, "message", Value::str(m), HIDDEN);
    }
    define(&value, "stack", Value::Undefined, HIDDEN);
    if let ObjKind::Error(_, pending) = value.kind() {
        *pending.borrow_mut() = Some(trace);
    }
    value
}

/// Error.prototype.toString as diagnostics show it.
pub fn error_to_string(value: &Obj) -> String {
    // Display never runs program code: a program getter reads as undefined.
    let name = crate::object::peek(value, &PropKey::str("name"));
    let message = crate::object::peek(value, &PropKey::str("message"));
    let shown_name = if name.is_undefined() { "Error".to_string() } else { coerce_to_string(&name).to_rust() };
    let shown_message = if message.is_undefined() { String::new() } else { coerce_to_string(&message).to_rust() };
    super::coerce::error_text(&shown_name, &shown_message)
}

/// A failure as plain data (upstream `normalizeError`, psychoscript 0.6.0). Its message is what Node prints for an
/// uncaught error: `name: message` and the program's stack where it was thrown, or for a value that is not an Error,
/// `Uncaught <value>` and the stack of the throw. `location` is the stack's innermost frame.
pub fn normalize_error(error: &Thrown) -> Diagnostic {
    match error {
        // A session's host call cancelled when its cell ended reads as the host failure it is upstream.
        Thrown::Pending(p) if p.unlocated && p.message == crate::session::CANCELLED_CALL => {
            Diagnostic { kind: p.kind, message: p.message.clone(), location: None, suggestions: None }
        }
        Thrown::Pending(p) => traced(
            p.kind,
            format!("{}: {}", p.error_type.name(), p.message),
            *p.node.borrow(),
            p.trace.borrow().as_deref(),
            p.suggestions.clone(),
        ),
        Thrown::ToolRuntime(e) => {
            let header = if e.message.is_empty() { "Error".to_string() } else { format!("Error: {}", e.message) };
            let suggestions = if e.suggestions.is_empty() { None } else { Some(e.suggestions.clone()) };
            traced(e.kind, header, e.node.get(), e.trace.borrow().as_deref(), suggestions)
        }
        Thrown::Value(thrown) => {
            let value = &thrown.value;
            if let Value::Object(o) = value
                && let ObjKind::Error(host, _) = o.kind()
            {
                let host = host.borrow().clone();
                if let Some(h) = host {
                    return normalize_error(&Thrown::Pending(h));
                }
                let text = match crate::object::peek(o, &PropKey::str("stack")) {
                    Value::String(s) if !s.is_empty() => s.to_rust(),
                    _ => error_to_string(o),
                };
                // A `stack` the program replaced with text naming no frame still says where the error was thrown.
                return match stack_frame_location(&text) {
                    None => traced(
                        DiagnosticKind::ExecutionFailure,
                        text,
                        thrown.node.get(),
                        thrown.trace.borrow().as_deref(),
                        None,
                    ),
                    Some(location) => Diagnostic {
                        kind: DiagnosticKind::ExecutionFailure,
                        message: text,
                        location,
                        suggestions: None,
                    },
                };
            }
            let message = if contains_runtime_reference(value) {
                // Never expose runtime reference internals through thrown values.
                "a non-data value".to_string()
            } else if let Value::String(s) = value {
                s.to_rust()
            } else {
                // A text past the string limit can't be shown; it is described instead.
                stdlib::console::format_value(value).unwrap_or_else(|_| "a value too long to show".to_string())
            };
            traced(
                DiagnosticKind::ExecutionFailure,
                format!("Uncaught {message}"),
                thrown.node.get(),
                thrown.trace.borrow().as_deref(),
                None,
            )
        }
        Thrown::GeneratorReturn(_) => Diagnostic::new(DiagnosticKind::ExecutionFailure, "Uncaught generator return"),
        Thrown::Interrupt => Diagnostic::new(DiagnosticKind::ExecutionFailure, "Execution was interrupted."),
        Thrown::ShortCircuit => Diagnostic::new(DiagnosticKind::ExecutionFailure, "Optional chain short-circuited."),
    }
}

/// A diagnostic whose message is `header` and the failure's stack, located at the stack's innermost frame.
fn traced(
    kind: DiagnosticKind,
    header: String,
    node: Option<crate::ast::Loc>,
    trace: Option<&str>,
    suggestions: Option<Vec<String>>,
) -> Diagnostic {
    let stack = match (trace, node) {
        (Some(trace), _) => trace.to_string(),
        (None, Some(node)) => super::stack::frame_line(node, None),
        (None, None) => String::new(),
    };
    Diagnostic {
        kind,
        message: header + &stack,
        location: node.map(source_location),
        suggestions: suggestions.filter(|s| !s.is_empty()),
    }
}

fn program_frame(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix("<program>:")?;
    let text = text.strip_suffix(')').unwrap_or(text);
    let (line, column) = text.split_once(':')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(line) && digits(column)).then_some((line, column))
}

/// The location in an Error's `stack` text: its first line naming a program frame, `    at name (<program>:L:C)` or
/// `    at <program>:L:C` (`Some(None)` when that line names a line no source has); `None` when no line does.
pub fn stack_frame_location(text: &str) -> Option<Option<Location>> {
    // JavaScript's `m` flag: lines end at \n, \r, U+2028 and U+2029.
    for line in text.split(['\n', '\r', '\u{2028}', '\u{2029}']) {
        let Some(rest) = line.strip_prefix("    at ") else { continue };
        let found = program_frame(rest).or_else(|| rest.rmatch_indices(" (").find_map(|(at, _)| program_frame(&rest[at + 2..])));
        let Some((line, column)) = found else { continue };
        // Text the program wrote may name a line no source has.
        let number = |s: &str| s.parse::<f64>().ok().filter(|n| *n >= 1.0 && *n <= 9007199254740991.0);
        return Some(match (number(line), number(column)) {
            (Some(l), Some(c)) if l <= u32::MAX as f64 && c <= u32::MAX as f64 => {
                Some(Location { line: l as u32, column: c as u32 })
            }
            _ => None,
        });
    }
    None
}

pub fn create_aggregate_error_value(rt: &Rt, errors: Vec<Value>, message: Option<&str>, proto: Option<&Obj>) -> Obj {
    let proto = proto.cloned().unwrap_or_else(|| rt.builtins.error(ErrorType::AggregateError).clone());
    let value = create_error_value(&proto, message);
    define(&value, "errors", Value::Object(Obj::array(&rt.builtins.array, errors)), HIDDEN);
    value
}

fn construct_error(rt: &Rt, site: Site, error_type: ErrorType, args: Vec<Value>, proto: Obj) -> NResult {
    let rt = rt.clone();
    NResult::future(async move {
        let created = if error_type == ErrorType::AggregateError {
            // 2.4.5: without a message there is no own `message`, as with the other error constructors.
            let message = match arg(&args, 1) {
                Value::Undefined => None,
                m => Some(to_primitive_string(&rt, &m, site).await?.to_rust()),
            };
            let cursor = iteration::iterate(&rt, &arg(&args, 0), None, site).await?;
            let Some(cursor) = cursor else {
                return Err(iteration::not_iterable(&arg(&args, 0)));
            };
            let mut errors = Vec::new();
            loop {
                let step = cursor.next().await?;
                if step.done {
                    break;
                }
                errors.push(step.value);
            }
            let created = create_aggregate_error_value(&rt, errors, message.as_deref(), Some(&proto));
            if let ObjKind::Error(_, trace) = created.kind() {
                *trace.borrow_mut() = Some(super::stack::trace());
            }
            created
        } else {
            let message = match arg(&args, 0) {
                Value::Undefined => None,
                m => Some(to_primitive_string(&rt, &m, site).await?.to_rust()),
            };
            create_traced_error(&proto, message.as_deref(), super::stack::trace())
        };
        // ES2022 `new Error(message, { cause })`: installed only when the options object has the property.
        let options = arg(&args, if error_type == ErrorType::AggregateError { 2 } else { 1 });
        if let Value::Object(o) = &options
            && has(o, &PropKey::str("cause"))
        {
            define(&created, "cause", get_str(o, "cause")?, HIDDEN);
        }
        Ok(Value::Object(created))
    })
}

/// An error constructor such as `Error` or `TypeError`; callable with or without `new`, like JS.
pub fn error_global(rt: &Rt, error_type: ErrorType) -> Value {
    let b = &rt.builtins;
    let prototype = b.error(error_type).clone();
    let p2 = prototype.clone();
    let ctor = constructor(
        &b.function,
        &prototype,
        error_type.name(),
        if error_type == ErrorType::AggregateError { 2 } else { 1 },
        NativeFn {
            call: Rc::new(move |rt, site, _, args| construct_error(rt, site, error_type, args, p2.clone())),
            construct: Some(Rc::new(move |rt, site, args, new_target| {
                let proto = prototype_from(&new_target, rt.builtins.error(error_type));
                construct_error(rt, site, error_type, args, proto)
            })),
            callback: true,
        },
    );
    if error_type == ErrorType::Error {
        methods(
            &b.function,
            &prototype,
            vec![method("toString", 0, |_, _, this, _| {
                NResult::Ready(receiver(&this, "Error.prototype.toString", |_| true).and_then(|o| {
                    // `name` and `message` through their getters (2.4.1).
                    let name = get_str(&o, "name")?;
                    let message = get_str(&o, "message")?;
                    let shown_name =
                        if name.is_undefined() { "Error".to_string() } else { coerce_to_string(&name).to_rust() };
                    let shown_message =
                        if message.is_undefined() { String::new() } else { coerce_to_string(&message).to_rust() };
                    Ok(Value::str(&super::coerce::error_text(&shown_name, &shown_message)))
                }))
            })],
        );
        methods(
            &b.function,
            &ctor,
            vec![method("isError", 1, |_, _, _, args| {
                NResult::ok(matches!(arg(&args, 0), Value::Object(o) if o.is_error()))
            })],
        );
        return Value::Object(ctor);
    }
    // Derived constructors extend Error itself, so its statics are inherited.
    if let Ok(Value::Object(error_ctor)) = get(b.error(ErrorType::Error), &PropKey::str("constructor")) {
        ctor.set_proto(Some(error_ctor));
    }
    Value::Object(ctor)
}

// CreateListFromArrayLike: `apply` reads `length` and the indexed properties of any object.
fn list_from_array_like(value: &Value) -> JsResult<Vec<Value>> {
    match value {
        Value::Undefined | Value::Null => Ok(Vec::new()),
        Value::Object(o) if o.is_array() => Ok(o.array_values()),
        Value::Object(o) => {
            let length = coerce_to_integer(&get_str(o, "length")?)?.max(0.0);
            check_array_length(length)?;
            let mut out = Vec::new();
            for i in 0..length as usize {
                out.push(get(o, &PropKey::str(&i.to_string()))?);
            }
            Ok(out)
        }
        _ => Err(type_error("Function.prototype.apply expects an array-like argument list.")),
    }
}

/// What `Function.prototype.toString` gives for `f`: a program function's text as written (a class's whole
/// definition, a method's from its key or `get`, `async` or `*`), and `function name() { [native code] }` for a
/// built-in, host or bound function.
pub(crate) fn function_source(rt: &Rt, f: &Obj) -> crate::value::JsStr {
    if let Some(c) = f.closure() {
        let loc = c.text.get().or_else(|| c.class.borrow().as_ref().map(|info| info.node.loc)).unwrap_or(c.func.loc);
        let source = super::source_text(rt, c.env.borrow().as_ref());
        let (start, end) = (loc.start as usize, (loc.end as usize).min(source.len()));
        if start <= end {
            return crate::value::JsStr::from_units(source[start..end].to_vec());
        }
    }
    let name = match crate::object::get_own(f, &PropKey::str("name")) {
        Ok(Value::String(s)) => s.to_rust(),
        _ => String::new(),
    };
    crate::value::JsStr::from(format!("function {name}() {{ [native code] }}").as_str())
}

// Function.prototype.constructor exists so `fn.constructor === Function` holds; dynamic code is unsupported.
fn function_global(rt: &Rt) -> Value {
    let b = &rt.builtins;
    let target = |this: &Value, m: &str| receiver(this, &format!("Function.prototype.{m}"), |o| o.is_callable());
    methods(
        &b.function,
        &b.function,
        vec![
            // 2.4.5: a program function's source text, `function name() { [native code] }` for the others.
            method("toString", 0, move |rt, _, this, _| {
                let f = match target(&this, "toString") {
                    Ok(f) => f,
                    Err(e) => return NResult::err(e),
                };
                NResult::ok(Value::String(function_source(rt, &f)))
            }),
            method("call", 1, move |rt, site, this, args| {
                let f = match target(&this, "call") {
                    Ok(f) => f,
                    Err(e) => return NResult::err(e),
                };
                let rt = rt.clone();
                NResult::future(async move {
                    call_value(&rt, &Value::Object(f), arg(&args, 0), args.get(1..).map(|s| s.to_vec()).unwrap_or_default(), site)
                        .await
                })
            }),
            method("apply", 2, move |rt, site, this, args| {
                let f = match target(&this, "apply") {
                    Ok(f) => f,
                    Err(e) => return NResult::err(e),
                };
                let list = match list_from_array_like(&arg(&args, 1)) {
                    Ok(l) => l,
                    Err(e) => return NResult::err(e),
                };
                let rt = rt.clone();
                NResult::future(async move { call_value(&rt, &Value::Object(f), arg(&args, 0), list, site).await })
            }),
            method("bind", 1, move |rt, _, this, args| {
                let f = match target(&this, "bind") {
                    Ok(f) => f,
                    Err(e) => return NResult::err(e),
                };
                let bound: Vec<Value> = args.get(1..).map(|s| s.to_vec()).unwrap_or_default();
                // The target's `name` and `length` as they read now, getters included (2.4.1, #64908).
                let read = |key: &str| get_str(&f, key);
                let (name, length) = match (read("name"), read("length")) {
                    (Ok(name), Ok(length)) => (name, length),
                    (Err(e), _) | (_, Err(e)) => return NResult::err(e),
                };
                let name = format!("bound {}", if let Value::String(s) = &name { s.to_rust() } else { String::new() });
                let length = match length {
                    Value::Number(n) if !n.is_nan() => (n.trunc() - bound.len() as f64).max(0.0),
                    _ => 0.0,
                };
                let this_arg = arg(&args, 0);
                let parts: super::BoundParts = Rc::new(RefCell::new((Value::Object(f), this_arg, bound)));
                let bound_fn = native(&rt.builtins.function, &name, 0, super::bound_native(parts.clone()));
                if rt.session.is_some() {
                    rt.bound.borrow_mut().insert(bound_fn.addr(), parts);
                }
                define(&bound_fn, "length", Value::Number(length), crate::object::READONLY);
                NResult::ok(Value::Object(bound_fn))
            }),
        ],
    );
    // 2.4.1 (#64965): strict functions' restricted `caller` and `arguments`, accessors that throw.
    let restricted = || -> JsResult<Value> {
        Err(type_error("'caller' and 'arguments' are restricted function properties and cannot be accessed in this context."))
    };
    for key in ["caller", "arguments"] {
        crate::object::define_accessor(
            &b.function,
            key,
            Some(Rc::new(move |_| restricted())),
            Some(Rc::new(move |_, _| restricted().map(|_| ()))),
        );
    }
    let reject: super::function::NativeCall =
        Rc::new(|_, _, _, _| NResult::err(type_error("The Function constructor is not supported; write the function inline.")));
    Value::Object(constructor(
        &b.function,
        &b.function,
        "Function",
        1,
        NativeFn {
            call: reject.clone(),
            construct: Some(Rc::new(move |rt, site, args, _| reject(rt, site, Value::Undefined, args))),
            callback: true,
        },
    ))
}

// psychoscript 0.3.0 (2.4.3): the four well-known symbols, and `Symbol.prototype` with `toString`, `valueOf`,
// `description`, `[Symbol.toPrimitive]` and `[Symbol.toStringTag]`.
fn symbol_global(rt: &Rt) -> Value {
    let b = &rt.builtins;
    let symbol = constructor(
        &b.function,
        &b.symbol,
        "Symbol",
        0,
        NativeFn {
            call: Rc::new(|_, _, _, _| {
                NResult::err(type_error(
                    "Symbol is not callable; only Symbol.asyncIterator, Symbol.iterator, Symbol.toPrimitive and Symbol.toStringTag are available.",
                ))
            }),
            construct: None,
            callback: false,
        },
    );
    constants(&symbol, Sym::ALL.iter().map(|s| (s.property(), Value::Symbol(*s))).collect());
    fn this_symbol(this: &Value, name: &str) -> JsResult<Sym> {
        match this {
            Value::Symbol(s) => Ok(*s),
            _ => Err(type_error(format!("Symbol.prototype.{name} requires that 'this' be a Symbol."))),
        }
    }
    methods(
        &b.function,
        &b.symbol,
        vec![
            method("toString", 0, |_, _, this, _| {
                NResult::Ready(this_symbol(&this, "toString").map(|s| Value::str(s.description())))
            }),
            method("valueOf", 0, |_, _, this, _| NResult::Ready(this_symbol(&this, "valueOf").map(Value::Symbol))),
        ],
    );
    crate::object::define_accessor(
        &b.symbol,
        "description",
        Some(Rc::new(|this: &Value| this_symbol(this, "description").map(|s| Value::str(s.label())))),
        None,
    );
    let to_primitive = fn_(&b.function, "[Symbol.toPrimitive]", 1, |_, _, this, _| {
        NResult::Ready(this_symbol(&this, "[Symbol.toPrimitive]").map(Value::Symbol))
    });
    define(&b.symbol, Sym::ToPrimitive, Value::Object(to_primitive), crate::object::READONLY);
    define(&b.symbol, Sym::ToStringTag, Value::str("Symbol"), crate::object::READONLY);
    Value::Object(symbol)
}

/// Names bound in every program before extensions apply, in declaration order.
pub const GLOBAL_NAMES: &[&str] = &[
    "tools",
    "search",
    "require",
    "undefined",
    "NaN",
    "Infinity",
    "Object",
    "Function",
    "Array",
    "Math",
    "JSON",
    "console",
    "Promise",
    "Symbol",
    "Iterator",
    "Number",
    "BigInt",
    "String",
    "Boolean",
    "parseInt",
    "parseFloat",
    "isFinite",
    "isNaN",
    "Date",
    "RegExp",
    "Map",
    "Set",
    "WeakMap",
    "WeakSet",
    "URL",
    "URLSearchParams",
    "Headers",
    "ArrayBuffer",
    "DataView",
    "Uint8Array",
    // 2.6.4 (psychoscript 0.20.0): the other typed array kinds.
    "Int8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Uint16Array",
    "Int32Array",
    "Uint32Array",
    "Float16Array",
    "Float32Array",
    "Float64Array",
    "BigInt64Array",
    "BigUint64Array",
    "Buffer",
    "TextEncoder",
    "TextDecoder",
    "encodeURI",
    "encodeURIComponent",
    "decodeURI",
    "decodeURIComponent",
    "atob",
    "btoa",
    "crypto",
    "structuredClone",
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "EvalError",
    "URIError",
    "AggregateError",
];

// Since 2.3.1 `search` is a host function made from core's `searchCall(args, call)`, whose name and length it shows.
fn search_global(rt: &Rt) -> Value {
    Value::Object(native(
        &rt.builtins.function,
        "searchCall",
        2,
        NativeFn {
            call: Rc::new(|rt, site, _, args| {
                let rt = rt.clone();
                NResult::future(async move { crate::tool_runtime::run_search(&rt, args, site).await })
            }),
            construct: None,
            // A host function, which callback sites admit (2.4.3 shows it: `new Promise(search)`).
            callback: true,
        },
    ))
}

/// `require(name)`: a module by its Node module name (see [`super::modules`]).
fn require_global(rt: &Rt) -> Value {
    function_value(rt, "require", 1, |rt, site, _, args| {
        let Some(Value::String(specifier)) = args.first() else {
            return NResult::err(type_error("require expects a module name string."));
        };
        match super::modules::module(rt, &specifier.to_rust(), site.node) {
            Ok(module) => NResult::ok(module),
            Err(e) => NResult::err(e),
        }
    })
}

/// The immutable global bindings of every program, in declaration order.
pub fn globals(rt: &Rt) -> Vec<(&'static str, Value)> {
    super::generators::generator_globals(rt);
    let mut out = Vec::new();
    for &name in GLOBAL_NAMES {
        let value = match name {
            "tools" => Value::Tool(ToolRef::new(Vec::new())),
            "search" => search_global(rt),
            "require" => require_global(rt),
            "undefined" => Value::Undefined,
            "NaN" => Value::Number(f64::NAN),
            "Infinity" => Value::Number(f64::INFINITY),
            "Object" => stdlib::object::object_global(rt),
            "Function" => function_global(rt),
            "Array" => stdlib::array::array_global(rt),
            "Math" => stdlib::math::math_global(rt),
            "JSON" => stdlib::json::json_global(rt),
            "console" => stdlib::console::console_global(rt),
            "Promise" => super::promises::promise_global(rt),
            "Symbol" => symbol_global(rt),
            "Iterator" => stdlib::iterator::iterator_globals(rt),
            "Number" => stdlib::number::number_global(rt),
            "BigInt" => stdlib::number::bigint_global(rt),
            "String" => stdlib::string::string_global(rt),
            "Boolean" => stdlib::number::boolean_global(rt),
            "parseInt" => stdlib::value::coercion(rt, "parseInt", 2),
            "parseFloat" => stdlib::value::coercion(rt, "parseFloat", 1),
            "isFinite" => stdlib::value::coercion(rt, "isFinite", 1),
            "isNaN" => stdlib::value::coercion(rt, "isNaN", 1),
            "Date" => stdlib::date::date_global(rt),
            "RegExp" => stdlib::regexp::regexp_global(rt),
            "Map" => stdlib::collections::map_global(rt),
            "Set" => stdlib::collections::set_global(rt),
            "WeakMap" => stdlib::collections::weak_map_global(rt),
            "WeakSet" => stdlib::collections::weak_set_global(rt),
            "URL" => stdlib::url::url_global(rt),
            "URLSearchParams" => stdlib::url::url_search_params_global(rt),
            "Headers" => stdlib::headers::headers_global(rt),
            "ArrayBuffer" => stdlib::typed_array::array_buffer_global(rt),
            "DataView" => stdlib::typed_array::data_view_global(rt),
            "Uint8Array" => stdlib::bytes::uint8_array_global(rt),
            "Int8Array" | "Uint8ClampedArray" | "Int16Array" | "Uint16Array" | "Int32Array" | "Uint32Array"
            | "Float16Array" | "Float32Array" | "Float64Array" | "BigInt64Array" | "BigUint64Array" => {
                stdlib::typed_arrays::typed_array_global(rt, crate::object::ElementKind::from_name(name).expect("a kind"))
            }
            "Buffer" => stdlib::buffer::buffer_global(rt),
            "TextEncoder" => stdlib::bytes::text_encoder_global(rt),
            "TextDecoder" => stdlib::bytes::text_decoder_global(rt),
            "encodeURI" | "encodeURIComponent" | "decodeURI" | "decodeURIComponent" => {
                stdlib::url::uri_global(rt, name)
            }
            "atob" | "btoa" => stdlib::web::base64_global(rt, name),
            "crypto" => stdlib::web::crypto_global(rt),
            "structuredClone" => stdlib::web::structured_clone_global(rt),
            other => match ErrorType::from_name(other) {
                Some(t) => error_global(rt, t),
                None => Value::Undefined,
            },
        };
        // The intrinsics JS gives a `Symbol.toStringTag`, which psychoscript 0.3.0 reports without one (2.4.3).
        let tag = match name {
            "Math" => Some("Math"),
            "JSON" => Some("JSON"),
            "crypto" => Some("Crypto"),
            _ => None,
        };
        if let (Some(tag), Value::Object(o)) = (tag, &value) {
            rt.tags.borrow_mut().push((o.clone(), tag, true));
        }
        out.push((name, value));
    }
    let b = &rt.builtins;
    rt.tags.borrow_mut().extend([(b.text_encoder.clone(), "TextEncoder", true), (b.text_decoder.clone(), "TextDecoder", true)]);
    out
}

/// Helper for natives: a one-off plain function value.
pub fn function_value(rt: &Rt, name: &str, length: usize, f: impl Fn(&Rt, Site, Value, Vec<Value>) -> NResult + 'static) -> Value {
    Value::Object(fn_(&rt.builtins.function, name, length, f))
}
