//! `Array` and `Array.prototype`. Port of `stdlib/array.ts`.
//!
//! Two helpers are shared with the `Uint8Array` port (`stdlib/bytes.rs`), as upstream exports them:
//!
//! - [`sort_array`]`(rt, values, &comparator, "Uint8Array.sort", site).await` sorts a snapshot like
//!   `Array.prototype.sort`: without a comparator by the built-in string form (UTF-16 code-unit order), with one by a
//!   stable top-down merge sort that calls it as `comparator(a, b)` (a NaN result counts as equal); `undefined`
//!   values sort last and are never passed to the comparator. The comparator is validated with
//!   `apply_collection_callback` under `name`.
//! - [`callback_methods`]`("Uint8Array", Elements { receiver, length, get, wrap })` builds `map`, `filter`, `find`,
//!   `findIndex`, `findLast`, `findLastIndex`, `some`, `every`, `forEach`, `reduce`, and `reduceRight`. They fix the
//!   iteration length when called and read the elements live through the [`Elements`] accessors:
//!   - `receiver(&this, name)` narrows `this` (`name` is the bare method name, e.g. `"map"`) or returns the
//!     incompatible-receiver TypeError, e.g. `receiver(this, &format!("Uint8Array.prototype.{name}"), |o| ...)`;
//!   - `length(&obj)` is the current length; `get(&obj, index)` is the element, or `None` for a hole or an index
//!     past the end (the `index in target` test);
//!   - `wrap(rt, &target, values)` builds what `map` and `filter` return (a Buffer's are a Buffer); `None` entries are holes `map` skipped (never
//!     produced for a collection without holes).

use std::rc::Rc;

use futures::future::LocalBoxFuture;

use crate::interp::callback::{apply_collection_callback, invoke_with, Callback};
use crate::interp::coerce::{coerce_to_integer, coerce_to_string, to_primitive, with_primitives, Hint};
use crate::interp::errors::{invalid_data, range_error, type_error, JsResult};
use crate::interp::function::{
    arg, constructor, method, methods, prototype_from, receiver, Method, NResult, NativeFn,
};
use crate::interp::iteration::{self, iterator_object, preserve_consumer_error, ArrayCursor, Mode};
use crate::interp::limits::{check_array_length, check_string_length, MAX_ARRAY_LENGTH, MAX_STRING_LENGTH};
use crate::interp::references::{is_opaque, reject_circular_insertion};
use crate::interp::{describe_value, Rt, Site};
use crate::object::{define, get, get_str, index_key, reject_addition, Obj, ObjKind, HIDDEN};
use crate::value::{JsStr, PropKey, Sym, Value};

macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return NResult::err(e),
        }
    };
}

/// A snapshot of an array's elements (`None` is a hole).
fn items_of(o: &Obj) -> Vec<Option<Value>> {
    o.array_data().map(|a| a.borrow().items.clone()).unwrap_or_default()
}

/// A snapshot with holes read as `undefined`, as spread and `[...items]` see it.
fn dense_of(o: &Obj) -> Vec<Value> {
    o.array_values()
}

fn with_items<T>(o: &Obj, f: impl FnOnce(&mut Vec<Option<Value>>) -> T) -> T {
    let data = o.array_data().expect("array receiver");
    f(&mut data.borrow_mut().items)
}

fn read_items<T>(o: &Obj, f: impl FnOnce(&Vec<Option<Value>>) -> T) -> T {
    let data = o.array_data().expect("array receiver");
    f(&data.borrow().items)
}

fn wrap(rt: &Rt, items: Vec<Option<Value>>) -> Value {
    Value::Object(Obj::array_holes(&rt.builtins.array, items))
}

fn wrap_dense(rt: &Rt, items: Vec<Value>) -> Value {
    Value::Object(Obj::array(&rt.builtins.array, items))
}

/// `optNumber`: ToIntegerOrInfinity, keeping `undefined` absent.
fn opt_number(value: &Value) -> JsResult<Option<f64>> {
    if value.is_undefined() { Ok(None) } else { coerce_to_integer(value).map(Some) }
}

/// A relative index clamped to `0..=len` (slice, fill, splice, copyWithin).
fn relative(n: f64, len: usize) -> usize {
    let length = len as f64;
    if n < 0.0 { (length + n).max(0.0) as usize } else { n.min(length) as usize }
}

fn this_array(this: &Value, name: &str) -> JsResult<Obj> {
    receiver(this, &format!("Array.prototype.{name}"), |o| o.is_array())
}

/// A mutating method fails where its first element write, delete, or `length` write would on a frozen, sealed, or
/// non-extensible array. `growth` is given by the methods that always write `length`, even when it is 0; holes a
/// method would fill on a non-extensible array are not checked.
fn mutable(target: &Obj, growth: Option<i64>) -> JsResult<()> {
    let (length, elements) = {
        let data = target.array_data().expect("array receiver").borrow();
        (data.items.len(), data.elements)
    };
    let g = growth.unwrap_or(0);
    if g > 0 {
        reject_addition(target, &length.to_string())?;
    }
    if g < 0 && length > 0 && !elements.configurable {
        return Err(type_error(format!("Cannot delete property '{}'.", length - 1)));
    }
    if !elements.writable && (length > 0 || growth.is_some()) {
        let key = if length > 0 { "0".to_string() } else { "length".to_string() };
        return Err(type_error(format!("Cannot assign to read only property '{key}'.")));
    }
    Ok(())
}

fn array_like_source(source: &Value) -> JsResult<(usize, Obj)> {
    // JS would treat a promise as an empty array-like; that would hide a missing `await`.
    if let Value::Object(o) = source
        && !o.is_promise()
    {
        let length = coerce_to_integer(&get_str(o, "length")?)?.max(0.0);
        check_array_length(length)?;
        return Ok((length as usize, o.clone()));
    }
    Err(invalid_data(format!(
        "Array.from expects an iterable or array-like value, received {}.",
        describe_value(source)
    )))
}

