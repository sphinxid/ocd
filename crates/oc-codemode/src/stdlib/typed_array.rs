//! `ArrayBuffer` and `DataView` (2.4.5, psychoscript 0.11.0 `stdlib/typed-array.ts`), and the Uint8Array view over an
//! ArrayBuffer (`new Uint8Array(buffer, offset, length)`).
//!
//! An ArrayBuffer holds a [`Memory`] that Uint8Arrays, Buffers and DataViews share. It is never detached or resized:
//! `maxByteLength` is refused. A Uint8Array's `buffer` is made the first time it is asked for, and every view of the
//! same memory gives that one object (the [`crate::object::BufferSlot`] the views share).

use std::cell::RefCell;
use std::rc::Rc;

use crate::interp::coerce::{coerce_to_number, to_primitive, to_primitive_number, Hint};
use crate::interp::errors::{range_error, type_error, JsResult};
use crate::interp::function::{arg, constructor, method, methods, prototype_from, receiver, requires_new, NResult, NativeFn};
use crate::interp::limits::MAX_ARRAY_LENGTH;
use crate::interp::{Rt, Site};
use crate::object::{define_accessor, get, BytesData, DataViewData, Getter, Memory, Obj, ObjKind};
use crate::value::{PropKey, Value};

const MAX_INDEX: f64 = 9_007_199_254_740_991.0;

/// ToIntegerOrInfinity on a number (`-0` is `0`).
fn integer(value: f64) -> f64 {
    if value.is_nan() { 0.0 } else { value.trunc() + 0.0 }
}

fn shown(value: f64) -> String {
    crate::number::to_string(value)
}

/// ToIndex on a number: a RangeError for a negative or unsafe one.
fn to_index(value: f64, what: &str) -> JsResult<f64> {
    let index = integer(value);
    if !(0.0..=MAX_INDEX).contains(&index) {
        return Err(range_error(format!("Invalid {what}: {}", shown(value))));
    }
    Ok(index)
}

/// ToNumber after ToPrimitive, which may call program code.
async fn number(rt: &Rt, value: &Value, site: Site) -> JsResult<f64> {
    to_primitive_number(rt, value, site).await
}

/// A relative index (`slice`) clamped to `[0, length]`; `undefined` stands for `fallback`.
fn relative(raw: &Value, value: f64, length: usize, fallback: usize) -> usize {
    if raw.is_undefined() {
        return fallback;
    }
    let index = integer(value);
    if index < 0.0 { (length as f64 + index).max(0.0) as usize } else { index.min(length as f64) as usize }
}

fn new_memory(length: usize) -> Memory {
    Rc::new(RefCell::new(vec![0; length]))
}

/// A new `ArrayBuffer` object over `memory`.
pub fn array_buffer(proto: &Obj, memory: Memory) -> Obj {
    Obj::new(Some(proto.clone()), ObjKind::ArrayBuffer(memory))
}

/// The program `ArrayBuffer` for a Uint8Array's memory, made when first asked for: views that share memory share it.
pub fn buffer_of(rt: &Rt, bytes: &BytesData) -> Obj {
    let mut slot = bytes.array_buffer.borrow_mut();
    slot.get_or_insert_with(|| array_buffer(&rt.builtins.array_buffer, bytes.buffer.clone())).clone()
}

fn self_buffer(this: &Value, name: &str) -> JsResult<Memory> {
    receiver(this, &format!("ArrayBuffer.prototype.{name}"), |o| o.array_buffer().is_some())
        .map(|o| o.array_buffer().expect("checked").clone())
}

