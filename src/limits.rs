use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::BackendByteLimitExceeded;

/// Conservative defaults used by the library and the `fl` command line.
///
/// The limits are intentionally finite.  Embedders that run trusted scripts
/// can opt into [`RuntimeLimits::unlimited`] explicitly.
///
/// Default nesting depth for calls.
///
/// A shallow user-function call costs roughly 24 KiB of native stack in a
/// debug build after the evaluator's expression arms were split into small
/// frames. The default of 32 therefore uses about 0.8 MiB on a 2 MiB thread,
/// which keeps it safe for hosts with a small stack (libtest threads, wasm,
/// embedded threads). The stack used *inside* a call body is covered
/// separately by [`DEFAULT_MAX_EVAL_DEPTH`]. Embedders with a larger stack can
/// raise this via `RuntimeLimits::with_max_call_depth`; if they raise it much
/// beyond the default they may also need to raise the evaluation budget.
pub const DEFAULT_MAX_CALL_DEPTH: usize = 32;

/// Default nesting depth for expression evaluation.
///
/// This is a portable bound on the native stack and the fallback where the
/// direct remaining-stack guard cannot work. The call-depth budget only counts
/// calls, so a single call body containing a deeply nested expression
/// (array/map literals, `if`/`while` bodies, binary chains, ...) can consume
/// the native stack without ever entering another call. Every active
/// `Evaluator::eval_expr` frame consumes one unit here. On supported targets
/// [`NATIVE_STACK_RED_ZONE_BYTES`] also checks the actual remaining stack at
/// every expression, call, and block entry; this counter remains the
/// deterministic fallback when that query is unavailable (`stacker` returns
/// `None`).
///
/// Measured on a 2 MiB thread with a debug build, the smallest stack the
/// runtime documents: the issue #317 repro (four nested arrays around every
/// recursive call) reaches this limit at about 1.5 MiB of native stack, and
/// the most expensive construct measured (nested `try`/`rescue` inside
/// recursive calls) at about 1.6 MiB. Both leave headroom before a stack
/// overflow, which the check interval between expression levels needs. The
/// limit is also comfortably above the parser's default nesting depth of 32,
/// so every
/// non-recursive expression the parser accepts can still be evaluated.
/// Release builds use much smaller
/// frames, so the limit is conservative there. Embedders with a larger stack
/// may raise it, but a limit that outgrows the native stack turns a budget
/// error back into a process abort; [`RuntimeLimits::unlimited`] is only for
/// trusted scripts.
pub const DEFAULT_MAX_EVAL_DEPTH: usize = 160;

