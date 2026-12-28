// Outbound (driven) adapters: the app drives the outside world through these.
// Each implements a driven port from `ports/`.
pub mod cache;
pub mod config;
pub mod connectors;
pub mod directory;
pub mod enrichers;
pub mod git;
pub mod output;
pub mod peers;
pub mod python;
// Not a port implementation: how every adapter that runs a local script starts it.
pub(crate) mod script;
pub mod secrets;
