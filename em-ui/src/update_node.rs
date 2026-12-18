//! A node with its update flow supplied from outside: [`WithUpdate`] wraps any [`UiNode`] and
//! answers [`UiNode::update_view`] and [`UiNode::update_cmd`] from an [`UpdatePort`], passing
//! everything else to the wrapped node unchanged.
//!
//! The firmware uses it to give the role's UI bridge the platform's update controller without
//! the bridge knowing about it: the port lives in the UI task, so a capability that must stay
//! there (the T-Deck's `UiCap`) never goes into a shared place.
//!
//! Every [`UiNode`] method is forwarded here, the defaulted ones too: a method added to the trait
//! must be added here as well, or the wrapper would answer with the trait's default.

use crate::model::{
    AdvertKind, ChannelSummary, ContactSummary, ConvId, ConvSummary, DisplayPrefs, KeyPrefix,
    Message, MsgDetail, MsgId, NodeEvent, NodeStatus, PacketInfo, Passphrase, Revisions, SendError,
    SetError, SettingId, SettingResult, SettingState, SettingValue, SettingsCommand, SettingsError,
    SettingsLimits, StorageCommand, StorageError, StorageStatus, SystemInfo, UiNode,
};
use crate::update::{UpdateCmd, UpdateErr, UpdateView};

/// The update flow of a [`WithUpdate`] node.
pub trait UpdatePort {
    /// The update view now (see [`UiNode::update_view`]).
    fn view(&self) -> Option<UpdateView>;
    /// Runs a command (see [`UiNode::update_cmd`]).
    ///
    /// # Errors
    ///
    /// Why it was refused.
    fn cmd(&mut self, c: UpdateCmd) -> Result<(), UpdateErr>;
}

/// `node`, with its update flow from `port`.
#[derive(Debug)]
pub struct WithUpdate<N, P> {
    /// The node.
    pub node: N,
    /// The update flow.
    pub port: P,
}

