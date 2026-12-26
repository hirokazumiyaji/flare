//! Storage emulator CRUD integration tests.
//!
//! These tests are skipped unless FIREBASE_STORAGE_EMULATOR_HOST is set by
//! `firebase emulators:exec`. The unit tests in `src/storage/emulator.rs`
//! cover the same REST contract with a fake transport when Firebase CLI is
//! unavailable.

use std::cell::RefCell;
use std::error::Error;

use flare::storage::{InMemoryStorage, Storage, StorageMetadata};
use flare::{run_script_with_storage, StorageEmulator, Value};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;
use proptest::test_runner::{Config, TestRunner};

fn emulator() -> Option<StorageEmulator> {
    match StorageEmulator::from_env() {
        Ok(emulator) => emulator,
        Err(error) => {
            panic!(
                "FIREBASE_STORAGE_EMULATOR_HOST is configured, but emulator setup failed: {error}"
            )
        }
    }
}

fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}_{n}")
}

#[test]
fn storage_emulator_crud_and_lossless_binary_round_trip() {
    let Some(storage) = emulator() else {
        eprintln!("skip: FIREBASE_STORAGE_EMULATOR_HOST is not set");
        return;
    };
    let path = format!("flare-tests/{}", unique("crud"));
    let script = format!(
        r#"
payload = bytes([0, 255, 128, 10, 0])
before = Storage.exists("{path}")
uploaded = storage_upload("{path}", payload, content_type: "application/octet-stream")
downloaded = storage_download("{path}")
meta = storage_metadata("{path}")
[downloaded, meta["name"], meta["content_type"], meta["size"], before, Storage.exists("{path}")]
"#
    );
    let out = run_script_with_storage(&script, storage).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bytes(vec![0, 255, 128, 10, 0].into()),
            Value::from(path.clone()),
            Value::from("application/octet-stream"),
            Value::Int(5),
            Value::Bool(false),
            Value::Bool(true),
        ])
    );
}

/// `src/storage/memory.rs` tests what the in-memory backend does.
#[test]
fn storage_emulator_agrees_with_in_memory() {
    let Some(emulator) = emulator() else {
        eprintln!("skip: FIREBASE_STORAGE_EMULATOR_HOST is not set");
        return;
    };
    let emulator = RefCell::new(emulator);
    // The emulator decodes a name in the URL twice, so there is no `%` here.
    let name = "[a-zA-Z0-9 ._~!$&'()*+,;=:@?#\\[\\]\"<>\\\\^`{|}é日😀-]{1,6}";
    let path = vec(name, 1..4).prop_map(|names| names.join("/"));
    let kinds = [
        "text/plain",
        "image/PNG",
        "a/b; c=\"d\"",
        "application/x-www-form-urlencoded",
    ];
    let data = prop_oneof![
        vec(any::<u8>(), 0..20),
        (vec(any::<u8>(), 1), 0..40_000usize).prop_map(|(byte, n)| byte.repeat(n)),
    ];
    let upload = (data, select(kinds.to_vec())).prop_map(Some);
    let calls = vec(prop_oneof![2 => upload, 1 => Just(None)], 1..5);
    let outcome = TestRunner::new(Config::with_cases(100)).run(&(path, calls), |(path, calls)| {
        let path = format!("{}/{path}", unique("agree")).parse().unwrap();
        let mut memory = InMemoryStorage::default();
        for call in calls {
            let run = |storage: &mut dyn Storage| {
                let known = |metadata: StorageMetadata| StorageMetadata {
                    name: metadata.name,
                    content_type: metadata.content_type,
                    size: metadata.size,
                    metageneration: metadata.metageneration,
                    ..StorageMetadata::default()
                };
                let text = |error: Box<dyn Error>| error.to_string();
                let changed = match &call {
                    Some((data, kind)) => storage.upload(&path, data, kind).map(known),
                    None => storage.delete(&path).map(|()| StorageMetadata::default()),
                };
                let metadata = storage.metadata(&path).map(known);
                let data = storage.download(&path);
                (
                    changed.map_err(text),
                    metadata.map_err(text),
                    data.map_err(text),
                )
            };
            prop_assert_eq!(run(&mut memory), run(&mut *emulator.borrow_mut()));
        }
        Ok(())
    });
    outcome.unwrap_or_else(|failure| panic!("{failure}"));
}