/// Native stack kept in reserve before another evaluator frame may start.
///
/// The evaluation-depth budget above is a portable upper bound, but a unit of
/// that budget is not a fixed number of native bytes: builtin dispatch,
/// method-contract validation, and block setup add frames between two
/// `eval_expr` entries (and a block-invoking builtin can recurse through
/// several such frames). To keep a 2 MiB worker safe even for those paths, the
/// evaluator also asks [`stacker::remaining_stack`] how much native stack is
/// actually left and stops when less than this red zone remains. 512 KiB is
/// deliberately larger than the deepest single check interval measured in a
/// debug build (tens of KiB), so the budget error is raised before the stack
/// can be exhausted, while ordinary programs on a 2 MiB thread still fit.
///
/// `stacker` cannot determine the stack limit on every target (for example,
/// targets without pthread support); `remaining_stack` then returns `None` and
/// [`DEFAULT_MAX_EVAL_DEPTH`] remains the fallback guard. Disabling both
/// recursion budgets (`RuntimeLimits::unlimited`) also disables this guard,
/// matching the documented trusted-script opt-in.
pub const NATIVE_STACK_RED_ZONE_BYTES: usize = 512 * 1024;
pub const DEFAULT_MAX_STEPS: u64 = 1_000_000;
pub const DEFAULT_MAX_LOOP_ITERATIONS: u64 = 100_000;
pub const DEFAULT_MAX_WALL_CLOCK_MS: u64 = 5_000;
/// Default nesting depth for expressions and blocks.
///
/// The parser uses several recursive frames per nesting level, so the parser
/// depth has to be safe on the same 2 MiB stack as the call depth. Measured in
/// a debug build on a 2 MiB thread (aarch64 macOS, rustc 1.98.1): one level of
/// nested parentheses costs about 22 KiB of native stack, nested array/Map
/// literals about 24-25 KiB, and nested `if` blocks (the deepest construct
/// measured) about 28 KiB. 91 nested parentheses overflow the stack, and the
/// default of 32 levels stays below 1 MiB even for the worst measured
/// construct, leaving more than a MiB of margin. The limit is charged
/// by the iterative postfix and binary chains as well, so a rejected deep
/// chain is never built and the recursive AST `Drop` stays shallow. That keeps
/// the default safe for hosts with a small stack (libtest threads, wasm,
/// embedded threads). Embedders with a larger stack can raise it via
/// [`RuntimeLimits::with_max_parser_depth`](crate::RuntimeLimits::with_max_parser_depth).
pub const DEFAULT_MAX_PARSER_DEPTH: usize = 32;
pub const DEFAULT_MAX_VALUE_DEPTH: usize = 64;
pub const DEFAULT_MAX_QUERY_RESULTS: usize = 10_000;
pub const DEFAULT_MAX_SOURCE_BYTES: usize = 1_048_576;
pub const DEFAULT_MAX_TOKENS: usize = 100_000;
pub const DEFAULT_MAX_INTERPOLATION_DEPTH: usize = 32;
pub const DEFAULT_MAX_VALUE_NODES: usize = 100_000;
/// Default aggregate byte ceiling for one runtime `Value` tree.
///
/// Unlike [`DEFAULT_MAX_STRING_BYTES`] / [`DEFAULT_MAX_BYTES_SIZE`], this bounds
/// the whole tree rather than each leaf: the byte lengths of every `Str` and
/// `Bytes` plus every `Map` key. Container overhead is not counted.
///
/// 64 MiB is deliberately larger than the largest single payload
/// ([`DEFAULT_MAX_BYTES_SIZE`], 50 MiB) so one maximum-size byte sequence still
/// round-trips, while an amplification such as `array(b, b, ...)` over an
/// 8 MiB string stops after a small multiple of this ceiling instead of
/// materializing several GiB.
pub const DEFAULT_MAX_VALUE_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_MAX_STRING_BYTES: usize = 10 * 1024 * 1024;
pub const DEFAULT_MAX_BYTES_SIZE: usize = 50 * 1024 * 1024;
/// Default aggregate ceiling for every live variable binding's content bytes.
///
/// [`DEFAULT_MAX_VALUE_BYTES`] bounds one tree. Without a separate ceiling
/// for live bindings, each `v = big_string` keeps allocating past the
/// per-tree limit (one line of source can bind an 8 MiB value), so 256 MiB
/// caps the sum across every scope.
pub const DEFAULT_MAX_LIVE_BINDING_BYTES: usize = 256 * 1024 * 1024;
/// Default aggregate ceiling for every live variable and parameter binding's
/// node count.
///
/// [`DEFAULT_MAX_LIVE_BINDING_BYTES`] counts only content bytes, so values
/// without string or byte payloads, such as `range(99999)` (a 100,000-node
/// integer array), cost zero bytes each. Without a separate node ceiling a
/// tiny script can bind any number of such arrays. One million nodes caps
/// the sum across every live scope while still allowing ten maximum-size
/// (`max_value_nodes`) values.
pub const DEFAULT_MAX_LIVE_BINDING_NODES: usize = 1_000_000;
pub const DEFAULT_BACKEND_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_MAX_FILE_IO_BYTES: usize = 10 * 1024 * 1024;
/// Default aggregate byte ceiling for the in-memory Firestore and Storage
/// backends.
///
/// `InMemoryFirestore::apply` and `InMemoryStorage::upload` store every byte
/// unconditionally, so without a shared ceiling the default CLI backends can
/// grow to the host's memory while the wall-clock budget still permits more
/// writes (#416). 256 MiB is a few times the single-document / single-object
/// limits and leaves generous room for seed scripts, while cutting the
/// pathological reproducers short at a positioned, uncatchable budget error.
pub const DEFAULT_MAX_IN_MEMORY_BACKEND_BYTES: usize = 256 * 1024 * 1024;

