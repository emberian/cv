//! Coordination between agents on several machines: who is here, what they said, what they hold.
//!
//! One **hub** owns `bus.db` and applies every operation in one transaction, in one order, on its
//! own clock ([`store::Bus::apply`]). A **place** (one machine) relays its agents' operations to the
//! hub and reports which of their processes are alive. Design: `docs/design/BUS.md`.

#[cfg(unix)]
pub mod client;
#[cfg(unix)]
pub mod hub;
pub mod model;
#[cfg(unix)]
pub mod place;
#[cfg(unix)]
mod serve;
#[cfg(unix)]
mod spool;
pub mod store;
#[cfg(all(test, unix))]
mod tests;
pub mod wire;

pub use model::*;
pub use store::{Bus, BusError};
