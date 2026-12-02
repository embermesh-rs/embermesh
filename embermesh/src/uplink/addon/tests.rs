//! Add-on tests over a recording port and `RamStorage`.

use std::format;
use std::string::String;
use std::vec;
use std::vec::Vec;

use super::*;
use crate::storage::ram::{RamStorage, block_on};
use crate::uplink::{BROKERS_FILE_MAX, LinkState, TlsMode, Transport, UplinkNews, decode_brokers};

type Store = RamStorage<12, 6144>;

const NOW: u32 = 10_000;
const T: u32 = 1_800_000_000;

/// Records everything the add-on hands to the network side.
#[derive(Default)]
struct Port {
    configs: Vec<(UplinkCommon, Vec<BrokerCfg>, Reconnect)>,
    ca: Option<Vec<u8>>,
    published: Vec<(u8, TopicKind, Vec<u8>)>,
    tokens: Vec<(usize, Option<Vec<u8>>)>,
    slots: [SlotState; MAX_BROKERS],
    lost: [u32; MAX_BROKERS],
    news: UplinkNews,
}

impl UplinkPort for Port {
    fn configure(&mut self, common: &UplinkCommon, brokers: &[BrokerCfg], reconnect: Reconnect) {
        self.configs
            .push((common.clone(), brokers.to_vec(), reconnect));
    }
    fn set_ca(&mut self, pem: &[u8]) {
        self.ca = Some(pem.to_vec());
    }
    fn publish(&mut self, targets: u8, topic: TopicKind, payload: &[u8]) -> bool {
        if payload.len() > PUB_PAYLOAD_MAX {
            return false;
        }
        self.published.push((targets, topic, payload.to_vec()));
        true
    }
    fn post_token(&mut self, slot: usize, token: Option<&[u8]>) {
        self.tokens.push((slot, token.map(<[u8]>::to_vec)));
    }
    fn link(&self) -> LinkState {
        LinkState {
            wifi_ready: true,
            mqtt_connected: self.slots.contains(&SlotState::Up),
        }
    }
    fn slot_state(&self, slot: usize) -> SlotState {
        self.slots.get(slot).copied().unwrap_or_default()
    }
    fn take_news(&mut self) -> UplinkNews {
        core::mem::take(&mut self.news)
    }
    fn dropped(&self, slot: usize) -> u32 {
        self.lost.get(slot).copied().unwrap_or(0)
    }
}

fn id() -> LocalIdentity {
    LocalIdentity::from_seed(&[0x42; 32])
}

