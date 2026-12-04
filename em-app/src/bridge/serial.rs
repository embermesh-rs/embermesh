//! The RS-232 bridge transport: frames mesh packets onto a UART and deframes what arrives.

use embassy_futures::join::join;
use embassy_futures::select::{Either, select};
use embassy_futures::yield_now;
use embedded_io_async::{Read, Write};
use meshcore::bridge::{MAX_SERIAL_FRAME, SerialDeframer, encode_serial};
use meshcore::consts::MAX_TRANS_UNIT;

use super::{BridgeChannels, BridgeLinkCfg, Item};

/// Bytes per UART read.
const CHUNK: usize = 64;

/// Runs the transport over an open UART until a config request arrives, and returns it
/// (`None` means stop). The caller then closes the UART and, on `Some`, reopens it at the new
/// baud and calls this again; this task never changes the baud itself.
///
/// Received bytes go through a [`SerialDeframer`]; each payload with a good checksum and at most
/// `MAX_TRANS_UNIT` bytes is queued on the inbound channel and `wake` is called (the firmware
/// raises the bridge event there). A full queue drops the packet and counts it. Queued outbound
/// packets are framed with `encode_serial` and written. Read and write errors are counted;
/// a read error also forgets the partial frame, and a write error drops that frame.
///
/// While it runs, [`BridgeChannels::running`] is true. On return both queues are emptied.
pub async fn serial_run<R, W>(
    rx: R,
    tx: W,
    chans: &BridgeChannels,
    wake: impl Fn(),
) -> Option<BridgeLinkCfg>
where
    R: Read,
    W: Write,
{
    chans.set_running(true);
    // Both tasks loop forever, so only a config request ends the select.
    let next = match select(
        join(read_task(rx, chans, &wake), write_task(tx, chans)),
        chans.wait_cfg(),
    )
    .await
    {
        Either::First(_) => None,
        Either::Second(cfg) => cfg,
    };
    chans.set_running(false);
    chans.clear_queues();
    next
}

async fn read_task<R: Read>(mut rx: R, chans: &BridgeChannels, wake: &impl Fn()) {
    let mut deframer = SerialDeframer::new();
    let mut buf = [0u8; CHUNK];
    loop {
        match rx.read(&mut buf).await {
            Ok(0) => yield_now().await,
            Ok(n) => {
                for &b in buf.iter().take(n) {
                    let Some(payload) = deframer.push(b) else {
                        continue;
                    };
                    // An empty payload is not a packet.
                    if payload.is_empty() {
                        continue;
                    }
                    if payload.len() > MAX_TRANS_UNIT {
                        chans.count_rx_drop();
                        continue;
                    }
                    let queued = Item::from_slice(payload)
                        .ok()
                        .is_some_and(|item| chans.inbound.try_send(item).is_ok());
                    if queued {
                        wake();
                    } else {
                        chans.count_rx_drop();
                    }
                }
            }
            Err(_) => {
                chans.count_io_error();
                deframer.reset();
                // A persistently failing UART must not starve the other tasks.
                yield_now().await;
            }
        }
    }
}

