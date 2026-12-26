//! Storage script API and backend contract tests.

use std::cell::RefCell;

use flare::{
    run_script, run_script_with_storage, InMemoryStorage, Storage, StorageEmulator, StorageRequest,
    StorageResponse, StorageTransport, Value,
};

#[test]
fn storage_exists_tracks_creation_and_deletion() {
    let result = run_script(
        r#"
before = Storage.exists("file")
Storage.upload("file", bytes([]))
present = storage_exists("file")
Storage.delete("file")
[before, present, Storage.exists("file")]
"#,
    )
    .unwrap();
    assert_eq!(
        result,
        Value::from(vec![
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(false)
        ])
    );
}

#[test]
fn storage_exists_checks_metadata_and_only_treats_not_found_as_absence() {
    struct Reply(u16);
    impl StorageTransport for Reply {
        fn send(
            &self,
            req: &StorageRequest,
        ) -> Result<StorageResponse, Box<dyn std::error::Error>> {
            assert_eq!(req.method, "GET");
            assert_eq!(req.target, "/v0/b/p.appspot.com/o/test");
            Ok(StorageResponse::new(self.0, vec![]))
        }
    }
    for (status, expected) in [
        (404, Value::Bool(false)),
        (403, Value::from("storage/permission-denied")),
        (500, Value::from("storage/backend")),
        (200, Value::from("storage/invalid-metadata")),
    ] {
        let storage = StorageEmulator::with_transport("p", Reply(status)).unwrap();
        let result = run_script_with_storage(
            r#"try { Storage.exists("test") } rescue |e| { e.code }"#,
            storage,
        )
        .unwrap();
        assert_eq!(result, expected, "HTTP {status}");
    }
}

#[test]
fn in_memory_storage_crud_round_trips_binary_content() {
    let script = r#"
payload = bytes([0, 255, 128, 10])
uploaded = storage_upload("avatars/alice.bin", payload, content_type: "application/octet-stream")
downloaded = storage_download("avatars/alice.bin")
meta = storage_metadata("avatars/alice.bin")
[downloaded, meta["content_type"], meta["size"], len(downloaded), storage_delete("avatars/alice.bin"), storage_download("avatars/alice.bin")]
"#;
    let err = run_script(script).unwrap_err();
    // The final read is intentionally a not-found contract check.
    assert!(
        format!("{err}").contains("storage object not found"),
        "{err}"
    );

    let script = r#"
payload = bytes([0, 255, 128, 10])
storage_upload("avatars/alice.bin", payload, content_type: "application/octet-stream")
downloaded = storage_download("avatars/alice.bin")
meta = storage_metadata("avatars/alice.bin")
[downloaded, meta["content_type"], meta["size"], len(downloaded)]
"#;
    let out = run_script(script).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bytes(vec![0, 255, 128, 10].into()),
            Value::from("application/octet-stream"),
            Value::Int(4),
            Value::Int(4),
        ])
    );
}

#[test]
fn storage_paths_and_content_have_clear_errors() {
    for (script, expected) in [
        (
            "storage_download(\"avatars//alice.png\")",
            "invalid storage object path",
        ),
        (
            "storage_upload(\"avatars/a\", bytes([1]), content_type: \"bad type\")",
            "invalid storage content type",
        ),
        (
            "storage_upload(\"avatars/a\", \"not bytes\", content_type: \"image/png\")",
            "bytes",
        ),
        (
            "storage_upload(\"avatars/a\", bytes([1]), \"text/plain\", content_type: \"image/png\")",
            "duplicate argument content_type",
        ),
        ("storage_delete(\"missing\")", "storage object not found"),
        ("Storage.exists(\"/bad\")", "invalid storage object path"),
    ] {
        let err = run_script(script).unwrap_err();
        assert!(format!("{err}").contains(expected), "{script}: {err}");
    }
}