fn facts() -> StatusFacts<'static> {
    StatusFacts {
        model: "Test Board",
        firmware_version: "1.2.3",
        radio: ModemConfig {
            freq_mhz: 869.618,
            bw_khz: 62.5,
            sf: 7,
            cr: 5,
        },
        repeat: false,
        uptime_secs: 5,
        noise_floor: -110,
        recv_errors: 0,
        epoch: T,
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

/// An add-on loaded from `store` and started.
fn addon_on(store: &mut Store, profile: Profile, cap: usize) -> UplinkAddon<Port> {
    let mut a = UplinkAddon::blank(Port::default(), profile);
    a.set_broker_cap(cap);
    block_on(a.load(store, &id().identity().pub_key, b"Hill Top")).expect("load");
    a.start(NOW);
    a
}

fn addon(cap: usize) -> UplinkAddon<Port> {
    addon_on(&mut Store::new(), Profile::Observer, cap)
}

fn cli(a: &mut UplinkAddon<Port>, line: &str) -> (CliOutcome, String) {
    let mut r = HString::new();
    let o = a.cli(line, &mut r);
    (o, r.as_str().into())
}

fn set_iata(a: &mut UplinkAddon<Port>, iata: &[u8]) {
    let c = a.creds_mut();
    c.mqtt_iata = [0; 8];
    c.mqtt_iata[..iata.len()].copy_from_slice(iata);
}

fn want_token(aud: &str, iat: u32) -> Vec<u8> {
    let mut buf = [0u8; TOKEN_MAX];
    let n = write_token(&mut buf, &id(), aud, iat, iat + TOKEN_TTL_S).expect("fits");
    buf[..n].to_vec()
}

// ---- Tokens -------------------------------------------------------------------------------------

#[test]
fn a_token_needs_a_trusted_clock_and_an_iata_code() {
    let mut a = addon(3);
    set_iata(&mut a, b"BUD");
    // No trusted clock: refused.
    a.port_mut().news.token_wanted = 0b010;
    a.service(NOW, None, &id(), &facts());
    assert_eq!(a.port().tokens, vec![(1, None)]);
    // No IATA code (the topics say XXX): refused, even with a trusted clock.
    set_iata(&mut a, b"");
    a.port_mut().tokens.clear();
    a.port_mut().news.token_wanted = 0b001;
    a.service(NOW, Some(T), &id(), &facts());
    assert_eq!(a.port().tokens, vec![(0, None)]);
    // A code of XXX counts as none.
    set_iata(&mut a, b"XXX");
    a.port_mut().tokens.clear();
    a.port_mut().news.token_wanted = 0b001;
    a.service(NOW, Some(T), &id(), &facts());
    assert_eq!(a.port().tokens, vec![(0, None)]);
    // A zero time is no time.
    set_iata(&mut a, b"BUD");
    a.port_mut().tokens.clear();
    a.port_mut().news.token_wanted = 0b001;
    a.service(NOW, Some(0), &id(), &facts());
    assert_eq!(a.port().tokens, vec![(0, None)]);
}

#[test]
fn the_audience_defaults_to_the_host() {
    let mut a = addon(3);
    set_iata(&mut a, b"BUD");
    a.creds_mut().mqtt_host[..9].copy_from_slice(b"main.test");
    cli(&mut a, "set mqtt2.host two.test");
    cli(&mut a, "set mqtt1.host one.test");
    cli(&mut a, "set mqtt1.audience aud.one");
    a.port_mut().news.token_wanted = 0b111;
    a.service(NOW, Some(T), &id(), &facts());
    let t = &a.port().tokens;
    assert_eq!(t.len(), 3);
    assert_eq!(t[0], (0, Some(want_token("main.test", T))));
    assert_eq!(t[1], (1, Some(want_token("aud.one", T))));
    assert_eq!(t[2], (2, Some(want_token("two.test", T))));
    // Broker 0's audience comes from its extras.
    cli(&mut a, "set mqtt.audience aud.zero");
    a.port_mut().tokens.clear();
    a.port_mut().news.token_wanted = 0b001;
    a.service(NOW, Some(T + 9), &id(), &facts());
    assert_eq!(a.port().tokens[0], (0, Some(want_token("aud.zero", T + 9))));
}

#[test]
fn a_time_reading_in_the_news_is_trusted_at_once() {
    let mut a = addon(3);
    set_iata(&mut a, b"BUD");
    a.creds_mut().mqtt_host[..1].copy_from_slice(b"h");
    let sample = SntpSample {
        unix_secs: T,
        at_ms: NOW - 3_000,
    };
    a.port_mut().news = UplinkNews {
        connected: 0,
        token_wanted: 1,
        sntp: Some(sample),
    };
    let (got, _) = a.service(NOW, None, &id(), &facts());
    assert_eq!(got, Some(sample));
    assert_eq!(a.port().tokens, vec![(0, Some(want_token("h", T + 3)))]);
}

#[test]
fn slots_over_the_cap_get_no_token() {
    let mut a = addon(2);
    set_iata(&mut a, b"BUD");
    a.port_mut().news.token_wanted = 0b100;
    a.service(NOW, Some(T), &id(), &facts());
    assert_eq!(a.port().tokens, vec![(2, None)]);
}

// ---- Publishing ---------------------------------------------------------------------------------

#[test]
fn a_new_session_gets_its_own_status_and_self_advert() {
    let mut a = addon(3);
    a.creds_mut().lat_e6 = 47_000_000;
    a.creds_mut().lon_e6 = 19_000_000;
    a.port_mut().slots[0] = SlotState::Up;
    a.port_mut().slots[2] = SlotState::Up;
    a.port_mut().news.connected = 0b100;
    a.service(NOW, Some(T), &id(), &facts());
    let p = &a.port().published;
    assert_eq!(p.len(), 2);
    assert_eq!((p[0].0, p[0].1), (0b100, TopicKind::Status));
    let status = String::from_utf8(p[0].2.clone()).unwrap();
    assert!(status.contains("\"origin\":\"Hill Top\""), "{status}");
    assert!(status.contains("\"repeat\":\"off\""), "{status}");
    assert!(status.contains("\"model\":\"Test Board\""), "{status}");
    assert_eq!((p[1].0, p[1].1), (0b100, TopicKind::Packets));
    let advert = String::from_utf8(p[1].2.clone()).unwrap();
    assert!(advert.contains("\"packet_type\":\"4\""), "{advert}");
    // Nothing more until the status timer.
    let (_, next) = a.service(NOW + 1, Some(T), &id(), &facts());
    assert_eq!(a.port().published.len(), 2);
    assert_eq!(next, Some(NOW + STATUS_PERIOD_MS));
}

#[test]
fn a_session_that_is_down_again_gets_nothing() {
    let mut a = addon(3);
    a.port_mut().news.connected = 0b010;
    // Slot 1 went down before the role looked.
    a.service(NOW, Some(T), &id(), &facts());
    assert!(a.port().published.is_empty());
    // And nothing is left pending.
    a.port_mut().slots[1] = SlotState::Up;
    a.service(NOW + RETRY_MS, Some(T), &id(), &facts());
    assert!(a.port().published.is_empty());
}

#[test]
fn the_status_timer_goes_to_the_brokers_that_are_up() {
    let mut a = addon(3);
    a.service(NOW + STATUS_PERIOD_MS, None, &id(), &facts());
    assert!(a.port().published.is_empty(), "nothing up: skipped");
    a.port_mut().slots[1] = SlotState::Up;
    a.port_mut().slots[2] = SlotState::Up;
    // A slot over the cap is not counted even if it reports up.
    a.port_mut().slots[4] = SlotState::Up;
    let (_, next) = a.service(NOW + 2 * STATUS_PERIOD_MS, None, &id(), &facts());
    let p = &a.port().published;
    assert_eq!(p.len(), 1);
    assert_eq!((p[0].0, p[0].1), (0b110, TopicKind::Status));
    assert_eq!(next, Some(NOW + 3 * STATUS_PERIOD_MS));
}

#[test]
fn the_repeat_flag_reaches_the_status() {
    let mut a = addon(3);
    a.port_mut().slots[0] = SlotState::Up;
    let f = StatusFacts {
        repeat: true,
        ..facts()
    };
    assert_eq!(a.publish_status(TARGETS_ALL, T, &f), Publish::Queued);
    let s = String::from_utf8(a.port().published[0].2.clone()).unwrap();
    assert!(s.contains("\"repeat\":\"on\""), "{s}");
}

#[test]
fn the_node_profile_follows_the_enable_bit_and_the_link() {
    let mut store = Store::new();
    let mut a = addon_on(&mut store, Profile::Node, 3);
    // Off: not configured, nothing done.
    assert!(!a.enabled());
    assert!(a.port().configs.is_empty());
    a.port_mut().news.token_wanted = 1;
    assert_eq!(a.service(NOW, Some(T), &id(), &facts()), (None, None));
    assert!(a.port().tokens.is_empty());
    let mut frame = vec![0x11, 0x00];
    frame.extend_from_slice(&[0xAB; 40]);
    let mut pkt = Packet::default();
    pkt.read_from(&frame).expect("frame");
    a.on_rx_raw(5.0, -90.0, &frame);
    a.on_rx(&pkt, 0.5, T);
    assert!(a.port().published.is_empty());
    // On, but no broker up: still nothing.
    a.creds_mut().reserved = 1;
    assert!(a.enabled());
    a.on_rx(&pkt, 0.5, T);
    assert!(a.port().published.is_empty());
    // A broker up: published to all.
    a.port_mut().slots[1] = SlotState::Up;
    a.on_rx(&pkt, 0.5, T);
    assert_eq!(a.port().published.len(), 1);
    assert_eq!(a.port().published[0].0, TARGETS_ALL);
    // The observer publishes with no broker up (the queue holds it until one connects).
    let mut o = addon(3);
    o.on_rx_raw(5.0, -90.0, &frame);
    o.on_rx(&pkt, 0.5, T);
    assert_eq!(o.port().published.len(), 1);
    let j = String::from_utf8(o.port().published[0].2.clone()).unwrap();
    assert!(j.contains(&format!("\"raw\":\"{}\"", hex(&frame))), "{j}");
    assert!(j.contains("\"RSSI\":\"-90\",\"score\":\"500\""), "{j}");
}

// ---- Configuration ------------------------------------------------------------------------------

#[test]
fn start_hands_over_the_main_broker_and_the_slots_under_the_cap() {
    let mut store = Store::new();
    let mut c = ObserverCreds::defaults();
    c.mqtt_host[..9].copy_from_slice(b"main.test");
    c.mqtt_user[..2].copy_from_slice(b"us");
    c.mqtt_tls = 2;
    store.put(CREDS_PATH, &c.to_bytes()[..]).unwrap();
    let a = addon_on(&mut store, Profile::Observer, 3);
    let p = a.port();
    assert_eq!(p.ca.as_deref(), Some(&[][..]));
    assert_eq!(p.configs.len(), 1);
    let (common, brokers, rc) = &p.configs[0];
    assert_eq!(*rc, Reconnect::Wifi);
    assert_eq!(brokers.len(), 3);
    let b0 = &brokers[0];
    assert!(b0.enabled);
    assert_eq!(b0.host_str(), "main.test");
    assert_eq!(ObserverCreds::field_str(&b0.user), "us");
    assert_eq!((b0.transport, b0.verify_ca), (Transport::Tls, true));
    assert_eq!((b0.port, b0.auth), (8883, Auth::Password));
    assert!(!brokers[1].enabled && !brokers[2].enabled);
    let key = hex(&id().identity().pub_key);
    assert_eq!(common.key_user, format!("v1_{key}").as_str());
    assert_eq!(common.client_id, format!("Hill Top-{}", &key[..8]).as_str());
    assert_eq!(
        common.packets_topic,
        format!("meshcore/XXX/{key}/packets").as_str()
    );
    // The stored extras of slot 0 are not the creds-filled copy.
    assert_eq!(a.brokers()[0].host[0], 0);
}

#[test]
fn a_cli_change_reconfigures_and_asks_for_a_save() {
    let mut a = addon(3);
    let before = a.port().configs.len();
    assert_eq!(
        cli(&mut a, "set mqtt1.enable on"),
        (
            CliOutcome::Done { save: true },
            "mqtt1.enable=on (reconnecting)".into()
        )
    );
    assert_eq!(a.port().configs.len(), before + 1);
    let (_, brokers, rc) = a.port().configs.last().unwrap();
    assert_eq!(*rc, Reconnect::Mqtt);
    assert!(brokers[1].enabled);
    assert_eq!(brokers[1].port, 1883);
    // A read changes nothing.
    assert_eq!(
        cli(&mut a, "get mqtt1.enable"),
        (CliOutcome::Done { save: false }, "on".into())
    );
    assert_eq!(a.port().configs.len(), before + 1);
    // ZephCore's own keys are the role's.
    assert_eq!(cli(&mut a, "set mqtt.host x").0, CliOutcome::NotMine);
    assert_eq!(cli(&mut a, "get mqtt.status").0, CliOutcome::NotMine);
    assert_eq!(cli(&mut a, "help").0, CliOutcome::NotMine);
}

#[test]
fn slots_over_the_board_cap_are_refused() {
    let mut a = addon(DEFAULT_BROKER_CAP);
    assert_eq!(a.broker_cap(), 3);
    let before = a.port().configs.len();
    assert_eq!(
        cli(&mut a, "set mqtt3.host h"),
        (
            CliOutcome::Done { save: false },
            "ERR broker limit 3".into()
        )
    );
    assert_eq!(cli(&mut a, "get mqtt5.status").1, "ERR broker limit 3");
    assert_eq!(a.port().configs.len(), before);
    let mut a = addon(MAX_BROKERS);
    assert_eq!(
        cli(&mut a, "set mqtt5.host h").1,
        "mqtt5.host=h (reconnecting)"
    );
    assert_eq!(cli(&mut a, "set mqtt6.host h").1, "ERR broker limit 6");
    assert_eq!(a.port().configs.last().unwrap().1.len(), MAX_BROKERS);
    a.set_broker_cap(0);
    assert_eq!(a.broker_cap(), 1);
    a.set_broker_cap(100);
    assert_eq!(a.broker_cap(), MAX_BROKERS);
}

#[test]
fn status_shows_the_slot_state_and_its_losses() {
    let mut a = addon(3);
    a.port_mut().slots[1] = SlotState::Refused(5);
    a.port_mut().lost[1] = 12;
    assert_eq!(cli(&mut a, "get mqtt1.status").1, "refused 5 dropped=12");
    a.port_mut().slots[0] = SlotState::Up;
    assert_eq!(cli(&mut a, "get mqtt0.status").1, "up dropped=0");
}

// ---- Persistence --------------------------------------------------------------------------------

#[test]
fn brokers_round_trip_through_the_cli_save_and_load() {
    let mut store = Store::new();
    let mut a = addon_on(&mut store, Profile::Observer, 6);
    for line in [
        "set mqtt1.host one.test",
        "set mqtt1.transport wss",
        "set mqtt1.auth token",
        "set mqtt1.audience aud.one",
        "set mqtt1.path /ws",
        "set mqtt1.verify on",
        "set mqtt1.enable on",
        "set mqtt4.host four.test",
        "set mqtt4.port 1884",
        "set mqtt4.auth password",
        "set mqtt4.user u4",
        "set mqtt4.password p4-secret",
        "set mqtt.transport ws",
        "set mqtt.auth none",
    ] {
        assert_eq!(
            cli(&mut a, line).0,
            CliOutcome::Done { save: true },
            "{line}"
        );
    }
    block_on(a.save(&mut store)).expect("save");
    let file = store.get(BROKERS_PATH).expect("brokers file").to_vec();
    assert_eq!(file.len(), BROKERS_FILE_MAX);
    assert_eq!(&file[..8], b"EMUB\x01\x06\0\0");
    let mut decoded = core::array::from_fn(|_| BrokerCfg::BLANK);
    assert_eq!(decode_brokers(&file, &mut decoded), MAX_BROKERS);
    assert_eq!(decoded[1].host_str(), "one.test");
    // The main broker's TLS byte went to 0 with `ws`; its record keeps the WebSocket part.
    assert_eq!(store.get(CREDS_PATH).unwrap()[258], 0);
    assert_eq!(decoded[0].transport, Transport::Ws);

    let b = addon_on(&mut store, Profile::Observer, 6);
    let (x, y) = (a.brokers(), b.brokers());
    for i in 0..MAX_BROKERS {
        assert_eq!(format!("{:?}", x[i]), format!("{:?}", y[i]), "slot {i}");
        assert_eq!(x[i].password, y[i].password, "slot {i}");
    }
    let s1 = &y[1];
    assert!(s1.enabled && s1.verify_ca);
    assert_eq!(
        (s1.transport, s1.auth, s1.port),
        (Transport::Wss, Auth::Token, 443)
    );
    assert_eq!((s1.audience_str(), s1.ws_path_str()), ("aud.one", "/ws"));
    assert_eq!(ObserverCreds::field_str(&y[4].password), "p4-secret");
    assert_eq!(b.creds().tls_mode(), TlsMode::Plain);
    // The loaded slots are handed over at start.
    let (_, brokers, _) = &b.port().configs[0];
    assert_eq!(brokers[0].transport, Transport::Ws);
    assert_eq!(brokers[0].auth, Auth::None);
    assert!(brokers[1].enabled);
}

#[test]
fn a_zephcore_creds_file_is_kept_byte_for_byte() {
    // A file as ZephCore writes it: every byte set, the reserved byte and position included.
    let mut img = [0u8; CREDS_LEN];
    for (i, v) in img.iter_mut().enumerate() {
        *v = (i % 97) as u8 + 1;
    }
    img[CREDS_LEN - 8..].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let mut store = Store::new();
    store.put(CREDS_PATH, &img).unwrap();
    let mut a = addon_on(&mut store, Profile::Observer, 3);
    assert_eq!(*a.creds().to_bytes(), img);
    block_on(a.save(&mut store)).expect("save");
    assert_eq!(store.get(CREDS_PATH).unwrap(), &img[..]);
    // No extra setting changed: ZephCore's volume gains no new file.
    assert!(store.get(BROKERS_PATH).is_none());
    // An extra slot writes the extras file and leaves the creds file alone.
    cli(&mut a, "set mqtt1.host x");
    block_on(a.save(&mut store)).expect("save");
    assert_eq!(store.get(CREDS_PATH).unwrap(), &img[..]);
    assert!(store.get(BROKERS_PATH).is_some());
    // A long file is read from its first 404 bytes, as ZephCore reads it.
    let mut long = img.to_vec();
    long.extend_from_slice(&[0xEE; 20]);
    let mut store = Store::new();
    store.put(CREDS_PATH, &long).unwrap();
    let a = addon_on(&mut store, Profile::Observer, 3);
    assert_eq!(*a.creds().to_bytes(), img);
    // A short or missing file gives ZephCore's defaults.
    let mut store = Store::new();
    store.put(CREDS_PATH, &img[..CREDS_LEN - 1]).unwrap();
    let a = addon_on(&mut store, Profile::Observer, 3);
    assert_eq!(*a.creds().to_bytes(), *ObserverCreds::defaults().to_bytes());
}

#[test]
fn a_bad_brokers_file_reads_as_missing() {
    let mut store = Store::new();
    store.put(BROKERS_PATH, b"JUNKJUNKJUNK").unwrap();
    let a = addon_on(&mut store, Profile::Observer, 3);
    assert!(a.brokers()[0].enabled);
    assert_eq!(a.brokers()[0].auth, Auth::Password);
    assert!(!a.brokers()[1].enabled);
    // A record cut short is not read.
    let mut file = [0u8; BROKERS_HEADER_LEN + BROKER_REC_LEN];
    let mut one = BrokerCfg::BLANK;
    one.enabled = true;
    crate::uplink::encode_brokers(&[BROKER0_DEFAULT, one], &mut file[..]);
    let mut store = Store::new();
    store.put(BROKERS_PATH, &file[..file.len() - 1]).unwrap();
    let a = addon_on(&mut store, Profile::Observer, 3);
    assert!(!a.brokers()[1].enabled);
}

/// A store whose reads of one path fail with a device error.
struct FailRead {
    inner: Store,
    path: &'static str,
}

impl Storage for FailRead {
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        if path == self.path {
            return Err(StoreError::Io);
        }
        self.inner.read(path, offset, buf).await
    }
    async fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        self.inner.len(path).await
    }
    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        self.inner.write_atomic(path, src).await
    }
    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        self.inner.write_in_place(path, src).await
    }
    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        self.inner.write_at(path, offset, data).await
    }
    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        self.inner.remove(path).await
    }
    async fn format(&mut self) -> Result<(), StoreError> {
        self.inner.format().await
    }
}