pub fn array_buffer_global(rt: &Rt) -> Value {
    let proto = rt.builtins.array_buffer.clone();
    let fp = rt.builtins.function.clone();
    let construct_proto = proto.clone();
    let ctor = constructor(
        &fp,
        &proto,
        "ArrayBuffer",
        1,
        NativeFn {
            call: requires_new("ArrayBuffer"),
            construct: Some(Rc::new(move |rt, site, args, new_target| {
                let rt = rt.clone();
                let into = prototype_from(&new_target, &construct_proto);
                NResult::future(async move {
                    let length = to_index(number(&rt, &arg(&args, 0), site).await?, "array buffer length")?;
                    if let Value::Object(options) = arg(&args, 1)
                        && !get(&options, &PropKey::str("maxByteLength"))?.is_undefined()
                    {
                        return Err(type_error("Resizable ArrayBuffers (maxByteLength) are not supported."));
                    }
                    if length > MAX_ARRAY_LENGTH as f64 {
                        return Err(range_error("Array buffer allocation failed"));
                    }
                    Ok(Value::Object(array_buffer(&into, new_memory(length as usize))))
                })
            })),
            callback: true,
        },
    );
    methods(
        &fp,
        &ctor,
        vec![method("isView", 1, |_, _, _, args| {
            NResult::ok(Value::Bool(
                matches!(arg(&args, 0), Value::Object(o) if o.typed().is_some() || o.data_view().is_some()),
            ))
        })],
    );
    let byte_length: Getter = Rc::new(|this| Ok(Value::Number(self_buffer(this, "byteLength")?.borrow().len() as f64)));
    define_accessor(&proto, "byteLength", Some(byte_length), None);
    let max_byte_length: Getter =
        Rc::new(|this| Ok(Value::Number(self_buffer(this, "maxByteLength")?.borrow().len() as f64)));
    define_accessor(&proto, "maxByteLength", Some(max_byte_length), None);
    let resizable: Getter = Rc::new(|this| self_buffer(this, "resizable").map(|_| Value::Bool(false)));
    define_accessor(&proto, "resizable", Some(resizable), None);
    let detached: Getter = Rc::new(|this| self_buffer(this, "detached").map(|_| Value::Bool(false)));
    define_accessor(&proto, "detached", Some(detached), None);
    methods(
        &fp,
        &proto,
        vec![method("slice", 2, |rt, site, this, args| {
            let data = match self_buffer(&this, "slice") {
                Ok(data) => data,
                Err(e) => return NResult::err(e),
            };
            let (first_arg, final_arg) = (arg(&args, 0), arg(&args, 1));
            crate::interp::coerce::with_primitives(
                rt,
                site,
                vec![Hint::Number],
                vec![first_arg.clone(), final_arg.clone()],
                {
                    let proto = rt.builtins.array_buffer.clone();
                    move |p| {
                        let (start, end) = (coerce_to_number(&p[0])?, coerce_to_number(&p[1])?);
                        let length = data.borrow().len();
                        let first = relative(&first_arg, start, length, 0);
                        let last = relative(&final_arg, end, length, length).max(first);
                        let copy = data.borrow()[first..last].to_vec();
                        Ok(Value::Object(array_buffer(&proto, Rc::new(RefCell::new(copy)))))
                    }
                },
            )
        })],
    );
    Value::Object(ctor)
}

// The DataView element types, their method names and their sizes in bytes.
const VIEW_TYPES: [(&str, &str, &str, usize); 11] = [
    ("Int8", "getInt8", "setInt8", 1),
    ("Uint8", "getUint8", "setUint8", 1),
    ("Int16", "getInt16", "setInt16", 2),
    ("Uint16", "getUint16", "setUint16", 2),
    ("Int32", "getInt32", "setInt32", 4),
    ("Uint32", "getUint32", "setUint32", 4),
    ("Float16", "getFloat16", "setFloat16", 2),
    ("Float32", "getFloat32", "setFloat32", 4),
    ("Float64", "getFloat64", "setFloat64", 8),
    ("BigInt64", "getBigInt64", "setBigInt64", 8),
    ("BigUint64", "getBigUint64", "setBigUint64", 8),
];

const OUTSIDE: &str = "Offset is outside the bounds of the DataView";

fn self_view(this: &Value, name: &str) -> JsResult<Obj> {
    receiver(this, &format!("DataView.prototype.{name}"), |o| o.data_view().is_some())
}

/// GetViewValue's index: a RangeError for a negative or unsafe one.
fn view_index(raw: f64) -> JsResult<usize> {
    let at = integer(raw);
    if !(0.0..=MAX_INDEX).contains(&at) {
        return Err(range_error(OUTSIDE));
    }
    Ok(at as usize)
}

fn in_bounds(view: &DataViewData, at: usize, size: usize) -> JsResult<usize> {
    if at.saturating_add(size) > view.length {
        return Err(range_error(OUTSIDE));
    }
    Ok(view.offset + at)
}

