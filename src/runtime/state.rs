use std::collections::HashMap;
use std::time::Instant;

use crate::limits::{RuntimeLimits, RuntimeUsage};
use crate::value::Value;

use super::ExecCtx;

pub(crate) struct RuntimeState {
    pub(super) scopes: Vec<HashMap<String, Value>>,
    pub(super) current_frame_base: usize,
    pub(super) exec: ExecCtx,
    pub(super) pending_rollback: bool,
    pub(super) limits: RuntimeLimits,
    pub(super) usage: RuntimeUsage,
    pub(super) call_depth: usize,
    pub(super) eval_depth: usize,
    pub(super) started_at: Option<Instant>,
    pub(super) execution_active: bool,
    pub(super) repl_mode: bool,
    /// Aggregate content bytes of every live variable binding, charged on
    /// `set_var` and released when the enclosing scope is dropped. Bounds
    /// the total memory the stack of bindings can hold; without it, each
    /// top-level `v = big_string` is unmetered after the value itself passes
    /// the per-tree budget.
    pub(super) live_binding_bytes: usize,
    /// Aggregate node count of every live variable and parameter binding,
    /// charged on `set_var` and released when the enclosing scope is dropped.
    /// Companion to [`Self::live_binding_bytes`] for values whose content
    /// bytes are zero, such as arrays of integers.
    pub(super) live_binding_nodes: usize,
    /// Set to `true` whenever a sensitive auth builtin (`auth_sign_in`,
    /// `auth_sign_up`, or their `Auth.*` method dispatch) is invoked during
    /// `run`. The REPL resets it at the start of every run and reads it after
    /// the run to decide whether the input line may be persisted to history.
    pub(super) sensitive_auth_called: bool,
}

impl RuntimeState {
    pub(crate) fn new(limits: RuntimeLimits) -> Self {
        Self {
            scopes: vec![HashMap::new()],
            current_frame_base: 0,
            exec: ExecCtx::Normal,
            pending_rollback: false,
            limits,
            usage: RuntimeUsage::default(),
            call_depth: 0,
            eval_depth: 0,
            started_at: None,
            execution_active: false,
            repl_mode: false,
            sensitive_auth_called: false,
            live_binding_bytes: 0,
            live_binding_nodes: 0,
        }
    }
}
