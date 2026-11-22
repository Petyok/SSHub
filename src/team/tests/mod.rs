//! Tests of the team modules live here, never in root `tests/`: the authority functions are
//! `pub(crate)`. One file per lane module, each owned by the lane that writes the module.

mod agent;
mod authority;
mod bench;
mod cli;
mod client;
mod connect;
mod engine;
mod hub;
mod join;
mod owner;
mod publish;
mod recovery;
mod review;
mod view;
mod words;
