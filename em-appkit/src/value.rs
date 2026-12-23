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

const NIL: u8 = 0;
const FALSE: u8 = 1;
const TRUE: u8 = 2;
const INT: u8 = 3;
const STR: u8 = 4;
const ARRAY: u8 = 5;
const MAP: u8 = 6;

/// An array or a map that is being read.
#[derive(Clone, Copy, Default, Debug)]
struct Level {
    /// Values that are still to come.
    left: u16,
    map: bool,
    /// In a map: the key of the next value was read.
    keyed: bool,
}

/// Reads encoded values one after the other.
///
/// It keeps count of the arrays and maps it is in: a value inside a map is only given after its
/// [`Reader::key`], and a key nowhere else.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    rest: &'a [u8],
    levels: [Level; DEPTH_MAX],
    /// The arrays and maps that are open, the outermost first in `levels`.
    depth: usize,
    failed: bool,
}

impl<'a> Reader<'a> {
    /// From the start of `bytes`.
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            rest: bytes,
            levels: [Level::default(); DEPTH_MAX],
            depth: 0,
            failed: false,
        }
    }

    /// Keeps the error, so that nothing more is read.
    fn end<T>(&mut self, r: Option<T>) -> Result<T, BadValue> {
        self.failed |= r.is_none();
        r.ok_or(BadValue)
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.rest.split_at_checked(n)?;
        self.rest = rest;
        Some(taken)
    }

    fn take_array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (taken, rest) = self.rest.split_first_chunk()?;
        self.rest = rest;
        Some(*taken)
    }

    /// The innermost open array or map.
    fn level(&mut self) -> Option<&mut Level> {
        self.levels.get_mut(self.depth.checked_sub(1)?)
    }

    fn try_value(&mut self) -> Option<Value<'a>> {
        if self.failed {
            return None;
        }
        if let Some(level) = self.level() {
            if level.map && !level.keyed {
                return None;
            }
            level.keyed = false;
            // An open one has at least one value to come.
            level.left = level.left.saturating_sub(1);
        }
        let [tag] = self.take_array()?;
        let v = match tag {
            NIL => Value::Nil,
            FALSE => Value::Bool(false),
            TRUE => Value::Bool(true),
            INT => Value::Int(i64::from_le_bytes(self.take_array()?)),
            STR => {
                let len = u16::from_le_bytes(self.take_array()?);
                Value::Str(self.take(usize::from(len))?)
            }
            ARRAY => {
                let count = u16::from_le_bytes(self.take_array()?);
                self.open(count, false)?;
                Value::Array(count)
            }
            MAP => {
                let [count] = self.take_array()?;
                self.open(u16::from(count), true)?;
                Value::Map(count)
            }
            _ => return None,
        };
        while self.level().is_some_and(|l| l.left == 0) {
            self.depth -= 1;
        }
        Some(v)
    }

    /// An array or a map begins.
    fn open(&mut self, left: u16, map: bool) -> Option<()> {
        *self.levels.get_mut(self.depth)? = Level {
            left,
            map,
            keyed: false,
        };
        self.depth += 1;
        Some(())
    }

    fn try_key(&mut self) -> Option<&'a [u8]> {
        if self.failed {
            return None;
        }
        let level = self.level().filter(|l| l.map && !l.keyed)?;
        level.keyed = true;
        let [len] = self.take_array()?;
        self.take(usize::from(len))
    }

    fn try_skip(&mut self) -> Option<()> {
        let outside = self.depth;
        self.try_value()?;
        // Every turn reads at least one byte.
        while self.depth > outside {
            if self.level().is_some_and(|l| l.map) {
                self.try_key()?;
            }
            self.try_value()?;
        }
        Some(())
    }

    /// The next value. After an [`Value::Array`] or a [`Value::Map`] its content comes next.
    ///
    /// # Errors
    ///
    /// [`BadValue`]; nothing more can be read then.
    pub fn value(&mut self) -> Result<Value<'a>, BadValue> {
        let v = self.try_value();
        self.end(v)
    }

    /// The key of the next entry of a map.
    ///
    /// # Errors
    ///
    /// [`BadValue`], as in [`Reader::value`].
    pub fn key(&mut self) -> Result<&'a [u8], BadValue> {
        let k = self.try_key();
        self.end(k)
    }

    /// Passes the next value, with all it holds: for a field nobody asked for.
    ///
    /// # Errors
    ///
    /// [`BadValue`], as in [`Reader::value`].
    pub fn skip(&mut self) -> Result<(), BadValue> {
        let s = self.try_skip();
        self.end(s)
    }

    /// Ends reading.
    ///
    /// # Errors
    ///
    /// [`BadValue`] when there is something left, when an array or a map is not complete, and after
    /// any other error.
    pub fn finish(self) -> Result<(), BadValue> {
        if self.rest.is_empty() && self.depth == 0 && !self.failed {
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
    /// Where its count is.
    at: usize,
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
        match v {
            Value::Nil => self.put(&[NIL], &[]),
            Value::Bool(false) => self.put(&[FALSE], &[]),
            Value::Bool(true) => self.put(&[TRUE], &[]),
            Value::Int(i) => self.put(&[INT], &i.to_le_bytes()),
            Value::Str(s) => {
                let [l0, l1] = u16::try_from(s.len()).map_err(|_| TooBig)?.to_le_bytes();
                self.put(&[STR, l0, l1], s)
            }
            Value::Array(count) => self.put(&[ARRAY], &count.to_le_bytes()),
            Value::Map(count) => self.put(&[MAP, count], &[]),
        }
    }

    /// Writes both parts or nothing.
    fn put(&mut self, head: &[u8], body: &[u8]) -> Result<(), TooBig> {
        let free = self.buf.get_mut(self.len..).ok_or(TooBig)?;
        let (to_head, free) = free.split_at_mut_checked(head.len()).ok_or(TooBig)?;
        let to_body = free.get_mut(..body.len()).ok_or(TooBig)?;
        to_head.copy_from_slice(head);
        to_body.copy_from_slice(body);
        self.len += head.len() + body.len();
        Ok(())
    }

    /// Writes the key of the next entry of a map; its value comes next.
    ///
    /// # Errors
    ///
    /// [`TooBig`], also for a key of more than 255 bytes.
    pub fn key(&mut self, key: &[u8]) -> Result<(), TooBig> {
        let len = u8::try_from(key.len()).map_err(|_| TooBig)?;
        self.put(&[len], key)
    }

    /// Starts an array whose values are counted while they are written.
    ///
    /// # Errors
    ///
    /// [`TooBig`].
    pub fn begin_array(&mut self) -> Result<OpenArray, TooBig> {
        let at = self.len + 1;
        self.value(Value::Array(0))?;
        Ok(OpenArray { at })
    }

    /// Ends such an array: `count` values were written since.
    pub fn end_array(&mut self, a: OpenArray, count: u16) {
        if let Some(to) = self.buf.get_mut(a.at..).and_then(|b| b.first_chunk_mut()) {
            *to = count.to_le_bytes();
        }
    }

    /// What was written.
    pub fn written(&self) -> &[u8] {
        self.buf.get(..self.len).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;
    use crate::test_rng::Rng;

    /// Reads one whole value and nothing after it.
    fn check(b: &[u8]) -> Result<(), BadValue> {
        let mut r = Reader::new(b);
        r.skip()?;
        r.finish()
    }

    #[test]
    fn the_encoding_is_the_documented_one() {
        let mut buf = [0xee; 64];
        let mut w = Writer::new(&mut buf);
        w.value(Value::Array(6)).expect("room");
        w.value(Value::Nil).expect("room");
        w.value(Value::Bool(false)).expect("room");
        w.value(Value::Bool(true)).expect("room");
        w.value(Value::Int(-2)).expect("room");
        w.value(Value::Str(b"hi")).expect("room");
        w.value(Value::Map(1)).expect("room");
        w.key(b"k").expect("room");
        w.value(Value::Int(0x0102)).expect("room");
        let want = [
            &[5, 6, 0, 0, 1, 2][..],
            &[3, 0xfe, 255, 255, 255, 255, 255, 255, 255],
            &[4, 2, 0, b'h', b'i'],
            &[6, 1, 1, b'k', 3, 2, 1, 0, 0, 0, 0, 0, 0],
        ]
        .concat();
        assert_eq!(w.written(), want);

        let mut r = Reader::new(&want);
        assert_eq!(r.value(), Ok(Value::Array(6)));
        assert_eq!(r.value(), Ok(Value::Nil));
        assert_eq!(r.value(), Ok(Value::Bool(false)));
        assert_eq!(r.value(), Ok(Value::Bool(true)));
        assert_eq!(r.value(), Ok(Value::Int(-2)));
        assert_eq!(r.value(), Ok(Value::Str(b"hi")));
        assert_eq!(r.value(), Ok(Value::Map(1)));
        assert_eq!(r.key(), Ok(&b"k"[..]));
        assert_eq!(r.value(), Ok(Value::Int(0x0102)));
        assert_eq!(r.finish(), Ok(()));

        assert_eq!(check(&want), Ok(()));
        for len in 0..want.len() {
            assert_eq!(check(&want[..len]), Err(BadValue), "cut to {len}");
        }
        let long = [&want[..], &[0]].concat();
        assert_eq!(check(&long), Err(BadValue), "two values");
    }

    #[test]
    fn unknown_tags_are_no_values() {
        for tag in 7..=u8::MAX {
            assert_eq!(check(&[tag, 0, 0, 0, 0, 0, 0, 0, 0]), Err(BadValue));
        }
    }

    #[test]
    fn values_are_at_most_four_deep() {
        let array = [ARRAY, 1, 0].as_slice();
        let map = [MAP, 1, 0].as_slice();
        for kind in [array, map] {
            for depth in 0..8 {
                let b = [&kind.repeat(depth)[..], &[NIL]].concat();
                assert_eq!(check(&b).is_ok(), depth <= DEPTH_MAX, "{depth}");
            }
            // An empty one counts too.
            for (depth, good) in [(3, true), (4, false)] {
                let b = [&kind.repeat(depth)[..], &[ARRAY, 0, 0]].concat();
                assert_eq!(check(&b).is_ok(), good, "{depth}");
            }
        }
        // Side by side is not deep.
        let mut b = vec![ARRAY, 200, 0];
        for _ in 0..200 {
            b.extend([ARRAY, 1, 0, ARRAY, 1, 0, MAP, 0]);
        }
        assert_eq!(check(&b), Ok(()));
    }

    #[test]
    fn a_map_gives_key_and_value_in_turns() {
        let b = [MAP, 2, 1, b'a', TRUE, 0, ARRAY, 0, 0];
        assert_eq!(check(&b), Ok(()));
        let mut r = Reader::new(&b);
        r.value().expect("a map");
        assert_eq!(r.value(), Err(BadValue), "a key comes first");
        let mut r = Reader::new(&b);
        assert_eq!(r.key(), Err(BadValue), "not in a map");
        let mut r = Reader::new(&b);
        r.value().expect("a map");
        r.key().expect("a key");
        assert_eq!(r.key(), Err(BadValue), "a value comes first");
        let mut r = Reader::new(&[ARRAY, 1, 0, NIL]);
        r.value().expect("an array");
        assert_eq!(r.key(), Err(BadValue), "an array has no keys");
    }

    #[test]
    fn after_an_error_nothing_is_read() {
        let mut r = Reader::new(&[9, NIL, NIL]);
        assert_eq!(r.value(), Err(BadValue));
        assert_eq!(r.value(), Err(BadValue));
        assert_eq!(r.key(), Err(BadValue));
        assert_eq!(r.skip(), Err(BadValue));
        assert_eq!(r.finish(), Err(BadValue));
        let mut r = Reader::new(&[INT, 1]);
        assert_eq!(r.value(), Err(BadValue));
        assert_eq!(r.finish(), Err(BadValue));
        let mut r = Reader::new(&[ARRAY, 1, 0]);
        r.value().expect("an array");
        assert_eq!(r.finish(), Err(BadValue), "its value is missing");
        assert_eq!(Reader::new(&[]).finish(), Ok(()));
    }

    #[test]
    fn a_field_can_be_passed() {
        let b = [MAP, 2, 1, b'x', ARRAY, 1, 0, MAP, 1, 0, NIL, 1, b'y', TRUE];
        let mut r = Reader::new(&b);
        r.value().expect("a map");
        assert_eq!(r.key(), Ok(&b"x"[..]));
        assert_eq!(r.skip(), Ok(()));
        assert_eq!(r.key(), Ok(&b"y"[..]));
        assert_eq!(r.value(), Ok(Value::Bool(true)));
        assert_eq!(r.finish(), Ok(()));
    }

    #[test]
    fn what_does_not_fit_is_not_written() {
        let values = [
            (Value::Nil, 1),
            (Value::Bool(true), 1),
            (Value::Int(i64::MIN), 9),
            (Value::Str(b"abc"), 6),
            (Value::Array(u16::MAX), 3),
            (Value::Map(u8::MAX), 2),
        ];
        for (v, len) in values {
            for size in 0..12 {
                let mut buf = vec![0xee; size];
                let mut w = Writer::new(&mut buf);
                assert_eq!(w.value(v), if size < len { Err(TooBig) } else { Ok(()) });
                assert_eq!(w.written().len(), if size < len { 0 } else { len });
                if size < len {
                    assert!(buf.iter().all(|&b| b == 0xee));
                }
            }
        }
        let mut w = Writer::new(&mut []);
        assert_eq!(w.begin_array().err(), Some(TooBig));
        assert_eq!(w.key(b""), Err(TooBig));
    }

    #[test]
    fn lengths_fit_their_fields() {
        let long = vec![b'x'; 65_536];
        let mut buf = vec![0; 70_000];
        let mut w = Writer::new(&mut buf);
        assert_eq!(w.value(Value::Str(&long)), Err(TooBig));
        assert_eq!(w.key(&long[..256]), Err(TooBig));
        assert_eq!(w.written(), []);
        w.value(Value::Map(1)).expect("room");
        w.key(&long[..255]).expect("the longest key");
        w.value(Value::Str(&long[..65_535])).expect("the longest");
        assert_eq!(check(w.written()), Ok(()));
    }

    #[test]
    fn arrays_can_be_counted_while_they_are_written() {
        let mut buf = [0; 64];
        let mut w = Writer::new(&mut buf);
        let outer = w.begin_array().expect("room");
        for n in 0..3 {
            let inner = w.begin_array().expect("room");
            for i in 0..n {
                w.value(Value::Int(i)).expect("room");
            }
            w.end_array(inner, n as u16);
        }
        w.end_array(outer, 3);
        assert_eq!(check(w.written()), Ok(()));
        let mut r = Reader::new(w.written());
        assert_eq!(r.value(), Ok(Value::Array(3)));
        assert_eq!(r.value(), Ok(Value::Array(0)));
        assert_eq!(r.value(), Ok(Value::Array(1)));
        assert_eq!(r.value(), Ok(Value::Int(0)));
        assert_eq!(r.value(), Ok(Value::Array(2)));
    }

    /// Copies a whole value as `r` gives it.
    fn copy(r: &mut Reader<'_>, w: &mut Writer<'_>) -> Result<(), BadValue> {
        let v = r.value()?;
        w.value(v).expect("room");
        let (count, map) = match v {
            Value::Array(n) => (n, false),
            Value::Map(n) => (u16::from(n), true),
            _ => (0, false),
        };
        for _ in 0..count {
            if map {
                w.key(r.key()?).expect("room");
            }
            copy(r, w)?;
        }
        Ok(())
    }

    #[test]
    fn random_bytes_never_panic_and_what_is_read_is_what_was_there() {
        let mut rng = Rng::new(5);
        let mut good = 0;
        for round in 0..200_000 {
            let len = rng.below(48);
            let b: Vec<u8> = if round % 4 == 0 {
                rng.bytes(len)
            } else {
                rng.pick(&[0, 0, 0, 1, 2, 3, 4, 5, 6, 7], len)
            };
            let mut buf = [0; 64];
            let mut w = Writer::new(&mut buf);
            let mut r = Reader::new(&b);
            let whole = copy(&mut r, &mut w).and_then(|()| r.finish());
            assert_eq!(whole, check(&b), "{b:?}");
            if whole.is_ok() {
                good += 1;
                assert_eq!(w.written(), b);
            }
            // Any calls in any order.
            let mut r = Reader::new(&b);
            for _ in 0..20 {
                match rng.below(3) {
                    0 => drop(r.value()),
                    1 => drop(r.key()),
                    _ => drop(r.skip()),
                }
            }
        }
        assert!(good > 1000, "{good}");
    }
}
