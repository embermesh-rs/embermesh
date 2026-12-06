//! ZephCore host: a deterministic multi-node simulator, a TCP companion link, a stdin CLI and
//! scripting, so the repeater and companion roles run and are tested together on a PC.
//!
//! The simulated radio, clock and RNG are for tests: the RNG is not cryptographic, so any
//! identity generated here is sim-only and must not be used on a real network.

pub mod app;
pub mod clock;
pub mod exec;
pub mod kiss_tcp;
pub mod link;
pub mod medium;
pub mod probe;
pub mod script;
pub mod sim;
pub mod storage;

pub use clock::{SimClock, SimIdRng, SimRng};
pub use exec::block_now;
pub use medium::{Corruption, LinkParams, Medium, SimRadio, SimRadioCtl};
pub use script::RoleKind;
pub use sim::{Mode, NodeSpec, Sim, SimConfig, SimError};
pub use storage::{DirStorage, NodeStorage};