/// A number's low 64 bits as JS integer conversion gives them (NaN and infinities are 0).
pub fn to_bits(v: f64) -> u64 {
    if !v.is_finite() {
        return 0;
    }
    let t = v.trunc();
    if t.abs() < 9_223_372_036_854_775_808.0 {
        return t as i64 as u64;
    }
    t.rem_euclid(18_446_744_073_709_551_616.0) as u64
}

/// An IEEE half-precision number's bits for `value`, rounded to nearest, ties to even (straight from the double, so
/// never rounded twice).
pub fn f16_bits(value: f64) -> u16 {
    let sign: u16 = if value.is_sign_negative() { 0x8000 } else { 0 };
    if value.is_nan() {
        return 0x7e00;
    }
    let abs = value.abs();
    if abs >= 65520.0 {
        return sign | 0x7c00;
    }
    // Below the smallest normal number, 2^-14: a multiple of 2^-24.
    if abs < 6.103_515_625e-5 {
        return sign | (abs * 16_777_216.0).round_ties_even() as u16;
    }
    let exponent = ((abs.to_bits() >> 52) & 0x7ff) as i32 - 1023;
    let scaled = abs / 2f64.powi(exponent);
    let mut mantissa = ((scaled - 1.0) * 1024.0).round_ties_even() as u16;
    let mut biased = (exponent + 15) as u16;
    if mantissa == 1024 {
        mantissa = 0;
        biased += 1;
    }
    if biased >= 31 {
        return sign | 0x7c00;
    }
    sign | (biased << 10) | mantissa
}

pub fn f16_value(bits: u16) -> f64 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = ((bits >> 10) & 0x1f) as i32;
    let mantissa = (bits & 0x3ff) as f64;
    sign * match exponent {
        0 => mantissa * 2f64.powi(-24),
        31 if mantissa == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        e => (1.0 + mantissa / 1024.0) * 2f64.powi(e - 15),
    }
}

/// The element of `type` in `bytes` (big-endian unless `little`).
fn decode(type_name: &str, bytes: &[u8], little: bool) -> Value {
    let mut chunk = bytes.to_vec();
    if !little {
        chunk.reverse();
    }
    let mut word = [0u8; 8];
    word[..chunk.len()].copy_from_slice(&chunk);
    let raw = u64::from_le_bytes(word);
    match type_name {
        "Int8" => Value::Number(raw as u8 as i8 as f64),
        "Uint8" => Value::Number(raw as u8 as f64),
        "Int16" => Value::Number(raw as u16 as i16 as f64),
        "Uint16" => Value::Number(raw as u16 as f64),
        "Int32" => Value::Number(raw as u32 as i32 as f64),
        "Uint32" => Value::Number(raw as u32 as f64),
        "Float16" => Value::Number(f16_value(raw as u16)),
        "Float32" => Value::Number(f32::from_bits(raw as u32) as f64),
        "Float64" => Value::Number(f64::from_bits(raw)),
        "BigInt64" => Value::bigint(num_bigint::BigInt::from(raw as i64)),
        _ => Value::bigint(num_bigint::BigInt::from(raw)),
    }
}

/// `value` as the bytes of an element of `type` (big-endian unless `little`), converted as SetViewValue does.
fn encode(type_name: &str, size: usize, value: &Value, little: bool) -> JsResult<Vec<u8>> {
    let raw: u64 = if type_name.starts_with("Big") {
        let n = crate::stdlib::number::to_bigint(value)?;
        let mask = num_bigint::BigInt::from(u64::MAX);
        num_traits::ToPrimitive::to_u64(&(&n & &mask)).unwrap_or(0)
    } else {
        let n = coerce_to_number(value)?;
        match type_name {
            "Float16" => f16_bits(n) as u64,
            "Float32" => (n as f32).to_bits() as u64,
            "Float64" => n.to_bits(),
            _ => to_bits(n),
        }
    };
    let mut bytes = raw.to_le_bytes()[..size].to_vec();
    if !little {
        bytes.reverse();
    }
    Ok(bytes)
}

