//! The typed array globals (2.6.4, psychoscript 0.20.0 `stdlib/typed-array.ts`): `Int8Array`, `Uint8Array`,
//! `Uint8ClampedArray`, `Int16Array`, `Uint16Array`, `Int32Array`, `Uint32Array`, `Float16Array`, `Float32Array`,
//! `Float64Array`, `BigInt64Array` and `BigUint64Array`.
//!
//! Each kind has its own constructor and prototype (inheriting from `Object.prototype`; there is no `%TypedArray%`
//! object), with the methods every kind has; `Uint8Array` adds its base64 and hex methods (`stdlib::bytes`). A typed
//! array is a [`BytesData`] of its kind: elements convert as the host typed array converts them (wrapping, clamping,
//! rounding to float16 or float32, ToBigInt for the BigInt kinds). Uint8Array's methods take only Uint8Arrays and name
//! Uint8Array in their errors; the other kinds' take any typed array, convert the index arguments of `with` and
//! `copyWithin` through a program `valueOf`, and name `%TypedArray%` in `sort`, `toSorted`, `toReversed`, `with`,
//! `copyWithin` and the callback methods.

use std::rc::Rc;

use crate::interp::callback::{Callback, apply_collection_callback};
use crate::interp::coerce::{Hint, coerce_to_integer, coerce_to_number, coerce_to_string, with_primitives};
use crate::interp::errors::{JsResult, range_error, type_error};
use crate::interp::function::{
    Method, NResult, NativeFn, arg, constructor, method, methods, prototype_from, receiver, requires_new,
};
use crate::interp::iteration::{ArrayCursor, Mode, iterate, iterator_object};
use crate::interp::limits::{check_array_length, check_string_length};
use crate::interp::{Rt, Site, describe_value};
use crate::object::{BytesData, ElementKind, FROZEN, Getter, HIDDEN, Obj, ObjKind, define, define_accessor, get};
use crate::stdlib::array::{Elements, sort_array};
use crate::value::{JsStr, PropKey, Sym, Value};

/// What the constructor and the methods of one kind add (Uint8Array's base64 and hex methods).
#[derive(Default)]
pub struct Own {
    pub statics: Vec<Method>,
    pub methods: Vec<Method>,
}

/// A new typed array of `kind`'s with prototype `proto` over `data`.
pub fn typed_obj(proto: &Obj, data: BytesData) -> Obj {
    Obj::new(Some(proto.clone()), ObjKind::Bytes(data))
}

/// A typed array of the receiver's kind holding `data`, as `slice`, `subarray`, `map` and `filter` make them: a
/// Buffer's are a Buffer (2.4.1, #64933, as JS's species does).
pub fn derive(rt: &Rt, source: &BytesData, data: BytesData) -> Obj {
    let proto = if source.node { &rt.builtins.buffer } else { rt.builtins.typed_array(source.kind) };
    typed_obj(proto, BytesData { node: source.node, kind: source.kind, ..data })
}

/// A typed array of the receiver's kind, never a Buffer (`toSorted`, `toReversed`, `with`: upstream's `same`).
fn same(rt: &Rt, source: &BytesData, data: BytesData) -> Obj {
    typed_obj(rt.builtins.typed_array(source.kind), BytesData { kind: source.kind, ..data })
}

fn data_of(o: &Obj) -> &BytesData {
    o.typed().expect("receiver checked")
}

/// ToIntegerOrInfinity on a number.
fn integer(value: f64) -> f64 {
    if value.is_nan() { 0.0 } else { value.trunc() + 0.0 }
}

fn shown(value: f64) -> String {
    crate::number::to_string(value)
}

/// An optional integer argument: `undefined` stays absent, anything else is ToIntegerOrInfinity (no program code).
fn opt_number(value: &Value) -> JsResult<Option<f64>> {
    if value.is_undefined() { Ok(None) } else { coerce_to_integer(value).map(Some) }
}

