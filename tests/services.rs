use std::cell::RefCell;
use std::error::Error;
use std::rc::Rc;
use std::time::Duration;

use flare::value::QueryRef;
use flare::{
    firestore::{QueryCandidates, WriteOp},
    run_script_with_services, run_script_with_services_and_limits, Auth, AuthError, AuthSession,
    AuthUser, CapabilityError, DocumentPath, Firestore, InMemoryFirestore, InMemoryStorage,
    ProjectConfig, Runtime, RuntimeLimits, ServiceId, Services, Storage, StorageMetadata,
    StorageObjectPath, Value,
};

#[derive(Default)]
struct RecordingFirestore {
    inner: RefCell<InMemoryFirestore>,
    reads: Rc<core::cell::Cell<usize>>,
    writes: Rc<core::cell::Cell<usize>>,
    timeout: Rc<core::cell::Cell<Option<Option<Duration>>>>,
}

impl Firestore for RecordingFirestore {
    fn get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.borrow().get(path)
    }

    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        self.writes.set(self.writes.get() + 1);
        self.inner.borrow_mut().apply(writes)
    }

    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        self.inner.borrow().run_query(query)
    }

    fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        self.inner.borrow_mut().begin_transaction()
    }

    fn transaction_get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
        self.inner.borrow().transaction_get(path)
    }

    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        self.inner.borrow_mut().commit_transaction(writes)
    }

    fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        self.inner.borrow_mut().abort_transaction()
    }

    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout.set(Some(timeout));
    }
}

/// Records the timeout `Runtime::from_services_with_limits` applies to Auth.
struct RecordingAuth {
    timeout: Rc<core::cell::Cell<Option<Option<Duration>>>>,
}

impl Auth for RecordingAuth {
    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout.set(Some(timeout));
    }

    fn sign_up(&mut self, _email: &str, _password: &str) -> Result<AuthSession, AuthError> {
        Err(AuthError::Configuration("unused in this test".into()))
    }

    fn sign_in(&mut self, _email: &str, _password: &str) -> Result<AuthSession, AuthError> {
        Err(AuthError::Configuration("unused in this test".into()))
    }

    fn current_user(&self) -> Result<Option<AuthUser>, AuthError> {
        Ok(None)
    }

    fn sign_out(&mut self) -> Result<(), AuthError> {
        Ok(())
    }
}

/// Records the timeout `Runtime::from_services_with_limits` applies to Storage.
struct RecordingStorage {
    timeout: Rc<core::cell::Cell<Option<Option<Duration>>>>,
}

impl Storage for RecordingStorage {
    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout.set(Some(timeout));
    }

    fn upload(
        &mut self,
        _path: &StorageObjectPath,
        _data: &[u8],
        _content_type: &str,
    ) -> Result<StorageMetadata, Box<dyn Error>> {
        Err("unused in this test".into())
    }

    fn download(&self, _path: &StorageObjectPath) -> Result<Vec<u8>, Box<dyn Error>> {
        Err("unused in this test".into())
    }

    fn metadata(&self, _path: &StorageObjectPath) -> Result<StorageMetadata, Box<dyn Error>> {
        Err("unused in this test".into())
    }

    fn delete(&mut self, _path: &StorageObjectPath) -> Result<(), Box<dyn Error>> {
        Err("unused in this test".into())
    }
}

