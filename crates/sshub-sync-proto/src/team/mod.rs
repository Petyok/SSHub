//! Team Hub op set (SSHub #81): types, canonical bytes, id derivations and the static rules that
//! need no state. `docs/host-sync-contract.md` 4n. Pure functions, no store, no I/O, no clock.

pub mod canonical;
pub mod ids;
pub mod ops;
pub mod static_rules;

pub use ops::*;

#[cfg(test)]
mod tests;