/// A relative index resolved against `len`; `None` stands for `default`.
fn relative(value: Option<f64>, len: usize, default: usize) -> usize {
    match value {
        None => default,
        Some(n) if n < 0.0 => (len as f64 + n).max(0.0) as usize,
        Some(n) => n.min(len as f64) as usize,
    }
}

/// The bytes of `values` as elements of `kind` (`elementsOf`), each converted as an element write converts it.
pub fn elements_of(kind: ElementKind, values: &[Value]) -> JsResult<Vec<u8>> {
    let size = kind.size();
    check_array_length((values.len() * size) as f64)?;
    let mut bytes = vec![0; values.len() * size];
    for (at, value) in values.iter().enumerate() {
        bytes[at * size..(at + 1) * size].copy_from_slice(&kind.encode(value)?[..size]);
    }
    Ok(bytes)
}

/// What a typed array is filled from: values read from the program, or another typed array's elements.
pub enum Source {
    Values(Vec<Value>),
    Typed(BytesData),
}

/// Where elements go: a new typed array with this prototype, or into a typed array at an offset (`set`).
pub enum Into {
    New(Obj),
    Set(Obj, f64),
}

/// `finishElements`: a new typed array of `kind` holding `source`, or `source` written into a typed array at an offset.
/// The host array converts the elements; a BigInt kind and a number kind never mix.
pub fn finish_elements(source: Source, kind: ElementKind, into: Into) -> JsResult<Value> {
    if let Source::Typed(typed) = &source
        && kind.is_bigint() != typed.kind.is_bigint()
    {
        return Err(type_error("Cannot mix BigInt and other types, use explicit conversions"));
    }
    let values = match source {
        Source::Values(values) => values,
        Source::Typed(typed) => typed.elements(),
    };
    match into {
        Into::New(proto) => {
            let bytes = elements_of(kind, &values)?;
            Ok(Value::Object(typed_obj(&proto, BytesData::typed(kind, bytes))))
        }
        Into::Set(target, offset) => {
            let data = data_of(&target);
            let bytes = elements_of(data.kind, &values)?;
            if offset.fract() != 0.0 || offset < 0.0 || values.len() as f64 + offset > data.length as f64 {
                return Err(range_error(format!("{}.set: the source does not fit at that offset.", data.kind.name())));
            }
            let size = data.kind.size();
            let start = data.offset + offset as usize * size;
            data.buffer.borrow_mut()[start..start + bytes.len()].copy_from_slice(&bytes);
            Ok(Value::Undefined)
        }
    }
}

/// The elements a typed array, array, iterable or array-like holds (`collect`, the prelude's `collectBytes`), mapped
/// when there is a mapper, which sees the original values after the source is consumed in full.
pub fn collect(rt: &Rt, site: Site, kind: ElementKind, source: Value, name: String, into: Into, mapper: Value, this_arg: Value) -> NResult {
    let callback = if mapper.is_undefined() {
        None
    } else {
        match apply_collection_callback(&mapper, &name) {
            Ok(c) => Some(c),
            Err(e) => return NResult::err(e),
        }
    };
    if callback.is_none()
        && let Value::Object(o) = &source
        && let Some(typed) = o.typed()
    {
        return NResult::from(finish_elements(Source::Typed(typed.clone()), kind, into));
    }
    let rt = rt.clone();
    NResult::future(async move {
        let values = read_values(&rt, &source, &name, site, callback.map(|c| (c, this_arg))).await?;
        finish_elements(Source::Values(values), kind, into)
    })
}

