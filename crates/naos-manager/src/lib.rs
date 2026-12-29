//! The manager of a host's naos VMs.
//!
//! `naosd` is one process for the host. It keeps a record of each VM in a
//! directory, starts a VMM process (`naos-linux`) for each VM that is to
//! run, and serves an HTTP API on a Unix socket. `naos` is the
//! command-line client of that API.
//!
//! - [`paths`] says where everything is kept, and [`store`] is the only
//!   code that writes it.
//! - [`states`] is which request is allowed in which state. It is
//!   `naos-api`'s, because a client goes by it too.
//! - [`api`] is the HTTP API, and [`daemon`] is `naosd` around it. The
//!   client, `naos`, is a crate of its own.
//! - [`vmm`] starts a VMM and speaks to it, [`vm`] is the task that looks
//!   after one VM, and [`manager`] is the list of them.

pub mod adopt;
pub mod api;
pub mod config;
pub mod daemon;
pub mod manager;
pub mod net;
pub mod paths;
pub mod store;
pub mod vm;
pub mod vmm;

pub use naos_api::states;