/// Resource limits for one [`crate::runtime::Runtime`] execution.
///
/// `None` disables an individual limit.  Counts are cumulative for one call
/// to `run`/`eval_program` and are reset at the beginning of the next run.
/// A step is one evaluated statement; a loop iteration is one pass through a
/// `while`, `each`, or `map` body.
///
/// `RuntimeLimits` is the only name for this type. There are deliberately no
/// aliases (`RuntimeConfig` / `ExecutionLimits` / `Budgets`): several names
/// for one type make it unclear which is the real API surface while adding no
/// behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RuntimeLimits {
    /// Maximum nested call depth.  Calls include built-ins and user functions.
    ///
    /// Call depth bounds plain recursion. It does not bound the native stack
    /// consumed *inside* one call body; [`Self::max_eval_depth`] covers that.
    pub max_call_depth: Option<usize>,
    /// Maximum nested expression-evaluation depth.
    ///
    /// One unit is consumed for every active expression evaluator frame
    /// (`eval_expr`), including the frames of a call's arguments, receiver,
    /// body, and nested literals/control flow. This is a proxy for native
    /// stack usage; it protects hosts with a small stack even when the script
    /// stays under `max_call_depth`.
    pub max_eval_depth: Option<usize>,
    /// Maximum number of evaluated statements.
    pub max_steps: Option<u64>,
    /// Maximum number of loop-body iterations (shared by all loops in a run).
    pub max_loop_iterations: Option<u64>,
    /// Maximum elapsed time for parsing and evaluation.
    ///
    /// **協調的な phase 境界の deadline**: 評価ステップの開始時、lex/parse
    /// の前後、backend 呼び出しの前後など、処理の区切りでだけ評価する。
    /// したがって 1 つの巨大な配列/map リテラルを組み立てるような区間では、
    /// 実際の経過がこの予算を超えてから検出することがある。
    /// 厳密な強制が要るなら source / token / value-node の各予算を併せて
    /// 設定すること（それらは構文・評価の途中で必ず検査される）。
    /// 実際の RPC には `backend_timeout` が別途効く。
    pub max_wall_clock: Option<Duration>,
    /// Maximum parser/AST nesting depth.
    pub max_parser_depth: Option<usize>,
    /// Maximum nesting depth of runtime `Value`s (the root is depth zero).
    pub max_value_depth: Option<usize>,
    /// Maximum number of matching candidates scanned by one query or count
    /// operation.
    pub max_query_results: Option<usize>,
    /// Maximum source size accepted by the lexer, in UTF-8 bytes.
    pub max_source_bytes: Option<usize>,
    /// Maximum number of lexical tokens (including tokens in interpolations).
    pub max_tokens: Option<usize>,
    /// Maximum nested string-interpolation depth.
    pub max_interpolation_depth: Option<usize>,
    /// Maximum number of nodes in a runtime `Value`, counted as
    /// [`crate::value::value_nodes`] does.
    pub max_value_nodes: Option<usize>,
    /// Maximum aggregate content bytes of one runtime `Value` tree.
    ///
    /// Counts what [`crate::value::value_bytes`] counts: every string and
    /// byte sequence in the tree, but no container overhead. Exceeding it is
    /// a positioned, uncatchable `BudgetError`:
    /// `value byte limit exceeded (max N)`.
    pub max_value_bytes: Option<usize>,
    /// Maximum byte size of any single string counted by
    /// [`crate::value::value_bytes`], except the tokens of an `AuthSession`.
    pub max_string_bytes: Option<usize>,
    /// Maximum byte size of a single `Value::Bytes`.
    pub max_bytes_size: Option<usize>,
    /// Maximum aggregate content bytes across every live variable binding.
    ///
    /// Charged at `set_var` and released when the scope is dropped.
    /// Exceeding it is a positioned, uncatchable `BudgetError`:
    /// `live binding byte limit exceeded (max N)`.
    pub max_live_binding_bytes: Option<usize>,
    /// Maximum aggregate node count across every live variable and parameter
    /// binding.
    ///
    /// Counts the same nodes as [`Self::max_value_nodes`]: the root of each
    /// bound value is one node and every child adds one. Charged at `set_var`
    /// (REPL reassignment subtracts the previous value's nodes first) and
    /// released when the enclosing function, block, `batch`, or `transaction`
    /// scope is dropped. Exceeding it is a positioned, uncatchable
    /// `BudgetError`: `live binding node limit exceeded (max N)`.
    pub max_live_binding_nodes: Option<usize>,
    /// Per-call timeout propagated to Auth, Storage, and (unless overridden by
    /// [`Self::firestore_timeout`]) Firestore.
    ///
    /// The generic synchronous backends cannot forcibly interrupt an
    /// arbitrary user implementation, so the trait's compatibility default is
    /// a no-op. The built-in emulators honor this value for every RPC; other
    /// backends should override the hook and enforce it themselves. Use
    /// [`crate::runtime::Runtime::backend_timeout_supported`] to inspect the
    /// capability when an embedding application supports multiple backends.
    pub backend_timeout: Option<Duration>,
    /// Firestore-only override for [`Self::backend_timeout`].
    ///
    /// [`crate::runtime::Runtime`] applies this value to the Firestore backend
    /// while Auth and Storage keep using `backend_timeout`. The `fl` CLI uses
    /// it to propagate the deadline resolved from `--emulator-timeout-ms` /
    /// `FIRESTORE_EMULATOR_TIMEOUT_MS` without retiming the other services.
    /// `None` falls back to `backend_timeout`.
    pub firestore_timeout: Option<Duration>,
    /// Maximum number of bytes allowed for one file read or write.
    pub max_file_io_bytes: Option<usize>,
    /// Maximum aggregate byte total shared by the in-memory Firestore
    /// documents and in-memory Storage objects.
    ///
    /// Protects CLI users who run untrusted scripts on the default
    /// in-memory backends: the wall-clock budget alone lets a script
    /// allocate tens of gigabytes of document / object payloads (#416).
    /// Only growth is refused, so lowering it below current usage still
    /// lets scripts delete and shrink.
    /// Exceeding it is a positioned, uncatchable `BudgetError`
    /// (`in-memory backend byte limit exceeded (max N)`). Does not apply
    /// to the emulator backends, which the real server bounds.
    pub max_in_memory_backend_bytes: Option<usize>,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_call_depth: Some(DEFAULT_MAX_CALL_DEPTH),
            max_eval_depth: Some(DEFAULT_MAX_EVAL_DEPTH),
            max_steps: Some(DEFAULT_MAX_STEPS),
            max_loop_iterations: Some(DEFAULT_MAX_LOOP_ITERATIONS),
            max_wall_clock: Some(Duration::from_millis(DEFAULT_MAX_WALL_CLOCK_MS)),
            max_parser_depth: Some(DEFAULT_MAX_PARSER_DEPTH),
            max_value_depth: Some(DEFAULT_MAX_VALUE_DEPTH),
            max_query_results: Some(DEFAULT_MAX_QUERY_RESULTS),
            max_source_bytes: Some(DEFAULT_MAX_SOURCE_BYTES),
            max_tokens: Some(DEFAULT_MAX_TOKENS),
            max_interpolation_depth: Some(DEFAULT_MAX_INTERPOLATION_DEPTH),
            max_value_nodes: Some(DEFAULT_MAX_VALUE_NODES),
            max_value_bytes: Some(DEFAULT_MAX_VALUE_BYTES),
            max_string_bytes: Some(DEFAULT_MAX_STRING_BYTES),
            max_bytes_size: Some(DEFAULT_MAX_BYTES_SIZE),
            max_live_binding_bytes: Some(DEFAULT_MAX_LIVE_BINDING_BYTES),
            max_live_binding_nodes: Some(DEFAULT_MAX_LIVE_BINDING_NODES),
            backend_timeout: Some(Duration::from_millis(DEFAULT_BACKEND_TIMEOUT_MS)),
            firestore_timeout: None,
            max_file_io_bytes: Some(DEFAULT_MAX_FILE_IO_BYTES),
            max_in_memory_backend_bytes: Some(DEFAULT_MAX_IN_MEMORY_BACKEND_BYTES),
        }
    }
}

