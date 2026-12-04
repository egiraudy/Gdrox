//! Deterministic simulator for Gdrox: in-memory [`SimFs`] and [`SimRemote`] with
//! scripted faults (crash points, disk full, swap races, throttling, auth revocation,
//! unmounted volumes, and partial listings).

pub mod sim_fs;
pub mod sim_remote;

pub use sim_fs::{SimFs, sha256_hex};
pub use sim_remote::{RemoteErrorKind, SimRemote};