#[test]
fn firestore_accepts_bytes_fields() {
    // `Bytes` is a first-class Firestore value: writes and query filters
    // accept it on both backends.
    let out =
        run_script("set(\"users/a\", {data: bytes([1])})\nget(\"users/a\")[\"data\"]").unwrap();
    assert_eq!(out, Value::Bytes(vec![1].into()));
    let out = run_script(
        "set(\"users/a\", {data: bytes([1])})\ncol(\"users\").where(\"data\", \"==\", bytes([1])).get().len()",
    )
    .unwrap();
    assert_eq!(out, Value::Int(1));
}

#[test]
fn storage_can_be_selected_without_changing_firestore() {
    let mut storage = InMemoryStorage::default();
    let out = run_script_with_storage(
        "storage_upload(\"x\", bytes([1, 2]))\nstorage_download(\"x\")",
        &mut storage,
    )
    .unwrap();
    assert_eq!(out, Value::Bytes(vec![1, 2].into()));
    assert_eq!(storage.download(&"x".parse().unwrap()).unwrap(), vec![1, 2]);
}

struct RecordingTransport {
    requests: RefCell<Vec<StorageRequest>>,
}

impl StorageTransport for RecordingTransport {
    fn send(
        &self,
        request: &StorageRequest,
    ) -> Result<StorageResponse, Box<dyn std::error::Error>> {
        self.requests.borrow_mut().push(request.clone());
        if request.method == "POST" {
            Ok(StorageResponse::new(
                200,
                br#"{"name":"x","bucket":"p.appspot.com","contentType":"application/octet-stream","size":2}"#,
            ))
        } else {
            Ok(StorageResponse::new(200, vec![1, 2]))
        }
    }
}

#[test]
fn fake_transport_can_drive_the_emulator_contract() {
    let transport = RecordingTransport {
        requests: RefCell::new(vec![]),
    };
    let storage = StorageEmulator::with_transport("p", transport).unwrap();
    let mut runtime =
        flare::runtime::Runtime::with_storage(flare::InMemoryFirestore::default(), storage);
    let out = runtime
        .run("storage_upload(\"x\", bytes([1, 2]))\nstorage_download(\"x\")")
        .unwrap();
    assert_eq!(out, Value::Bytes(vec![1, 2].into()));
    // The transport is owned by the runtime, so the fake's request log is
    // checked through a fresh direct client below rather than reaching into a
    // private Runtime field.
    let transport = RecordingTransport {
        requests: RefCell::new(vec![]),
    };
    let mut direct = StorageEmulator::with_transport("p", transport).unwrap();
    direct
        .upload(&"x".parse().unwrap(), &[1, 2], "application/octet-stream")
        .unwrap();
    // This assertion mainly documents the public transport seam; the runtime
    // path above is the script-level vertical slice.
    assert_eq!(direct.transport().requests.borrow().len(), 1);
}