async fn array_from(rt: Rt, args: Vec<Value>, apply: Option<Callback>, site: Site) -> JsResult<Value> {
    let source = arg(&args, 0);
    let this_arg = arg(&args, 2);
    let cursor = iteration::iterate(&rt, &source, None, site).await?;
    let Some(cursor) = cursor else {
        if let Value::Object(o) = &source
            && matches!(o.kind(), ObjKind::Generator(_))
        {
            return Err(type_error(format!(
                "Array.from expects a synchronous iterable or array-like value, received {}.",
                describe_value(&source)
            )));
        }
        let (length, from) = array_like_source(&source)?;
        let mut values = Vec::new();
        for index in 0..length {
            let item = get(&from, &PropKey::Str(index_key(index)))?;
            values.push(match &apply {
                None => item,
                Some(apply) => apply(&rt, vec![item, Value::Number(index as f64)], this_arg.clone(), site).await?,
            });
        }
        return Ok(wrap_dense(&rt, values));
    };
    let mut values = Vec::new();
    let mut index = 0usize;
    loop {
        let step = cursor.next().await?;
        if step.done {
            return Ok(wrap_dense(&rt, values));
        }
        values.push(match &apply {
            None => step.value,
            Some(apply) => {
                let mapped = apply(&rt, vec![step.value, Value::Number(index as f64)], this_arg.clone(), site).await;
                preserve_consumer_error(&cursor, mapped).await?
            }
        });
        index += 1;
    }
}

fn merge_sort(
    rt: Rt,
    apply: Rc<Callback>,
    items: Vec<Value>,
    site: Site,
) -> LocalBoxFuture<'static, JsResult<Vec<Value>>> {
    Box::pin(async move {
        if items.len() <= 1 {
            return Ok(items);
        }
        let midpoint = items.len() / 2;
        let mut left = items;
        let right = left.split_off(midpoint);
        let left = merge_sort(rt.clone(), apply.clone(), left, site).await?;
        let right = merge_sort(rt.clone(), apply.clone(), right, site).await?;
        let mut merged = Vec::with_capacity(left.len() + right.len());
        let (mut li, mut ri) = (0, 0);
        while li < left.len() && ri < right.len() {
            // Treat a NaN comparator result as equal to preserve stable ordering. The result is read as unary `+`
            // reads it (upstream 2.3.0's sort is program code): an object's valueOf/toString run, a promise or
            // other opaque value is refused.
            let result = apply(&rt, vec![left[li].clone(), right[ri].clone()], Value::Undefined, site).await?;
            let operand = to_primitive(&rt, &result, Hint::Number, site).await?;
            if is_opaque(&operand) {
                return Err(invalid_data("Unary operators require data values."));
            }
            let order = crate::stdlib::number::to_number(&operand)?;
            if order.is_nan() || order <= 0.0 {
                merged.push(left[li].clone());
                li += 1;
            } else {
                merged.push(right[ri].clone());
                ri += 1;
            }
        }
        merged.extend_from_slice(&left[li..]);
        merged.extend_from_slice(&right[ri..]);
        Ok(merged)
    })
}

/// Sorts a snapshot like `Array.prototype.sort` (see the module docs). Holes should be passed as `undefined`.
pub async fn sort_array(rt: &Rt, target: Vec<Value>, comparator: &Value, name: &str, site: Site) -> JsResult<Vec<Value>> {
    if comparator.is_undefined() {
        return sort_default(rt, target, name, site).await;
    }
    let apply = Rc::new(apply_collection_callback(comparator, name)?);
    let defined: Vec<Value> = target.iter().filter(|v| !v.is_undefined()).cloned().collect();
    let undefined_count = target.len() - defined.len();
    let mut sorted = merge_sort(rt.clone(), apply, defined, site).await?;
    sorted.extend(std::iter::repeat_n(Value::Undefined, undefined_count));
    Ok(sorted)
}

/// Whether a default sort refuses to order `value` (psychoscript 0.10.0): plain objects and class instances have no
/// order of their own, while built-ins with a text form (arrays, Dates, RegExps, URLs, bytes, errors) sort by it.
fn unsortable(value: &Value) -> bool {
    let Value::Object(o) = value else { return false };
    !matches!(
        o.kind(),
        ObjKind::Array(_)
            | ObjKind::Date(_)
            | ObjKind::RegExp(_)
            | ObjKind::URL(_)
            | ObjKind::URLSearchParams(_)
            | ObjKind::Bytes(_)
            | ObjKind::Error(..)
    )
}

/// What a default sort compares an item by: numbers and BigInts by value when every item is one (a deliberate
/// difference from JavaScript, whose `[10, 9, 1].sort()` is `[1, 10, 9]`), otherwise strings by UTF-16 code unit.
enum SortKey {
    Number(f64),
    BigInt(Rc<num_bigint::BigInt>),
    Text(JsStr),
}

fn compare_keys(a: &SortKey, b: &SortKey) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match (a, b) {
        (SortKey::Text(x), SortKey::Text(y)) => x.cmp(y),
        // NaN sorts last, and -0 equals 0.
        (SortKey::Number(x), SortKey::Number(y)) => match (x.is_nan(), y.is_nan()) {
            (true, true) => Equal,
            (true, false) => Greater,
            (false, true) => Less,
            _ => x.partial_cmp(y).unwrap_or(Equal),
        },
        (SortKey::BigInt(x), SortKey::BigInt(y)) => x.cmp(y),
        (SortKey::BigInt(x), SortKey::Number(n)) => {
            if n.is_nan() { Less } else { crate::bigint::compare_number(x, *n).unwrap_or(Equal) }
        }
        (SortKey::Number(n), SortKey::BigInt(x)) => {
            if n.is_nan() { Greater } else { crate::bigint::compare_number(x, *n).map(|o| o.reverse()).unwrap_or(Equal) }
        }
        _ => Equal,
    }
}

/// Whether `item` is an array whose text the built-in `toString` and `join` make: no `Symbol.toPrimitive`, and both
/// methods are the built-ins.
fn native_array(rt: &Rt, item: &Obj) -> bool {
    if !item.is_array() {
        return false;
    }
    let Some((to_string, join)) = rt.array_text.borrow().clone() else { return false };
    let is = |key: &str, expected: &Obj| {
        matches!(crate::object::lookup(item, &PropKey::str(key)), Some(crate::object::Slot::Data { value: Value::Object(f), .. }) if Obj::ptr_eq(&f, expected))
    };
    crate::object::lookup(item, &PropKey::Sym(crate::value::Sym::ToPrimitive)).is_none()
        && is("toString", &to_string)
        && is("join", &join)
}