#[test]
fn an_unreadable_brokers_file_is_never_overwritten() {
    let mut inner = Store::new();
    inner.put(BROKERS_PATH, b"precious").unwrap();
    let mut st = FailRead {
        inner,
        path: BROKERS_PATH,
    };
    let mut a = UplinkAddon::blank(Port::default(), Profile::Observer);
    assert_eq!(
        block_on(a.load(&mut st, &[7; 32], b"n")),
        Err(StoreError::Io)
    );
    a.start(NOW);
    // Still configured, with the defaults.
    assert_eq!(a.port().configs.len(), 1);
    cli(&mut a, "set mqtt1.host x");
    assert_eq!(block_on(a.save(&mut st)), Err(StoreError::Io));
    assert_eq!(st.inner.get(BROKERS_PATH).unwrap(), b"precious");
    // The creds file was written all the same.
    assert!(st.inner.get(CREDS_PATH).is_some());
}

#[test]
fn an_unreadable_creds_file_is_never_overwritten() {
    let mut inner = Store::new();
    inner.put(CREDS_PATH, b"precious").unwrap();
    let mut st = FailRead {
        inner,
        path: CREDS_PATH,
    };
    let mut a = UplinkAddon::blank(Port::default(), Profile::Observer);
    assert_eq!(
        block_on(a.load(&mut st, &[7; 32], b"n")),
        Err(StoreError::Io)
    );
    assert_eq!(*a.creds().to_bytes(), *ObserverCreds::defaults().to_bytes());
    assert_eq!(block_on(a.save(&mut st)), Err(StoreError::Io));
    assert_eq!(st.inner.get(CREDS_PATH).unwrap(), b"precious");
}