impl RuntimeLimits {
    /// Construct limits with every guard disabled.
    ///
    /// This is an explicit opt-in for trusted input.  Prefer the finite
    /// [`Default`] limits for files, CLI input, or other untrusted sources.
    pub fn unlimited() -> Self {
        Self {
            max_call_depth: None,
            max_eval_depth: None,
            max_steps: None,
            max_loop_iterations: None,
            max_wall_clock: None,
            max_parser_depth: None,
            max_value_depth: None,
            max_query_results: None,
            max_source_bytes: None,
            max_tokens: None,
            max_interpolation_depth: None,
            max_value_nodes: None,
            max_value_bytes: None,
            max_string_bytes: None,
            max_bytes_size: None,
            max_live_binding_bytes: None,
            max_live_binding_nodes: None,
            backend_timeout: None,
            firestore_timeout: None,
            max_file_io_bytes: None,
            max_in_memory_backend_bytes: None,
        }
    }

    /// Alias for [`RuntimeLimits::unlimited`] emphasizing that this should only
    /// be used for trusted scripts.
    pub fn trusted() -> Self {
        Self::unlimited()
    }

    pub fn with_max_call_depth(mut self, limit: usize) -> Self {
        self.max_call_depth = Some(limit);
        self
    }

    pub fn with_max_eval_depth(mut self, limit: usize) -> Self {
        self.max_eval_depth = Some(limit);
        self
    }

