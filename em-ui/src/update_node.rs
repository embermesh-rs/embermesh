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
//!
//! With feature `apps`, the port can also answer for the apps on the card ([`UpdatePort::apps`]).
//! One that does not leaves them to the wrapped node.

use crate::model::{
    AdvertKind, ChannelSummary, ContactSummary, ConvId, ConvSummary, DisplayPrefs, FolderList,
    KeyPrefix, Message, MsgDetail, MsgId, NodeEvent, NodeStatus, PacketInfo, Passphrase, Revisions,
    SendError, SetError, SettingId, SettingResult, SettingState, SettingValue, SettingsCommand,
    SettingsError, SettingsLimits, StorageCommand, StorageError, StorageStatus, SystemInfo, UiNode,
};
#[cfg(feature = "apps")]
use crate::model::{
    AllowedApp, AppCmd, AppCmdErr, AppResult, CardApp, CardState, Opening, SendTarget, SetOutcome,
};
use crate::update::{UpdateCmd, UpdateErr, UpdateView};

/// The apps on the card of a [`WithUpdate`] node: the methods of [`UiNode`] with these names.
#[cfg(feature = "apps")]
pub trait AppPort {
    /// See [`UiNode::card_apps`].
    fn card_apps(&self) -> Option<(u32, CardState)>;
    /// See [`UiNode::for_each_card_app`].
    fn for_each_card_app(&self, f: &mut dyn FnMut(&CardApp));
    /// See [`UiNode::for_each_allowed_app`].
    fn for_each_allowed_app(&self, f: &mut dyn FnMut(&AllowedApp));
    /// See [`UiNode::opening`].
    fn opening(&self) -> Opening;
    /// See [`UiNode::app_cmd`].
    ///
    /// # Errors
    ///
    /// Why it was refused.
    fn app_cmd(&mut self, c: AppCmd) -> Result<(), AppCmdErr>;
    /// See [`UiNode::take_app_result`].
    fn take_app_result(&mut self) -> Option<AppResult>;
    /// The setting [`SettingId::AppVolume`]. `None` (the default): this port has no sound, and the
    /// setting is the node's.
    fn volume(&self) -> Option<SettingState> {
        None
    }
    /// Changes it, to a value that its descriptor accepts; see [`UiNode::setting_set`].
    ///
    /// # Errors
    ///
    /// Why it was refused.
    fn set_volume(&mut self, _value: &SettingValue) -> Result<(), SetError> {
        Err(SetError::Unavailable)
    }
    /// What came of that, once; see [`UiNode::take_setting_result`].
    fn take_volume_result(&mut self) -> Option<Result<SetOutcome, SetError>> {
        None
    }
    /// Moves up whenever the volume may have changed.
    fn volume_rev(&self) -> u32 {
        0
    }
}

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
    /// The apps on the card, if this port has them instead of the node.
    #[cfg(feature = "apps")]
    fn apps(&self) -> Option<&dyn AppPort> {
        None
    }
    /// The same, for the methods that change something.
    #[cfg(feature = "apps")]
    fn apps_mut(&mut self) -> Option<&mut dyn AppPort> {
        None
    }
}

/// `node`, with its update flow from `port`.
#[derive(Debug)]
pub struct WithUpdate<N, P> {
    /// The node.
    pub node: N,
    /// The update flow.
    pub port: P,
}