/// The values of an iterable or array-like, mapped when there is a mapper.
async fn read_values(rt: &Rt, source: &Value, name: &str, site: Site, mapper: Option<(Callback, Value)>) -> JsResult<Vec<Value>> {
    if source.is_nullish() {
        return Err(type_error(format!(
            "{name} expects a Uint8Array, an array, an iterable, or an array-like of numbers, received {}.",
            describe_value(source)
        )));
    }
    let mut values: Vec<Value> = Vec::new();
    if let Some(cursor) = iterate(rt, source, None, site).await? {
        loop {
            let step = cursor.next().await?;
            if step.done {
                break;
            }
            values.push(step.value);
            check_array_length(values.len() as f64)?;
        }
    } else {
        let read = |key: &str| match source {
            Value::Object(o) => get(o, &PropKey::str(key)),
            other => match rt.builtins.primitive_prototype(other) {
                Some(p) => crate::object::get_with_receiver(p, &PropKey::str(key), other),
                None => Ok(Value::Undefined),
            },
        };
        let length = coerce_to_integer(&read("length")?)?.max(0.0);
        check_array_length(length)?;
        for index in 0..length as usize {
            values.push(read(&index.to_string())?);
        }
    }
    if let Some((apply, this_arg)) = mapper {
        let mut mapped = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            mapped.push(apply(rt, vec![value, Value::Number(index as f64)], this_arg.clone(), site).await?);
        }
        values = mapped;
    }
    Ok(values)
}

/// ToNumber on each value after ToPrimitive, which may call program code (upstream `numbers`).
fn numbers(rt: &Rt, site: Site, values: Vec<Value>, body: impl FnOnce(Vec<f64>) -> JsResult<Value> + 'static) -> NResult {
    let hints = vec![Hint::Number; values.len()];
    with_primitives(rt, site, hints, values, move |primitives| {
        let converted: JsResult<Vec<f64>> = primitives.iter().map(coerce_to_number).collect();
        body(converted?)
    })
}

/// Runs a native result and then `next` on its value.
fn then(result: NResult, next: impl FnOnce(Value) -> NResult + 'static) -> NResult {
    match result {
        NResult::Ready(Ok(v)) => next(v),
        NResult::Ready(Err(e)) => NResult::err(e),
        NResult::Future(f) => NResult::future(async move { next(f.await?).resolve().await }),
    }
}

/// InitializeTypedArrayFromArrayBuffer: a view that shares the buffer's memory.
pub fn view_of(rt: &Rt, site: Site, kind: ElementKind, buffer: Obj, args: Vec<Value>, proto: Obj) -> NResult {
    let size = kind.size();
    let available = buffer.array_buffer().map_or(0, |m| m.borrow().len());
    let rt2 = rt.clone();
    let offset_arg = arg(&args, 1);
    let length_arg = arg(&args, 2);
    let first = numbers(rt, site, vec![offset_arg], move |raw| {
        let raw = raw[0];
        let offset = integer(raw);
        if offset < 0.0 || !offset.is_finite() {
            return Err(range_error(format!("Start offset {} is outside the bounds of the buffer", shown(raw))));
        }
        if offset % size as f64 != 0.0 {
            return Err(range_error(format!("start offset of {} should be a multiple of {size}", kind.name())));
        }
        Ok(Value::Number(offset))
    });
    then(first, move |offset| {
        let offset = offset.as_number().unwrap_or(0.0);
        let absent = length_arg.is_undefined();
        numbers(&rt2, site, vec![length_arg], move |raw| {
            let raw = raw[0];
            if absent {
                if available % size != 0 {
                    return Err(range_error(format!("byte length of {} should be a multiple of {size}", kind.name())));
                }
                if offset > available as f64 {
                    return Err(range_error(format!("Start offset {} is outside the bounds of the buffer", shown(offset))));
                }
            }
            let length = if absent { (available as f64 - offset) / size as f64 } else { integer(raw) };
            if length < 0.0 || offset + length * size as f64 > available as f64 {
                return Err(range_error(format!("Invalid typed array length: {}", shown(raw))));
            }
            let view = BytesData::over_as(kind, &buffer, offset as usize, length as usize).expect("an ArrayBuffer");
            Ok(Value::Object(typed_obj(&proto, view)))
        })
    })
}

