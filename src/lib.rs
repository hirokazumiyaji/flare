pub mod ast;
pub mod auth;
mod domain;
pub mod error;
pub mod firestore;
pub mod io;
pub mod lexer;
pub mod limits;
pub mod parser;
#[cfg(feature = "cli")]
pub mod repl;
pub mod runtime;
pub mod services;
pub mod storage;
pub mod value;

use std::error::Error;

pub use runtime::{builtin_module_methods, builtin_names, value_method_names, Runtime};
pub use services::{
    is_remote_emulator_allowed, validate_emulator_host, ProjectConfig, Services,
    ALLOW_REMOTE_EMULATOR_ENV,
};

pub use auth::{
    Auth, AuthClock, AuthError, AuthErrorKind, AuthSession, AuthToken, AuthUser, InMemoryAuth,
    UnavailableAuth, DEFAULT_ID_TOKEN_TTL_SECONDS,
};
#[cfg(feature = "emulator")]
pub use auth::{AuthEmulator, AuthEmulatorOptions, DEFAULT_AUTH_OPERATION_TIMEOUT};
pub use domain::paths::{
    CollectionGroupId, CollectionPath, DocumentPath, InvalidPath, QueryFieldPath, StorageObjectPath,
};
pub use error::{
    add_call_frame, BackendByteLimitExceeded, BackendCategory, BudgetError, CallFrame,
    CapabilityError, ErrorKind, FlareError, ServiceId, Span, UserRaisedError,
};
#[cfg(feature = "emulator")]
pub use firestore::{
    parse_timeout_ms, EmulatorAuth, EmulatorConfig, EmulatorConnectionError, FirestoreEmulator,
    FirestoreEmulatorOptions, DEFAULT_OPERATION_TIMEOUT, OPERATION_TIMEOUT_ENV,
};
pub use firestore::{Firestore, InMemoryFirestore, RequestClock, UnavailableFirestore};
pub use io::{InMemoryIo, Io, StdIo, UnavailableIO};
pub use limits::{
    ParserLimits, RuntimeLimits, RuntimeUsage, ValueLimits, DEFAULT_BACKEND_TIMEOUT_MS,
    DEFAULT_MAX_BYTES_SIZE, DEFAULT_MAX_CALL_DEPTH, DEFAULT_MAX_EVAL_DEPTH,
    DEFAULT_MAX_FILE_IO_BYTES, DEFAULT_MAX_INTERPOLATION_DEPTH,
    DEFAULT_MAX_IN_MEMORY_BACKEND_BYTES, DEFAULT_MAX_LIVE_BINDING_BYTES,
    DEFAULT_MAX_LIVE_BINDING_NODES, DEFAULT_MAX_LOOP_ITERATIONS, DEFAULT_MAX_PARSER_DEPTH,
    DEFAULT_MAX_QUERY_RESULTS, DEFAULT_MAX_SOURCE_BYTES, DEFAULT_MAX_STEPS,
    DEFAULT_MAX_STRING_BYTES, DEFAULT_MAX_TOKENS, DEFAULT_MAX_VALUE_BYTES, DEFAULT_MAX_VALUE_DEPTH,
    DEFAULT_MAX_VALUE_NODES, DEFAULT_MAX_WALL_CLOCK_MS, NATIVE_STACK_RED_ZONE_BYTES,
};
#[cfg(feature = "cli")]
pub use repl::ReplOptions;
pub use storage::{
    parse_http_response, parse_http_response_with_limit, HttpStorageTransport, InMemoryStorage,
    Storage, StorageEmulator, StorageError, StorageErrorKind, StorageMetadata, StorageRequest,
    StorageResponse, StorageTransport, UnavailableStorage, DEFAULT_MAX_STORAGE_BODY_BYTES,
    DEFAULT_MAX_STORAGE_METADATA_BYTES, STORAGE_HEADER_ALLOWANCE_BYTES,
};
pub use value::{
    drop_value_iteratively, validate_value_depth, validate_value_limits,
    validate_value_limits_with_bytes, validate_value_limits_with_sizes, value_bytes, value_nodes,
    BuiltinModule, Value,
};

/// Shortest entry point for embedding flare. Uses [`Services::in_memory`],
/// which pairs the in-memory Firestore / Storage / Auth backends with
/// **real host file I/O** through [`StdIo`]. `IO.File.read` /
/// `IO.File.write` in the script can therefore read and write any path on
/// the host filesystem subject to [`RuntimeLimits::max_file_io_bytes`].
///
/// For untrusted scripts or embedded sandboxes, build a [`Services`] with
/// [`Services::sandboxed`] (or `Services::in_memory().with_io(UnavailableIO)`)
/// and call [`run_script_with_services`]:
///
/// ```
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// use flare::{run_script_with_services, Services};
///
/// let _ = run_script_with_services("1 + 1", Services::sandboxed())?;
/// # Ok(()) }
/// # example().unwrap();
/// ```
pub fn run_script(source: &str) -> Result<Value, Box<dyn Error>> {
    run_script_with_services(source, Services::in_memory())
}

pub fn run_script_with_firestore<F: Firestore>(
    source: &str,
    firestore: F,
) -> Result<Value, Box<dyn Error>> {
    run_script_with_services(source, Services::in_memory().with_firestore(firestore))
}

/// Run a script with the default in-memory Firestore backend and an explicit
/// Auth backend.
pub fn run_script_with_auth<A: Auth + 'static>(
    source: &str,
    auth: A,
) -> Result<Value, Box<dyn Error>> {
    run_script_with_services(source, Services::in_memory().with_auth(auth))
}

/// Run a script with the in-memory Firestore backend and the supplied Storage
/// backend. This is the convenient entry point for Storage-only scripts.
pub fn run_script_with_storage<S: Storage>(
    source: &str,
    storage: S,
) -> Result<Value, Box<dyn Error>> {
    run_script_with_services(source, Services::in_memory().with_storage(storage))
}

/// Run a script with explicit budgets against the in-memory Firestore backend.
pub fn run_script_with_limits(
    source: &str,
    limits: RuntimeLimits,
) -> Result<Value, Box<dyn Error>> {
    run_script_with_services_and_limits(source, Services::in_memory(), limits)
}

/// Run a script against one Firestore backend with explicit budgets.
pub fn run_script_with_firestore_and_limits<F: Firestore>(
    source: &str,
    firestore: F,
    limits: RuntimeLimits,
) -> Result<Value, Box<dyn Error>> {
    run_script_with_services_and_limits(
        source,
        Services::in_memory().with_firestore(firestore),
        limits,
    )
}

pub fn run_script_with_services<F: Firestore, S: Storage>(
    source: &str,
    services: Services<F, S>,
) -> Result<Value, Box<dyn Error>> {
    Runtime::from_services(services).run(source)
}

pub fn run_script_with_services_and_limits<F: Firestore, S: Storage>(
    source: &str,
    services: Services<F, S>,
    limits: RuntimeLimits,
) -> Result<Value, Box<dyn Error>> {
    Runtime::from_services_with_limits(services, limits).run(source)
}

/// Runs the Rust examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
