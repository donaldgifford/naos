//! `naos`, the command-line client of `naosd`, the manager of a host's
//! naos VMs.
//!
//! [`cli`] is the commands, each of which is one request to the manager's
//! HTTP API, and [`client`] is how a request is sent: HTTP on a Unix
//! socket. The types of the API are in `naos-api`. This crate does not
//! depend on the manager, and a host that only speaks to one elsewhere
//! needs nothing else.

pub mod cli;
pub mod client;