#[test]
fn an_object_over_the_limit_cannot_be_rescued_on_the_emulator_either() {
    struct HugeTransport;
    impl StorageTransport for HugeTransport {
        fn send(
            &self,
            _req: &StorageRequest,
        ) -> Result<StorageResponse, Box<dyn std::error::Error>> {
            Ok(StorageResponse::new(200, vec![0x42; 200]))
        }
    }
    let storage = StorageEmulator::with_transport("p", HugeTransport).unwrap();
    let limits = flare::limits::RuntimeLimits::default().with_max_bytes_size(100);
    let mut runtime = flare::runtime::Runtime::with_storage_and_limits(
        flare::InMemoryFirestore::default(),
        storage,
        limits,
    );
    let err = runtime
        .run(r#"try { storage_download("file.bin") } rescue |e| { "rescued" }"#)
        .unwrap_err()
        .to_string();
    assert!(err.contains("bytes size limit exceeded (max 100)"), "{err}");
}

#[test]
fn storage_upload_within_bytes_budget_tolerates_normal_metadata_json() {
    struct MetaTransport;
    impl StorageTransport for MetaTransport {
        fn send(
            &self,
            _req: &StorageRequest,
        ) -> Result<StorageResponse, Box<dyn std::error::Error>> {
            Ok(StorageResponse::new(
                200,
                br#"{"name":"tiny.bin","bucket":"p.appspot.com","contentType":"application/octet-stream","size":1,"generation":"1","metageneration":"1"}"#,
            ))
        }
    }
    let storage = StorageEmulator::with_transport("p", MetaTransport).unwrap();
    let limits = flare::limits::RuntimeLimits::default().with_max_bytes_size(1);
    let mut runtime = flare::runtime::Runtime::with_storage_and_limits(
        flare::InMemoryFirestore::default(),
        storage,
        limits,
    );
    let result = runtime
        .run(r#"storage_upload("tiny.bin", bytes([42]))"#)
        .unwrap();
    match result {
        Value::Map(map) => assert_eq!(map.get("size"), Some(&Value::Int(1))),
        other => panic!("expected metadata map, got {other:?}"),
    }
}

#[test]
fn storage_emulator_with_unlimited_runtime_limits_allows_large_response() {
    struct HugeTransport;
    impl StorageTransport for HugeTransport {
        fn send(
            &self,
            _req: &StorageRequest,
        ) -> Result<StorageResponse, Box<dyn std::error::Error>> {
            Ok(StorageResponse::new(200, vec![0x42; 60 * 1024 * 1024]))
        }
    }
    let storage = StorageEmulator::with_transport("p", HugeTransport).unwrap();
    let mut runtime = flare::runtime::Runtime::with_storage_and_limits(
        flare::InMemoryFirestore::default(),
        storage,
        flare::limits::RuntimeLimits::unlimited(),
    );
    let result = runtime.run("storage_download(\"file.bin\")").unwrap();
    match result {
        flare::value::Value::Bytes(bytes) => assert_eq!(bytes.len(), 60 * 1024 * 1024),
        other => panic!("expected bytes value, got {other:?}"),
    }
}

#[test]
fn runtime_set_limits_updates_storage_emulator_limits() {
    struct TestTransport;
    impl StorageTransport for TestTransport {
        fn send(
            &self,
            _req: &StorageRequest,
        ) -> Result<StorageResponse, Box<dyn std::error::Error>> {
            Ok(StorageResponse::new(200, vec![0x42; 500]))
        }
    }
    let storage = StorageEmulator::with_transport("p", TestTransport).unwrap();
    let mut runtime =
        flare::runtime::Runtime::with_storage(flare::InMemoryFirestore::default(), storage);

    // Initial default limits (50 MiB) allow 500 bytes.
    let result = runtime.run("storage_download(\"file.bin\")").unwrap();
    match result {
        flare::value::Value::Bytes(bytes) => assert_eq!(bytes.len(), 500),
        other => panic!("expected bytes value, got {other:?}"),
    }

    // Lowering limit via set_limits constrains the storage emulator.
    runtime.set_limits(flare::limits::RuntimeLimits::default().with_max_bytes_size(100));
    let err = runtime
        .run("storage_download(\"file.bin\")")
        .unwrap_err()
        .to_string();
    assert!(err.contains("bytes size limit exceeded (max 100)"), "{err}");

    // Disabling limits via set_limits allows downloads of any size.
    runtime.set_limits(flare::limits::RuntimeLimits::unlimited());
    let result = runtime.run("storage_download(\"file.bin\")").unwrap();
    match result {
        flare::value::Value::Bytes(bytes) => assert_eq!(bytes.len(), 500),
        other => panic!("expected bytes value, got {other:?}"),
    }
}

#[test]
fn rescue_map_exposes_typed_storage_codes() {
    // storage/not-found for a missing object
    let out = run_script(r#"try { storage_download("missing/x.txt") } rescue |e| { e }"#).unwrap();
    let Value::Map(m) = out else {
        panic!("expected Map");
    };
    assert_eq!(m.get("kind"), Some(&Value::Str("Backend".into())));
    assert_eq!(m.get("code"), Some(&Value::Str("storage/not-found".into())));

    // storage/invalid-path surfaces as Runtime (validation before backend) with typed code
    let out = run_script(r#"try { storage_download("") } rescue |e| { e }"#).unwrap();
    let Value::Map(m) = out else {
        panic!("expected Map");
    };
    assert_eq!(m.get("kind"), Some(&Value::Str("Runtime".into())));
    assert_eq!(
        m.get("code"),
        Some(&Value::Str("storage/invalid-path".into()))
    );
}
