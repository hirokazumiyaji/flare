//! Replays on the runtime what the models in `specs/` can do, and compares
//! the two after every step. `specs/README.md` says how traces are made.

mod block;
mod budget;
#[cfg(feature = "emulator")]
#[path = "../common/mod.rs"]
mod common;
mod itf;
mod transaction;