/// InitializeTypedArray: from a length, a buffer, another typed array, or the values an object holds.
fn construct(rt: &Rt, site: Site, kind: ElementKind, args: Vec<Value>, proto: Obj) -> NResult {
    let source = arg(&args, 0);
    if let Value::Object(buffer) = &source
        && buffer.array_buffer().is_some()
    {
        return view_of(rt, site, kind, buffer.clone(), args, proto);
    }
    // Upstream tests `typeof source === "object"`, which every interpreter object (functions included) and tool
    // reference passes.
    if matches!(source, Value::Object(_) | Value::Tool(_)) {
        let name = format!("new {}(...)", kind.name());
        return collect(rt, site, kind, source, name, Into::New(proto), Value::Undefined, Value::Undefined);
    }
    // ToIndex: fractions truncate and NaN is 0.
    let length = if source.is_undefined() {
        0.0
    } else {
        match coerce_to_number(&source) {
            Ok(n) => n.trunc(),
            Err(e) => return NResult::err(e),
        }
    };
    let length = if length.is_nan() || length == 0.0 { 0.0 } else { length };
    if !length.is_finite() || length < 0.0 {
        return NResult::err(range_error(format!("Invalid typed array length: {}", coerce_to_string(&source).to_rust())));
    }
    if let Err(e) = check_array_length(length * kind.size() as f64) {
        return NResult::err(e);
    }
    NResult::ok(Value::Object(typed_obj(&proto, BytesData::typed(kind, vec![0; length as usize * kind.size()]))))
}

/// Only a number equals an element, or a BigInt in range for a BigInt kind (the host would wrap one out of range):
/// anything else searches for nothing.
fn search(kind: ElementKind, value: &Value) -> Option<Value> {
    match value {
        Value::Number(_) if !kind.is_bigint() => Some(value.clone()),
        Value::BigInt(n) if kind.is_bigint() => {
            let encoded = kind.encode_bigint(n);
            (kind.decode(&encoded[..8]).strict_equals(value)).then(|| value.clone())
        }
        _ => None,
    }
}

/// Strict equality of an element and a search value (`indexOf`), or SameValueZero (`includes`, which finds NaN).
fn matches(element: &Value, wanted: &Value, zero: bool) -> bool {
    if zero { element.same_value_zero(wanted) } else { element.strict_equals(wanted) }
}

fn index_of(values: &[Value], wanted: &Option<Value>, from: Option<f64>, zero: bool) -> Option<usize> {
    let wanted = wanted.as_ref()?;
    let len = values.len() as f64;
    let n = from.unwrap_or(0.0);
    if n == f64::INFINITY || len == 0.0 {
        return None;
    }
    let start = if n >= 0.0 { n } else { (len + n).max(0.0) };
    (start as usize..values.len()).find(|&i| matches(&values[i], wanted, zero))
}

/// A typed array's text (`join`): refused before joining when it could not fit the string limit. A BigInt kind's
/// elements show without their `n`.
pub fn join(data: &BytesData, separator: &JsStr) -> JsResult<JsStr> {
    let length = data.length;
    if length > 0 {
        check_string_length(length + (length - 1) * separator.len())?;
    }
    let mut out: Vec<u16> = Vec::new();
    for (i, value) in data.elements().iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(separator.units());
        }
        out.extend_from_slice(coerce_to_string(value).units());
        check_string_length(out.len())?;
    }
    Ok(JsStr::from_units(out))
}

/// How the console shows a typed array: `Float32Array(2) [1,2]`, a BigInt kind's elements with their `n`.
pub fn inspect(data: &BytesData) -> String {
    let separator = if data.kind.is_bigint() { "n," } else { "," };
    let mut text = join(data, &JsStr::from(separator)).map(|s| s.to_rust()).unwrap_or_default();
    if data.kind.is_bigint() && data.length > 0 {
        text.push('n');
    }
    format!("{}({}) [{text}]", data.kind.name(), data.length)
}

/// The default sort of a typed array: numerically, NaN last and -0 before +0 (the host's).
fn sort_default(values: &mut [Value]) {
    use std::cmp::Ordering::{Equal, Greater, Less};
    values.sort_by(|a, b| match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x.is_nan() {
                if y.is_nan() { Equal } else { Greater }
            } else if y.is_nan() {
                Less
            } else if x == y {
                x.is_sign_positive().cmp(&y.is_sign_positive())
            } else {
                x.partial_cmp(y).unwrap_or(Equal)
            }
        }
        (Value::BigInt(x), Value::BigInt(y)) => x.cmp(y),
        _ => Equal,
    });
}