#[cfg(feature = "apps")]
impl<N, P: UpdatePort> WithUpdate<N, P> {
    /// The volume of apps, when `id` is that and the port has it.
    fn volume(&self, id: SettingId) -> Option<SettingState> {
        if id != SettingId::AppVolume {
            return None;
        }
        self.port.apps()?.volume()
    }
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
        #[cfg(feature = "apps")]
        if let Some(volume) = self.volume(id) {
            return Some(volume);
        }
        self.node.setting(id)
    }
    fn setting_check(&self, id: SettingId, value: &SettingValue) -> Result<(), SetError> {
        #[cfg(feature = "apps")]
        if let Some(volume) = self.volume(id) {
            return volume.desc.check(value);
        }
        self.node.setting_check(id, value)
    }
    fn setting_set(&mut self, id: SettingId, value: &SettingValue) -> Result<(), SetError> {
        #[cfg(feature = "apps")]
        if let Some(volume) = self.volume(id) {
            volume.desc.check(value)?;
            return match self.port.apps_mut() {
                Some(p) => p.set_volume(value),
                None => Err(SetError::Unavailable),
            };
        }
        self.node.setting_set(id, value)
    }
    fn setting_list_add(&mut self, id: SettingId, key: KeyPrefix) -> Result<(), SetError> {
        self.node.setting_list_add(id, key)
    }
    fn setting_list_remove(&mut self, id: SettingId, key: KeyPrefix) -> Result<(), SetError> {
        self.node.setting_list_remove(id, key)
    }
    fn take_setting_result(&mut self) -> Option<SettingResult> {
        #[cfg(feature = "apps")]
        if let Some(result) = self.port.apps_mut().and_then(|p| p.take_volume_result()) {
            let id = SettingId::AppVolume;
            return Some(SettingResult { id, result });
        }
        self.node.take_setting_result()
    }
    fn take_folder(&mut self) -> Option<FolderList> {
        self.node.take_folder()
    }
    fn settings_rev(&self) -> u32 {
        // Neither goes back, so the sum moves with each.
        #[cfg(feature = "apps")]
        if let Some(p) = self.port.apps() {
            return self.node.settings_rev().wrapping_add(p.volume_rev());
        }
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
    #[cfg(feature = "apps")]
    fn card_apps(&self) -> Option<(u32, CardState)> {
        match self.port.apps() {
            Some(p) => p.card_apps(),
            None => self.node.card_apps(),
        }
    }
    #[cfg(feature = "apps")]
    fn for_each_card_app(&self, f: &mut dyn FnMut(&CardApp)) {
        match self.port.apps() {
            Some(p) => p.for_each_card_app(f),
            None => self.node.for_each_card_app(f),
        }
    }
    #[cfg(feature = "apps")]
    fn for_each_allowed_app(&self, f: &mut dyn FnMut(&AllowedApp)) {
        match self.port.apps() {
            Some(p) => p.for_each_allowed_app(f),
            None => self.node.for_each_allowed_app(f),
        }
    }
    #[cfg(feature = "apps")]
    fn opening(&self) -> Opening {
        match self.port.apps() {
            Some(p) => p.opening(),
            None => self.node.opening(),
        }
    }
    #[cfg(feature = "apps")]
    fn app_cmd(&mut self, c: AppCmd) -> Result<(), AppCmdErr> {
        match self.port.apps_mut() {
            Some(p) => p.app_cmd(c),
            None => self.node.app_cmd(c),
        }
    }
    #[cfg(feature = "apps")]
    fn take_app_result(&mut self) -> Option<AppResult> {
        match self.port.apps_mut() {
            Some(p) => p.take_app_result(),
            None => self.node.take_app_result(),
        }
    }
    #[cfg(feature = "apps")]
    fn send_target(&self, conv: ConvId) -> Option<SendTarget> {
        self.node.send_target(conv)
    }
    #[cfg(feature = "apps")]
    fn send_bound(&mut self, to: &SendTarget, text: &str) -> Result<MsgId, SendError> {
        self.node.send_bound(to, text)
    }
    #[cfg(feature = "apps")]
    fn message_range(&self) -> Option<(MsgId, MsgId)> {
        self.node.message_range()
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

    #[cfg(feature = "apps")]
    struct Apps(Vec<AppCmd>);

    #[cfg(feature = "apps")]
    impl AppPort for Apps {
        fn card_apps(&self) -> Option<(u32, CardState)> {
            Some((77, CardState::NoCard))
        }
        fn for_each_card_app(&self, _f: &mut dyn FnMut(&CardApp)) {}
        fn for_each_allowed_app(&self, _f: &mut dyn FnMut(&AllowedApp)) {}
        fn opening(&self) -> Opening {
            Opening::Saving
        }
        fn app_cmd(&mut self, c: AppCmd) -> Result<(), AppCmdErr> {
            self.0.push(c);
            Err(AppCmdErr::Busy)
        }
        fn take_app_result(&mut self) -> Option<AppResult> {
            None
        }
    }

    #[cfg(feature = "apps")]
    struct AppsToo(Apps);

    /// Apps with a volume, and nothing else.
    #[cfg(feature = "apps")]
    #[derive(Default)]
    struct Loud {
        level: i32,
        set: Vec<SettingValue>,
        rev: u32,
        mute: bool,
    }

    #[cfg(feature = "apps")]
    impl AppPort for Loud {
        fn card_apps(&self) -> Option<(u32, CardState)> {
            None
        }
        fn for_each_card_app(&self, _f: &mut dyn FnMut(&CardApp)) {}
        fn for_each_allowed_app(&self, _f: &mut dyn FnMut(&AllowedApp)) {}
        fn opening(&self) -> Opening {
            Opening::None
        }
        fn app_cmd(&mut self, _c: AppCmd) -> Result<(), AppCmdErr> {
            Err(AppCmdErr::Unsupported)
        }
        fn take_app_result(&mut self) -> Option<AppResult> {
            None
        }
        fn volume(&self) -> Option<SettingState> {
            (!self.mute).then(|| SettingState {
                desc: SettingId::AppVolume.base_desc(),
                value: SettingValue::Int(self.level),
                pending: None,
            })
        }
        fn set_volume(&mut self, value: &SettingValue) -> Result<(), SetError> {
            self.set.push(value.clone());
            self.rev += 1;
            Ok(())
        }
        fn take_volume_result(&mut self) -> Option<Result<SetOutcome, SetError>> {
            let Some(SettingValue::Int(level)) = self.set.last() else {
                return None;
            };
            (core::mem::replace(&mut self.level, *level) != *level)
                .then_some(Ok(SetOutcome::Applied))
        }
        fn volume_rev(&self) -> u32 {
            self.rev
        }
    }

    #[cfg(feature = "apps")]
    impl UpdatePort for Loud {
        fn view(&self) -> Option<UpdateView> {
            None
        }
        fn cmd(&mut self, _c: UpdateCmd) -> Result<(), UpdateErr> {
            Err(UpdateErr::Busy)
        }
        fn apps(&self) -> Option<&dyn AppPort> {
            Some(self)
        }
        fn apps_mut(&mut self) -> Option<&mut dyn AppPort> {
            Some(self)
        }
    }

    #[cfg(feature = "apps")]
    #[test]
    fn the_volume_is_the_ports_and_every_other_setting_the_nodes() {
        use SettingId::{AppVolume, Brightness};
        let mut n = WithUpdate {
            node: FakeNode::sample(),
            port: Loud {
                level: 3,
                ..Loud::default()
            },
        };
        let is = |n: &dyn UiNode, id| n.setting(id).map(|s| s.value);
        assert_eq!(is(&n, AppVolume), Some(SettingValue::Int(3)));
        assert_eq!(is(&n, Brightness), n.node.value_of(Brightness));
        // Checked before the port gets it.
        for bad in [
            SettingValue::Int(4),
            SettingValue::Int(-1),
            SettingValue::Bool(true),
        ] {
            assert!(n.setting_check(AppVolume, &bad).is_err());
            assert!(n.setting_set(AppVolume, &bad).is_err());
        }
        assert!(n.port.set.is_empty());
        let rev = n.settings_rev();
        let quiet = SettingValue::Int(0);
        assert_eq!(n.setting_check(AppVolume, &quiet), Ok(()));
        assert_eq!(n.setting_set(AppVolume, &quiet), Ok(()));
        assert_ne!(n.settings_rev(), rev);
        let id = AppVolume;
        let result = Ok(SetOutcome::Applied);
        assert_eq!(n.take_setting_result(), Some(SettingResult { id, result }));
        assert_eq!(n.take_setting_result(), None);
        assert_eq!(is(&n, AppVolume), Some(quiet));
        assert!(n.node.set_log.is_empty());
        // The others get to the node, and back.
        let dim = SettingValue::Int(50);
        assert_eq!(n.setting_set(Brightness, &dim), Ok(()));
        let id = Brightness;
        assert_eq!(n.take_setting_result(), Some(SettingResult { id, result }));
        assert_eq!(n.port.set.len(), 1);
        // A port without sound leaves it to the node.
        n.port.mute = true;
        assert_eq!(is(&n, AppVolume), n.node.value_of(AppVolume));
    }

    #[test]
    fn the_folder_lists_of_the_node_pass_through() {
        use crate::model::{FolderId, FolderList, FolderRows, StorageCommand};
        let mut inner = FakeNode::with_update();
        inner.storage.state = StorageState::Ready;
        inner.folders.push((
            FolderId(None),
            Ok(FolderRows {
                rows: Vec::new(),
                more: false,
            }),
        ));
        let mut n = WithUpdate {
            node: inner,
            port: Port::default(),
        };
        assert_eq!(n.take_folder(), None);
        assert_eq!(
            n.storage_command(StorageCommand::ListFolder(FolderId(None))),
            Ok(())
        );
        let got: Option<FolderList> = n.take_folder();
        assert_eq!(got.map(|l| l.folder), Some(FolderId(None)));
        assert_eq!(n.take_folder(), None);
    }

    #[cfg(feature = "apps")]
    impl UpdatePort for AppsToo {
        fn view(&self) -> Option<UpdateView> {
            None
        }
        fn cmd(&mut self, _c: UpdateCmd) -> Result<(), UpdateErr> {
            Err(UpdateErr::Busy)
        }
        fn apps(&self) -> Option<&dyn AppPort> {
            Some(&self.0)
        }
        fn apps_mut(&mut self) -> Option<&mut dyn AppPort> {
            Some(&mut self.0)
        }
    }

    #[cfg(feature = "apps")]
    #[test]
    fn the_apps_come_from_the_port_if_it_has_them_and_else_from_the_node() {
        fn count(n: &dyn UiNode) -> (usize, usize) {
            let (mut apps, mut allowed) = (0, 0);
            n.for_each_card_app(&mut |_| apps += 1);
            n.for_each_allowed_app(&mut |_| allowed += 1);
            (apps, allowed)
        }
        let mut n = WithUpdate {
            node: crate::sim_shelf::sample_node(),
            port: AppsToo(Apps(Vec::new())),
        };
        assert_eq!(n.card_apps(), Some((77, CardState::NoCard)));
        assert_eq!(count(&n), (0, 0));
        assert_eq!(n.opening(), Opening::Saving);
        assert_eq!(n.app_cmd(AppCmd::Rescan), Err(AppCmdErr::Busy));
        assert_eq!(n.take_app_result(), None);
        assert_eq!(n.port.0.0, [AppCmd::Rescan]);

        let mut n = WithUpdate {
            node: n.node,
            port: Port::default(),
        };
        assert_eq!(n.card_apps(), n.node.card_apps());
        assert!(n.card_apps().is_some());
        assert_eq!(count(&n), count(&n.node));
        assert_ne!(count(&n), (0, 0));
        assert_eq!(n.opening(), Opening::None);
        assert_eq!(n.app_cmd(AppCmd::Rescan), Ok(()));
        assert_eq!(n.node.shelf.cmds, [AppCmd::Rescan]);
    }

    #[cfg(feature = "apps")]
    #[test]
    fn the_messages_of_apps_go_to_the_node() {
        /// Answers the three methods; the rest is the fake node's business.
        struct Sender(FakeNode, Vec<(SendTarget, alloc::string::String)>);
        impl Sender {
            fn target(conv: ConvId) -> SendTarget {
                SendTarget {
                    conv,
                    kind: crate::model::ConvKind::Channel(crate::model::ChannelKind::Private),
                    name: crate::model::Name::new(),
                    bind: [0xA5; 32],
                }
            }
        }
        impl UiNode for Sender {
            fn revisions(&self) -> Revisions {
                self.0.revisions()
            }
            fn status(&self) -> NodeStatus {
                self.0.status()
            }
            fn for_each_conversation(&self, _f: &mut dyn FnMut(&ConvSummary)) {}
            fn for_each_contact(&self, _f: &mut dyn FnMut(&ContactSummary)) {}
            fn for_each_channel(&self, _f: &mut dyn FnMut(&ChannelSummary)) {}
            fn messages(
                &self,
                _conv: ConvId,
                _before: Option<MsgId>,
                _max: usize,
                _f: &mut dyn FnMut(&Message),
            ) -> usize {
                0
            }
            fn message(&self, _id: MsgId) -> Option<Message> {
                None
            }
            fn max_text_bytes(&self, _conv: ConvId) -> usize {
                0
            }
            fn take_event(&mut self) -> Option<NodeEvent> {
                None
            }
            fn send_text(&mut self, _conv: ConvId, _text: &str) -> Result<MsgId, SendError> {
                Err(SendError::Busy)
            }
            fn retry(&mut self, _id: MsgId) -> Result<(), SendError> {
                Err(SendError::Busy)
            }
            fn mark_read(&mut self, _conv: ConvId) {}
            fn send_advert(&mut self, _kind: AdvertKind) {}
            fn send_target(&self, conv: ConvId) -> Option<SendTarget> {
                Some(Self::target(conv))
            }
            fn send_bound(&mut self, to: &SendTarget, text: &str) -> Result<MsgId, SendError> {
                self.1.push((to.clone(), text.into()));
                Ok(MsgId(5))
            }
            fn message_range(&self) -> Option<(MsgId, MsgId)> {
                Some((MsgId(1), MsgId(5)))
            }
        }
        let mut n = WithUpdate {
            node: Sender(FakeNode::with_update(), Vec::new()),
            port: Port::default(),
        };
        let conv = ConvId::Channel(3);
        let to = n.send_target(conv).expect("the node's");
        assert_eq!(to, Sender::target(conv));
        assert_eq!(n.send_bound(&to, "x"), Ok(MsgId(5)));
        assert_eq!(n.node.1, [(to, "x".into())]);
        assert_eq!(n.message_range(), Some((MsgId(1), MsgId(5))));
        // The fake node answers from its own tables: a chat that is not in them is refused, and
        // nothing prints what the recipient is bound to.
        let mut plain = FakeNode::with_update();
        let absent = ConvId::Channel(9);
        assert_eq!(plain.send_target(absent), None);
        let to = Sender::target(absent);
        assert_eq!(plain.send_bound(&to, "x"), Err(SendError::NotFound));
        assert_eq!(plain.message_range(), Some((MsgId(1), MsgId(18))));
        plain.msgs.clear();
        assert_eq!(plain.message_range(), None);
        assert!(!alloc::format!("{to:?}").contains("165"));
    }
}