#[test]
fn services_combine_independent_backends_and_keep_borrowed_storage() {
    let mut firestore = RecordingFirestore::default();
    let mut storage = InMemoryStorage::default();
    let services = Services::in_memory()
        .with_firestore(&mut firestore)
        .with_storage(&mut storage);
    let mut runtime: Runtime<&mut RecordingFirestore, &mut InMemoryStorage> =
        Runtime::from_services(services);

    let result = runtime
        .run(
            r#"
set("users/alice", {name: "Alice"})
auth_sign_up("alice@example.com", "secret1")
storage_upload("avatars/alice", bytes([1, 2]))
[get("users/alice")["name"], storage_download("avatars/alice")]
"#,
        )
        .unwrap();

    assert_eq!(
        result,
        Value::from(vec![
            Value::Str("Alice".into()),
            Value::Bytes(vec![1, 2].into())
        ])
    );
    assert_eq!(
        runtime.auth().current_user().unwrap().unwrap().email,
        "alice@example.com"
    );
    drop(runtime);
    assert_eq!(firestore.reads.get(), 1);
    assert_eq!(firestore.writes.get(), 1);
    assert_eq!(
        storage.download(&"avatars/alice".parse().unwrap()).unwrap(),
        vec![1, 2]
    );
}

#[test]
fn runtime_borrows_firestore_so_caller_can_inspect_after_run() {
    let mut fs = InMemoryFirestore::default();
    Runtime::new(&mut fs)
        .run(r#"set("users/1", {name: "Ada"})"#)
        .unwrap();
    assert_eq!(
        fs.get(&"users/1".parse().unwrap()).unwrap(),
        Some(Value::Map(
            [("name".to_string(), Value::Str("Ada".into()))]
                .into_iter()
                .collect()
        ))
    );
}

#[test]
fn services_entry_points_run_scripts_with_and_without_explicit_limits() {
    let _: Runtime<InMemoryFirestore> = Runtime::from_services(Services::in_memory());
    let services = Services::in_memory();
    assert_eq!(
        run_script_with_services(
            "set(\"users/a\", {n: 1})\nget(\"users/a\")[\"n\"]",
            services
        )
        .unwrap(),
        Value::Int(1)
    );

    assert_eq!(
        run_script_with_services_and_limits(
            "set(\"users/a\", {n: 2})\nget(\"users/a\")[\"n\"]",
            Services::in_memory(),
            RuntimeLimits::default(),
        )
        .unwrap(),
        Value::Int(2)
    );
}

#[test]
fn services_can_replace_firestore_and_auth_independently() {
    let services = Services::in_memory()
        .with_firestore(InMemoryFirestore::default())
        .with_auth(flare::InMemoryAuth::default());

    assert_eq!(
        run_script_with_services("auth_current_user()", services).unwrap(),
        Value::Nil
    );
}

#[test]
fn runtime_keeps_auth_session_and_resets_usage_across_runs() {
    let mut runtime = Runtime::from_services(Services::in_memory());
    runtime
        .run("auth_sign_up(\"alice@example.com\", \"secret1\")")
        .unwrap();

    assert_eq!(
        runtime.run("auth_current_user()[\"email\"]").unwrap(),
        Value::Str("alice@example.com".into())
    );
    assert_eq!(runtime.usage().steps, 1);
    runtime.run("1").unwrap();
    assert_eq!(runtime.usage().steps, 1);
}

#[test]
fn services_sandboxed_blocks_file_io_but_keeps_other_services_available() {
    for (source, expected_service) in [
        ("File.read(\"x\")", ServiceId::IO),
        ("File.write(\"x\", \"y\")", ServiceId::IO),
        ("IO.File.read(\"x\")", ServiceId::IO),
        ("IO.File.write(\"x\", \"y\")", ServiceId::IO),
    ] {
        let err = run_script_with_services(source, Services::sandboxed()).unwrap_err();
        let capability = err
            .downcast_ref::<CapabilityError>()
            .unwrap_or_else(|| panic!("{source}: expected CapabilityError, got {err}"));
        assert_eq!(capability.service, expected_service, "{source}: {err}");
    }

    // The in-memory services remain available in a sandboxed configuration
    // so scripts can still use Firestore, Auth, Storage, and codecs.
    let value = run_script_with_services(
        r#"
        set("users/a", {n: 1})
        auth_sign_up("user@example.com", "password")
        [get("users/a")["n"], auth_current_user()["email"], JSON.generate({ok: true})]
        "#,
        Services::sandboxed(),
    )
    .unwrap();
    let Value::Array(items) = value else {
        panic!("expected array result");
    };
    assert_eq!(items[0], Value::Int(1));
    assert_eq!(items[1], Value::from("user@example.com"));
    assert_eq!(items[2], Value::from("{\"ok\":true}"));
}

#[test]
fn unavailable_services_report_typed_errors_with_source_spans() {
    for (source, service) in [
        ("set(\"users/a\", {n: 1})", ServiceId::Firestore),
        ("auth_current_user()", ServiceId::Auth),
        ("storage_download(\"avatars/a\")", ServiceId::Storage),
        ("col(\"users\").get()", ServiceId::Firestore),
        ("col(\"users\").count()", ServiceId::Firestore),
        ("File.read(\"x\")", ServiceId::IO),
        ("File.write(\"x\", \"y\")", ServiceId::IO),
        ("IO.File.read(\"x\")", ServiceId::IO),
        ("IO.File.write(\"x\", \"y\")", ServiceId::IO),
    ] {
        let err = run_script_with_services(source, Services::empty(ProjectConfig::default()))
            .unwrap_err();
        let capability = err
            .downcast_ref::<CapabilityError>()
            .expect("capability error remains downcastable");
        assert_eq!(capability.service, service, "{source}: {err}");
        assert_eq!(
            capability.span,
            Some(flare::Span::new(1, 1)),
            "{source}: {err}"
        );
        assert_eq!(
            err.to_string(),
            format!("1:1: service unavailable: {service}")
        );
    }
}

#[test]
fn unavailable_auth_and_storage_do_not_evaluate_side_effecting_arguments() {
    let auth_writes = Rc::new(core::cell::Cell::new(0));
    let firestore = RecordingFirestore {
        inner: RefCell::default(),
        reads: Rc::new(core::cell::Cell::new(0)),
        writes: Rc::clone(&auth_writes),
        timeout: Rc::new(core::cell::Cell::new(None)),
    };
    let err = run_script_with_services(
        "auth_sign_up(set(\"users/a\", {n: 1}), \"secret1\")",
        Services::empty(ProjectConfig::default()).with_firestore(firestore),
    )
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<CapabilityError>().unwrap().service,
        ServiceId::Auth
    );
    assert_eq!(auth_writes.get(), 0);

    let storage_writes = Rc::new(core::cell::Cell::new(0));
    let firestore = RecordingFirestore {
        inner: RefCell::default(),
        reads: Rc::new(core::cell::Cell::new(0)),
        writes: Rc::clone(&storage_writes),
        timeout: Rc::new(core::cell::Cell::new(None)),
    };
    let err = run_script_with_services(
        "storage_upload(set(\"users/a\", {n: 1}), bytes([1]))",
        Services::empty(ProjectConfig::default()).with_firestore(firestore),
    )
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<CapabilityError>().unwrap().service,
        ServiceId::Storage
    );
    assert_eq!(storage_writes.get(), 0);

    let err = run_script_with_services(
        "set(\"users/a\", auth_sign_up(\"nested@example.com\", \"secret1\"))",
        Services::empty(ProjectConfig::default()),
    )
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<CapabilityError>().unwrap().service,
        ServiceId::Firestore
    );
}