fn write_all(data: &BytesData, values: &[Value]) -> JsResult<()> {
    for (i, v) in values.iter().enumerate() {
        data.set_element(i, v)?;
    }
    Ok(())
}

/// The constructor and prototype of `kind`, with `own` after the methods every kind has.
pub fn typed_array_global(rt: &Rt, kind: ElementKind) -> Value {
    typed_array_global_with(rt, kind, Own::default())
}

pub fn typed_array_global_with(rt: &Rt, kind: ElementKind, own: Own) -> Value {
    let proto = rt.builtins.typed_array(kind).clone();
    let fp = rt.builtins.function.clone();
    let bytes = kind == ElementKind::Uint8;
    let name = kind.name();
    let construct_proto = proto.clone();
    let ctor = constructor(
        &fp,
        &proto,
        name,
        3,
        NativeFn {
            call: requires_new(name),
            construct: Some(Rc::new(move |rt, site, args, new_target| {
                construct(rt, site, kind, args, prototype_from(&new_target, &construct_proto))
            })),
            callback: true,
        },
    );
    let mut statics = vec![
        method("from", 1, move |rt, site, _, args| {
            let proto = rt.builtins.typed_array(kind).clone();
            collect(rt, site, kind, arg(&args, 0), format!("{name}.from"), Into::New(proto), arg(&args, 1), arg(&args, 2))
        }),
        method("of", 0, move |rt, _, _, args| {
            NResult::from(finish_elements(Source::Values(args), kind, Into::New(rt.builtins.typed_array(kind).clone())))
        }),
    ];
    statics.extend(own.statics);
    methods(&fp, &ctor, statics);
    define(&ctor, "BYTES_PER_ELEMENT", Value::Number(kind.size() as f64), FROZEN);
    define(&proto, "BYTES_PER_ELEMENT", Value::Number(kind.size() as f64), FROZEN);

    // `self`: Uint8Array's methods take only Uint8Arrays; the other kinds' take any typed array.
    let this_typed = move |this: &Value, method: &str| -> JsResult<Obj> {
        if bytes {
            receiver(this, &format!("{name}.prototype.{method}"), |o| o.bytes().is_some())
        } else {
            receiver(this, &format!("{name}.prototype.{method}"), |o| o.typed().is_some())
        }
    };
    // `shared`: those of the other kinds name %TypedArray%.
    let this_shared = move |this: &Value, method: &str| -> JsResult<Obj> {
        if bytes {
            receiver(this, &format!("{name}.prototype.{method}"), |o| o.bytes().is_some())
        } else {
            receiver(this, &format!("%TypedArray%.prototype.{method}"), |o| o.typed().is_some())
        }
    };
    let label = if bytes { "Uint8Array" } else { "TypedArray" };

    let buffer: Getter = Rc::new(move |this| {
        let target = this_typed(this, "buffer")?;
        Ok(Value::Object(crate::stdlib::typed_array::buffer_of(&crate::interp::rt(), data_of(&target))))
    });
    define_accessor(&proto, "buffer", Some(buffer), None);
    let length: Getter = Rc::new(move |this| Ok(Value::Number(data_of(&this_typed(this, "length")?).length as f64)));
    define_accessor(&proto, "length", Some(length), None);
    let byte_length: Getter =
        Rc::new(move |this| Ok(Value::Number(data_of(&this_typed(this, "byteLength")?).byte_length() as f64)));
    define_accessor(&proto, "byteLength", Some(byte_length), None);
    let byte_offset: Getter =
        Rc::new(move |this| Ok(Value::Number(data_of(&this_typed(this, "byteOffset")?).offset as f64)));
    define_accessor(&proto, "byteOffset", Some(byte_offset), None);

    let mut table = vec![
        method("at", 1, move |_, _, this, args| {
            NResult::from(this_typed(&this, "at").and_then(|o| {
                let data = data_of(&o);
                let n = opt_number(&arg(&args, 0))?.unwrap_or(0.0);
                let k = if n >= 0.0 { n } else { data.length as f64 + n };
                Ok(if k < 0.0 || k >= data.length as f64 { Value::Undefined } else { data.element(k as usize).unwrap_or_default() })
            }))
        }),
        method("slice", 2, move |rt, _, this, args| {
            NResult::from(this_typed(&this, "slice").and_then(|o| {
                let data = data_of(&o);
                let start = relative(opt_number(&arg(&args, 0))?, data.length, 0);
                let end = relative(opt_number(&arg(&args, 1))?, data.length, data.length);
                let size = data.kind.size();
                let all = data.to_vec();
                let slice = if start < end { all[start * size..end * size].to_vec() } else { Vec::new() };
                Ok(Value::Object(derive(rt, data, BytesData::typed(data.kind, slice))))
            }))
        }),
        // A view on the same memory, as in JS: writes through one are visible through the other.
        method("subarray", 2, move |rt, _, this, args| {
            NResult::from(this_typed(&this, "subarray").and_then(|o| {
                let data = data_of(&o);
                let start = relative(opt_number(&arg(&args, 0))?, data.length, 0);
                let end = relative(opt_number(&arg(&args, 1))?, data.length, data.length);
                let sub = data.view(data.offset + start * data.kind.size(), end.saturating_sub(start));
                Ok(Value::Object(derive(rt, data, sub)))
            }))
        }),
        method("set", 1, move |rt, site, this, args| {
            let target = match this_typed(&this, "set") {
                Ok(t) => t,
                Err(e) => return NResult::err(e),
            };
            let offset = match opt_number(&arg(&args, 1)) {
                Ok(offset) => offset.unwrap_or(0.0),
                Err(e) => return NResult::err(e),
            };
            let kind = data_of(&target).kind;
            let label = format!("{}.set", kind.name());
            collect(rt, site, kind, arg(&args, 0), label, Into::Set(target, offset), Value::Undefined, Value::Undefined)
        }),
        method("fill", 1, move |_, _, this, args| {
            NResult::from(this_typed(&this, "fill").and_then(|o| {
                let data = data_of(&o);
                let encoded = data.kind.encode(&arg(&args, 0))?;
                let start = relative(opt_number(&arg(&args, 1))?, data.length, 0);
                let end = relative(opt_number(&arg(&args, 2))?, data.length, data.length);
                for i in start..end.max(start) {
                    data.store(i, &encoded);
                }
                Ok(Value::Object(o))
            }))
        }),
        method("reverse", 0, move |_, _, this, _| {
            NResult::from(this_typed(&this, "reverse").and_then(|o| {
                let data = data_of(&o);
                let mut values = data.elements();
                values.reverse();
                write_all(data, &values)?;
                Ok(Value::Object(o))
            }))
        }),
        method("sort", 1, move |rt, site, this, args| {
            let target = match this_shared(&this, "sort") {
                Ok(t) => t,
                Err(e) => return NResult::err(e),
            };
            let comparator = arg(&args, 0);
            let mut values = data_of(&target).elements();
            // Without a comparator, typed arrays sort numerically rather than by string.
            if comparator.is_undefined() {
                sort_default(&mut values);
                return NResult::from(write_all(data_of(&target), &values).map(|_| Value::Object(target)));
            }
            let rt = rt.clone();
            NResult::future(async move {
                let sorted = sort_array(&rt, values, &comparator, &format!("{label}.sort"), site).await?;
                write_all(data_of(&target), &sorted)?;
                Ok(Value::Object(target))
            })
        }),
        method("toSorted", 1, move |rt, site, this, args| {
            let target = match this_shared(&this, "toSorted") {
                Ok(t) => t,
                Err(e) => return NResult::err(e),
            };
            let data = data_of(&target).clone();
            let mut values = data.elements();
            let comparator = arg(&args, 0);
            if comparator.is_undefined() {
                sort_default(&mut values);
                return NResult::from(
                    elements_of(data.kind, &values).map(|b| Value::Object(same(rt, &data, BytesData::typed(data.kind, b)))),
                );
            }
            let rt = rt.clone();
            NResult::future(async move {
                let sorted = sort_array(&rt, values, &comparator, &format!("{label}.toSorted"), site).await?;
                let b = elements_of(data.kind, &sorted)?;
                Ok(Value::Object(same(&rt, &data, BytesData::typed(data.kind, b))))
            })
        }),
        method("toReversed", 0, move |rt, _, this, _| {
            NResult::from(this_shared(&this, "toReversed").map(|o| {
                let data = data_of(&o);
                let size = data.kind.size();
                let all = data.to_vec();
                let reversed: Vec<u8> = all.chunks(size).rev().flatten().copied().collect();
                Value::Object(same(rt, data, BytesData::typed(data.kind, reversed)))
            }))
        }),
        method("with", 2, move |rt, site, this, args| {
            let target = match this_shared(&this, "with") {
                Ok(t) => t,
                Err(e) => return NResult::err(e),
            };
            // The value is converted before the index is checked, as in JS.
            let replace = move |rt: &Rt, target: &Obj, index: f64, value: &Value| -> JsResult<Value> {
                let data = data_of(target);
                let encoded = data.kind.encode(value)?;
                let resolved = if index < 0.0 { data.length as f64 + index } else { index };
                if resolved < 0.0 || resolved >= data.length as f64 {
                    return Err(range_error(if bytes {
                        format!("{name}.with index is out of range.")
                    } else {
                        "Invalid typed array index".to_string()
                    }));
                }
                let copy = BytesData::typed(data.kind, data.to_vec());
                copy.store(resolved as usize, &encoded);
                Ok(Value::Object(same(rt, data, copy)))
            };
            if bytes {
                return NResult::from(
                    opt_number(&arg(&args, 0)).and_then(|index| replace(rt, &target, index.unwrap_or(0.0), &arg(&args, 1))),
                );
            }
            let rt2 = rt.clone();
            let index_arg = arg(&args, 0);
            let absent = index_arg.is_undefined();
            let value = arg(&args, 1);
            then(numbers(rt, site, vec![index_arg], |n| Ok(Value::Number(n[0]))), move |index| {
                let index = if absent { 0.0 } else { integer(index.as_number().unwrap_or(0.0)) };
                with_primitives(&rt2.clone(), site, vec![Hint::Number], vec![value], move |v| replace(&rt2, &target, index, &v[0]))
            })
        }),
        method("copyWithin", 2, move |rt, site, this, args| {
            let target = match this_shared(&this, "copyWithin") {
                Ok(t) => t,
                Err(e) => return NResult::err(e),
            };
            let copy = move |target: Obj, to: Option<f64>, start: Option<f64>, end: Option<f64>| -> JsResult<Value> {
                let data = data_of(&target);
                let len = data.length;
                let to = relative(Some(to.unwrap_or(0.0)), len, 0);
                let from = relative(Some(start.unwrap_or(0.0)), len, 0);
                let end = relative(end, len, len);
                let count = end.saturating_sub(from).min(len - to);
                let size = data.kind.size();
                let all = data.to_vec();
                data.buffer.borrow_mut()[data.offset + to * size..data.offset + (to + count) * size]
                    .copy_from_slice(&all[from * size..(from + count) * size]);
                Ok(Value::Object(target))
            };
            if bytes {
                let read = || -> JsResult<(Option<f64>, Option<f64>, Option<f64>)> {
                    Ok((opt_number(&arg(&args, 0))?, opt_number(&arg(&args, 1))?, opt_number(&arg(&args, 2))?))
                };
                return NResult::from(read().and_then(|(to, start, end)| copy(target, to, start, end)));
            }
            let given: Vec<bool> = (0..3).map(|i| !arg(&args, i).is_undefined()).collect();
            numbers(rt, site, vec![arg(&args, 0), arg(&args, 1), arg(&args, 2)], move |n| {
                let at = |i: usize| given[i].then(|| integer(n[i]));
                copy(target, at(0), at(1), at(2))
            })
        }),
        method("indexOf", 1, move |_, _, this, args| {
            NResult::from(this_typed(&this, "indexOf").and_then(|o| {
                let data = data_of(&o);
                let wanted = search(data.kind, &arg(&args, 0));
                let found = index_of(&data.elements(), &wanted, opt_number(&arg(&args, 1))?, false);
                Ok(Value::Number(found.map(|i| i as f64).unwrap_or(-1.0)))
            }))
        }),
        method("lastIndexOf", 1, move |_, _, this, args| {
            NResult::from(this_typed(&this, "lastIndexOf").and_then(|o| {
                let data = data_of(&o);
                let Some(wanted) = search(data.kind, &arg(&args, 0)) else { return Ok(Value::Number(-1.0)) };
                let values = data.elements();
                let len = values.len() as f64;
                if values.is_empty() {
                    return Ok(Value::Number(-1.0));
                }
                let n = if args.len() < 2 { len - 1.0 } else { coerce_to_integer(&arg(&args, 1))? };
                if n == f64::NEG_INFINITY {
                    return Ok(Value::Number(-1.0));
                }
                let mut k = if n >= 0.0 { n.min(len - 1.0) } else { len + n };
                while k >= 0.0 {
                    if matches(&values[k as usize], &wanted, false) {
                        return Ok(Value::Number(k));
                    }
                    k -= 1.0;
                }
                Ok(Value::Number(-1.0))
            }))
        }),
        method("includes", 1, move |_, _, this, args| {
            NResult::from(this_typed(&this, "includes").and_then(|o| {
                let data = data_of(&o);
                let wanted = search(data.kind, &arg(&args, 0));
                Ok(Value::Bool(index_of(&data.elements(), &wanted, opt_number(&arg(&args, 1))?, true).is_some()))
            }))
        }),
        method("join", 1, move |_, _, this, args| {
            NResult::from(this_typed(&this, "join").and_then(|o| {
                let separator = match arg(&args, 0) {
                    Value::Undefined => JsStr::from(","),
                    other => coerce_to_string(&other),
                };
                Ok(Value::String(join(data_of(&o), &separator)?))
            }))
        }),
        method("toString", 0, move |_, _, this, _| {
            NResult::from(this_typed(&this, "toString").and_then(|o| Ok(Value::String(join(data_of(&o), &JsStr::from(","))?))))
        }),
    ];
    table.extend(own.methods);
    for (key, mode) in [("keys", Mode::Keys), ("values", Mode::Values), ("entries", Mode::Entries)] {
        table.push(method(key, 0, move |rt, _, this, _| {
            NResult::from(this_typed(&this, key).map(|o| iterator_object(rt, ArrayCursor::new(rt, o, mode))))
        }));
    }
    // The callback methods (the prelude's upstream).
    let receiver_label: Rc<dyn Fn(&Value, &str) -> JsResult<Obj>> = if bytes {
        Rc::new(move |this, method| receiver(this, &format!("Uint8Array.prototype.{method}"), |o| o.bytes().is_some()))
    } else {
        Rc::new(|this, method| receiver(this, &format!("%TypedArray%.prototype.{method}"), |o| o.typed().is_some()))
    };
    table.extend(crate::stdlib::array::callback_methods(
        label,
        Elements {
            receiver: receiver_label,
            length: Rc::new(|o| data_of(o).length),
            get: Rc::new(|o, index| data_of(o).element(index)),
            wrap: Rc::new(|rt, target, values| {
                let data = data_of(target);
                let values: Vec<Value> = values.into_iter().map(|v| v.unwrap_or_default()).collect();
                let bytes = elements_of(data.kind, &values)?;
                Ok(Value::Object(derive(rt, data, BytesData::typed(data.kind, bytes))))
            }),
        },
    ));
    methods(&fp, &proto, table);
    let values_fn = get(&proto, &PropKey::str("values")).unwrap_or_default();
    define(&proto, PropKey::Sym(Sym::Iterator), values_fn, HIDDEN);
    Value::Object(ctor)
}