// ---- Secrets ------------------------------------------------------------------------------------

#[test]
fn secrets_never_show() {
    let mut a = addon(3);
    a.creds_mut().mqtt_password[..8].copy_from_slice(b"mainPass");
    a.creds_mut().wifi_psk[..7].copy_from_slice(b"wifiPsk");
    let (_, r) = cli(&mut a, "set mqtt1.password slotPass");
    assert_eq!(r, "mqtt1.password=*** (saved, reconnecting)");
    let (_, r) = cli(&mut a, "get mqtt1.password");
    assert_eq!(r, "***");
    let dbg = format!("{a:?}");
    for s in ["mainPass", "wifiPsk", "slotPass"] {
        assert!(!dbg.contains(s), "{s} in {dbg}");
    }
    // Every reply to every get of slot 1.
    for k in [
        "enable",
        "host",
        "port",
        "transport",
        "verify",
        "auth",
        "user",
        "password",
        "audience",
        "path",
        "status",
    ] {
        let (_, r) = cli(&mut a, &format!("get mqtt1.{k}"));
        assert!(!r.contains("slotPass"), "{k}: {r}");
    }
}

#[test]
fn the_broker_file_source_yields_whole_records_in_any_chunks() {
    let brokers: [BrokerCfg; 2] = [BROKER0_DEFAULT, BrokerCfg::BLANK];
    for chunk in [1usize, 7, 64, 1000] {
        let mut src = BrokerFile {
            brokers: &brokers,
            next: 0,
            buf: Zeroizing::new([0; BROKER_REC_LEN]),
            pos: 0,
            len: 0,
        };
        let mut out = Vec::new();
        let mut buf = vec![0u8; chunk];
        loop {
            let n = src.next_chunk(&mut buf);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        let mut want = [0u8; BROKERS_HEADER_LEN + 2 * BROKER_REC_LEN];
        crate::uplink::encode_brokers(&brokers, &mut want);
        assert_eq!(out, want, "chunk {chunk}");
    }
}

#[test]
fn no_uplink_is_zero_sized_and_inert() {
    assert_eq!(core::mem::size_of::<NoUplink>(), 0);
    let mut n = NoUplink;
    let mut reply = HString::new();
    assert_eq!(n.cli("uplink.enable on", &mut reply), CliOutcome::NotMine);
    assert!(reply.is_empty());
    assert!(!n.enabled());
    n.on_rx_raw(0.0, 0.0, &[1, 2]);
    assert_eq!(n.service(0, Some(T), &id(), &facts()), (None, None));
    let mut st = Store::new();
    assert_eq!(block_on(n.load(&mut st, &[0; 32], b"")), Ok(()));
    assert_eq!(block_on(n.save(&mut st)), Ok(()));
}
