//! Helpers to build and read plain JS values. Everything read from JS is checked: a value of
//! the wrong type is `E_INPUT`, never a panic.

use js_sys::{Array, Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use zeroize::{Zeroize, Zeroizing};

use crate::error::WebError;

/// A new empty object.
pub fn obj() -> Object {
    Object::new()
}

/// Sets `o[key] = value`.
pub fn set(o: &Object, key: &str, value: impl Into<JsValue>) {
    // A fresh plain object has no setters or frozen keys, so this cannot fail.
    let _ = Reflect::set(o, &JsValue::from_str(key), &value.into());
}

/// A `Uint8Array` holding a copy of `b`.
pub fn bytes(b: &[u8]) -> Uint8Array {
    Uint8Array::from(b)
}

/// `{ addr, len }`.
pub fn region(addr: u32, len: u32) -> Object {
    let o = obj();
    set(&o, "addr", addr);
    set(&o, "len", len);
    o
}

/// An array of the items.
pub fn array<T: Into<JsValue>>(items: impl IntoIterator<Item = T>) -> Array {
    items.into_iter().map(Into::into).collect()
}

/// `o[key]`, where `o` must be an object.
fn get(o: &JsValue, key: &str) -> Result<JsValue, WebError> {
    if !o.is_object() {
        return Err(WebError::input(format!("expected an object with {key}")));
    }
    Reflect::get(o, &JsValue::from_str(key))
        .map_err(|_| WebError::input(format!("cannot read {key}")))
}

/// `o[key]` as a string.
pub fn get_string(o: &JsValue, key: &str) -> Result<String, WebError> {
    get(o, key)?
        .as_string()
        .ok_or_else(|| WebError::input(format!("{key} must be a string")))
}

/// `o[key]` as a number.
pub fn get_number(o: &JsValue, key: &str) -> Result<f64, WebError> {
    get(o, key)?
        .as_f64()
        .ok_or_else(|| WebError::input(format!("{key} must be a number")))
}

/// A `Uint8Array` value as bytes, in a buffer that is zeroed when dropped (the callers hold
/// backup files, which hold private keys). The allocation is checked: a buffer that does not fit
/// is `E_NO_MEMORY`, not a trap.
pub fn to_bytes(v: &JsValue, what: &str) -> Result<Zeroizing<Vec<u8>>, WebError> {
    let arr = v
        .dyn_ref::<Uint8Array>()
        .ok_or_else(|| WebError::input(format!("{what} must be a Uint8Array")))?;
    let len = arr.length() as usize;
    // One exact reservation, so the buffer never grows (and never leaves an unzeroed copy).
    let mut buf = Zeroizing::new(Vec::new());
    buf.try_reserve_exact(len)
        .map_err(|_| WebError::no_memory())?;
    buf.resize(len, 0);
    arr.copy_to(&mut buf);
    Ok(buf)
}

/// A `Uint8Array` that holds a copy of `b`, then zeroes `b`.
pub fn take_bytes(mut b: Zeroizing<Vec<u8>>) -> Uint8Array {
    let out = Uint8Array::from(b.as_slice());
    b.zeroize();
    out
}

/// `o[key]` as bytes.
pub fn get_bytes(o: &JsValue, key: &str) -> Result<Zeroizing<Vec<u8>>, WebError> {
    to_bytes(&get(o, key)?, key)
}

/// A value that must be a JS number (a string or a boolean is not coerced).
pub fn number(name: &str, v: &JsValue) -> Result<f64, WebError> {
    v.as_f64()
        .ok_or_else(|| WebError::input(format!("{name} must be a number")))
}