#[test]
fn firestore_references_and_query_builders_do_not_require_a_backend() {
    let services = Services::empty(ProjectConfig::default());
    assert!(matches!(
        run_script_with_services("col(\"users\").where(\"active\", \"==\", true)", services)
            .unwrap(),
        Value::QueryRef(_)
    ));

    assert_eq!(
        run_script_with_services(
            "server_timestamp()",
            Services::empty(ProjectConfig::default()),
        )
        .unwrap(),
        Value::ServerTimestamp
    );
}

#[test]
fn runtime_reports_timeout_support_for_selected_services() {
    let mut runtime = Runtime::from_services_with_limits(
        Services::in_memory(),
        RuntimeLimits::default().with_backend_timeout(Duration::from_millis(123)),
    );
    assert!(!runtime.service_backend_timeout_supported(ServiceId::Auth));
    assert!(!runtime.service_backend_timeout_supported(ServiceId::Storage));
    assert_eq!(runtime.project_config(), &ProjectConfig::default());
    runtime.set_limits(RuntimeLimits::default().without_backend_timeout());
}

#[test]
fn boxed_firestore_preserves_service_hooks_and_query_methods() {
    let services = Services::in_memory().with_firestore(Box::new(InMemoryFirestore::default()));
    assert_eq!(
        run_script_with_services(
            "set(\"users/a\", {n: 1})\nget(\"users/a\")[\"n\"]",
            services
        )
        .unwrap(),
        Value::Int(1)
    );
}

