//! What naos programs say to each other.
//!
//! - [`config`] is a VM's definition, [`VmConfig`]: what a JSON definition
//!   file holds, and what the VMM's flags produce. It is plain data, with
//!   the rules a definition must keep and the kernel command line it leads
//!   to. Building a VM from one is the VMM's work and is not here.
//! - [`protocol`] is what is said on a VMM's control socket, and which
//!   requests are allowed in which state.
//! - [`manager`] is what is said to the manager, `naosd`: the types of its
//!   HTTP API.
//!
//! The VMM (`naos-linux`) and the manager both use this crate, so that a
//! definition and the protocol are each written once.

pub mod config;
mod disk;
mod mac;
pub mod manager;
pub mod protocol;
pub mod states;

pub use config::{Cidr, ConsoleConfig, DriveConfig, NetConfig, VmConfig};
pub use disk::{CacheMode, EngineKind};
pub use mac::Mac;
