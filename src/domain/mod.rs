//! Functional core: pure rules with no I/O, shared by the evaluator, the
//! builtins, and the in-memory backends.

pub(crate) mod accounting;
pub(crate) mod bindings;
pub(crate) mod firestore_limits;
pub(crate) mod memory;
pub(crate) mod paths;
pub(crate) mod query;
pub(crate) mod staging;
pub(crate) mod writes;