    pub fn with_max_steps(mut self, limit: u64) -> Self {
        self.max_steps = Some(limit);
        self
    }

    pub fn with_max_loop_iterations(mut self, limit: u64) -> Self {
        self.max_loop_iterations = Some(limit);
        self
    }

    pub fn with_max_wall_clock(mut self, limit: Duration) -> Self {
        self.max_wall_clock = Some(limit);
        self
    }

    pub fn with_max_wall_clock_ms(mut self, limit: u64) -> Self {
        self.max_wall_clock = Some(Duration::from_millis(limit));
        self
    }

    pub fn with_max_parser_depth(mut self, limit: usize) -> Self {
        self.max_parser_depth = Some(limit);
        self
    }

    pub fn with_max_value_depth(mut self, limit: usize) -> Self {
        self.max_value_depth = Some(limit);
        self
    }

    pub fn with_max_query_results(mut self, limit: usize) -> Self {
        self.max_query_results = Some(limit);
        self
    }

    pub fn with_max_source_bytes(mut self, limit: usize) -> Self {
        self.max_source_bytes = Some(limit);
        self
    }

    pub fn with_max_tokens(mut self, limit: usize) -> Self {
        self.max_tokens = Some(limit);
        self
    }

    pub fn with_max_interpolation_depth(mut self, limit: usize) -> Self {
        self.max_interpolation_depth = Some(limit);
        self
    }

    pub fn with_max_value_nodes(mut self, limit: usize) -> Self {
        self.max_value_nodes = Some(limit);
        self
    }

    pub fn with_max_value_bytes(mut self, limit: usize) -> Self {
        self.max_value_bytes = Some(limit);
        self
    }

    pub fn with_max_string_bytes(mut self, limit: usize) -> Self {
        self.max_string_bytes = Some(limit);
        self
    }

    pub fn with_max_bytes_size(mut self, limit: usize) -> Self {
        self.max_bytes_size = Some(limit);
        self
    }

    pub fn with_max_live_binding_bytes(mut self, limit: usize) -> Self {
        self.max_live_binding_bytes = Some(limit);
        self
    }

    pub fn with_max_live_binding_nodes(mut self, limit: usize) -> Self {
        self.max_live_binding_nodes = Some(limit);
        self
    }

    pub fn with_backend_timeout(mut self, limit: Duration) -> Self {
        self.backend_timeout = Some(limit);
        self
    }

    /// Opt out of the shared backend timeout. Auth, Storage, and Firestore
    /// then run without a deadline unless Firestore carries its own.
    pub fn without_backend_timeout(mut self) -> Self {
        self.backend_timeout = None;
        self
    }

    /// Set the Firestore-only timeout override. Auth and Storage keep using
    /// [`Self::backend_timeout`].
    pub fn with_firestore_timeout(mut self, limit: Duration) -> Self {
        self.firestore_timeout = Some(limit);
        self
    }

    pub fn with_max_file_io_bytes(mut self, limit: usize) -> Self {
        self.max_file_io_bytes = Some(limit);
        self
    }

    pub fn with_max_in_memory_backend_bytes(mut self, limit: usize) -> Self {
        self.max_in_memory_backend_bytes = Some(limit);
        self
    }

    /// The subset passed to the lexer and parser.
    pub fn parser_limits(&self) -> ParserLimits {
        ParserLimits {
            max_depth: self.max_parser_depth,
            max_source_bytes: self.max_source_bytes,
            max_tokens: self.max_tokens,
            max_interpolation_depth: self.max_interpolation_depth,
        }
    }
}

/// Limits used by the public lexer/parser APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParserLimits {
    pub max_depth: Option<usize>,
    pub max_source_bytes: Option<usize>,
    pub max_tokens: Option<usize>,
    pub max_interpolation_depth: Option<usize>,
}

impl Default for ParserLimits {
    fn default() -> Self {
        Self {
            max_depth: Some(DEFAULT_MAX_PARSER_DEPTH),
            max_source_bytes: Some(DEFAULT_MAX_SOURCE_BYTES),
            max_tokens: Some(DEFAULT_MAX_TOKENS),
            max_interpolation_depth: Some(DEFAULT_MAX_INTERPOLATION_DEPTH),
        }
    }
}