impl<N: UiNode, P: UpdatePort> UiNode for WithUpdate<N, P> {
    fn revisions(&self) -> Revisions {
        self.node.revisions()
    }
    fn status(&self) -> NodeStatus {
        self.node.status()
    }
    fn for_each_conversation(&self, f: &mut dyn FnMut(&ConvSummary)) {
        self.node.for_each_conversation(f);
    }
    fn for_each_contact(&self, f: &mut dyn FnMut(&ContactSummary)) {
        self.node.for_each_contact(f);
    }
    fn for_each_channel(&self, f: &mut dyn FnMut(&ChannelSummary)) {
        self.node.for_each_channel(f);
    }
    fn messages(
        &self,
        conv: ConvId,
        before: Option<MsgId>,
        max: usize,
        f: &mut dyn FnMut(&Message),
    ) -> usize {
        self.node.messages(conv, before, max, f)
    }
    fn message(&self, id: MsgId) -> Option<Message> {
        self.node.message(id)
    }
    fn max_text_bytes(&self, conv: ConvId) -> usize {
        self.node.max_text_bytes(conv)
    }
    fn take_event(&mut self) -> Option<NodeEvent> {
        self.node.take_event()
    }
    fn send_text(&mut self, conv: ConvId, text: &str) -> Result<MsgId, SendError> {
        self.node.send_text(conv, text)
    }
    fn retry(&mut self, id: MsgId) -> Result<(), SendError> {
        self.node.retry(id)
    }
    fn resend(&mut self, id: MsgId) -> Result<(), SendError> {
        self.node.resend(id)
    }
    fn trace(&mut self, id: MsgId) -> Result<(), SendError> {
        self.node.trace(id)
    }
    fn message_detail(&self, id: MsgId) -> Option<MsgDetail> {
        self.node.message_detail(id)
    }
    fn mark_read(&mut self, conv: ConvId) {
        self.node.mark_read(conv);
    }
    fn send_advert(&mut self, kind: AdvertKind) {
        self.node.send_advert(kind);
    }
    fn storage(&self) -> StorageStatus {
        self.node.storage()
    }
    fn storage_command(&mut self, cmd: StorageCommand) -> Result<(), StorageError> {
        self.node.storage_command(cmd)
    }
    fn take_backup_passphrase(&mut self, out: &mut Passphrase) -> bool {
        self.node.take_backup_passphrase(out)
    }
    fn for_each_packet(&self, max: usize, f: &mut dyn FnMut(&PacketInfo)) {
        self.node.for_each_packet(max, f);
    }
    fn settings_limits(&self) -> Option<SettingsLimits> {
        self.node.settings_limits()
    }
    fn settings_command(&mut self, cmd: &SettingsCommand) -> Result<(), SettingsError> {
        self.node.settings_command(cmd)
    }
    fn setting(&self, id: SettingId) -> Option<SettingState> {
        self.node.setting(id)
    }
    fn setting_check(&self, id: SettingId, value: &SettingValue) -> Result<(), SetError> {
        self.node.setting_check(id, value)
    }
    fn setting_set(&mut self, id: SettingId, value: &SettingValue) -> Result<(), SetError> {
        self.node.setting_set(id, value)
    }
    fn setting_list_add(&mut self, id: SettingId, key: KeyPrefix) -> Result<(), SetError> {
        self.node.setting_list_add(id, key)
    }
    fn setting_list_remove(&mut self, id: SettingId, key: KeyPrefix) -> Result<(), SetError> {
        self.node.setting_list_remove(id, key)
    }
    fn take_setting_result(&mut self) -> Option<SettingResult> {
        self.node.take_setting_result()
    }
    fn settings_rev(&self) -> u32 {
        self.node.settings_rev()
    }
    fn restart_pending(&self) -> bool {
        self.node.restart_pending()
    }
    fn display_prefs(&self) -> DisplayPrefs {
        self.node.display_prefs()
    }
    fn system_info(&self) -> Option<SystemInfo> {
        self.node.system_info()
    }
    fn preview_brightness(&mut self, pct: Option<u8>) {
        self.node.preview_brightness(pct);
    }
    fn update_view(&self) -> Option<UpdateView> {
        self.port.view()
    }
    fn update_cmd(&mut self, c: UpdateCmd) -> Result<(), UpdateErr> {
        self.port.cmd(c)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;
    use crate::model::{StorageState, SystemInfo};
    use crate::sim::FakeNode;
    use crate::update::{UpdateState, WebWindow};

    #[derive(Default)]
    struct Port {
        view: Option<UpdateView>,
        cmds: Vec<UpdateCmd>,
    }

    impl UpdatePort for Port {
        fn view(&self) -> Option<UpdateView> {
            self.view.clone()
        }
        fn cmd(&mut self, c: UpdateCmd) -> Result<(), UpdateErr> {
            self.cmds.push(c);
            Err(UpdateErr::Busy)
        }
    }

    #[test]
    fn the_update_flow_comes_from_the_port_and_the_rest_from_the_node() {
        let mut inner = FakeNode::with_update();
        inner.system = Some(SystemInfo::default());
        inner.storage.state = StorageState::Ready;
        let mut view = UpdateView::idle("9.9.9");
        view.state = UpdateState::Verifying;
        let mut n = WithUpdate {
            node: inner,
            port: Port {
                view: Some(view.clone()),
                cmds: Vec::new(),
            },
        };
        // The update flow: the port's, never the node's.
        assert_eq!(n.update_view(), Some(view));
        assert_eq!(
            n.update_cmd(UpdateCmd::WebWindow(true)),
            Err(UpdateErr::Busy)
        );
        assert_eq!(n.port.cmds, [UpdateCmd::WebWindow(true)]);
        assert!(n.node.update_cmds.is_empty());
        assert_eq!(
            n.node.update.as_ref().and_then(|v| v.web.clone()),
            None::<WebWindow>
        );
        // The rest: the node's, defaulted methods included.
        assert_eq!(n.revisions(), n.node.revisions());
        assert_eq!(n.status(), n.node.status());
        assert_eq!(n.system_info(), n.node.system_info());
        assert_eq!(n.storage(), n.node.storage());
        assert_eq!(n.display_prefs(), n.node.display_prefs());
        assert_eq!(n.settings_limits(), n.node.settings_limits());
        assert_eq!(n.settings_rev(), n.node.settings_rev());
        let (mut a, mut b) = (0, 0);
        n.for_each_contact(&mut |_| a += 1);
        n.node.for_each_contact(&mut |_| b += 1);
        assert_eq!(a, b);
    }
}
