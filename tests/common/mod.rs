//! テスト共有ヘルパー。各 integration test から `mod common;` で使う。

pub mod parity;
pub mod query_model;
pub mod script_model;
pub mod value_model;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use flare::{
    run_script_with_firestore, run_script_with_firestore_and_limits, Firestore, InMemoryFirestore,
    RuntimeLimits, Value,
};

#[allow(dead_code)]
static NEXT_UNIQUE: AtomicU64 = AtomicU64::new(0);

/// 同じプロセス内でも衝突しない一意な ID を返す。process ID と時刻も組み合わせるため、
/// integration test binary を分けて実行しても同じ永続 emulator 上で衝突しない。
#[allow(dead_code)]
pub(crate) fn unique(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after Unix epoch")
        .as_nanos();
    let sequence = NEXT_UNIQUE.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{nanos}_{sequence}", std::process::id())
}

/// test 固有の ancestor document。配下の collection を別の test と共有しない。
#[allow(dead_code)]
pub(crate) fn test_namespace(test_name: &str) -> String {
    format!("_flare_tests/{test_name}_{}", unique("run"))
}

/// test 固有の subcollection。通常の emulator integration test fixture はここへ書く。
#[allow(dead_code)]
pub(crate) fn test_collection(test_name: &str) -> String {
    format!("{}/docs", test_namespace(test_name))
}

/// `Value::Map` リテラル。キーは文字列式なら何でもよい(`&str` を想定)。
#[macro_export]
macro_rules! map {
    ($($k:expr => $v:expr),* $(,)?) => {
        Value::from(
            [$( ( ($k).to_string(), ($v)) ),*]
                .into_iter()
                .collect::<std::collections::BTreeMap<String, Value>>(),
        )
    };
}

/// `set` 等の書き込みバリデーションが返す `FlareError` を確認するヘルパー。
#[allow(dead_code)]
pub(crate) fn assert_runtime_write_error(err: Box<dyn std::error::Error>) {
    use flare::{ErrorKind, FlareError};

    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("write validation should produce a FlareError");
    assert_eq!(ferr.kind, ErrorKind::Runtime, "{ferr}");
    assert!(
        ferr.message.contains("unsupported value in write"),
        "{ferr}"
    );
}

/// `{a: {a: ... {a: 1}}}` のネストした Map リテラル source。
#[allow(dead_code)]
pub(crate) fn nested_map_literal(levels: usize) -> String {
    let mut literal = "1".to_string();
    for _ in 0..levels {
        literal = format!("{{a: {literal}}}");
    }
    literal
}

/// `nested_map_literal` を eval した期待値。
#[allow(dead_code)]
pub(crate) fn nested_map_value(levels: usize) -> Value {
    let mut value = Value::Int(1);
    for _ in 0..levels {
        value = Value::from(BTreeMap::from([("a".to_string(), value)]));
    }
    value
}

/// `c0/d0/c1/d1/...` の document path。
#[allow(dead_code)]
pub(crate) fn document_path(pairs: usize) -> String {
    (0..pairs)
        .map(|index| format!("c{index}/d{index}"))
        .collect::<Vec<_>>()
        .join("/")
}

/// `_flare_tests/<first>/c1/d1/...` の document path。emulator 上の
/// 共有 namespace を汚染せず、`unique` な prefix を使う側に合わせる。
#[allow(dead_code)]
pub(crate) fn document_path_with_pairs(first_document_id: &str, pairs: usize) -> String {
    let mut segments = vec!["_flare_tests".to_string(), first_document_id.to_string()];
    for index in 1..pairs {
        segments.push(format!("c{index}"));
        segments.push(format!("d{index}"));
    }
    segments.join("/")
}

/// script を in-memory と渡された backend の両方で実行し、`Result<Value, String>`
/// が一致することを確認する。spec §12 の「両バックエンドの観測可能な挙動の
/// 一致」を literal copy ではなく実行した結果の比較で固定する。
#[allow(dead_code)]
pub(crate) fn assert_parity_result<F: Firestore>(
    script: &str,
    firestore: F,
) -> Result<Value, String> {
    let memory =
        run_script_with_firestore(script, InMemoryFirestore::default()).map_err(|e| e.to_string());
    let emulated = run_script_with_firestore(script, firestore).map_err(|e| e.to_string());
    assert_eq!(
        emulated, memory,
        "emulator diverged from in-memory for script:\n{script}"
    );
    memory
}

/// `assert_parity_result` に加えて、期待値の等価も検査する。
#[allow(dead_code)]
pub(crate) fn assert_parity_ok<F: Firestore>(script: &str, firestore: F, expected: Value) {
    let result = assert_parity_result(script, firestore);
    assert_eq!(
        result,
        Ok(expected),
        "in-memory output diverged from expected for script:\n{script}"
    );
}

/// `assert_parity_result` のエラー版。両バックエンドのエラー文字列が完全一致し、
/// `expected_message` と一致することを確認する。
#[allow(dead_code)]
pub(crate) fn assert_parity_err<F: Firestore>(script: &str, firestore: F, expected_message: &str) {
    let result = assert_parity_result(script, firestore);
    assert_eq!(
        result,
        Err(expected_message.to_string()),
        "in-memory error diverged from expected for script:\n{script}"
    );
}

/// `assert_parity_ok` の limits 版。
#[allow(dead_code)]
pub(crate) fn assert_parity_ok_with_limits<F, G>(
    script: &str,
    make_firestore: G,
    limits: RuntimeLimits,
    expected: Value,
) where
    F: Firestore,
    G: Fn() -> F,
{
    let memory = run_script_with_firestore_and_limits(script, InMemoryFirestore::default(), limits)
        .map_err(|e| e.to_string());
    let emulated = run_script_with_firestore_and_limits(script, make_firestore(), limits)
        .map_err(|e| e.to_string());
    assert_eq!(
        emulated, memory,
        "emulator diverged from in-memory for script:\n{script}"
    );
    assert_eq!(
        memory,
        Ok(expected),
        "in-memory output diverged from expected for script:\n{script}"
    );
}