async fn write_task<W: Write>(mut tx: W, chans: &BridgeChannels) {
    let mut frame = [0u8; MAX_SERIAL_FRAME];
    loop {
        let item = chans.outbound.receive().await;
        // Cannot fail: an item is at most MAX_TRANS_UNIT + 1 bytes.
        let Some(n) = encode_serial(&item, &mut frame) else {
            continue;
        };
        let sent = async {
            tx.write_all(&frame[..n]).await?;
            tx.flush().await
        };
        if sent.await.is_err() {
            chans.count_io_error();
        }
    }
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};
    use core::future::{Future, poll_fn};
    use core::task::Poll;
    use std::boxed::Box;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::vec::Vec;

    use embassy_futures::block_on;
    use embedded_io_async::{ErrorKind, ErrorType};

    use super::super::ChannelPort;
    use super::*;

    type Script = Rc<RefCell<VecDeque<Result<Vec<u8>, ErrorKind>>>>;

    struct FakeRx(Script);

    impl ErrorType for FakeRx {
        type Error = ErrorKind;
    }

    impl Read for FakeRx {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
            poll_fn(|cx| {
                let next = self.0.borrow_mut().pop_front();
                match next {
                    Some(Ok(mut chunk)) => {
                        let n = chunk.len().min(buf.len());
                        buf[..n].copy_from_slice(&chunk[..n]);
                        if n < chunk.len() {
                            self.0.borrow_mut().push_front(Ok(chunk.split_off(n)));
                        }
                        Poll::Ready(Ok(n))
                    }
                    Some(Err(e)) => Poll::Ready(Err(e)),
                    None => {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                }
            })
            .await
        }
    }

    /// Takes at most 7 bytes per call, so a frame needs several writes.
    struct FakeTx {
        out: Rc<RefCell<Vec<u8>>>,
        fail_next: Rc<Cell<bool>>,
    }

    impl ErrorType for FakeTx {
        type Error = ErrorKind;
    }

    impl Write for FakeTx {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
            if self.fail_next.replace(false) {
                return Err(ErrorKind::Other);
            }
            let n = buf.len().min(7);
            self.out.borrow_mut().extend_from_slice(&buf[..n]);
            Ok(n)
        }

        async fn flush(&mut self) -> Result<(), ErrorKind> {
            Ok(())
        }
    }

    struct Rig {
        chans: &'static BridgeChannels,
        script: Script,
        out: Rc<RefCell<Vec<u8>>>,
        fail_next: Rc<Cell<bool>>,
        woke: Rc<Cell<u32>>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                chans: Box::leak(Box::new(BridgeChannels::new())),
                script: Rc::default(),
                out: Rc::default(),
                fail_next: Rc::default(),
                woke: Rc::default(),
            }
        }

        fn port(&self) -> ChannelPort {
            ChannelPort::new(self.chans)
        }

        fn feed(&self, bytes: &[u8]) {
            self.script.borrow_mut().push_back(Ok(bytes.to_vec()));
        }

        /// Runs the transport beside `scenario`; returns the scenario's output, or the
        /// transport's if it ends first.
        fn run<T>(&self, scenario: impl Future<Output = T>) -> Either<Option<BridgeLinkCfg>, T> {
            let woke = self.woke.clone();
            let run = serial_run(
                FakeRx(self.script.clone()),
                FakeTx {
                    out: self.out.clone(),
                    fail_next: self.fail_next.clone(),
                },
                self.chans,
                move || woke.set(woke.get() + 1),
            );
            block_on(select(run, scenario))
        }
    }

    async fn settle() {
        for _ in 0..300 {
            yield_now().await;
        }
    }

    fn framed(raw: &[u8]) -> Vec<u8> {
        let mut f = [0u8; MAX_SERIAL_FRAME];
        let n = encode_serial(raw, &mut f).unwrap();
        f[..n].to_vec()
    }

    fn pkt(seed: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    #[test]
    fn frames_outbound_packets() {
        let rig = Rig::new();
        let mut port = rig.port();
        let a = pkt(1, 40);
        let b = pkt(9, MAX_TRANS_UNIT + 1);
        assert!(port.send(&a));
        assert!(port.send(&b));
        let _ = rig.run(settle());
        let mut want = framed(&a);
        want.extend(framed(&b));
        assert_eq!(*rig.out.borrow(), want);
        assert_eq!(port.tx_dropped(), 0);
    }

    #[test]
    fn deframes_across_fragmented_reads() {
        let rig = Rig::new();
        let raw = pkt(3, 90);
        for b in framed(&raw) {
            rig.feed(&[b]);
        }
        let _ = rig.run(settle());
        let mut port = rig.port();
        let mut out = [0u8; MAX_TRANS_UNIT];
        let n = port.recv(&mut out).expect("one packet");
        assert_eq!(&out[..n], &raw[..]);
        assert!(port.recv(&mut out).is_none());
        assert_eq!(rig.woke.get(), 1);
    }

    #[test]
    fn two_frames_in_one_read() {
        let rig = Rig::new();
        let (a, b) = (pkt(1, 10), pkt(2, 20));
        let mut both = framed(&a);
        both.extend(framed(&b));
        rig.feed(&both);
        let _ = rig.run(settle());
        let mut port = rig.port();
        let mut out = [0u8; MAX_TRANS_UNIT];
        let n = port.recv(&mut out).unwrap();
        assert_eq!(&out[..n], &a[..]);
        let n = port.recv(&mut out).unwrap();
        assert_eq!(&out[..n], &b[..]);
        assert_eq!(rig.woke.get(), 2);
    }

    #[test]
    fn resyncs_after_garbage_and_bad_checksum() {
        let rig = Rig::new();
        let raw = pkt(5, 30);
        let mut bad = framed(&pkt(6, 30));
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        // Boot-log noise, a lone C0, a corrupt frame, an oversize length, then a good frame.
        rig.feed(b"ets Jun  8 2016 00:22:57\r\n\xC0");
        rig.feed(&bad);
        rig.feed(&[0xC0, 0x3E, 0xFF, 0xFF]);
        rig.feed(&framed(&raw));
        let _ = rig.run(settle());
        let mut port = rig.port();
        let mut out = [0u8; MAX_TRANS_UNIT];
        let n = port.recv(&mut out).expect("the good frame");
        assert_eq!(&out[..n], &raw[..]);
        assert!(port.recv(&mut out).is_none());
        assert_eq!(rig.chans.rx_dropped(), 0);
    }

    #[test]
    fn empty_and_oversize_payloads_are_not_queued() {
        let rig = Rig::new();
        rig.feed(&framed(&[]));
        rig.feed(&framed(&pkt(0, MAX_TRANS_UNIT + 1)));
        let _ = rig.run(settle());
        let mut out = [0u8; MAX_TRANS_UNIT];
        assert!(rig.port().recv(&mut out).is_none());
        assert_eq!(rig.chans.rx_dropped(), 1);
        assert_eq!(rig.woke.get(), 0);
    }

    #[test]
    fn full_inbound_queue_drops_and_counts() {
        let rig = Rig::new();
        for i in 0..6 {
            rig.feed(&framed(&pkt(i, 12)));
        }
        let _ = rig.run(settle());
        assert_eq!(rig.chans.rx_dropped(), 2);
        let mut port = rig.port();
        let mut out = [0u8; MAX_TRANS_UNIT];
        for i in 0..4 {
            let n = port.recv(&mut out).unwrap();
            assert_eq!(&out[..n], &pkt(i, 12)[..]);
        }
        assert!(port.recv(&mut out).is_none());
    }

    #[test]
    fn full_outbound_queue_and_oversize_send_drop_and_count() {
        let rig = Rig::new();
        let mut port = rig.port();
        for _ in 0..4 {
            assert!(port.send(&[1, 2, 3]));
        }
        assert!(!port.send(&[1, 2, 3]));
        assert_eq!(port.tx_dropped(), 1);
        assert!(!port.send(&pkt(0, MAX_TRANS_UNIT + 2)));
        assert_eq!(port.tx_dropped(), 2);
    }

    #[test]
    fn write_and_read_errors_are_counted() {
        let rig = Rig::new();
        rig.fail_next.set(true);
        let mut port = rig.port();
        assert!(port.send(&[7; 5]));
        rig.script.borrow_mut().push_back(Err(ErrorKind::Other));
        let _ = rig.run(settle());
        assert_eq!(rig.chans.io_errors(), 2);
        // The failed frame is dropped, not retried.
        assert!(rig.out.borrow().is_empty());
    }

    #[test]
    fn config_change_ends_the_task_and_clears_queues() {
        let rig = Rig::new();
        let mut port = rig.port();
        let cfg = BridgeLinkCfg {
            baud: 57_600,
            channel: 1,
            secret: [0; 16],
        };
        let chans = rig.chans;
        let scenario = async {
            settle().await;
            assert!(chans.running());
            // Fill the inbound queue and the outbound path, then ask for a new config.
            chans.apply(Some(&cfg));
            core::future::pending::<()>().await
        };
        match rig.run(scenario) {
            Either::First(next) => assert_eq!(next, Some(cfg.clone())),
            Either::Second(()) => unreachable!(),
        }
        assert!(!rig.chans.running());
        assert!(port.send(&[1]));
        let mut out = [0u8; MAX_TRANS_UNIT];
        assert!(port.recv(&mut out).is_none());
    }

    #[test]
    fn stop_request_returns_none_and_drops_stale_packets() {
        let rig = Rig::new();
        let mut port = rig.port();
        rig.feed(&framed(&pkt(1, 8)));
        let chans = rig.chans;
        let scenario = async {
            settle().await;
            chans.apply(None);
            core::future::pending::<()>().await
        };
        match rig.run(scenario) {
            Either::First(next) => assert_eq!(next, None),
            Either::Second(()) => unreachable!(),
        }
        let mut out = [0u8; MAX_TRANS_UNIT];
        assert!(port.recv(&mut out).is_none());
    }

    #[test]
    fn debug_hides_the_secret() {
        let cfg = BridgeLinkCfg {
            baud: 9600,
            channel: 1,
            secret: *b"hunter2\0\0\0\0\0\0\0\0\0",
        };
        assert!(!std::format!("{cfg:?}").contains("hunter2"));
    }
}
