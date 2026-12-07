//! TheOS shared library: the event model, the bus client, system probes,
//! the daemon and the CLI.
//!
//! Two binaries are built from this: `theos` (the CLI Claude drives the
//! machine with) and `theosd` (the root daemon that journals and displays
//! everything).

pub mod bootfiles;
pub mod cli;
pub mod client;
pub mod daemon;
pub mod event;
pub mod guard;
pub mod paths;
pub mod probe;
pub mod vm;

pub use event::Event;
