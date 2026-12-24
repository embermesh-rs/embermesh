//! A recording [`UplinkPort`] for tests of the add-on and of the roles that embed it.

use std::vec::Vec;

use super::{
    BrokerCfg, HeapStats, LinkState, MAX_BROKERS, PUB_PAYLOAD_MAX, Reconnect, SlotState, TopicKind,
    UplinkCommon, UplinkNews, UplinkPort,
};

/// Records everything the add-on hands to the network side; tests set the slot states and
/// the news it reports.
#[derive(Default)]
pub(crate) struct Port {
    pub(crate) configs: Vec<(UplinkCommon, Vec<BrokerCfg>, Reconnect)>,
    pub(crate) ca: Option<Vec<u8>>,
    pub(crate) published: Vec<(u8, TopicKind, Vec<u8>)>,
    pub(crate) tokens: Vec<(usize, Option<Vec<u8>>)>,
    pub(crate) slots: [SlotState; MAX_BROKERS],
    pub(crate) lost: [u32; MAX_BROKERS],
    pub(crate) news: UplinkNews,
    pub(crate) heap: Option<HeapStats>,
    /// What the role last asked for ([`UplinkPort::want_time`]).
    pub(crate) time_wanted: bool,
}

impl core::fmt::Debug for Port {
    /// Only the counts: the configuration holds secrets.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Port")
            .field("configs", &self.configs.len())
            .field("published", &self.published.len())
            .field("tokens", &self.tokens.len())
            .finish_non_exhaustive()
    }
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
    fn want_time(&mut self, wanted: bool) {
        self.time_wanted = wanted;
    }
    fn overruns(&self, slot: usize) -> u32 {
        self.lost.get(slot).copied().unwrap_or(0)
    }
    fn heap(&self) -> Option<HeapStats> {
        self.heap
    }
}