/// An array's text as psychoscript 0.11.0 writes it natively (`Arr.toString`): one pass that counts toward the string
/// limit as it goes, a nested array as one character, so that shared sub-arrays (whose text can be exponentially
/// longer than the arrays) and chains of one-item arrays are refused early. `None` when an item needs program code.
fn native_array_text(rt: &Rt, array: &Obj) -> Option<JsResult<JsStr>> {
    fn write(rt: &Rt, array: &Obj, out: &mut Vec<u16>, length: &mut usize, depth: usize) -> Option<JsResult<()>> {
        if depth > crate::interp::limits::MAX_CALL_DEPTH {
            return None;
        }
        for (at, item) in items_of(array).into_iter().enumerate() {
            if at > 0 {
                out.push(b',' as u16);
            }
            let nested = match &item {
                Some(Value::Object(o)) if native_array(rt, o) => Some(o.clone()),
                Some(Value::Object(_)) | Some(Value::Tool(_)) => return None,
                _ => None,
            };
            let text = match &item {
                None | Some(Value::Undefined) | Some(Value::Null) | Some(Value::Object(_)) => JsStr::empty(),
                Some(v) => coerce_to_string(v),
            };
            *length += usize::from(at > 0) + if nested.is_some() { 1 } else { text.units().len() };
            if let Err(e) = check_string_length(*length) {
                return Some(Err(e));
            }
            match nested {
                Some(o) => match write(rt, &o, out, length, depth + 1)? {
                    Ok(()) => {}
                    Err(e) => return Some(Err(e)),
                },
                None => out.extend_from_slice(text.units()),
            }
        }
        Some(Ok(()))
    }
    let mut out = Vec::new();
    let mut length = 0;
    Some(write(rt, array, &mut out, &mut length, 0)?.map(|()| JsStr::from_units(out)))
}

/// `join`'s separator and items as primitives, the arrays among them converted natively; `None` when any needs
/// program code.
fn native_items(rt: &Rt, values: &[Value]) -> Option<JsResult<Vec<Value>>> {
    if !values.iter().any(|v| matches!(v, Value::Object(o) if o.is_array())) {
        return None;
    }
    let mut out = Vec::with_capacity(values.len());
    for (i, value) in values.iter().enumerate() {
        match value {
            Value::Object(o) if i > 0 && native_array(rt, o) => match native_array_text(rt, o)? {
                Ok(text) => out.push(Value::String(text)),
                Err(e) => return Some(Err(e)),
            },
            Value::Object(_) | Value::Tool(_) => return None,
            other => out.push(other.clone()),
        }
    }
    Some(Ok(out))
}

/// At most how many characters a BigInt's decimal form has, sign included (psychoscript's `decimalLength`).
fn decimal_length(n: &num_bigint::BigInt) -> usize {
    let hex = n.bits().div_ceil(4).max(1) as f64;
    (hex * 4.0 * std::f64::consts::LOG10_E * std::f64::consts::LN_2).floor() as usize + 2
}

/// The separator (first) and the items, joined (psychoscript 0.11.0 `joinText`): refused before any conversion when
/// the result would be too long, as a BigInt's decimal form near the size limit takes long to make.
fn join_text(primitives: &[Value]) -> JsResult<Value> {
    let separator = coerce_to_string(&primitives[0]);
    let items = &primitives[1..];
    let estimate: usize = items
        .iter()
        .map(|item| {
            separator.units().len()
                + match item {
                    Value::BigInt(n) => decimal_length(n),
                    Value::String(s) => s.units().len(),
                    _ => 0,
                }
        })
        .sum();
    check_string_length(estimate.saturating_sub(separator.units().len()))?;
    let mut out: Vec<u16> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(separator.units());
        }
        out.extend_from_slice(coerce_to_string(item).units());
        if out.len() > MAX_STRING_LENGTH {
            check_string_length(out.len())?;
        }
    }
    check_string_length(out.len())?;
    Ok(Value::String(JsStr::from_units(out)))
}