pub fn data_view_global(rt: &Rt) -> Value {
    let proto = rt.builtins.data_view.clone();
    let fp = rt.builtins.function.clone();
    let construct_proto = proto.clone();
    let ctor = constructor(
        &fp,
        &proto,
        "DataView",
        1,
        NativeFn {
            call: requires_new("DataView"),
            construct: Some(Rc::new(move |rt, site, args, new_target| {
                let buffer = match arg(&args, 0) {
                    Value::Object(o) if o.array_buffer().is_some() => o,
                    _ => return NResult::err(type_error("First argument to DataView constructor must be an ArrayBuffer")),
                };
                let rt = rt.clone();
                let into = prototype_from(&new_target, &construct_proto);
                NResult::future(async move {
                    let offset = integer(number(&rt, &arg(&args, 1), site).await?);
                    let memory = buffer.array_buffer().expect("checked").clone();
                    let available = memory.borrow().len() as f64;
                    if offset < 0.0 || offset > available {
                        return Err(range_error(format!(
                            "Start offset {} is outside the bounds of the buffer",
                            shown(offset)
                        )));
                    }
                    let length = match arg(&args, 2) {
                        Value::Undefined => available - offset,
                        raw => integer(number(&rt, &raw, site).await?),
                    };
                    if length < 0.0 || offset + length > available {
                        return Err(range_error(format!("Invalid DataView length {}", shown(length))));
                    }
                    let view = DataViewData { buffer, memory, offset: offset as usize, length: length as usize };
                    Ok(Value::Object(Obj::new(Some(into), ObjKind::DataView(view))))
                })
            })),
            callback: true,
        },
    );
    let buffer: Getter = Rc::new(|this| Ok(Value::Object(self_view(this, "buffer")?.data_view().expect("checked").buffer.clone())));
    define_accessor(&proto, "buffer", Some(buffer), None);
    let byte_length: Getter =
        Rc::new(|this| Ok(Value::Number(self_view(this, "byteLength")?.data_view().expect("checked").length as f64)));
    define_accessor(&proto, "byteLength", Some(byte_length), None);
    let byte_offset: Getter =
        Rc::new(|this| Ok(Value::Number(self_view(this, "byteOffset")?.data_view().expect("checked").offset as f64)));
    define_accessor(&proto, "byteOffset", Some(byte_offset), None);
    let mut table = Vec::new();
    for (type_name, getter, setter, size) in VIEW_TYPES {
        table.push(method(getter, 1, move |rt, site, this, args| {
            let target = match self_view(&this, getter) {
                Ok(t) => t,
                Err(e) => return NResult::err(e),
            };
            let rt = rt.clone();
            NResult::future(async move {
                let at = view_index(number(&rt, &arg(&args, 0), site).await?)?;
                let view = target.data_view().expect("checked");
                let start = in_bounds(view, at, size)?;
                let bytes = view.memory.borrow()[start..start + size].to_vec();
                Ok(decode(type_name, &bytes, arg(&args, 1).truthy()))
            })
        }));
        table.push(method(setter, 2, move |rt, site, this, args| {
            let target = match self_view(&this, setter) {
                Ok(t) => t,
                Err(e) => return NResult::err(e),
            };
            let rt = rt.clone();
            NResult::future(async move {
                let at = view_index(number(&rt, &arg(&args, 0), site).await?)?;
                let value = to_primitive(&rt, &arg(&args, 1), Hint::Number, site).await?;
                let bytes = encode(type_name, size, &value, arg(&args, 2).truthy())?;
                let view = target.data_view().expect("checked");
                let start = in_bounds(view, at, size)?;
                view.memory.borrow_mut()[start..start + size].copy_from_slice(&bytes);
                Ok(Value::Undefined)
            })
        }));
    }
    methods(&fp, &proto, table);
    Value::Object(ctor)
}

/// How the console shows an ArrayBuffer or a DataView.
pub fn inspect(o: &Obj) -> Option<String> {
    match o.kind() {
        ObjKind::ArrayBuffer(m) => Some(format!("ArrayBuffer {{ byteLength: {} }}", m.borrow().len())),
        ObjKind::DataView(d) => Some(format!("DataView {{ byteLength: {}, byteOffset: {} }}", d.length, d.offset)),
        _ => None,
    }
}
