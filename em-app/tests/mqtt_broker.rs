//! The MQTT codec against a real broker (plain TCP).
//!
//! Ignored by default. Run with a broker address, for example a local Mosquitto:
//!
//! ```sh
//! EMBERMESH_MQTT_TEST_BROKER=127.0.0.1:1883 cargo test -p em-app --test mqtt_broker -- --ignored
//! ```
//!
//! `EMBERMESH_MQTT_TEST_USER` and `EMBERMESH_MQTT_TEST_PASSWORD` add credentials. The test
//! publishes only under `embermesh-test/`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use em_app::uplink::mqtt::{
    CONNACK_ACCEPTED, Connect, DISCONNECT, Decoder, PINGREQ, Packet, Will, encode_connect,
    encode_publish,
};

/// Reads until the decoder yields a packet.
fn next_packet(s: &mut TcpStream, d: &mut Decoder) -> Packet {
    let mut b = [0u8; 1];
    loop {
        let n = s.read(&mut b).expect("broker read");
        assert_eq!(n, 1, "broker closed the connection");
        match d.push(b[0]).expect("broker bytes decode") {
            Some(Packet::Skipped { .. }) | None => {}
            Some(p) => return p,
        }
    }
}

#[test]
#[ignore = "needs EMBERMESH_MQTT_TEST_BROKER=host:port"]
fn session_against_a_real_broker() {
    let addr = std::env::var("EMBERMESH_MQTT_TEST_BROKER")
        .expect("set EMBERMESH_MQTT_TEST_BROKER=host:port");
    let user = std::env::var("EMBERMESH_MQTT_TEST_USER").ok();
    let password = std::env::var("EMBERMESH_MQTT_TEST_PASSWORD").ok();
    let mut s = TcpStream::connect(&addr).expect("connect to the broker");
    s.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let status = "embermesh-test/status";
    let mut tx = [0u8; 1280];
    let n = encode_connect(
        &mut tx,
        &Connect {
            client_id: "embermesh-codec-test",
            keepalive_secs: 60,
            clean_session: true,
            will: Some(Will {
                topic: status,
                payload: br#"{"status":"offline"}"#,
                retain: true,
            }),
            user: user.as_deref(),
            password: password.as_deref().map(str::as_bytes),
        },
    )
    .expect("encode CONNECT");
    s.write_all(&tx[..n]).expect("send CONNECT");
    let mut d = Decoder::new();
    assert_eq!(
        next_packet(&mut s, &mut d),
        Packet::ConnAck {
            session_present: false,
            code: CONNACK_ACCEPTED
        }
    );
    let n = encode_publish(&mut tx, status, br#"{"status":"online"}"#, true).expect("encode");
    s.write_all(&tx[..n]).expect("publish online");
    let n =
        encode_publish(&mut tx, "embermesh-test/packets", &[b'x'; 1024], false).expect("encode");
    s.write_all(&tx[..n]).expect("publish packet");
    s.write_all(&PINGREQ).expect("ping");
    assert_eq!(next_packet(&mut s, &mut d), Packet::PingResp);
    let n = encode_publish(&mut tx, status, br#"{"status":"offline"}"#, true).expect("encode");
    s.write_all(&tx[..n]).expect("publish offline");
    s.write_all(&DISCONNECT).expect("disconnect");
    // The broker closes the connection after DISCONNECT.
    let mut b = [0u8; 1];
    assert_eq!(s.read(&mut b).unwrap_or(0), 0);
}
