//! The one encoding of all arguments and results of an app's calls.
//!
//! | tag u8 | value |
//! |---|---|
//! | 0 | nil |
//! | 1, 2 | false, true |
//! | 3 | integer: i64 LE |
//! | 4 | string: length u16 LE, bytes |
//! | 5 | array: count u16 LE, values |
//! | 6 | map: count u8, then for each entry: key length u8, key, value |
//!
//! Values are at most [`DEPTH_MAX`] deep. The arguments of a call are one array, its result is one
//! value. A request has at most [`REQUEST_MAX`] bytes, a reply [`REPLY_MAX`]. A number that is not an
//! integer has no encoding. Neither side trusts a length the other one wrote.
//!
//! Nothing here allocates.

/// The longest encoded arguments, bytes. `em-lua` has the same number.
pub const REQUEST_MAX: usize = 8192;
/// The longest encoded result, bytes. `em-lua` has the same number.
pub const REPLY_MAX: usize = 16_448;
/// The most arrays and maps inside each other; the array of a call's arguments counts.
pub const DEPTH_MAX: usize = 4;

/// The bytes are no value: cut short, an unknown tag, too deep, or more than one value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BadValue;

/// The value does not fit the buffer, or a length does not fit its field.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TooBig;

/// A value, or the start of one that holds others.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Value<'a> {
    /// Nothing.
    Nil,
    /// False or true.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// Any bytes: from an app, not always UTF-8.
    Str(&'a [u8]),
    /// An array: so many values follow.
    Array(u16),
    /// A map: so many entries follow, each a [`Reader::key`] and a value.
    Map(u8),
}

/// Reads encoded values one after the other.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    /// From the start of `bytes`.
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    /// The next value. After an [`Value::Array`] or a [`Value::Map`] its content comes next.
    ///
    /// # Errors
    ///
    /// [`BadValue`]; nothing more can be read then.
    pub fn value(&mut self) -> Result<Value<'a>, BadValue> {
        Err(BadValue)
    }

    /// The key of the next entry of a map.
    ///
    /// # Errors
    ///
    /// [`BadValue`], as in [`Reader::value`].
    pub fn key(&mut self) -> Result<&'a [u8], BadValue> {
        Err(BadValue)
    }

    /// Passes the next value, with all it holds: for a field nobody asked for.
    ///
    /// # Errors
    ///
    /// [`BadValue`], as in [`Reader::value`].
    pub fn skip(&mut self) -> Result<(), BadValue> {
        Err(BadValue)
    }

    /// Ends reading.
    ///
    /// # Errors
    ///
    /// [`BadValue`] when there is something left.
    pub fn finish(self) -> Result<(), BadValue> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(BadValue)
        }
    }
}

/// An array whose count is not known yet, see [`Writer::begin_array`].
#[derive(Debug)]
#[must_use = "the array has no count before `end_array`"]
pub struct OpenArray {
    _private: (),
}

/// Writes encoded values one after the other into a buffer. The caller sees to it that each array and
/// map gets as many values as it says, and that they are at most [`DEPTH_MAX`] deep.
///
/// After [`TooBig`] what was written is not to be sent.
#[derive(Debug)]
pub struct Writer<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> Writer<'a> {
    /// From the start of `buf`.
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    /// Writes any value; for an array or a map its start.
    ///
    /// # Errors
    ///
    /// [`TooBig`].
    pub fn value(&mut self, v: Value<'_>) -> Result<(), TooBig> {
        let _ = v;
        Err(TooBig)
    }

    /// Writes the key of the next entry of a map; its value comes next.
    ///
    /// # Errors
    ///
    /// [`TooBig`], also for a key of more than 255 bytes.
    pub fn key(&mut self, key: &[u8]) -> Result<(), TooBig> {
        let _ = key;
        Err(TooBig)
    }

    /// Starts an array whose values are counted while they are written.
    ///
    /// # Errors
    ///
    /// [`TooBig`].
    pub fn begin_array(&mut self) -> Result<OpenArray, TooBig> {
        Err(TooBig)
    }

    /// Ends such an array: `count` values were written since.
    pub fn end_array(&mut self, a: OpenArray, count: u16) {
        let _ = (a, count);
    }

    /// What was written.
    pub fn written(&self) -> &[u8] {
        self.buf.get(..self.len).unwrap_or_default()
    }
}
