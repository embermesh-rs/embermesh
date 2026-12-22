//! The screens of the COARSE UI. Each paints itself as a list of cells (see [`crate::paint`]).

pub mod apps;
#[cfg(feature = "apps")]
pub mod appui;
pub mod chat;
pub mod edit;
pub mod editor;
pub mod fwsheet;
pub mod home;
pub mod lists;
pub mod overlay;
pub mod passphrase;
pub mod radio;
pub mod section;
pub mod settings;
pub mod splash;
pub mod storage;
pub mod sysinfo;
pub mod update;
