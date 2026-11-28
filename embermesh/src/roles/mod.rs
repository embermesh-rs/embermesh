//! The firmware roles (P3-ROLES-DESIGN). Skeleton: the bodies arrive with units U2 and U3.

pub mod companion;
pub mod kiss;
pub(crate) mod radio_glue;
pub mod repeater;
pub mod room;
pub mod sensor;
pub(crate) mod server;

#[cfg(test)]
mod guard_tests;
