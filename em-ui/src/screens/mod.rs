//! The screens of the COARSE UI. Each paints itself as a list of cells (see [`crate::paint`]).

#[cfg(feature = "apps")]
pub mod approve;
pub mod apps;
#[cfg(feature = "apps")]
pub mod appui;
#[cfg(feature = "apps")]
pub mod card_apps;
pub mod chat;
pub mod edit;
pub mod editor;
pub mod files;
pub mod fwsheet;
pub mod home;
pub mod lists;
pub mod overlay;
pub mod passphrase;
pub mod radio;
pub mod section;
#[cfg(feature = "apps")]
pub mod sendpage;
pub mod settings;
pub mod splash;
pub mod storage;
pub mod sysinfo;
pub mod update;
