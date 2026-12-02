//! A WebSocket client (RFC 6455) for brokers that speak MQTT over WebSocket: the opening
//! handshake and a stream wrapper that carries bytes in masked binary frames.
//!
//! Only the signatures exist so far; every operation fails with [`NetError::Io`].

use core::marker::PhantomData;

use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
use rand_core::RngCore;

use super::session::{NetError, Service, SplitStream};

/// Sends the upgrade request for `path` on `host:port` with the 16-byte nonce `key` and checks
/// the answer: status 101, `Upgrade: websocket`, `Sec-WebSocket-Accept` equal to the base64 of
/// SHA-1 of the key and the protocol GUID, and subprotocol `mqtt`. Returns how many bytes after
/// the response header are already in `scratch` (the start of the first frame).
///
/// # Errors
///
/// A [`NetError`] if the request cannot be sent or the answer is not a valid upgrade.
pub async fn ws_handshake<S: Read + Write>(
    s: &mut S,
    host: &str,
    port: u16,
    path: &str,
    key: [u8; 16],
    scratch: &mut [u8; 1024],
) -> Result<usize, NetError> {
    let _ = (s, host, port, path, key, scratch);
    Err(NetError::Io)
}

/// A connection after the upgrade. Its writer sends one masked binary frame per `write` of up
/// to 1400 bytes (masks drawn from `R`); its reader returns the payload of binary and
/// continuation frames, answers pings, and reports a close frame as end of stream.
#[derive(Debug)]
pub struct WsStream<S, R> {
    inner: S,
    rng: R,
}

impl<S, R> WsStream<S, R> {
    /// Wraps `inner`, which has completed [`ws_handshake`].
    pub const fn new(inner: S, rng: R) -> Self {
        Self { inner, rng }
    }
}

/// The read half of a [`WsStream`].
pub struct WsReader<'a, S: SplitStream + 'a> {
    _inner: S::Reader<'a>,
}

/// The write half of a [`WsStream`].
pub struct WsWriter<'a, S: SplitStream + 'a, R> {
    _inner: S::Writer<'a>,
    _rng: PhantomData<&'a mut R>,
}

impl<S: SplitStream, R: RngCore> SplitStream for WsStream<S, R> {
    type Reader<'a>
        = WsReader<'a, S>
    where
        Self: 'a;
    type Writer<'a>
        = WsWriter<'a, S, R>
    where
        Self: 'a;

    fn split(&mut self) -> (Self::Reader<'_>, Self::Writer<'_>) {
        let _ = &mut self.rng;
        let (r, w) = self.inner.split();
        (
            WsReader { _inner: r },
            WsWriter {
                _inner: w,
                _rng: PhantomData,
            },
        )
    }
}

impl<S: SplitStream> ErrorType for WsReader<'_, S> {
    type Error = ErrorKind;
}

impl<S: SplitStream> Read for WsReader<'_, S> {
    async fn read(&mut self, _buf: &mut [u8]) -> Result<usize, Self::Error> {
        Err(ErrorKind::Other)
    }
}

impl<S: SplitStream, R> ErrorType for WsWriter<'_, S, R> {
    type Error = ErrorKind;
}

impl<S: SplitStream, R> Write for WsWriter<'_, S, R> {
    async fn write(&mut self, _buf: &[u8]) -> Result<usize, Self::Error> {
        Err(ErrorKind::Other)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Err(ErrorKind::Other)
    }
}

impl<S: SplitStream, R> Service for WsWriter<'_, S, R> {}