/// `Array.prototype.sort` without a comparator (psychoscript 0.10.0): objects convert as `String()` would, in program
/// code, then the items sort by [`SortKey`], undefined last.
async fn sort_default(rt: &Rt, target: Vec<Value>, name: &str, site: Site) -> JsResult<Vec<Value>> {
    if target.iter().any(unsortable) && target.iter().filter(|v| !v.is_undefined()).count() > 1 {
        let method = if name.ends_with("toSorted") { "toSorted" } else { "sort" };
        return Err(type_error(format!(
            "{method} without a comparator needs numbers or strings; pass a comparator for objects, e.g. (a, b) => a.age - b.age"
        )));
    }
    let mut primitives = Vec::with_capacity(target.len());
    for item in &target {
        // Built-ins around a host value (Dates, URLs, bytes) take their built-in text, as they always did.
        primitives.push(match item {
            Value::Object(o) if !o.is_wrapper() => to_primitive(rt, item, Hint::String, site).await?,
            other => other.clone(),
        });
    }
    let numeric = |v: &Value| matches!(v, Value::Number(_) | Value::BigInt(_));
    let by_value = primitives.iter().any(numeric) && primitives.iter().all(|v| v.is_undefined() || numeric(v));
    let mut keyed: Vec<(Option<SortKey>, Value)> = target
        .into_iter()
        .zip(primitives)
        .map(|(item, primitive)| {
            let key = match (&item, primitive) {
                (Value::Undefined, _) => None,
                (_, Value::Number(n)) if by_value => Some(SortKey::Number(n)),
                (_, Value::BigInt(b)) if by_value => Some(SortKey::BigInt(b)),
                (_, primitive) => Some(SortKey::Text(coerce_to_string(&primitive))),
            };
            (key, item)
        })
        .collect();
    keyed.sort_by(|a, b| match (&a.0, &b.0) {
        (Some(x), Some(y)) => compare_keys(x, y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    Ok(keyed.into_iter().map(|(_, v)| v).collect())
}

/// The JS `splice` on a plain list: relative start, clamped delete count.
fn splice_list(list: &mut Vec<Value>, start: f64, delete_count: Option<f64>, inserted: Vec<Value>) {
    let len = list.len();
    let from = relative(start, len);
    let count = match delete_count {
        None => len - from,
        Some(n) => n.max(0.0).min((len - from) as f64) as usize,
    };
    list.splice(from..from + count, inserted);
}

fn flatten(items: &[Option<Value>], depth: f64, out: &mut Vec<Value>) -> JsResult<()> {
    for item in items.iter().flatten() {
        match item {
            Value::Object(o) if o.is_array() && depth > 0.0 => flatten(&items_of(o), depth - 1.0, out)?,
            _ => {
                out.push(item.clone());
                if out.len() > MAX_ARRAY_LENGTH {
                    check_array_length(out.len() as f64)?;
                }
            }
        }
    }
    Ok(())
}

// Array constructs identically with or without new, like JS.
fn construct_array(args: Vec<Value>, into: &Obj) -> JsResult<Value> {
    if args.len() != 1 {
        return Ok(Value::Object(Obj::array(into, args)));
    }
    let first = args.into_iter().next().unwrap_or_default();
    let Value::Number(n) = first else { return Ok(Value::Object(Obj::array(into, vec![first]))) };
    if !n.is_finite() || n.trunc() != n || n < 0.0 || n > MAX_ARRAY_LENGTH as f64 {
        return Err(range_error("Invalid array length."));
    }
    // Sparse like JS: Array(3) has holes, and combinator loops already skip them.
    Ok(Value::Object(Obj::array_holes(into, vec![None; n as usize])))
}

/// A property of any value, read through a primitive's prototype (`items.length`, `items[0]`).
fn read_property(rt: &Rt, value: &Value, key: &PropKey) -> JsResult<Value> {
    match value {
        Value::Object(o) => get(o, key),
        Value::String(s) if matches!(key, PropKey::Str(k) if k.eq_str("length")) => Ok(Value::Number(s.len() as f64)),
        Value::String(s) if matches!(key, PropKey::Str(k) if crate::object::parse_array_index(k).is_some_and(|i| i < s.len())) => {
            let i = crate::object::parse_array_index(key.as_str().unwrap()).unwrap_or(0);
            Ok(Value::String(s.slice(i, i + 1)))
        }
        other => match rt.builtins.primitive_prototype(other) {
            Some(p) => crate::object::get_with_receiver(p, key, other),
            None => Ok(Value::Undefined),
        },
    }
}

/// `Array.fromAsync(items, mapper, thisArg)` (2.4.3): each value of an async iterable, an iterable or an array-like
/// is awaited, then mapped, and the mapped value awaited.
async fn array_from_async(rt: &Rt, args: Vec<Value>, site: Site) -> JsResult<Value> {
    let (items, mapper, this_arg) = (arg(&args, 0), arg(&args, 1), arg(&args, 2));
    let apply = if mapper.is_undefined() { None } else { Some(apply_collection_callback(&mapper, "Array.fromAsync")?) };
    if items.is_nullish() {
        return Err(type_error("Array.fromAsync expects an iterable or array-like value."));
    }
    let map = |item: Value, index: usize| {
        let apply = &apply;
        let this_arg = this_arg.clone();
        async move {
            match apply {
                None => Ok(item),
                Some(apply) => {
                    let mapped = apply(rt, vec![item, Value::Number(index as f64)], this_arg, site).await?;
                    crate::interp::runner::await_value(rt, mapped, None).await
                }
            }
        }
    };
    let mut result: Vec<Value> = Vec::new();
    let builtin = iteration::builtin_cursor(rt, &items);
    let custom = if builtin.is_none() { iteration::custom_iterator(rt, &items, None, true, site).await? } else { None };
    if builtin.is_some() || custom.is_some() {
        // `for await (const item of items)`: a synchronous iterator through CreateAsyncFromSyncIterator.
        let iterator = match custom {
            Some(c) if c.asynchronous => c,
            other => iteration::async_from_sync(rt, builtin, other, None),
        };
        loop {
            let step = iteration::next_iterator_result(rt, &iterator, None, site).await?;
            if step.done {
                break;
            }
            rt.interrupt.check()?;
            match map(step.value, result.len()).await {
                Ok(value) => {
                    check_array_length((result.len() + 1) as f64)?;
                    result.push(value);
                }
                Err(e) => {
                    let _ = iteration::close_iterator(rt, &iterator, None, site).await;
                    return Err(e);
                }
            }
        }
        return Ok(Value::Object(Obj::array(&rt.builtins.array, result)));
    }
    let length = read_property(rt, &items, &PropKey::str("length"))?;
    let length = crate::interp::coerce::to_primitive_number(rt, &length, site).await?;
    let length = if length.is_nan() { 0.0 } else { length.trunc().clamp(0.0, 9007199254740991.0) };
    check_array_length(length)?;
    for index in 0..length as usize {
        rt.interrupt.check()?;
        let item = read_property(rt, &items, &PropKey::Str(index_key(index)))?;
        let item = crate::interp::runner::await_value(rt, item, None).await?;
        result.push(map(item, index).await?);
    }
    Ok(Value::Object(Obj::array(&rt.builtins.array, result)))
}

pub fn array_global(rt: &Rt) -> Value {
    let b = &rt.builtins;
    let proto = b.array.clone();
    let array = constructor(
        &b.function,
        &proto,
        "Array",
        1,
        NativeFn {
            call: Rc::new(|rt, _, _, args| NResult::Ready(construct_array(args, &rt.builtins.array))),
            construct: Some(Rc::new(|rt, _, args, new_target| {
                NResult::Ready(construct_array(args, &prototype_from(&new_target, &rt.builtins.array)))
            })),
            callback: true,
        },
    );
    methods(
        &b.function,
        &array,
        vec![
            method("isArray", 1, |_, _, _, args| NResult::ok(matches!(arg(&args, 0), Value::Object(o) if o.is_array()))),
            method("of", 0, |rt, _, _, args| NResult::ok(wrap_dense(rt, args))),
            method("from", 1, |rt, site, _, args| {
                let mapper = arg(&args, 1);
                let apply = if args.len() < 2 || mapper.is_undefined() {
                    None
                } else {
                    Some(tri!(apply_collection_callback(&mapper, "Array.from")))
                };
                NResult::future(array_from(rt.clone(), args, apply, site))
            }),
            // 2.4.3: like psychoscript's prelude `async function`, the body runs now until it first awaits.
            method("fromAsync", 1, |rt, site, _, args| {
                let made = tri!(crate::interp::promises::capability(rt, None));
                let promise = made.promise.clone();
                let task_rt = rt.clone();
                let task = async move {
                    let completion = array_from_async(&task_rt, args, site)
                        .await
                        .map_err(|e| crate::interp::errors::locate(e, site.node));
                    made.settle_with(&task_rt, completion);
                };
                rt.runner.spawn_async(Box::pin(task), &promise);
                NResult::ok(Value::Object(promise))
            }),
        ],
    );
    // A prelude `async function` upstream, so `Object.prototype.toString` reports it as one.
    if let Ok(Value::Object(from_async)) = get_str(&array, "fromAsync") {
        rt.tags.borrow_mut().push((from_async, "AsyncFunction", false));
    }

    let mut table: Vec<Method> = vec![
        method("join", 1, |rt, site, this, args| {
            // Holes and nullish elements join as empty strings.
            let target = tri!(this_array(&this, "join"));
            let separator = match arg(&args, 0) {
                Value::Undefined => Value::str(","),
                other => other,
            };
            let mut values = vec![separator];
            values.extend(items_of(&target).into_iter().map(|item| match item {
                None | Some(Value::Undefined) | Some(Value::Null) => Value::String(JsStr::empty()),
                Some(v) => v,
            }));
            // 2.4.5: nested arrays that still use the built-in `toString` and `join` convert natively, each counting
            // toward the string limit as it is written, as psychoscript's do; anything needing program code converts
            // as ToPrimitive does.
            if let Some(converted) = native_items(rt, &values) {
                return NResult::from(converted.and_then(|primitives| join_text(&primitives)));
            }
            with_primitives(rt, site, vec![Hint::String], values, |primitives| join_text(&primitives))
        }),
        // 2.4.3: the receiver's own `join`, whatever the receiver; `[object Tag]` when it has none.
        method("toString", 0, |rt, site, this, _| {
            let target = match &this {
                Value::Object(o) => o.clone(),
                other => match rt.builtins.primitive_prototype(other) {
                    Some(p) => p.clone(),
                    None => return NResult::err(type_error("Array.prototype.toString called on null or undefined.")),
                },
            };
            let join = tri!(get(&target, &PropKey::str("join")));
            if crate::interp::typeof_value(&join) != "function" {
                return NResult::ok(Value::str(&format!("[object {}]", super::object::class_tag(rt, &this))));
            }
            let join = tri!(crate::interp::callback::apply_collection_callback(&join, "Array.prototype.toString"));
            NResult::future(join(rt, Vec::new(), this, site))
        }),
        method("includes", 1, |_, _, this, args| {
            let target = tri!(this_array(&this, "includes"));
            let needle = arg(&args, 0);
            let from = tri!(opt_number(&arg(&args, 1))).unwrap_or(0.0);
            NResult::ok(read_items(&target, |items| {
                let len = items.len();
                if len == 0 || from == f64::INFINITY {
                    return false;
                }
                let start = if from >= 0.0 { from.min(len as f64) as usize } else { (len as f64 + from).max(0.0) as usize };
                items[start..].iter().any(|item| match item {
                    Some(v) => v.same_value_zero(&needle),
                    None => needle.is_undefined(),
                })
            }))
        }),
        method("indexOf", 1, |_, _, this, args| {
            let target = tri!(this_array(&this, "indexOf"));
            let needle = arg(&args, 0);
            let from = tri!(opt_number(&arg(&args, 1))).unwrap_or(0.0);
            NResult::ok(read_items(&target, |items| {
                let len = items.len();
                if len == 0 || from == f64::INFINITY {
                    return -1.0;
                }
                let start = if from >= 0.0 { from.min(len as f64) as usize } else { (len as f64 + from).max(0.0) as usize };
                for (i, item) in items.iter().enumerate().skip(start) {
                    if let Some(v) = item
                        && v.strict_equals(&needle)
                    {
                        return i as f64;
                    }
                }
                -1.0
            }))
        }),
        method("lastIndexOf", 1, |_, _, this, args| {
            let target = tri!(this_array(&this, "lastIndexOf"));
            let needle = arg(&args, 0);
            // An explicit undefined is a fromIndex of 0, unlike omitting it.
            let from = if args.len() < 2 { None } else { Some(tri!(opt_number(&arg(&args, 1))).unwrap_or(0.0)) };
            NResult::ok(read_items(&target, |items| {
                let len = items.len();
                if len == 0 {
                    return -1.0;
                }
                let n = from.unwrap_or(len as f64 - 1.0);
                if n == f64::NEG_INFINITY {
                    return -1.0;
                }
                let k = if n >= 0.0 { n.min(len as f64 - 1.0) } else { len as f64 + n };
                if k < 0.0 {
                    return -1.0;
                }
                let mut i = k as usize as isize;
                while i >= 0 {
                    if let Some(v) = &items[i as usize]
                        && v.strict_equals(&needle)
                    {
                        return i as f64;
                    }
                    i -= 1;
                }
                -1.0
            }))
        }),
        method("at", 1, |_, _, this, args| {
            let target = tri!(this_array(&this, "at"));
            let n = tri!(opt_number(&arg(&args, 0))).unwrap_or(0.0);
            NResult::ok(read_items(&target, |items| {
                let len = items.len() as f64;
                let k = if n >= 0.0 { n } else { len + n };
                if k < 0.0 || k >= len { Value::Undefined } else { items[k as usize].clone().unwrap_or_default() }
            }))
        }),
        method("slice", 2, |rt, _, this, args| {
            let target = tri!(this_array(&this, "slice"));
            let start = tri!(opt_number(&arg(&args, 0)));
            let end = tri!(opt_number(&arg(&args, 1)));
            let sliced = read_items(&target, |items| {
                let len = items.len();
                let from = relative(start.unwrap_or(0.0), len);
                let to = end.map(|e| relative(e, len)).unwrap_or(len);
                if to <= from { Vec::new() } else { items[from..to].to_vec() }
            });
            NResult::ok(wrap(rt, sliced))
        }),
        method("concat", 1, |rt, _, this, args| {
            let target = tri!(this_array(&this, "concat"));
            let mut joined = items_of(&target);
            let total = joined.len()
                + args
                    .iter()
                    .map(|item| match item {
                        Value::Object(o) if o.is_array() => o.array_len(),
                        _ => 1,
                    })
                    .sum::<usize>();
            tri!(check_array_length(total as f64));
            for item in args {
                match &item {
                    Value::Object(o) if o.is_array() => joined.extend(items_of(o)),
                    _ => joined.push(Some(item)),
                }
            }
            NResult::ok(wrap(rt, joined))
        }),
        method("flat", 0, |rt, _, this, args| {
            let target = tri!(this_array(&this, "flat"));
            let depth = tri!(opt_number(&arg(&args, 0))).unwrap_or(1.0);
            let mut out = Vec::new();
            tri!(flatten(&items_of(&target), depth, &mut out));
            tri!(check_array_length(out.len() as f64));
            NResult::ok(wrap_dense(rt, out))
        }),
        method("reverse", 0, |_, _, this, _| {
            let target = tri!(this_array(&this, "reverse"));
            // Fewer than two elements means no writes at all, so a frozen one-element array reverses fine.
            if target.array_len() > 1 {
                tri!(mutable(&target, None));
            }
            with_items(&target, |items| items.reverse());
            NResult::ok(Value::Object(target))
        }),
        method("sort", 1, |rt, site, this, args| {
            let target = tri!(this_array(&this, "sort"));
            tri!(mutable(&target, None));
            let items = items_of(&target);
            let length = items.len();
            let hole_count = items.iter().filter(|i| i.is_none()).count();
            let item_count = length - hole_count;
            let values: Vec<Value> = items.into_iter().map(Option::unwrap_or_default).collect();
            let comparator = arg(&args, 0);
            let rt = rt.clone();
            NResult::future(async move {
                let sorted = sort_array(&rt, values, &comparator, "Array.sort", site).await?;
                with_items(&target, |items| {
                    for (index, item) in sorted.into_iter().take(item_count).enumerate() {
                        if index >= items.len() {
                            items.resize(index + 1, None);
                        }
                        items[index] = Some(item);
                    }
                    for index in item_count..item_count + hole_count {
                        if index < items.len() {
                            items[index] = None;
                        }
                    }
                });
                Ok(Value::Object(target))
            })
        }),
        method("toSorted", 1, |rt, site, this, args| {
            let target = tri!(this_array(&this, "toSorted"));
            let values = dense_of(&target);
            let comparator = arg(&args, 0);
            let rt = rt.clone();
            NResult::future(async move {
                let sorted = sort_array(&rt, values, &comparator, "Array.toSorted", site).await?;
                Ok(wrap_dense(&rt, sorted))
            })
        }),
        method("toReversed", 0, |rt, _, this, _| {
            let target = tri!(this_array(&this, "toReversed"));
            let mut values = dense_of(&target);
            values.reverse();
            NResult::ok(wrap_dense(rt, values))
        }),
        method("with", 2, |rt, _, this, args| {
            let target = tri!(this_array(&this, "with"));
            let mut copied = dense_of(&target);
            let index = tri!(opt_number(&arg(&args, 0))).unwrap_or(0.0);
            let len = copied.len() as f64;
            let resolved = if index < 0.0 { len + index } else { index };
            if resolved < 0.0 || resolved >= len {
                return NResult::err(range_error("Array.with index is out of range."));
            }
            copied[resolved as usize] = arg(&args, 1);
            NResult::ok(wrap_dense(rt, copied))
        }),
        method("push", 1, |_, _, this, args| {
            let target = tri!(this_array(&this, "push"));
            tri!(mutable(&target, Some(args.len() as i64)));
            // Validate all insertions before mutating to avoid partial cyclic updates.
            for item in &args {
                tri!(reject_circular_insertion(&target, item, "Array.push result"));
            }
            let length = with_items(&target, |items| {
                items.extend(args.into_iter().map(Some));
                items.len()
            });
            NResult::ok(length as f64)
        }),
        method("unshift", 1, |_, _, this, args| {
            let target = tri!(this_array(&this, "unshift"));
            tri!(mutable(&target, Some(args.len() as i64)));
            for item in &args {
                tri!(reject_circular_insertion(&target, item, "Array.unshift result"));
            }
            let length = with_items(&target, |items| {
                items.splice(0..0, args.into_iter().map(Some));
                items.len()
            });
            NResult::ok(length as f64)
        }),
        method("pop", 0, |_, _, this, _| {
            let target = tri!(this_array(&this, "pop"));
            tri!(mutable(&target, Some(-1)));
            NResult::ok(with_items(&target, |items| items.pop().flatten().unwrap_or_default()))
        }),
        method("shift", 0, |_, _, this, _| {
            let target = tri!(this_array(&this, "shift"));
            tri!(mutable(&target, Some(-1)));
            NResult::ok(with_items(&target, |items| {
                if items.is_empty() { Value::Undefined } else { items.remove(0).unwrap_or_default() }
            }))
        }),
        method("splice", 2, |rt, _, this, args| {
            let target = tri!(this_array(&this, "splice"));
            let length = target.array_len();
            let start = tri!(opt_number(&arg(&args, 0))).unwrap_or(0.0);
            let from = relative(start, length);
            let delete_count = if args.len() == 1 {
                length - from
            } else {
                tri!(opt_number(&arg(&args, 1))).unwrap_or(0.0).max(0.0).min((length - from) as f64) as usize
            };
            let inserted: Vec<Value> = args.get(2..).map(|s| s.to_vec()).unwrap_or_default();
            for item in &inserted {
                tri!(reject_circular_insertion(&target, item, "Array.splice result"));
            }
            tri!(mutable(&target, Some(inserted.len() as i64 - delete_count as i64)));
            let removed = with_items(&target, |items| {
                // Program code ran nowhere since `length` was read, but stay in bounds regardless.
                let from = from.min(items.len());
                let end = (from + delete_count).min(items.len());
                items.splice(from..end, inserted.into_iter().map(Some)).collect::<Vec<_>>()
            });
            NResult::ok(wrap(rt, removed))
        }),
        method("toSpliced", 2, |rt, _, this, args| {
            let target = tri!(this_array(&this, "toSpliced"));
            let mut copied = dense_of(&target);
            if args.is_empty() {
                return NResult::ok(wrap_dense(rt, copied));
            }
            let start = tri!(opt_number(&arg(&args, 0))).unwrap_or(0.0);
            if args.len() == 1 {
                splice_list(&mut copied, start, None, Vec::new());
            } else {
                let count = tri!(opt_number(&arg(&args, 1))).unwrap_or(0.0);
                splice_list(&mut copied, start, Some(count), args[2..].to_vec());
            }
            NResult::ok(wrap_dense(rt, copied))
        }),
        method("fill", 1, |_, _, this, args| {
            let target = tri!(this_array(&this, "fill"));
            tri!(mutable(&target, None));
            let value = arg(&args, 0);
            tri!(reject_circular_insertion(&target, &value, "Array.fill result"));
            let start = tri!(opt_number(&arg(&args, 1)));
            let end = tri!(opt_number(&arg(&args, 2)));
            with_items(&target, |items| {
                let len = items.len();
                let from = relative(start.unwrap_or(0.0), len);
                let to = end.map(|e| relative(e, len)).unwrap_or(len);
                for item in items.iter_mut().take(to).skip(from) {
                    *item = Some(value.clone());
                }
            });
            NResult::ok(Value::Object(target))
        }),
        // psychoscript 0.11.0 follows the spec: `len` is read once, before an argument's `valueOf` can shrink the array,
        // and after a shrink or over holes each index is read, written or deleted on its own.
        method("copyWithin", 2, |rt, site, this, args| {
            let target = tri!(this_array(&this, "copyWithin"));
            let len = target.array_len() as f64;
            let values = vec![arg(&args, 0), arg(&args, 1), arg(&args, 2)];
            with_primitives(rt, site, vec![Hint::Number; 3], values, move |p| {
                mutable(&target, None)?;
                let relative = |value: &Value, fallback: f64| -> JsResult<f64> {
                    if value.is_undefined() {
                        return Ok(fallback);
                    }
                    let at = coerce_to_integer(value)?;
                    Ok(if at < 0.0 { (len + at).max(0.0) } else { at.min(len) })
                };
                let to = relative(&p[0], 0.0)?;
                let from = relative(&p[1], 0.0)?;
                let last = relative(&p[2], len)?;
                if from >= last {
                    return Ok(Value::Object(target));
                }
                let count = (last - from).min(len - to);
                if count <= 0.0 {
                    return Ok(Value::Object(target));
                }
                let (to, from, count) = (to as usize, from as usize, count as usize);
                let fast = with_items(&target, |items| {
                    if items.len() as f64 != len || items[from..from + count].iter().any(Option::is_none) {
                        return false;
                    }
                    let source: Vec<Option<Value>> = items[from..from + count].to_vec();
                    items[to..to + count].clone_from_slice(&source);
                    true
                });
                if fast {
                    return Ok(Value::Object(target));
                }
                let (mut source, mut destination, backwards) =
                    if from < to && to < from + count { (from + count - 1, to + count - 1, true) } else { (from, to, false) };
                for _ in 0..count {
                    let source_key = PropKey::from(index_key(source));
                    let destination_key = PropKey::from(index_key(destination));
                    if crate::object::has(&target, &source_key) {
                        let value = get(&target, &source_key)?;
                        crate::object::set(&target, &destination_key, value)?;
                    } else if !crate::object::remove(&target, &destination_key) {
                        return Err(type_error(format!("Cannot delete property '{destination}'.")));
                    }
                    if backwards {
                        source = source.wrapping_sub(1);
                        destination = destination.wrapping_sub(1);
                    } else {
                        source += 1;
                        destination += 1;
                    }
                }
                Ok(Value::Object(target))
            })
        }),
        // 2.4.3: each element's `toLocaleString` gets the locales and options.
        method("toLocaleString", 0, |rt, site, this, args| {
            let target = tri!(this_array(&this, "toLocaleString"));
            let values = dense_of(&target);
            let rt = rt.clone();
            let passed = vec![arg(&args, 0), arg(&args, 1)];
            NResult::future(async move {
                let mut out: Vec<u16> = Vec::new();
                for (i, item) in values.iter().enumerate() {
                    if i > 0 {
                        out.push(b',' as u16);
                    }
                    if item.is_nullish() {
                        continue;
                    }
                    let shown =
                        invoke_with(&rt, item, "toLocaleString", "Array.prototype.toLocaleString", passed.clone(), site)
                            .await?;
                    out.extend_from_slice(coerce_to_string(&shown).units());
                    // 2.4.5: refused as it grows past the string limit.
                    check_string_length(out.len())?;
                }
                Ok(Value::String(JsStr::from_units(out)))
            })
        }),
        method("keys", 0, |rt, _, this, _| {
            let target = tri!(this_array(&this, "keys"));
            NResult::ok(iterator_object(rt, ArrayCursor::new(rt, target, Mode::Keys)))
        }),
        method("values", 0, |rt, _, this, _| {
            let target = tri!(this_array(&this, "values"));
            NResult::ok(iterator_object(rt, ArrayCursor::new(rt, target, Mode::Values)))
        }),
        method("entries", 0, |rt, _, this, _| {
            let target = tri!(this_array(&this, "entries"));
            NResult::ok(iterator_object(rt, ArrayCursor::new(rt, target, Mode::Entries)))
        }),
        method("flatMap", 1, |rt, site, this, args| {
            let target = tri!(this_array(&this, "flatMap"));
            let apply = tri!(apply_collection_callback(&arg(&args, 0), "Array.flatMap"));
            let this_arg = arg(&args, 1);
            let rt = rt.clone();
            NResult::future(async move {
                let length = target.array_len();
                let mut values = Vec::new();
                for index in 0..length {
                    let Some(item) = array_element(&target, index) else { continue };
                    let mapped = apply(
                        &rt,
                        vec![item, Value::Number(index as f64), Value::Object(target.clone())],
                        this_arg.clone(),
                        site,
                    )
                    .await?;
                    match &mapped {
                        // Holes are skipped, as flattening does; they never become undefined.
                        Value::Object(o) if o.is_array() => {
                            values.extend((0..o.array_len()).filter_map(|i| array_element(o, i)))
                        }
                        _ => values.push(mapped),
                    }
                }
                Ok(wrap_dense(&rt, values))
            })
        }),
    ];
    table.extend(callback_methods(
        "Array",
        Elements {
            receiver: Rc::new(|this, name| this_array(this, name)),
            length: Rc::new(|o| o.array_len()),
            get: Rc::new(array_element),
            wrap: Rc::new(|rt, _, items| Ok(wrap(rt, items))),
        },
    ));
    // Upstream's order: `flatMap` and `toLocaleString` come after the callback methods.
    let (mut table, last): (Vec<Method>, Vec<Method>) =
        table.into_iter().partition(|(name, ..)| !matches!(*name, "flatMap" | "toLocaleString"));
    table.extend(last.into_iter().rev());
    methods(&b.function, &proto, table);
    if let (Ok(Value::Object(to_string)), Ok(Value::Object(join))) = (get_str(&proto, "toString"), get_str(&proto, "join")) {
        *rt.array_text.borrow_mut() = Some((to_string, join));
    }
    let values = get(&proto, &PropKey::str("values")).unwrap_or_default();
    define(&proto, PropKey::Sym(Sym::Iterator), values, HIDDEN);
    Value::Object(array)
}

/// An array element, or `None` for a hole or an index past the end.
pub fn array_element(target: &Obj, index: usize) -> Option<Value> {
    target.array_data().and_then(|a| a.borrow().items.get(index).cloned().flatten())
}

/// How [`callback_methods`] reads its receiver; see the module docs.
#[derive(Clone)]
pub struct Elements {
    pub receiver: Rc<dyn Fn(&Value, &str) -> JsResult<Obj>>,
    pub length: Rc<dyn Fn(&Obj) -> usize>,
    pub get: Rc<dyn Fn(&Obj, usize) -> Option<Value>>,
    pub wrap: Rc<dyn Fn(&Rt, &Obj, Vec<Option<Value>>) -> JsResult<Value>>,
}

/// One callback-method call: the receiver, its accessors, and the admitted callback.
struct Walk {
    rt: Rt,
    site: Site,
    elements: Elements,
    target: Obj,
    call: Callback,
    this_arg: Value,
    args: Vec<Value>,
    label: &'static str,
}

impl Walk {
    fn len(&self) -> usize {
        (self.elements.length)(&self.target)
    }
    fn at(&self, index: usize) -> Option<Value> {
        (self.elements.get)(&self.target, index)
    }
    async fn apply(&self, args: Vec<Value>) -> JsResult<Value> {
        (self.call)(&self.rt, args, self.this_arg.clone(), self.site).await
    }
    /// `[element, index, receiver]`.
    async fn visit(&self, item: Value, index: usize) -> JsResult<Value> {
        self.apply(vec![item, Value::Number(index as f64), Value::Object(self.target.clone())]).await
    }
}

type Body = fn(Walk) -> LocalBoxFuture<'static, JsResult<Value>>;

async fn walk_map(w: Walk) -> JsResult<Value> {
    let length = w.len();
    let mut values: Vec<Option<Value>> = vec![None; length];
    for (index, slot) in values.iter_mut().enumerate() {
        let Some(item) = w.at(index) else { continue };
        *slot = Some(w.visit(item, index).await?);
    }
    (w.elements.wrap)(&w.rt, &w.target, values)
}

async fn walk_filter(w: Walk) -> JsResult<Value> {
    let length = w.len();
    let mut values = Vec::new();
    for index in 0..length {
        let Some(item) = w.at(index) else { continue };
        if w.visit(item.clone(), index).await?.truthy() {
            values.push(Some(item));
        }
    }
    (w.elements.wrap)(&w.rt, &w.target, values)
}

async fn walk_find(w: Walk) -> JsResult<Value> {
    let length = w.len();
    for index in 0..length {
        let item = w.at(index).unwrap_or_default();
        if w.visit(item.clone(), index).await?.truthy() {
            return Ok(item);
        }
    }
    Ok(Value::Undefined)
}

async fn walk_find_index(w: Walk) -> JsResult<Value> {
    let length = w.len();
    for index in 0..length {
        if w.visit(w.at(index).unwrap_or_default(), index).await?.truthy() {
            return Ok(Value::Number(index as f64));
        }
    }
    Ok(Value::Number(-1.0))
}

async fn walk_find_last(w: Walk) -> JsResult<Value> {
    for index in (0..w.len()).rev() {
        let item = w.at(index).unwrap_or_default();
        if w.visit(item.clone(), index).await?.truthy() {
            return Ok(item);
        }
    }
    Ok(Value::Undefined)
}

async fn walk_find_last_index(w: Walk) -> JsResult<Value> {
    for index in (0..w.len()).rev() {
        if w.visit(w.at(index).unwrap_or_default(), index).await?.truthy() {
            return Ok(Value::Number(index as f64));
        }
    }
    Ok(Value::Number(-1.0))
}

async fn walk_some(w: Walk) -> JsResult<Value> {
    let length = w.len();
    for index in 0..length {
        let Some(item) = w.at(index) else { continue };
        if w.visit(item, index).await?.truthy() {
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

async fn walk_every(w: Walk) -> JsResult<Value> {
    let length = w.len();
    for index in 0..length {
        let Some(item) = w.at(index) else { continue };
        if !w.visit(item, index).await?.truthy() {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

async fn walk_for_each(w: Walk) -> JsResult<Value> {
    let length = w.len();
    for index in 0..length {
        if let Some(item) = w.at(index) {
            w.visit(item, index).await?;
        }
    }
    Ok(Value::Undefined)
}

async fn walk_reduce(w: Walk) -> JsResult<Value> {
    let length = w.len();
    let mut start = 0;
    let mut accumulator = arg(&w.args, 1);
    if w.args.len() < 2 {
        while start < length && w.at(start).is_none() {
            start += 1;
        }
        if start == length {
            return Err(type_error(format!("{}.reduce of an empty array with no initial value.", w.label)));
        }
        accumulator = w.at(start).unwrap_or_default();
        start += 1;
    }
    for index in start..length {
        let Some(item) = w.at(index) else { continue };
        accumulator = w
            .apply(vec![accumulator, item, Value::Number(index as f64), Value::Object(w.target.clone())])
            .await?;
    }
    Ok(accumulator)
}

async fn walk_reduce_right(w: Walk) -> JsResult<Value> {
    let mut start = w.len() as isize - 1;
    let mut accumulator = arg(&w.args, 1);
    if w.args.len() < 2 {
        while start >= 0 && w.at(start as usize).is_none() {
            start -= 1;
        }
        if start < 0 {
            return Err(type_error(format!("{}.reduceRight of an empty array with no initial value.", w.label)));
        }
        accumulator = w.at(start as usize).unwrap_or_default();
        start -= 1;
    }
    let mut index = start;
    while index >= 0 {
        if let Some(item) = w.at(index as usize) {
            accumulator = w
                .apply(vec![accumulator, item, Value::Number(index as f64), Value::Object(w.target.clone())])
                .await?;
        }
        index -= 1;
    }
    Ok(accumulator)
}

/// The callback methods Array and Uint8Array share; see the module docs.
pub fn callback_methods(label: &'static str, elements: Elements) -> Vec<Method> {
    let iterate = |name: &'static str, body: Body| -> Method {
        let elements = elements.clone();
        method(name, 1, move |rt, site, this, args| {
            let target = tri!((elements.receiver)(&this, name));
            let call = tri!(apply_collection_callback(&arg(&args, 0), &format!("{label}.{name}")));
            // reduce and reduceRight take an initial value where the others take a thisArg.
            let this_arg = if name.starts_with("reduce") { Value::Undefined } else { arg(&args, 1) };
            NResult::Future(body(Walk {
                rt: rt.clone(),
                site,
                elements: elements.clone(),
                target,
                call,
                this_arg,
                args,
                label,
            }))
        })
    };
    vec![
        // Upstream's order (2.6.4 lists a typed array's methods in it).
        iterate("map", |w| Box::pin(walk_map(w))),
        iterate("filter", |w| Box::pin(walk_filter(w))),
        iterate("forEach", |w| Box::pin(walk_for_each(w))),
        iterate("some", |w| Box::pin(walk_some(w))),
        iterate("every", |w| Box::pin(walk_every(w))),
        iterate("find", |w| Box::pin(walk_find(w))),
        iterate("findIndex", |w| Box::pin(walk_find_index(w))),
        iterate("findLast", |w| Box::pin(walk_find_last(w))),
        iterate("findLastIndex", |w| Box::pin(walk_find_last_index(w))),
        iterate("reduce", |w| Box::pin(walk_reduce(w))),
        iterate("reduceRight", |w| Box::pin(walk_reduce_right(w))),
    ]
}
