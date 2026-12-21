//! Coordination between agents on several machines: who is here, what they said, what they hold.
//!
//! One **hub** owns `bus.db` and applies every operation in one transaction, in one order, on its
//! own clock ([`store::Bus::apply`]). A **place** (one machine) relays its agents' operations to the
//! hub and reports which of their processes are alive. Design: `docs/design/BUS.md`.

pub mod model;
pub mod store;

pub use model::*;
pub use store::{Bus, BusError};
