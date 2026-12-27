use std::time::Instant;

use crate::domain::bindings::Bindings;
use crate::domain::memory::SharedByteBudget;
use crate::domain::staging::{Backend, Staging};
use crate::limits::{RuntimeLimits, RuntimeUsage};
use crate::value::{Shared, Value};

pub(crate) struct RuntimeState {
    pub(super) script_args: Shared<Vec<Value>>,
    pub(super) bindings: Bindings,
    pub(super) staging: Staging,
    pub(super) limits: RuntimeLimits,
    /// Shared by the in-memory backends and the writes of an open block.
    pub(super) backend_memory: SharedByteBudget,
    pub(super) usage: RuntimeUsage,
    pub(super) call_depth: usize,
    pub(super) eval_depth: usize,
    pub(super) started_at: Option<Instant>,
    /// How often something asked for a look at the clock.
    pub(super) polls: u32,
    pub(super) execution_active: bool,
    pub(super) repl_mode: bool,
    /// Set to `true` whenever a sensitive auth builtin (`auth_sign_in`,
    /// `auth_sign_up`, or their `Auth.*` method dispatch) is invoked during
    /// `run`. The REPL resets it at the start of every run and reads it after
    /// the run to decide whether the input line may be persisted to history.
    pub(super) sensitive_auth_called: bool,
}

impl RuntimeState {
    pub(crate) fn new(limits: RuntimeLimits) -> Self {
        Self {
            script_args: vec![].into(),
            bindings: Bindings::new(),
            staging: Staging::Normal(Backend::Idle),
            limits,
            backend_memory: SharedByteBudget::new(limits.max_in_memory_backend_bytes),
            usage: RuntimeUsage::default(),
            call_depth: 0,
            eval_depth: 0,
            started_at: None,
            polls: 0,
            execution_active: false,
            repl_mode: false,
            sensitive_auth_called: false,
        }
    }
}
