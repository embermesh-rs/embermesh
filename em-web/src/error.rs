//! The error every export throws: `{ code, message }`.

use core::fmt;

use js_sys::{Error, Reflect};
use wasm_bindgen::JsValue;

/// A failure with a stable code (`E_*`) and a one-line message that never holds input bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebError {
    /// The stable code, for example `E_BOOT_OTHER_BOARD`.
    pub code: String,
    /// What went wrong.
    pub message: String,
}

impl WebError {
    /// An error with `code` and `message`.
    pub fn new(code: &str, message: impl Into<String>) -> WebError {
        WebError {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    /// A call with an argument that is not what the declaration says (`E_INPUT`).
    pub fn input(message: impl Into<String>) -> WebError {
        WebError::new("E_INPUT", message)
    }

    /// A buffer that could not be allocated (`E_NO_MEMORY`). Throwing beats a wasm trap: the
    /// module is built with `panic=abort`, so an allocation failure in `Vec` growth would kill
    /// the instance.
    pub fn no_memory() -> WebError {
        WebError::new("E_NO_MEMORY", "out of memory")
    }

    /// A board name that is not a canonical board name (`E_BOARD_UNKNOWN`).
    pub fn board(name: &str) -> WebError {
        // The name is the caller's own string, but keep control characters out of the message.
        WebError::new(
            "E_BOARD_UNKNOWN",
            format!("unknown board {}", em_backup::drive::clean_name(name)),
        )
    }
}

impl fmt::Display for WebError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl core::error::Error for WebError {}

impl From<em_backup::Error> for WebError {
    fn from(e: em_backup::Error) -> WebError {
        WebError::new(e.kind().code(), e.message())
    }
}

impl From<WebError> for JsValue {
    /// A JS `Error` with the extra property `code`, so it is an `EmError` and has a stack.
    fn from(e: WebError) -> JsValue {
        let err = Error::new(&e.message);
        // Setting a property on a fresh Error cannot fail.
        let _ = Reflect::set(&err, &"code".into(), &JsValue::from_str(&e.code));
        err.into()
    }
}
