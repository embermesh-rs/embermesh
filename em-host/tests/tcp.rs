//! The TCP and in-memory companion links.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::thread::sleep;
use std::time::{Duration, Instant};

use em_host::link::{MemLink, QUEUE_FRAMES, TcpLink, frame_summary};
use embermesh::link::{CompanionLink, Frame, LinkEvent};

fn wait<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out");
        sleep(Duration::from_millis(2));
    }
}

fn connect(link: &mut TcpLink) -> TcpStream {
    let s = TcpStream::connect(link.local_addr()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert_eq!(wait(|| link.take_event()), LinkEvent::Connected);
    assert!(link.is_connected());
    s
}

fn app_frame(sync: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![sync];
    v.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

#[test]
fn binds_loopback_by_default_and_round_trips_frames() {
    let mut link = TcpLink::bind_loopback(0, None).unwrap();
    assert!(link.local_addr().ip().is_loopback());
    assert!(!link.is_connected());
    assert_eq!(
        link.try_send(&[1, 2, 3]),
        Ok(()),
        "no client: dropped, not busy"
    );

    let mut c = connect(&mut link);
    c.write_all(&app_frame(b'<', &[0x16, 1, 2, 3])).unwrap();
    let f = wait(|| link.try_recv());
    assert_eq!(&f[..], &[0x16, 1, 2, 3]);

    link.try_send(&[9, 8, 7]).unwrap();
    let mut buf = [0u8; 6];
    c.read_exact(&mut buf).unwrap();
    assert_eq!(buf, [b'>', 3, 0, 9, 8, 7]);

    // A 176-byte frame (the maximum) goes both ways.
    let big = [0xAB; 176];
    c.write_all(&app_frame(b'<', &big)).unwrap();
    assert_eq!(wait(|| link.try_recv()).len(), 176);
    link.try_send(&big).unwrap();
    let mut buf = vec![0u8; 179];
    c.read_exact(&mut buf).unwrap();
    assert_eq!(&buf[..3], &[b'>', 176, 0]);
}

#[test]
fn wrong_sync_and_zero_length_frames_are_skipped() {
    let mut link = TcpLink::bind_loopback(0, None).unwrap();
    let mut c = connect(&mut link);
    let mut bytes = app_frame(b'>', &[1, 2, 3]); // wrong direction
    bytes.extend(app_frame(b'<', &[])); // zero length
    bytes.extend(app_frame(b'<', &[0x42]));
    // Written in two pieces to exercise partial reads.
    c.write_all(&bytes[..4]).unwrap();
    sleep(Duration::from_millis(20));
    c.write_all(&bytes[4..]).unwrap();
    let f = wait(|| link.try_recv());
    assert_eq!(&f[..], &[0x42]);
    assert!(link.try_recv().is_none());
    assert!(link.is_connected());
}

#[test]
fn oversize_frame_closes_the_client() {
    let mut link = TcpLink::bind_loopback(0, None).unwrap();
    let mut c = connect(&mut link);
    c.write_all(&[b'<', 177, 0]).unwrap();
    assert_eq!(wait(|| link.take_event()), LinkEvent::Disconnected);
    assert!(!link.is_connected());
    let mut b = [0u8; 1];
    assert_eq!(
        c.read(&mut b).unwrap_or(0),
        0,
        "the server closed the socket"
    );
    assert!(link.try_recv().is_none());
}

#[test]
fn a_new_client_replaces_the_old_one() {
    let mut link = TcpLink::bind_loopback(0, None).unwrap();
    let mut first = connect(&mut link);
    let mut second = TcpStream::connect(link.local_addr()).unwrap();
    assert_eq!(wait(|| link.take_event()), LinkEvent::Disconnected);
    assert_eq!(wait(|| link.take_event()), LinkEvent::Connected);
    let mut b = [0u8; 1];
    assert_eq!(first.read(&mut b).unwrap_or(0), 0);
    second.write_all(&app_frame(b'<', &[5])).unwrap();
    assert_eq!(&wait(|| link.try_recv())[..], &[5]);
    link.try_send(&[6]).unwrap();
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut buf = [0u8; 4];
    second.read_exact(&mut buf).unwrap();
    assert_eq!(buf, [b'>', 1, 0, 6]);
}

#[test]
fn client_hangup_is_reported() {
    let mut link = TcpLink::bind_loopback(0, None).unwrap();
    let c = connect(&mut link);
    drop(c);
    assert_eq!(wait(|| link.take_event()), LinkEvent::Disconnected);
    assert!(!link.is_connected());
}

#[test]
fn memory_link_has_a_32_frame_outbound_queue() {
    assert_eq!(QUEUE_FRAMES, 32);
    let mut l = MemLink::new();
    assert_eq!(l.try_send(&[1]), Ok(()), "not connected: dropped");
    assert!(l.drain_to_app().is_empty());
    l.connect();
    assert_eq!(l.take_event(), Some(LinkEvent::Connected));
    for _ in 0..QUEUE_FRAMES {
        assert!(!l.is_write_busy());
        l.try_send(&[1]).unwrap();
    }
    assert!(l.is_write_busy());
    assert!(l.try_send(&[1]).is_err());
    assert_eq!(l.drain_to_app().len(), QUEUE_FRAMES);
    assert!(!l.is_write_busy());
    assert!(!l.push_from_app(&[]));
    assert!(!l.push_from_app(&[0; 177]));
    assert!(l.push_from_app(&[0; 176]));
    let f: Option<Frame> = l.try_recv();
    assert_eq!(f.map(|f| f.len()), Some(176));
}

#[test]
fn logs_show_opcode_and_length_only() {
    let s = frame_summary(&[0x16, 0xDE, 0xAD, 0xBE, 0xEF]);
    assert_eq!(s, "op=0x16 len=5");
    assert!(!s.to_lowercase().contains("de"));
    assert_eq!(frame_summary(&[]), "len=0");
}

#[test]
fn a_full_inbox_backs_up_instead_of_dropping_frames() {
    let mut link = TcpLink::bind_loopback(0, None).unwrap();
    let mut c = connect(&mut link);
    let total = QUEUE_FRAMES * 3;
    let mut bytes = Vec::new();
    for i in 0..total {
        bytes.extend(app_frame(b'<', &[i as u8, 0xEE]));
    }
    c.write_all(&bytes).unwrap();
    // Let the reader fill the inbox and stall, well past the old 250 ms drop timeout.
    sleep(Duration::from_millis(600));
    let mut got = Vec::new();
    while got.len() < total {
        let f = wait(|| link.try_recv());
        got.push(f[0]);
    }
    let want: Vec<u8> = (0..total).map(|i| i as u8).collect();
    assert_eq!(got, want, "every frame arrives, in order");
    assert!(link.is_connected());
}

#[test]
fn bounce_keeps_the_tcp_client_but_the_role_sees_a_reconnect() {
    let mut link = TcpLink::bind_loopback(0, None).unwrap();
    link.bounce(); // no client: nothing
    assert!(link.take_event().is_none());
    let mut c = connect(&mut link);
    c.write_all(&app_frame(b'<', &[7])).unwrap();
    sleep(Duration::from_millis(100));
    link.bounce();
    assert_eq!(link.take_event(), Some(LinkEvent::Disconnected));
    assert_eq!(link.take_event(), Some(LinkEvent::Connected));
    assert!(link.try_recv().is_none(), "frames of the old boot are gone");
    assert!(link.is_connected());
    c.write_all(&app_frame(b'<', &[8])).unwrap();
    assert_eq!(&wait(|| link.try_recv())[..], &[8]);
}