#[test]
fn firestore_timeout_override_applies_only_to_firestore() {
    let firestore_timeout = Rc::new(core::cell::Cell::new(None));
    let auth_timeout = Rc::new(core::cell::Cell::new(None));
    let storage_timeout = Rc::new(core::cell::Cell::new(None));
    let services = Services::in_memory()
        .with_firestore(RecordingFirestore {
            inner: RefCell::default(),
            reads: Rc::new(core::cell::Cell::new(0)),
            writes: Rc::new(core::cell::Cell::new(0)),
            timeout: Rc::clone(&firestore_timeout),
        })
        .with_auth(RecordingAuth {
            timeout: Rc::clone(&auth_timeout),
        })
        .with_storage(RecordingStorage {
            timeout: Rc::clone(&storage_timeout),
        });
    let limits = RuntimeLimits::default()
        .with_backend_timeout(Duration::from_secs(5))
        .with_firestore_timeout(Duration::from_millis(25));
    let runtime: Runtime<_, _> = Runtime::from_services_with_limits(services, limits);
    assert_eq!(runtime.limits(), limits);

    // The Firestore-specific deadline wins for Firestore only; Auth and
    // Storage keep the shared backend timeout instead of inheriting the
    // emulator flag.
    assert_eq!(
        firestore_timeout.get(),
        Some(Some(Duration::from_millis(25)))
    );
    assert_eq!(auth_timeout.get(), Some(Some(Duration::from_secs(5))));
    assert_eq!(storage_timeout.get(), Some(Some(Duration::from_secs(5))));

    // Without an override the shared timeout still reaches Firestore.
    let fallback = Rc::new(core::cell::Cell::new(None));
    let services = Services::in_memory().with_firestore(RecordingFirestore {
        inner: RefCell::default(),
        reads: Rc::new(core::cell::Cell::new(0)),
        writes: Rc::new(core::cell::Cell::new(0)),
        timeout: Rc::clone(&fallback),
    });
    let _runtime: Runtime<_, _> =
        Runtime::from_services_with_limits(services, RuntimeLimits::default());
    assert_eq!(
        fallback.get(),
        Some(Some(Duration::from_millis(
            flare::DEFAULT_BACKEND_TIMEOUT_MS
        )))
    );
}

#[test]
fn rescue_map_exposes_capability_code_for_unavailable_services() {
    let out = run_script_with_services(
        r#"try { auth_sign_in("missing@example.com", "password") } rescue |e| { e }"#,
        Services::empty(ProjectConfig::default()),
    )
    .unwrap();
    let Value::Map(m) = out else {
        panic!("expected Map");
    };
    assert_eq!(m.get("kind"), Some(&Value::Str("Runtime".into())));
    assert_eq!(
        m.get("code"),
        Some(&Value::Str("capability/auth-unavailable".into()))
    );

    let out = run_script_with_services(
        r#"try { storage_download("x/y") } rescue |e| { e }"#,
        Services::empty(ProjectConfig::default()),
    )
    .unwrap();
    let Value::Map(m) = out else {
        panic!("expected Map");
    };
    assert_eq!(
        m.get("code"),
        Some(&Value::Str("capability/storage-unavailable".into()))
    );
}