impl ParserLimits {
    pub fn unlimited() -> Self {
        Self {
            max_depth: None,
            max_source_bytes: None,
            max_tokens: None,
            max_interpolation_depth: None,
        }
    }

    pub fn with_max_depth(mut self, limit: usize) -> Self {
        self.max_depth = Some(limit);
        self
    }

    pub fn with_max_source_bytes(mut self, limit: usize) -> Self {
        self.max_source_bytes = Some(limit);
        self
    }

    pub fn with_max_tokens(mut self, limit: usize) -> Self {
        self.max_tokens = Some(limit);
        self
    }

    pub fn with_max_interpolation_depth(mut self, limit: usize) -> Self {
        self.max_interpolation_depth = Some(limit);
        self
    }
}

/// Shared aggregate byte ledger for the in-memory Firestore and Storage
/// backends.
///
/// `RuntimeLimits::max_in_memory_backend_bytes` is documented as one ceiling
/// covering both stores together. The runtime creates one ledger and attaches
/// it to both backends; each backend accounts for its own documents or
/// objects in that ledger before committing a mutation. It is public only
/// because the [`crate::firestore::Firestore`] and [`crate::storage::Storage`]
/// trait hooks use it in their signatures; embedders normally configure the
/// limit through `RuntimeLimits`.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct SharedByteBudget {
    inner: Arc<Mutex<SharedByteBudgetState>>,
}

#[derive(Debug)]
struct SharedByteBudgetState {
    used: usize,
    max: Option<usize>,
}

impl SharedByteBudget {
    pub fn new(max: Option<usize>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SharedByteBudgetState { used: 0, max })),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, SharedByteBudgetState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn set_max(&self, max: Option<usize>) {
        self.state().max = max;
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Register bytes that were already stored before this ledger was attached.
    pub(crate) fn attach_existing(&self, bytes: usize) {
        let mut state = self.state();
        state.used = state.used.saturating_add(bytes);
    }

    /// Replace `previous` bytes contributed by one backend with `next` bytes.
    ///
    /// Returns `Err` without changing the ledger when [`resized_total`]
    /// refuses the replacement.
    pub(crate) fn try_resize(
        &self,
        previous: usize,
        next: usize,
    ) -> Result<(), BackendByteLimitExceeded> {
        let mut state = self.state();
        state.used = resized_total(state.used, previous, next, state.max)?;
        Ok(())
    }

    /// Undo a previous resize, or release bytes from a deletion/rollback.
    pub(crate) fn release(&self, bytes: usize) {
        let mut state = self.state();
        state.used = state.used.saturating_sub(bytes);
    }

    /// Restore one backend's contribution during rollback without enforcing
    /// the ceiling (a rollback always moves back to a previously valid state).
    pub(crate) fn restore_contribution(&self, from: usize, to: usize) {
        let mut state = self.state();
        if to >= from {
            state.used = state.used.saturating_add(to - from);
        } else {
            state.used = state.used.saturating_sub(from - to);
        }
    }
}

/// The aggregate after `previous` of the `used` bytes become `next` bytes.
///
/// Only growth is checked against `max`: a store left above a lowered ceiling
/// could otherwise never delete or shrink its way back under it (#562).
pub(crate) fn resized_total(
    used: usize,
    previous: usize,
    next: usize,
    max: Option<usize>,
) -> Result<usize, BackendByteLimitExceeded> {
    let total = used.saturating_sub(previous).saturating_add(next);
    match max {
        Some(max) if next > previous && total > max => Err(BackendByteLimitExceeded { max }),
        _ => Ok(total),
    }
}

/// A snapshot of budget consumption after a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeUsage {
    pub steps: u64,
    pub loop_iterations: u64,
    pub max_call_depth: usize,
    pub max_eval_depth: usize,
    pub query_results: u64,
    pub max_query_results: usize,
    pub max_value_depth: usize,
    pub elapsed: Duration,
}

impl RuntimeUsage {
    pub fn call_depth(&self) -> usize {
        self.max_call_depth
    }

    pub fn steps_used(&self) -> u64 {
        self.steps
    }

    pub fn loop_iterations_used(&self) -> u64 {
        self.loop_iterations
    }

    pub fn query_results_used(&self) -> u64 {
        self.query_results
    }
}
