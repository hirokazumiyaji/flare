//! Integration tests against the Firestore emulator (`FIRESTORE_EMULATOR_HOST`).
//! Locally: build with `--features emulator`, start the emulator, or skip when
//! the host is unset. A configured but invalid or unreachable emulator is a
//! test failure, not a skip. CI: see `.github/workflows/ci.yml`
//! (`firebase emulators:exec` sets the host automatically).

#[macro_use]
mod common;

use common::query_model;
use common::{
    assert_parity_ok, assert_parity_ok_with_limits, assert_parity_result,
    assert_runtime_write_error, document_path_with_pairs, nested_map_literal, nested_map_value,
    parity, test_collection, test_namespace, unique,
};
use firestore::{FirestoreDb, FirestoreDbOptions};
use flare::run_script_with_firestore;
use flare::run_script_with_firestore_and_limits;
use flare::run_script_with_limits;
use flare::runtime::Runtime;
use flare::value::{QueryFilter, QueryOp, QueryRef, QuerySource};
use flare::{
    EmulatorAuth, ErrorKind, Firestore, FirestoreEmulator, FlareError, InMemoryFirestore,
    RuntimeLimits, Value,
};
use gcloud_sdk::google::firestore::v1::{
    value, write, ArrayValue, CommitRequest, Document, MapValue, Value as SdkValue, Write,
};
use gcloud_sdk::tonic::Request;
use std::collections::HashMap;

fn emulator() -> Option<FirestoreEmulator> {
    match FirestoreEmulator::try_from_env() {
        Ok(Some(emulator)) => Some(emulator),
        Ok(None) => None,
        Err(error) => {
            panic!("FIRESTORE_EMULATOR_HOST is configured, but emulator setup failed: {error}")
        }
    }
}

/// `tests/property.rs` compares the in-memory backend with the same model.
#[test]
fn emulator_queries_agree_with_the_model() {
    let Some(emulator) = emulator() else {
        return;
    };
    let emulator = std::cell::RefCell::new(emulator);
    let root = test_namespace("query_model");
    let case = query_model::arb_case(&root, &unique("items"));
    proptest::test_runner::TestRunner::new(proptest::test_runner::Config::with_cases(100))
        .run(&case, |case| case.check(&mut *emulator.borrow_mut()))
        .unwrap_or_else(|failure| panic!("{failure}"));
}

fn reference_value(project: &str, database: &str, path: &str) -> SdkValue {
    SdkValue {
        value_type: Some(value::ValueType::ReferenceValue(format!(
            "projects/{project}/databases/{database}/documents/{path}"
        ))),
    }
}

fn map_value(fields: impl IntoIterator<Item = (&'static str, SdkValue)>) -> SdkValue {
    SdkValue {
        value_type: Some(value::ValueType::MapValue(MapValue {
            fields: fields
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect::<HashMap<_, _>>(),
        })),
    }
}

fn array_value(values: impl IntoIterator<Item = SdkValue>) -> SdkValue {
    SdkValue {
        value_type: Some(value::ValueType::ArrayValue(ArrayValue {
            values: values.into_iter().collect(),
        })),
    }
}

fn int_value(value: i64) -> SdkValue {
    SdkValue {
        value_type: Some(value::ValueType::IntegerValue(value)),
    }
}

fn string_value(value: impl Into<String>) -> SdkValue {
    SdkValue {
        value_type: Some(value::ValueType::StringValue(value.into())),
    }
}

fn double_value(value: f64) -> SdkValue {
    SdkValue {
        value_type: Some(value::ValueType::DoubleValue(value)),
    }
}

fn matching_row_fields(payload: &str) -> HashMap<String, SdkValue> {
    HashMap::from([
        ("x".to_string(), int_value(1)),
        ("y".to_string(), int_value(2)),
        ("payload".to_string(), string_value(payload)),
    ])
}

fn seed_reference_documents(
    project_id: &str,
    collection_id: &str,
    documents: impl IntoIterator<Item = (&'static str, HashMap<String, SdkValue>)>,
) {
    let host = std::env::var("FIRESTORE_EMULATOR_HOST").expect("emulator host");
    let url = if host.contains("://") {
        host
    } else {
        format!("http://{host}")
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("create test runtime");
    let options = FirestoreDbOptions::new(project_id.to_string()).with_firebase_api_url(url);
    let db = runtime
        .block_on(FirestoreDb::with_options(options))
        .expect("connect test Firestore client");
    // These documents hold values flare cannot write (double, geo_point,
    // external reference), so they are seeded with a raw Firestore `commit`
    // instead of `set()`. The `firestore` crate's low-level helpers became
    // private in 0.57; the gRPC surface they wrapped is still public, and a
    // commit is the smallest request that writes an arbitrary `Document`.
    let database = db.get_database_path().to_string();
    let writes: Vec<Write> = documents
        .into_iter()
        .map(|(id, fields)| {
            let document = Document {
                name: format!("{database}/documents/{collection_id}/{id}"),
                fields,
                create_time: None,
                update_time: None,
            };
            Write {
                // An `update` write without a field mask overwrites every
                // field, which is what seeding needs. gcloud-sdk 0.32 types
                // `update_transforms` as a flat list of `FieldTransform`, so
                // there is no `DocumentTransform` to fill in.
                update_mask: None,
                update_transforms: vec![],
                current_document: None,
                operation: Some(write::Operation::Update(document)),
            }
        })
        .collect();
    runtime
        .block_on(db.client().get().commit(Request::new(CommitRequest {
            database: database.clone(),
            writes,
            transaction: vec![],
            request_options: None,
        })))
        .expect("seed reference documents");
}

#[test]
fn production_config_denies_firestore_writes() {
    if std::env::var("FLARE_FIRESTORE_RULES").as_deref() != Ok("deny") {
        return;
    }

    // 既定の `owner` 資格は emulator の admin で security rules を
    // バイパスするため、deny .rules の検証には admin でない資格が要る。
    // (owner のままだと書き込みが成功し、この検査は Always-green に
    // なってしまう。実測で `Ok` になって確認済み。)
    let fs = FirestoreEmulator::from_env_with_auth(EmulatorAuth::EnforceRules)
        .expect("the deny-rules check must run with an emulator");
    let doc_path = format!("production_guard/{}", unique("write"));
    let script = format!("set(doc(\"{doc_path}\"), {{value: \"blocked\"}})");
    let err = run_script_with_firestore(&script, fs).unwrap_err();
    let message = err.to_string();
    // emulator は rules 違反を gRPC の PermissionDenied(英語メッセージ
    // "The caller does not have permission...")として返すので、
    // PERMISSION_DENIED / permission / "does not have permission" を
    // すべて「拒否された」証拠として扱う。
    let lower = message.to_ascii_lowercase();
    assert!(
        message.contains("PERMISSION_DENIED")
            || lower.contains("permission denied")
            || lower.contains("does not have permission"),
        "expected a permission error, got: {message}"
    );
}

#[test]
fn firestore_global_functions_with_emulator() {
    let Some(fs) = emulator() else {
        return;
    };
    let doc_path = format!("{}/smoke", test_collection("global_functions"));
    let script = format!("set(doc(\"{doc_path}\"), {{value: \"ok\"}})\nget(\"{doc_path}\")");
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, map! {"value" => Value::from("ok")});
}

#[test]
fn emulator_document_name_filters_match_relative_paths() {
    let Some(fs) = emulator() else {
        return;
    };
    // Scope fixtures to a per-run subcollection: the emulator is shared
    // across tests, so an unscoped `!=` would also match other tests' docs.
    let id = unique("name_filter");
    let a = format!("users/{id}/docs/a");
    let b = format!("users/{id}/docs/b");
    let col = format!("users/{id}/docs");
    let script = format!(
        r#"set("{a}", {{n: 1}})
set("{b}", {{n: 2}})
[
  col("{col}").where("__name__", "==", "{a}").get().map {{ |r| r["__name__"] }},
  col("{col}").where("__name__", "!=", "{a}").get().map {{ |r| r["__name__"] }},
  col("{col}").where("__name__", "in", ["{a}", "{b}"]).get().map {{ |r| r["__name__"] }},
  col("{col}").where("__name__", ">", "{a}").get().map {{ |r| r["__name__"] }},
  col("{col}").where("__name__", "<=", "{a}").get().map {{ |r| r["__name__"] }}
]"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    let Value::Array(rows) = out else {
        panic!("expected array");
    };
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0], Value::from(vec![Value::from(a.clone())]));
    assert_eq!(rows[1], Value::from(vec![Value::from(b.clone())]));
    assert_eq!(
        rows[2],
        Value::from(vec![Value::from(a.clone()), Value::from(b.clone())])
    );
    // `>` / `<=` on `__name__` compare relative paths lexicographically (#406).
    assert_eq!(rows[3], Value::from(vec![Value::from(b)]));
    assert_eq!(rows[4], Value::from(vec![Value::from(a)]));
}

#[test]
fn emulator_accepts_1500_byte_path_segment() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let id = "x".repeat(1500);
    let collection = format!("users/{}/docs", unique("id_limit"));
    let path = format!("{collection}/{id}");
    let source = format!(
        r#"set("{path}", {{ok: true}})
get("{path}")"#
    );
    let out = run_script_with_firestore(&source, fs).unwrap();
    assert_eq!(out, map! {"ok" => Value::Bool(true)});
}

#[test]
fn emulator_merge_set() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let p = unique("merge");
    let path = format!("users/{p}");
    // Same pattern as in-memory keyword merge test (lib.rs).
    let script = format!(
        "set(\"{path}\", {{count: 1}})\nset(\"{path}\", {{count: 2}}, merge: true)\nget(\"{path}\")"
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, map! {"count" => Value::Int(2)});
}

#[test]
fn emulator_query_where_and_limit() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("query_where_and_limit");
    let script = format!(
        r#"set("{collection}/z", {{age: 10}})
set("{collection}/a", {{age: 30}})
set("{collection}/m", {{age: 25}})
col("{collection}").where("age", ">=", 20).limit(2).get()"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    let Value::Array(rows) = out else {
        panic!("expected array");
    };
    assert_eq!(rows.len(), 2);
    for (row, suffix) in rows.iter().zip(["a", "m"]) {
        let Value::Map(m) = row else {
            panic!("expected map row");
        };
        assert_eq!(
            m.get("__name__"),
            Some(&Value::from(format!("{collection}/{suffix}")))
        );
    }
}

#[test]
fn emulator_query_field_paths_match_in_memory() {
    // Simple, implicitly quoted, explicitly quoted, nested, and __name__ paths
    // use the same field-path contract in both backends.
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let run = unique("qfp");
    let one = format!("users/{run}/rows/one");
    let two = format!("users/{run}/rows/two");
    let script = format!(
        r#"set("{one}", {{"a-b": 1, "a.b": 2, profile: {{age: 3}}}})
set("{two}", {{"a-b": 9, "a.b": 8, profile: {{age: 1}}}})
[
  col("users/{run}/rows").where("a-b", "==", 1).get()[0]["__name__"],
  col("users/{run}/rows").where("`a.b`", "==", 2).get()[0]["__name__"],
  col("users/{run}/rows").where("profile.age", ">=", 3).get()[0]["__name__"],
  col("users/{run}/rows").where("__name__", "==", "{one}").get().len(),
  col("users/{run}/rows").where("__name__", "==", doc("{two}")).get().len(),
  col("users/{run}/rows").order_by("a-b", "asc").get()[0]["__name__"]
]"#,
    );
    // `order_by("a-b", "asc")` は `one`(a-b: 1)が `two`(a-b: 9)より前。
    // in-memory の parity テストと同じ並びを期待する。
    assert_parity_ok(
        &script,
        fs,
        Value::from(vec![
            Value::from(one.clone()),
            Value::from(one.clone()),
            Value::from(one.clone()),
            Value::Int(1),
            Value::Int(1),
            Value::from(one),
        ]),
    );
}

#[test]
fn emulator_rejects_invalid_query_field_paths_before_rpc() {
    let run = unique("qfp_invalid");
    for field in ["", "a.", ".a", "a..b", "`unterminated"] {
        let Some(fs) = emulator() else {
            eprintln!("skip: no emulator");
            return;
        };
        let script = format!(
            r#"col("users/{run}/rows").where("{}", "==", 1).get()"#,
            field
        );
        let err = run_script_with_firestore(&script, fs).unwrap_err();
        assert!(
            format!("{err}").contains("invalid field path"),
            "{field}: {err}"
        );
    }
}

#[test]
fn emulator_query_result_budget_uses_the_bounded_stream_path() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let run = unique("budget");
    let script = format!(
        r#"set("users/{run}/rows/a", {{kind: "match"}})
set("users/{run}/rows/b", {{kind: "match"}})
col("users/{run}/rows").where("kind", "==", "match").get()"#
    );
    let limits = RuntimeLimits::default().with_max_query_results(1);
    let err = run_script_with_firestore_and_limits(&script, fs, limits).unwrap_err();
    assert!(
        format!("{err}").contains("query result limit exceeded (max 1)"),
        "{err}"
    );
}

#[test]
fn emulator_count_fallback_stops_at_the_query_result_budget() {
    // Two equality filters leave one filter for the local matcher, so
    // `count()` cannot use the COUNT(*) aggregation and falls back to scanning
    // candidates. Eight 128 KiB payloads make the unbounded fallback's memory
    // cost visible (about 1 MiB of payloads versus the three rows the bounded
    // fallback may touch), and the deeply nested document below proves the
    // fallback stopped instead of merely failing later.
    if emulator().is_none() {
        eprintln!("skip: no emulator");
        return;
    }
    let project = std::env::var("FIRESTORE_PROJECT_ID").unwrap_or_else(|_| "flare-test".into());
    let collection = test_collection("count_budget");
    let payload = "x".repeat(128 * 1024);
    seed_reference_documents(
        &project,
        &collection,
        ["a", "b", "c", "d", "e", "f", "g", "h"].map(|id| (id, matching_row_fields(&payload))),
    );

    let count_script =
        format!(r#"col("{collection}").where("x", "==", 1).where("y", "==", 2).count()"#);

    let err = run_script_with_firestore_and_limits(
        &count_script,
        emulator().unwrap(),
        RuntimeLimits::default().with_max_query_results(2),
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("query result limit exceeded (max 2)"),
        "{err}"
    );

    // The bound is inclusive: exactly the budget still counts every match.
    let out = run_script_with_firestore_and_limits(
        &count_script,
        emulator().unwrap(),
        RuntimeLimits::default().with_max_query_results(8),
    )
    .unwrap();
    assert_eq!(out, Value::Int(8));

    // `z` sorts after the three normal matches and is undecodable at this
    // run's deliberately small value-depth budget. An unbounded fallback would
    // decode it and report the nesting error; the bounded fallback must stop
    // at the third match and report the normal budget error before `z` is
    // ever decoded. (The stored value stays within Firestore's own 20-level
    // nesting limit, so it can be seeded.)
    let deep_collection = test_collection("count_budget_deep");
    let mut deep_fields = matching_row_fields("");
    let mut nested = int_value(0);
    for _ in 0..3 {
        nested = map_value([("nested", nested)]);
    }
    deep_fields.insert("deep".to_string(), nested);
    seed_reference_documents(
        &project,
        &deep_collection,
        [
            ("a", matching_row_fields("")),
            ("b", matching_row_fields("")),
            ("c", matching_row_fields("")),
            ("z", deep_fields),
        ],
    );
    let deep_script =
        format!(r#"col("{deep_collection}").where("x", "==", 1).where("y", "==", 2).count()"#);
    let err = run_script_with_firestore_and_limits(
        &deep_script,
        emulator().unwrap(),
        RuntimeLimits::default()
            .with_max_query_results(2)
            .with_max_value_depth(2),
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("query result limit exceeded (max 2)"),
        "the bounded fallback must stop before decoding later payloads: {err}"
    );
}

#[test]
fn emulator_order_by_existence_filter_and_max_query_results_boundary_table() {
    // #560: emulator half of the in-memory boundary table test.
    // All five documents lack the `x` field; the budget is charged on every
    // filter-matching candidate (all 5), while the returned count and get
    // results drop everything to 0 / `[]` through the `order_by("x")`
    // implicit existence filter.
    let Some(_) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let collection = test_collection("order_by_existence_budget");
    let setup = (0..5)
        .map(|i| format!("set(\"{collection}/{i}\", {{v: {i}}})\n"))
        .collect::<String>();
    let get_script = format!("{setup}col(\"{collection}\").order_by(\"x\").get()");
    let count_script = format!("{setup}col(\"{collection}\").order_by(\"x\").count()");
    let limit_zero_script = format!("{setup}col(\"{collection}\").order_by(\"x\").limit(0).get()");

    for budget in [0_usize, 4] {
        let err = run_script_with_firestore_and_limits(
            &get_script,
            emulator().unwrap(),
            RuntimeLimits::default().with_max_query_results(budget),
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains(&format!("query result limit exceeded (max {budget})")),
            "get budget={budget}: {err}",
        );
        let err = run_script_with_firestore_and_limits(
            &count_script,
            emulator().unwrap(),
            RuntimeLimits::default().with_max_query_results(budget),
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains(&format!("query result limit exceeded (max {budget})")),
            "count budget={budget}: {err}",
        );
        let out = run_script_with_firestore_and_limits(
            &limit_zero_script,
            emulator().unwrap(),
            RuntimeLimits::default().with_max_query_results(budget),
        )
        .unwrap();
        assert_eq!(out, Value::from(vec![]), "limit(0) budget={budget}");
    }

    for budget in [5_usize, 6] {
        let out = run_script_with_firestore_and_limits(
            &get_script,
            emulator().unwrap(),
            RuntimeLimits::default().with_max_query_results(budget),
        )
        .unwrap();
        assert_eq!(out, Value::from(vec![]), "get budget={budget}");
        let out = run_script_with_firestore_and_limits(
            &count_script,
            emulator().unwrap(),
            RuntimeLimits::default().with_max_query_results(budget),
        )
        .unwrap();
        assert_eq!(out, Value::Int(0), "count budget={budget}");
    }
}

#[test]
fn emulator_limit_zero_validates_filter_and_order_by_paths() {
    // #559 parity: both backends reject malformed filter/order_by paths even
    // when `limit(0)` short-circuits the scan.  The in-memory half lives in
    // `src/firestore/memory.rs::limit_zero_validates_*`; here the same
    // `QueryRef` goes directly to the emulator trait implementation so the
    // check does not depend on the runtime script surface.
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let bad_filter = QueryRef {
        source: QuerySource::Collection(test_collection("limit_zero_bad_filter")),
        filters: vec![QueryFilter {
            field: "bad`path".into(),
            op: QueryOp::Eq,
            value: Value::Int(1),
        }],
        order_by: vec![],
        offset: None,
        limit: Some(0),
    };
    for method in [
        "run_query",
        "run_query_page",
        "run_query_bounded",
        "count_query",
        "count_query_bounded",
    ] {
        let err: Box<dyn std::error::Error> = match method {
            "run_query" => fs.run_query(&bad_filter).err().unwrap(),
            "run_query_page" => fs.run_query_page(&bad_filter).err().unwrap(),
            "run_query_bounded" => fs.run_query_bounded(&bad_filter, 10).err().unwrap(),
            "count_query" => fs.count_query(&bad_filter).err().unwrap(),
            "count_query_bounded" => fs.count_query_bounded(&bad_filter, 10).err().unwrap(),
            _ => unreachable!(),
        };
        assert!(
            err.to_string().contains("invalid field path"),
            "bad filter, {method}: {err}",
        );
    }

    let bad_order = QueryRef {
        source: QuerySource::Collection(test_collection("limit_zero_bad_order")),
        filters: vec![],
        order_by: vec![("bad`path".into(), flare::value::Direction::Asc)],
        offset: None,
        limit: Some(0),
    };
    for method in [
        "run_query",
        "run_query_page",
        "run_query_bounded",
        "count_query",
        "count_query_bounded",
    ] {
        let err: Box<dyn std::error::Error> = match method {
            "run_query" => fs.run_query(&bad_order).err().unwrap(),
            "run_query_page" => fs.run_query_page(&bad_order).err().unwrap(),
            "run_query_bounded" => fs.run_query_bounded(&bad_order, 10).err().unwrap(),
            "count_query" => fs.count_query(&bad_order).err().unwrap(),
            "count_query_bounded" => fs.count_query_bounded(&bad_order, 10).err().unwrap(),
            _ => unreachable!(),
        };
        assert!(
            err.to_string().contains("invalid field path"),
            "bad order_by, {method}: {err}",
        );
    }
}

#[test]
fn emulator_limit_zero_matches_in_memory_budget_behavior() {
    // The in-memory half is
    // `limit_zero_is_an_empty_page_and_is_not_a_budget_violation`. Both
    // backends short-circuit `limit(0)` before scanning, so a zero budget
    // does not reject an empty page (spec §7 / §13).
    if emulator().is_none() {
        eprintln!("skip: no emulator");
        return;
    }
    let collection = test_collection("limit_zero");
    let script = format!(
        r#"set("{collection}/a", {{n: 1}})
set("{collection}/b", {{n: 2}})
col("{collection}").order_by("n", "desc").offset(1).limit(0).get()"#
    );
    for max in [0, 1] {
        assert_parity_ok_with_limits(
            &script,
            || emulator().unwrap(),
            RuntimeLimits::default().with_max_query_results(max),
            Value::from(vec![]),
        );
    }

    // `count()` ignores `limit`, so the budget still applies on both backends.
    let count_script = format!(
        r#"set("{collection}/a", {{n: 1}})
set("{collection}/b", {{n: 2}})
col("{collection}").limit(0).count()"#
    );
    let err = run_script_with_firestore_and_limits(
        &count_script,
        emulator().unwrap(),
        RuntimeLimits::default().with_max_query_results(1),
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("query result limit exceeded (max 1)"),
        "{err}"
    );
}

#[test]
fn emulator_applies_limit_after_local_only_filters() {
    // Non-matching docs sort first (`a`) and in the middle (`m`) under
    // `__name__` order. Local-only `array_contains` must still see `z` when
    // `limit(1)` is set, whether the page comes from `run_query_page`, the
    // bounded budget path, or `--unlimited`.
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let collection = test_collection("page_after_local_filters");
    let seed = format!(
        r#"set("{collection}/a", {{tags: ["a"], kind: "other"}})
set("{collection}/m", {{tags: ["m"], kind: "other"}})
set("{collection}/z", {{tags: ["z"], kind: "match"}})"#
    );
    run_script_with_firestore(&seed, fs).unwrap();

    let expected_name = format!("{collection}/z");
    let local_only = QueryRef {
        source: QuerySource::Collection(collection.clone()),
        filters: vec![QueryFilter {
            field: "tags".to_string(),
            op: QueryOp::ArrayContains,
            value: Value::from("z"),
        }],
        order_by: vec![],
        offset: None,
        limit: Some(1),
    };
    let page = emulator().unwrap().run_query_page(&local_only).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].0, expected_name);

    let local_script = format!(
        r#"col("{collection}").where("tags", "array_contains", "z").limit(1).get().map {{ |r| r["__name__"] }}"#
    );
    let bounded = run_script_with_firestore_and_limits(
        &local_script,
        emulator().unwrap(),
        RuntimeLimits::default(),
    )
    .unwrap();
    let unlimited = run_script_with_firestore_and_limits(
        &local_script,
        emulator().unwrap(),
        RuntimeLimits::unlimited(),
    )
    .unwrap();
    let expected = Value::from(vec![Value::from(expected_name.clone())]);
    assert_eq!(bounded, expected);
    assert_eq!(unlimited, expected);

    let server_filterable = QueryRef {
        source: QuerySource::Collection(collection.clone()),
        filters: vec![QueryFilter {
            field: "kind".to_string(),
            op: QueryOp::Eq,
            value: Value::from("match"),
        }],
        order_by: vec![],
        offset: None,
        limit: Some(1),
    };
    let server_page = emulator()
        .unwrap()
        .run_query_page(&server_filterable)
        .unwrap();
    assert_eq!(server_page.len(), 1);
    assert_eq!(server_page[0].0, expected_name);

    let server_script = format!(
        r#"col("{collection}").where("kind", "==", "match").limit(1).get().map {{ |r| r["__name__"] }}"#
    );
    let server_bounded = run_script_with_firestore_and_limits(
        &server_script,
        emulator().unwrap(),
        RuntimeLimits::default(),
    )
    .unwrap();
    let server_unlimited = run_script_with_firestore_and_limits(
        &server_script,
        emulator().unwrap(),
        RuntimeLimits::unlimited(),
    )
    .unwrap();
    assert_eq!(server_bounded, expected);
    assert_eq!(server_unlimited, expected);
}

#[test]
fn emulator_collection_group_query() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let namespace = test_namespace("collection_group_query");
    let group = unique("members");
    let path_x = format!("{namespace}/teams/t1/{group}/x");
    let path_y = format!("{namespace}/teams/t2/{group}/y");
    let script = format!(
        r#"set("{path_x}", {{active: true}})
set("{path_y}", {{active: true}})
set("{path_x}/notes/n1", {{active: true}})
col_group("{group}").where("active", "==", true).get()"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    let Value::Array(rows) = out else {
        panic!("expected array");
    };
    let mut names: Vec<String> = rows
        .iter()
        .map(|row| {
            let Value::Map(row) = row else {
                panic!("expected map row");
            };
            let Some(Value::Str(name)) = row.get("__name__") else {
                panic!("expected document name");
            };
            name.to_string()
        })
        .collect();
    names.sort();
    let mut expected = vec![path_x, path_y];
    expected.sort();
    assert_eq!(names, expected);
}

#[test]
fn emulator_nested_map_roundtrip() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let path = format!("{}/nested", test_collection("nested_map_roundtrip"));
    let script = format!(
        r#"set("{path}", {{outer: {{inner: 42}}}})
get("{path}")"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, map! {"outer" => map! {"inner" => Value::Int(42)}});
}

/// Firestore の上限を超える fixture は source の 1 MiB budget に収まらない
/// ことがあるため、source 長だけ広げる。Firestore の制限自体は
/// `RuntimeLimits` では無効化されない。
fn firestore_limit_limits() -> RuntimeLimits {
    RuntimeLimits::default().with_max_source_bytes(4 * 1024 * 1024)
}

/// issue #330 の表の全ケースで、in-memory と emulator が同じ位置の同じ文言を
/// 返すことを確認する。制限は共有 validator が RPC 前に判定するため、
/// emulator 側は server に到達しない。
#[test]
fn emulator_size_depth_path_and_timestamp_limits_match_in_memory() {
    if emulator().is_none() {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    }
    let run = unique("limits");
    let over_value = "x".repeat(1_048_500);
    let over_entity_a = "x".repeat(600_000);
    let over_entity_b = "y".repeat(448_575);
    let deep = nested_map_literal(21);
    let long_field = "x".repeat(1501);

    let half_entity_a = "x".repeat(600_000);
    let half_entity_b = "y".repeat(500_000);

    let cases = [
        // 1,048,500 バイトの Str
        format!(r#"set("users/{run}/value", {{payload: "{over_value}"}})"#),
        // entity 合計 > 1 MiB
        format!(r#"set("users/{run}/entity", {{a: "{over_entity_a}", b: "{over_entity_b}"}})"#),
        // 既存の 600 KB に 500 KB を足して 1 MiB を超える
        format!(
            r#"set("users/{run}/grow", {{m: {{a: "{half_entity_a}"}}}})
update("users/{run}/grow", {{"m.b": "{half_entity_b}"}})"#,
        ),
        // 21 段の Map
        format!(r#"set("users/{run}/depth", {{v: {deep}}})"#),
        // dotted update key + 20 段の Map は document の 21 段目になる
        format!(
            r#"set("users/{run}/dotted_update", {{}})
update("users/{run}/dotted_update", {{"p.q": {}}})"#,
            nested_map_literal(20)
        ),
        // dotted merge set も同じ
        format!(
            r#"set("users/{run}/dotted_merge", {{"p.q": {}}}, merge: true)"#,
            nested_map_literal(20)
        ),
        // 102 ペア(204 セグメント)の document path
        format!(
            r#"set("{}", {{ok: true}})"#,
            document_path_with_pairs(&run, 102)
        ),
        // 1,500 / 1,501 バイトの where field path(emulator は 1,500 で拒否)
        format!(r#"col("users").where("{long_field}", "==", 1).get()"#),
        format!(
            r#"col("users").where("{}", "==", 1).get()"#,
            "x".repeat(1500)
        ),
        // timestamp(i64::MAX)
        format!(r#"set("users/{run}/timestamp", {{t: timestamp(9223372036854775807)}})"#),
    ];

    for source in cases {
        let Some(fs) = emulator() else {
            eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
            return;
        };
        let limits = firestore_limit_limits();
        let memory_err = run_script_with_limits(&source, limits).unwrap_err();
        let emulator_err = run_script_with_firestore_and_limits(&source, fs, limits).unwrap_err();
        assert_eq!(
            format!("{memory_err}"),
            format!("{emulator_err}"),
            "backends must report the same error for {source}"
        );
        use flare::{ErrorKind, FlareError};
        let ferr = memory_err
            .downcast_ref::<FlareError>()
            .expect("limit violations should produce a FlareError");
        assert_eq!(ferr.kind, ErrorKind::Runtime, "{ferr}");
        assert!(
            ferr.span.is_some(),
            "limit errors must carry a source position: {ferr}"
        );
    }
}

#[test]
fn emulator_accepts_maps_at_the_twenty_level_boundary() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let path = format!("{}/depth20", test_collection("depth_boundary"));
    let script = format!(
        r#"set("{path}", {{v: {}}})
get("{path}")"#,
        nested_map_literal(20)
    );
    let out = run_script_with_firestore_and_limits(&script, fs, firestore_limit_limits()).unwrap();
    assert_eq!(out, map! {"v" => nested_map_value(20)});
}

#[test]
fn emulator_accepts_query_field_paths_under_1500_bytes() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("field_path_limit");
    let field = "x".repeat(1499);
    let script = format!(
        r#"set("{collection}/one", {{ok: true}})
col("{collection}").where("{field}", "==", 1).get().len()"#
    );
    let out = run_script_with_firestore_and_limits(&script, fs, firestore_limit_limits()).unwrap();
    assert_eq!(out, Value::Int(0));
}

#[test]
fn emulator_accepts_dotted_updates_at_the_nineteen_map_boundary() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let run = unique("dotted_boundary");
    // `update` keeps the nested value as-is at the dotted path, so `p.q +
    // 19` levels of `a` fit inside the document depth / field-path limits
    // (spec §6). Merge `set` now expands nested plain Maps to leaf field
    // paths (#405), so its boundary shifts — covered by
    // `emulator_accepts_merge_set_at_the_eighteen_nested_map_boundary`.
    let value = nested_map_literal(19);
    let script = format!(
        r#"set("users/{run}/docs/update", {{}})
update("users/{run}/docs/update", {{"p.q": {value}}})
get("users/{run}/docs/update")["p"]["q"]"#
    );
    let out = run_script_with_firestore_and_limits(&script, fs, firestore_limit_limits()).unwrap();
    assert_eq!(out, nested_map_value(19));
}

#[test]
fn emulator_accepts_merge_set_at_the_eighteen_nested_map_boundary() {
    // #405: merge `set` with a nested plain Map value expands to leaf field
    // paths. The per-path 20-segment limit caps how deep the nest can go
    // under a dotted top-level key. `p.q` plus 18 nested `a` segments
    // reaches 20 segments total and is accepted.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let run = unique("merge_boundary");
    let value = nested_map_literal(18);
    let script = format!(
        r#"set("users/{run}/docs/merge", {{"p.q": {value}}}, merge: true)
get("users/{run}/docs/merge")["p"]["q"]"#
    );
    let out = run_script_with_firestore_and_limits(&script, fs, firestore_limit_limits()).unwrap();
    assert_eq!(out, nested_map_value(18));
}

#[test]
fn emulator_accepts_a_document_path_at_the_100_pair_boundary() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let path = document_path_with_pairs(&unique("path100"), 100);
    let script = format!(
        r#"set("{path}", {{ok: true}})
get("{path}")"#
    );
    let out = run_script_with_firestore_and_limits(&script, fs, firestore_limit_limits()).unwrap();
    assert_eq!(out, map! {"ok" => Value::Bool(true)});
}

#[test]
fn emulator_value_validation_matches_in_memory() {
    // The preflight validator must reject these before the emulator RPC, with
    // the same rules as the in-memory backend.
    let run = unique("values");
    for (source, expected) in [
        (
            format!(r#"set("users/{run}/docs/direct", {{values: [[1]]}})"#),
            "Nested arrays",
        ),
        (
            format!(r#"set("users/{run}/docs/empty", {{"": 1}})"#),
            "empty string",
        ),
        (
            format!(r#"set("users/{run}/docs/reserved", {{__name__: 1}})"#),
            "reserved",
        ),
        (
            format!(r#"set("users/{run}/docs/nested", {{outer: [{{"__secret__": 1}}]}})"#),
            "reserved",
        ),
    ] {
        let Some(fs) = emulator() else {
            eprintln!("skip: no emulator");
            return;
        };
        let result = assert_parity_result(&source, fs);
        let err = result.expect_err("expected the preflight validator to reject this write");
        assert!(err.contains(expected), "{source}: {err}");
    }

    let Some(fs) = emulator() else {
        return;
    };
    let path = format!("users/{run}/docs/valid");
    let source = format!(
        r#"set("{path}", {{rows: [{{values: [1, 2]}}, {{values: [3]}}]}})
get("{path}")"#
    );
    assert_parity_ok(
        &source,
        fs,
        map! {
            "rows" => Value::from(vec![
                map! {"values" => Value::from(vec![Value::Int(1), Value::Int(2)])},
                map! {"values" => Value::from(vec![Value::Int(3)])},
            ])
        },
    );
}

#[test]
fn emulator_bytes_roundtrip_and_query_equality() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let run = unique("bytes");
    let script = format!(
        r#"
set("files/{run}/docs/a", {{payload: bytes([0, 255]), parts: [bytes(""), bytes([0, 127, 128, 255])], meta: {{checksum: bytes([1, 2])}}}})
set("files/{run}/docs/b", {{payload: bytes([1, 0])}})
set("files/{run}/docs/c", {{payload: bytes([0, 255, 1])}})
rows = col("files/{run}/docs").where("payload", "==", bytes([0, 255])).get()
[
  get("files/{run}/docs/a")["payload"],
  get("files/{run}/docs/a")["parts"],
  rows[0]["meta"],
  rows.len(),
  col("files/{run}/docs").order_by("payload", "asc").get().map {{ |row| row["__name__"] }},
]
"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bytes(vec![0, 255].into()),
            Value::from(vec![
                Value::Bytes(vec![].into()),
                Value::Bytes(vec![0, 127, 128, 255].into()),
            ]),
            map! {"checksum" => Value::Bytes(vec![1, 2].into())},
            Value::Int(1),
            Value::from(vec![
                Value::from(format!("files/{run}/docs/a")),
                Value::from(format!("files/{run}/docs/c")),
                Value::from(format!("files/{run}/docs/b")),
            ]),
        ])
    );
}

#[test]
fn emulator_doc_ref_field_round_trips_through_get_and_set() {
    // Spec §6: `DocRef` is a writable value on both backends. The emulator
    // used to reject the write with `unsupported value in emulator write`,
    // which broke `get -> set` round trips for documents whose fields hold
    // references.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let run = unique("docref");
    let doc = format!("users/{run}/docs/original");
    let owner = format!("users/{run}/refs/owner");
    let tag = format!("users/{run}/refs/t1");
    let script = format!(
        r#"set("{doc}", {{owner: doc("{owner}"), tags: [doc("{tag}")], meta: {{owner: doc("{owner}")}}, n: 1}})
get("{doc}")"#
    );
    assert_parity_ok(
        &script,
        fs,
        map! {
            "owner" => Value::DocRef(flare::value::DocRef { path: owner.clone() }),
            "tags" => Value::from(vec![Value::DocRef(flare::value::DocRef { path: tag })]),
            "meta" => map! {
                "owner" => Value::DocRef(flare::value::DocRef { path: owner }),
            },
            "n" => Value::Int(1),
        },
    );
}

#[test]
fn emulator_server_timestamp_resolves() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let p = unique("st");
    let path = format!("users/{p}");
    let script = format!("set(\"{path}\", {{t: server_timestamp()}})\nget(\"{path}\")");
    let out = run_script_with_firestore(&script, fs).unwrap();
    let Value::Map(m) = out else {
        panic!("expected map");
    };
    assert!(matches!(m.get("t"), Some(Value::Timestamp(_))));
}

fn timestamp_value(seconds: i64, nanos: i32) -> SdkValue {
    SdkValue {
        value_type: Some(value::ValueType::TimestampValue(prost_types::Timestamp {
            seconds,
            nanos,
        })),
    }
}

#[test]
fn emulator_timestamp_equality_keeps_same_second_nanos() {
    // Server timestamps (and other raw writes) keep nanos. Flare reads them
    // as second-precision Timestamps. Equality and range queries must still
    // find rows whose stored nanos sit inside that Flare second.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let project = std::env::var("FIRESTORE_PROJECT_ID").unwrap_or_else(|_| "flare-test".into());
    let collection = format!("ts_eq_{}", unique("run"));
    let second = 1_700_000_000i64;
    seed_reference_documents(
        &project,
        &collection,
        [
            (
                "start",
                HashMap::from([("ts".to_string(), timestamp_value(second, 0))]),
            ),
            (
                "mid",
                HashMap::from([("ts".to_string(), timestamp_value(second, 500_000_000))]),
            ),
            (
                "prev",
                HashMap::from([("ts".to_string(), timestamp_value(second - 1, 999_999_999))]),
            ),
            (
                "next",
                HashMap::from([("ts".to_string(), timestamp_value(second + 1, 0))]),
            ),
        ],
    );

    let script = format!(
        r#"t = timestamp({second})
[
  col("{collection}").where("ts", "==", t).get().map {{ |r| r["__name__"] }},
  col("{collection}").where("ts", ">=", t).get().len(),
  col("{collection}").where("ts", ">", t).get().len(),
  col("{collection}").where("ts", "<=", t).get().len(),
  col("{collection}").where("ts", "<", t).get().len(),
]"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    let Value::Array(rows) = out else {
        panic!("expected array, got {out:?}");
    };
    assert_eq!(rows.len(), 5);
    let Value::Array(eq_paths) = &rows[0] else {
        panic!("expected equality paths, got {:?}", rows[0]);
    };
    let mut names: Vec<String> = eq_paths
        .iter()
        .map(|value| match value {
            Value::Str(path) => path.to_string(),
            other => panic!("expected path string, got {other:?}"),
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![format!("{collection}/mid"), format!("{collection}/start"),]
    );
    assert_eq!(rows[1], Value::Int(3)); // start, mid, next
    assert_eq!(rows[2], Value::Int(1)); // next only
    assert_eq!(rows[3], Value::Int(3)); // prev, start, mid
    assert_eq!(rows[4], Value::Int(1)); // prev only
}

#[test]
fn emulator_read_back_timestamp_equals_source_doc() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("ts_readback");
    let path = format!("{collection}/one");
    let script = format!(
        r#"set("{path}", {{ts: server_timestamp()}})
doc = get("{path}")
t = doc["ts"]
col("{collection}").where("ts", "==", t).get().len()"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, Value::Int(1));
}

#[test]
fn emulator_server_timestamp_count_matches_after_round_trip() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("ts_count_rt");
    let path = format!("{collection}/one");
    let script = format!(
        r#"set("{path}", {{ts: server_timestamp()}})
t = get("{path}")["ts"]
[
  col("{collection}").where("ts", "==", t).count(),
  col("{collection}").where("ts", "<=", t).count(),
  col("{collection}").where("ts", "==", t).get().len(),
]"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::Int(1), Value::Int(1)])
    );
}

#[test]
fn emulator_server_timestamp_is_shared_within_batch_and_transaction_commits() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    // ドキュメント path はセグメント数が偶数でなければならないため、run ごとの
    // subcollection(`users/{run}/docs/...`)へ fixture を置く。
    let collection = format!("users/{}/docs", unique("stcommit"));
    let script = format!(
        r#"
batch {{
  set("{collection}/batch_1", {{a: server_timestamp(), b: server_timestamp()}})
  set("{collection}/batch_2", {{c: server_timestamp()}})
}}
transaction {{
  set("{collection}/tx_1", {{a: server_timestamp(), b: server_timestamp()}})
  set("{collection}/tx_2", {{c: server_timestamp()}})
}}
[
  get("{collection}/batch_1")["a"],
  get("{collection}/batch_1")["b"],
  get("{collection}/batch_2")["c"],
  get("{collection}/tx_1")["a"],
  get("{collection}/tx_1")["b"],
  get("{collection}/tx_2")["c"],
]
"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    let Value::Array(times) = out else {
        panic!("expected timestamp list, got {out:?}");
    };
    assert_eq!(times.len(), 6);
    assert!(matches!(times[0], Value::Timestamp(_)));
    assert!(times[0..3].iter().all(|value| value == &times[0]));
    assert!(times[3..].iter().all(|value| value == &times[3]));
}

#[test]
fn emulator_batch_atomic_commit() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("batch_atomic_commit");
    let path_a = format!("{collection}/a");
    let path_b = format!("{collection}/b");
    let script = format!(
        r#"batch {{
  set("{path_a}", {{n: 1}})
  set("{path_b}", {{n: 2}})
}}
get("{path_b}")"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, map! {"n" => Value::Int(2)});
}

#[test]
fn emulator_transaction_read_then_write() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let path = format!("{}/transaction", test_collection("transaction_read_write"));
    let script = format!(
        r#"set("{path}", {{before: 1}})
transaction {{
  v = get("{path}")
  set("{path}", {{after: 2}})
}}
get("{path}")"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, map! {"after" => Value::Int(2)});
}

#[test]
fn emulator_transaction_multiple_gets_before_write() {
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("transaction_multiple_gets");
    let path_a = format!("{collection}/a");
    let path_b = format!("{collection}/b");
    let script = format!(
        r#"set("{path_a}", {{x: 1}})
set("{path_b}", {{y: 2}})
transaction {{
  a = get("{path_a}")
  b = get("{path_b}")
  set("{path_a}", {{sum: 3}})
}}
get("{path_a}")"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, map! {"sum" => Value::Int(3)});
}

#[test]
fn emulator_update_missing_fails() {
    // The not-found message for `update` on a missing document must be
    // byte-identical across backends: `document not found: <path>` with no
    // server-detail suffix (#408, spec §6).
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let path = format!("{}/missing", test_collection("update_missing"));
    let script = format!(r#"update("{path}", {{x: 1}})"#);
    let result = assert_parity_result(&script, fs);
    let err = result.expect_err("update on a missing document must fail");
    assert_eq!(err, format!("1:1: document not found: {path}"));
}

#[test]
fn emulator_batch_not_found_lists_only_update_targets() {
    // A batch that `set`s one document and `update`s another missing one
    // must report only the `update` target, not both. The in-memory and
    // emulator backends share the message (#408).
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let run = unique("batch_nf");
    let set_path = format!("users/{run}/docs/a");
    let missing_path = format!("users/{run}/docs/zz");
    let script = format!(
        r#"batch {{
set("{set_path}", {{n: 1}})
update("{missing_path}", {{n: 1}})
}}"#
    );
    let result = assert_parity_result(&script, fs);
    let err = result.expect_err("a missing `update` target must reject the batch");
    assert!(
        err.contains(&format!("document not found: {missing_path}")),
        "unexpected error: {err}"
    );
    assert!(
        !err.contains(&set_path),
        "unrelated set target leaked into message: {err}"
    );
}

#[test]
fn emulator_where_compare_matches_in_memory_semantics() {
    // Same case as in-memory `where_comparison_supports_str_timestamp_and_bool`.
    // Fixtures live in a per-run subcollection so the collection-scoped
    // queries stay repeatable against a long-lived local emulator.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("where_compare");
    let script = format!(
        r#"set("{collection}/1", {{name: "alice", created: timestamp(100), active: true}})
set("{collection}/2", {{name: "bob", created: timestamp(200), active: false}})
[
  col("{collection}").where("name", ">", "a").get().len(),
  col("{collection}").where("created", ">", timestamp(150)).get().len(),
  col("{collection}").where("active", ">", false).get().len(),
]"#
    );
    assert_parity_ok(
        &script,
        fs,
        Value::from(vec![Value::Int(2), Value::Int(1), Value::Int(1)]),
    );
}

#[test]
fn emulator_where_cross_type_comparison_contract_is_shared() {
    // Same contract as in-memory
    // `where_cross_type_comparison_contract_is_shared`. The local matcher is
    // authoritative even when Firestore's server-side type ordering is active.
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let run = unique("wherecmp");
    let collection = format!("users/{run}/rows");
    let setup = format!(
        r#"set("{collection}/int", {{v: 1}})
set("{collection}/str", {{v: "b"}})
set("{collection}/bool", {{v: true}})
set("{collection}/timestamp", {{v: timestamp(200)}})
set("{collection}/nil", {{v: nil}})
set("{collection}/array", {{v: [1]}})
set("{collection}/map", {{v: {{a: 1}}}})
set("{collection}/missing", {{other: 1}})"#,
    );
    let cases: &[(&str, &str, &str)] = &[
        (">", "0", "int"),
        (">=", "0", "int"),
        ("<", "2", "int"),
        ("<=", "2", "int"),
        (">", "\"a\"", "str"),
        (">=", "\"a\"", "str"),
        ("<", "\"c\"", "str"),
        ("<=", "\"c\"", "str"),
        (">", "false", "bool"),
        (">=", "false", "bool"),
        ("<", "true", ""),
        ("<=", "true", "bool"),
        (">", "timestamp(100)", "timestamp"),
        (">=", "timestamp(100)", "timestamp"),
        ("<", "timestamp(300)", "timestamp"),
        ("<=", "timestamp(300)", "timestamp"),
        (">", "nil", ""),
        (">=", "nil", ""),
        ("<", "nil", ""),
        ("<=", "nil", ""),
        (">", "[0]", ""),
        (">=", "[0]", ""),
        ("<", "[2]", ""),
        ("<=", "[2]", ""),
        (">", "{a: 0}", ""),
        (">=", "{a: 0}", ""),
        ("<", "{a: 2}", ""),
        ("<=", "{a: 2}", ""),
    ];
    let mut queries = Vec::new();
    let mut expected = Vec::new();
    for &(op, filter, suffix) in cases {
        queries.push(format!(
            "col(\"{collection}\").where(\"v\", \"{op}\", {filter}).get().map {{ |r| r[\"__name__\"] }}"
        ));
        let rows = if suffix.is_empty() {
            Vec::new()
        } else {
            vec![Value::from(format!("{collection}/{suffix}"))]
        };
        expected.push(Value::from(rows));
    }
    queries.push(format!(
        "col(\"{collection}\").where(\"v\", \"==\", nil).get().len()"
    ));
    queries.push(format!(
        "col(\"{collection}\").where(\"v\", \"!=\", nil).get().len()"
    ));
    expected.push(Value::Int(1));
    expected.push(Value::Int(6));
    queries.push(format!(
        "col(\"{collection}\").where(\"v\", \">\", \"a\").count()"
    ));
    expected.push(Value::Int(1));

    let script = format!("{setup}\n[\n{}\n]", queries.join(",\n"));
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, Value::from(expected));
}

#[test]
fn emulator_merge_set_expands_nested_map_to_leaf_paths() {
    // #405: pinned by the shared parity case
    // `merge_set_expands_nested_map_to_leaf_paths`.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let (script, expected) = parity::merge_set_expands_nested_map_to_leaf_paths();
    assert_parity_ok(&script, fs, expected);
}

#[test]
fn emulator_dotted_field_path_update_matches_in_memory() {
    // Same case as in-memory `update_supports_dotted_field_path_like_firestore`.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let path = format!("{}/dotted", test_collection("dotted_field_path_update"));
    let script = format!(
        r#"set("{path}", {{profile: {{name: "a", age: 1}}, n: 5}})
update("{path}", {{"profile.name": "b"}})
set("{path}", {{"profile.age": 2}}, merge: true)
get("{path}")"#
    );
    assert_parity_ok(
        &script,
        fs,
        map! {
            "profile" => map! {
                "name" => Value::from("b"),
                "age" => Value::Int(2)
            },
            "n" => Value::Int(5)
        },
    );
}

#[test]
fn emulator_non_map_intermediate_matches_in_memory() {
    // Issue #331: `update` / merge `set` / `delete_field()` の中間フィールドが
    // Map でない場合、in-memory は `cannot update field path: ...` で拒否する。
    // emulator も同じ positioned error を返し、スカラーの親を Map で置き換えない
    // (spec §6)。in-memory と emulator は同じ script を別 runtime で実行し、
    // エラー文字列と書き込み後の document が一致することを確認する。
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let run = unique("non_map");
    let mut memory = Runtime::new(InMemoryFirestore::default());
    let mut emulated = Runtime::new(fs);
    let cases = [
        ("update", "update(\"{doc}\", {\"a.b\": 2})"),
        ("merge_set", "set(\"{doc}\", {\"a.b\": 2}, true)"),
        (
            "delete_field_update",
            "update(\"{doc}\", {\"a.b\": delete_field()})",
        ),
        (
            "delete_field_merge_set",
            "set(\"{doc}\", {\"a.b\": delete_field()}, true)",
        ),
    ];
    for (name, op) in cases {
        let path = format!("users/{run}/docs/{name}");
        let setup = format!("set(\"{path}\", {{a: 1}})");
        let op = op.replace("{doc}", &path);
        let get = format!("get(\"{path}\")");

        memory.run(&setup).unwrap();
        let memory_error = format!("{}", memory.run(&op).unwrap_err());
        let memory_document = memory.run(&get).unwrap();

        emulated.run(&setup).unwrap();
        let emulator_error = format!("{}", emulated.run(&op).unwrap_err());
        let emulator_document = emulated.run(&get).unwrap();

        assert_eq!(
            emulator_error, memory_error,
            "{name}: both backends must report the same positioned error"
        );
        assert_eq!(
            emulator_error, "1:1: cannot update field path: field \"a\" is not a map",
            "{name}"
        );
        assert_eq!(
            emulator_document, memory_document,
            "{name}: document differ after the rejected write"
        );
        assert_eq!(
            emulator_document,
            map! {"a" => Value::Int(1)},
            "{name}: the scalar parent must not be replaced by a Map"
        );
    }
}

#[test]
fn emulator_non_map_intermediate_batch_and_transaction_match_in_memory() {
    // 同じ commit 内の先行 write は in-memory と同じ順序で適用される。先行 write
    // が Map を作れば後続の dotted write は成功し、スカラーを置けば同じエラーに
    // なる。transaction 内の検証は snapshot read で行う。
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let run = unique("non_map_commit");
    let mut memory = Runtime::new(InMemoryFirestore::default());
    let mut emulated = Runtime::new(fs);
    let cases: [(&str, bool, &str, &str); 5] = [
        (
            "batch_scalar",
            false,
            "{a: 1}",
            "batch {\nset(\"{path}\", {a: 1})\nupdate(\"{path}\", {\"a.b\": 2})\n}",
        ),
        (
            "batch_map",
            true,
            "",
            "batch {\nset(\"{path}\", {a: {}})\nupdate(\"{path}\", {\"a.b\": 2})\n}",
        ),
        (
            "transaction_scalar",
            false,
            "{a: 1}",
            "transaction {\nset(\"{path}\", {a: 1})\nupdate(\"{path}\", {\"a.b\": 2})\n}",
        ),
        (
            "transaction_merge_scalar",
            false,
            "{a: 1}",
            "transaction {\nset(\"{path}\", {a: 1}, merge: true)\nupdate(\"{path}\", {\"a.b\": 2})\n}",
        ),
        (
            "transaction_merge_map",
            true,
            "{a: 1}",
            "transaction {\nset(\"{path}\", {a: {}}, merge: true)\nupdate(\"{path}\", {\"a.b\": 2})\n}",
        ),
    ];
    for (name, succeeds, initial, template) in cases {
        let path = format!("users/{run}/docs/{name}");
        let script = template.replace("{path}", &path);
        if !initial.is_empty() {
            let setup = format!("set(\"{path}\", {initial})");
            memory.run(&setup).unwrap();
            emulated.run(&setup).unwrap();
        }

        let memory_result = memory.run(&script);
        let emulator_result = emulated.run(&script);

        match (memory_result, emulator_result) {
            (Err(memory_error), Err(emulator_error)) => {
                assert!(!succeeds, "{name}: expected success, got {emulator_error}");
                assert_eq!(
                    format!("{emulator_error}"),
                    format!("{memory_error}"),
                    "{name}: both backends must report the same positioned error"
                );
                assert!(
                    format!("{emulator_error}")
                        .contains("cannot update field path: field \"a\" is not a map"),
                    "{name}: {emulator_error}"
                );
            }
            (Ok(memory_value), Ok(emulator_value)) => {
                assert!(
                    succeeds,
                    "{name}: expected a failure, got {emulator_value:?}"
                );
                assert_eq!(emulator_value, memory_value, "{name}");
            }
            (memory_result, emulator_result) => panic!(
                "{name}: backend mismatch: in-memory={memory_result:?} emulator={emulator_result:?}"
            ),
        }

        let get = format!("get(\"{path}\")");
        let memory_document = memory.run(&get).unwrap();
        let emulator_document = emulated.run(&get).unwrap();
        assert_eq!(emulator_document, memory_document, "{name}");
        if succeeds {
            assert_eq!(
                emulator_document,
                map! {"a" => map! {"b" => Value::Int(2)}},
                "{name}"
            );
        } else {
            assert_eq!(
                emulator_document,
                map! {"a" => Value::Int(1)},
                "{name}: rejected commit must not modify the document"
            );
        }
    }
}

#[test]
fn emulator_merge_set_nested_map_scalar_intermediates_match_in_memory() {
    // #526: nested Maps in merge set expand to dotted leaf paths (#405).
    // The emulator's pre-write validation must inspect those expanded paths,
    // otherwise Firestore replaces a scalar parent while in-memory rejects it.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let run = unique("nested_merge_scalar");
    let mut memory = Runtime::new(InMemoryFirestore::default());
    let mut emulated = Runtime::new(fs);
    let cases: &[(&str, &str, &str, &str, Value)] = &[
        (
            "top_scalar",
            "set(\"{path}\", {p: 5})",
            "set(\"{path}\", {p: {x: 1}}, merge: true)",
            "p",
            map! {"p" => Value::Int(5)},
        ),
        (
            "nested_scalar_child",
            "set(\"{path}\", {p: {q: 5}})",
            "set(\"{path}\", {p: {q: {x: 1}}}, merge: true)",
            "q",
            map! {"p" => map! {"q" => Value::Int(5)}},
        ),
        (
            "scalar_with_sibling_dotted_key",
            "set(\"{path}\", {p: 5})",
            "set(\"{path}\", {p: {x: 1}, \"z.w\": 2}, merge: true)",
            "p",
            map! {"p" => Value::Int(5)},
        ),
        (
            "batch_scalar",
            "",
            "batch {\nset(\"{path}\", {p: 5})\nset(\"{path}\", {p: {x: 1}}, merge: true)\n}",
            "p",
            Value::Nil,
        ),
        (
            "transaction_scalar",
            "",
            "transaction {\nset(\"{path}\", {p: 5})\nset(\"{path}\", {p: {x: 1}}, merge: true)\n}",
            "p",
            Value::Nil,
        ),
    ];
    for (name, setup, op, field, expected_initial) in cases {
        let path = format!("users/{run}/docs/{name}");
        if !setup.is_empty() {
            let setup = setup.replace("{path}", &path);
            memory.run(&setup).unwrap();
            emulated.run(&setup).unwrap();
        }
        let op = op.replace("{path}", &path);
        let memory_error = format!("{}", memory.run(&op).unwrap_err());
        let emulator_error = format!("{}", emulated.run(&op).unwrap_err());
        assert_eq!(
            emulator_error, memory_error,
            "{name}: both backends must report the same positioned error"
        );
        let needle = format!("cannot update field path: field \"{field}\" is not a map");
        assert!(memory_error.contains(&needle), "{name}: {memory_error}");
        let get = format!("get(\"{path}\")");
        let memory_document = memory.run(&get).unwrap();
        let emulator_document = emulated.run(&get).unwrap();
        assert_eq!(emulator_document, memory_document, "{name}");
        assert_eq!(
            emulator_document, *expected_initial,
            "{name}: rejected merge must not modify the stored document"
        );
    }
}

#[test]
fn emulator_overlapping_update_and_merge_set_paths_match_in_memory() {
    let run = unique("ov");
    for script in [
        format!(
            r#"set("users/{run}/docs/update", {{}})
update("users/{run}/docs/update", {{a: delete_field(), "a.b": 1}})"#
        ),
        format!(
            r#"set("users/{run}/docs/merge", {{}})
set("users/{run}/docs/merge", {{a: 1, "a.b": 2}}, merge: true)"#
        ),
        // Every write is checked before the first one runs.
        format!(
            r#"batch {{ update("users/{run}/docs/batch-missing", {{a: 1}}); update("users/{run}/docs/batch-missing", {{a: 1, "a.b": 2}}) }}"#
        ),
    ] {
        let Some(fs) = emulator() else {
            eprintln!("skip: no emulator");
            return;
        };
        let result = assert_parity_result(&script, fs);
        let err = result.expect_err("expected overlapping field paths to be rejected");
        assert!(
            err.contains("overlapping field paths: a and a.b"),
            "{script}: {err}"
        );
    }
}

#[test]
fn emulator_replacement_set_non_simple_transform_keys_match_in_memory() {
    // A replacement `set` treats every map key as one literal field name.
    // Every non-simple transform target therefore needs a quoted API path,
    // including dotted, hyphenated, digit-leading, and backtick-containing keys.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("replacement_set_dotted_sentinel");
    let script = format!(
        r#"set("{collection}/names", {{"a-b": 1, "1start_digit": 2, "a`b": 3, "a\\b": 4}})
set("{collection}/names", {{"a-b": increment(1), "1start_digit": increment(2), "a`b": increment(3), "a\\b": increment(4)}})
set("{collection}/dotted", {{"a.b": [1]}})
set("{collection}/dotted", {{"a.b": array_union([2])}})
set("{collection}/remove", {{"x.y": ["a"]}})
set("{collection}/remove", {{"x.y": array_remove(["a"])}})
[
  get("{collection}/names")["a-b"],
  get("{collection}/names")["1start_digit"],
  get("{collection}/names")["a`b"],
  get("{collection}/names")["a\\b"],
  get("{collection}/dotted")["a.b"],
  get("{collection}/remove")["x.y"],
]"#
    );
    assert_parity_ok(
        &script,
        fs,
        Value::from(vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(3),
            Value::Int(4),
            Value::from(vec![Value::Int(2)]),
            Value::from(vec![]),
        ]),
    );
}

#[test]
fn emulator_where_rejects_large_string_filter_values() {
    // Same case as in-memory `where_rejects_large_string_filter_values`.
    // Firestore rejects string query filter values of 1,500 bytes or more
    // (`value for s is too large to be used in a query`); a 1,499-byte filter
    // evaluates normally on both backends.
    let collection = test_collection("large_string_filter");
    let p = "x".repeat(1500);
    let script = format!(
        r#"set("{collection}/gp1", {{s: "{p}a"}})
col("{collection}").where("s", "==", "{p}").get()"#
    );
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let err = run_script_with_firestore(&script, fs).unwrap_err();
    assert!(
        format!("{err}").contains("too large to be used in a query"),
        "{err}"
    );
    let script = format!(
        r#"set("{collection}/gp2", {{s: "{p}a"}})
col("{collection}").where("s", "==", "{}x").get().len()"#,
        "x".repeat(1498)
    );
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, Value::Int(0));
}

#[test]
fn emulator_where_validates_nested_filter_string_sizes() {
    // Same equality, membership, and array_contains cases as the in-memory
    // `where_validates_nested_filter_string_sizes` test.
    let valid = "x".repeat(1499);
    let invalid = "x".repeat(1500);
    let run = unique("nested_filter");
    let make_script = |op: &str, value: &str| {
        format!(r#"col("users/{run}/docs").where("payload", "{op}", {value}).get()"#)
    };

    let valid_cases = [
        make_script("==", &format!(r#"["{valid}"]"#)),
        make_script("in", &format!(r#"[["{valid}"]]"#)),
        make_script("array_contains", &format!(r#"["{valid}"]"#)),
    ];
    for script in valid_cases {
        let Some(fs) = emulator() else {
            eprintln!("skip: no emulator");
            return;
        };
        let out = run_script_with_firestore(&script, fs).unwrap();
        assert_eq!(out, Value::from(vec![]));
    }

    let invalid_cases = [
        make_script("==", &format!(r#"{{s: "{invalid}"}}"#)),
        make_script("in", &format!(r#"[{{s: "{invalid}"}}]"#)),
        make_script("array_contains", &format!(r#"{{s: "{invalid}"}}"#)),
        make_script("==", &format!(r#"{{s: ["{invalid}"]}}"#)),
    ];
    for script in invalid_cases {
        let Some(fs) = emulator() else {
            eprintln!("skip: no emulator");
            return;
        };
        let err = run_script_with_firestore(&script, fs).unwrap_err();
        assert!(
            format!("{err}").contains("value for payload is too large to be used in a query"),
            "{err}"
        );
    }
}

#[test]
fn emulator_update_field_paths_match_in_memory_validation() {
    // Same case as in-memory `update_field_paths_require_simple_field_grammar`.
    // Sentinel (transform) keys are validated too: Firestore's field_transforms
    // accepts quoted paths, so the write is rejected before the RPC to keep the
    // two backends consistent.
    let path = format!("{}/d1", test_collection("field_path_validation"));
    for script in [
        format!(r#"update("{path}", {{"`a.b`": 1}})"#),
        format!(r#"update("{path}", {{"a..b": 1}})"#),
        format!(r#"update("{path}", {{"`a.b`": array_union([1])}})"#),
        format!(r#"update("{path}", {{"a..b": array_union([1])}})"#),
        format!(r#"set("{path}", {{"`a.b`": array_union([1])}}, merge: true)"#),
        format!(r#"set("{path}", {{"a..b": array_union([1])}}, merge: true)"#),
    ] {
        let Some(fs) = emulator() else {
            eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
            return;
        };
        let result = assert_parity_result(&script, fs);
        let err = result.expect_err("invalid field paths must be rejected");
        assert!(err.contains("invalid field path"), "{script}: {err}");
    }
}

#[test]
fn emulator_field_path_depth_matches_in_memory() {
    // Same contract as in-memory `dotted_update_and_merge_set_accept_twenty_segments`
    // and `dotted_field_paths_over_twenty_segments_are_positioned_errors`.
    // Firestore allows at most 20 segments; 21 and 20,000 segments must fail
    // before the RPC with the same positioned error in both backends (#315).
    let path = format!("{}/depth", test_collection("field_path_depth"));
    let twenty = vec!["a"; 20].join(".");
    let twenty_one = vec!["a"; 21].join(".");
    let deep = vec!["a"; 20_000].join(".");
    let access = "[\"a\"]".repeat(20);

    // 20 segments succeed on both backends.
    let script = format!(
        "set(\"{path}\", {{z: 0}})\nupdate(\"{path}\", {{\"{twenty}\": 2}})\nset(\"{path}2\", {{z: 0}})\nset(\"{path}2\", {{\"{twenty}\": 3}}, merge: true)\n[get(\"{path}\"){access}, get(\"{path}2\"){access}]"
    );
    let mem = flare::run_script(&script).unwrap();
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, mem, "20-segment paths must behave the same");

    for script in [
        format!("set(\"{path}\", {{z: 0}})\nupdate(\"{path}\", {{\"{twenty_one}\": 2}})"),
        format!("set(\"{path}\", {{z: 0}})\nset(\"{path}\", {{\"{twenty_one}\": 2}}, merge: true)"),
        format!(
            "set(\"{path}\", {{z: 0}})\nupdate(\"{path}\", {{\"{twenty_one}\": delete_field()}})"
        ),
        format!("set(\"{path}\", {{z: 0}})\nupdate(\"{path}\", {{\"{deep}\": 2}})"),
        format!("set(\"{path}\", {{z: 0}})\nset(\"{path}\", {{\"{deep}\": 2}}, merge: true)"),
    ] {
        let mem = flare::run_script(&script).unwrap_err();
        let text = format!("{mem}");
        // 21 segments fails the segment-count rule; the 20,000-segment path
        // also exceeds the 1,500-byte field-path limit (#330), which is checked
        // first. Both are positioned, backend-identical errors.
        assert!(
            text.contains("must have at most 20 segments")
                || text.contains("property path is longer than 1500 bytes."),
            "in-memory: {text}"
        );
        assert!(text.starts_with("2:1: "), "in-memory positioned: {text}");

        let Some(fs) = emulator() else {
            eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
            return;
        };
        let err = run_script_with_firestore(&script, fs).unwrap_err();
        let text = format!("{err}");
        assert_eq!(text, format!("{mem}"), "backend parity");
        assert!(text.starts_with("2:1: "), "emulator positioned: {text}");
    }
}

#[test]
fn emulator_delete_field_and_increment_match_in_memory() {
    // Same cases as in-memory `delete_field_removes_fields_via_update_and_merge_set`
    // and `increment_adds_to_numeric_fields`.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let path = format!("{}/sentinel", test_collection("field_sentinels"));
    let script = format!(
        "set(\"{path}\", {{name: \"a\", age: 1, visits: 10}})\nupdate(\"{path}\", {{age: delete_field(), visits: increment(5)}})\nget(\"{path}\")"
    );
    // `age` だけが削除されるため `name` は残る(in-memory と同じ結果)。期待値に
    // `name` が無かった版は、このテストが実際に emulator を通ったことが
    // なかったためだけ緑に見えていた。
    assert_parity_ok(
        &script,
        fs,
        map! {
            "name" => Value::from("a"),
            "visits" => Value::Int(15)
        },
    );
}

#[test]
fn emulator_extended_query_matches_in_memory() {
    // Same cases as the in-memory order_by/where-offset-count tests.
    // Fixtures live in a per-run subcollection so the collection-scoped
    // queries stay repeatable against a long-lived local emulator.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("extended_query");
    let script = format!(
        r#"set("{collection}/r1", {{ord: 1, age: 20, tags: ["a", "b"]}})
set("{collection}/r2", {{ord: 2, age: 30, tags: ["b", "c"]}})
set("{collection}/r3", {{ord: 3, age: 20, tags: ["c"]}})
set("{collection}/r4", {{ord: 4, age: 40}})
set("{collection}/r5", {{ord: 5, age: 50, tags: []}})
set("{collection}/r6", {{other: 1}})
[
  col("{collection}").order_by("ord", "desc").limit(2).get().map {{ |r| r["ord"] }},
  col("{collection}").where("age", "!=", 20).get().len(),
  col("{collection}").where("age", "in", [20, 30]).get().len(),
  col("{collection}").where("tags", "array_contains", "b").get().len(),
  col("{collection}").where("tags", "array_contains_any", ["a", "c"]).get().len(),
  col("{collection}").order_by("ord", "asc").offset(3).get().len(),
  col("{collection}").where("age", ">=", 20).count(),
]"#
    );
    assert_parity_ok(
        &script,
        fs,
        Value::from(vec![
            Value::from(vec![Value::Int(5), Value::Int(4)]),
            Value::Int(3),
            Value::Int(3),
            Value::Int(2),
            Value::Int(3),
            Value::Int(2),
            Value::Int(5),
        ]),
    );
}

#[test]
fn emulator_int_filter_does_not_count_doubles_in_count_or_limit_page() {
    // #404: Firestore compares `Int` and `Double` as numbers, but the shared
    // local matcher treats `Double` as `Opaque`. The emulator must evaluate
    // `Int` filters locally for both `count()` and bounded `get()` pages so
    // a double row seeded by a different SDK neither inflates the count nor
    // steals a slot in the final page.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let project = std::env::var("FIRESTORE_PROJECT_ID").unwrap_or_else(|_| "demo-flare".into());
    let run = unique("int_double");
    let collection = format!("users/{run}/docs");
    seed_reference_documents(
        &project,
        &collection,
        [("d1", HashMap::from([("n".to_string(), double_value(1.0))]))],
    );
    let script = format!(
        r#"set("{collection}/d2", {{n: 1}})
set("{collection}/d3", {{n: 1}})
[
  col("{collection}").where("n", "==", 1).count(),
  col("{collection}").where("n", "==", 1).get().len(),
  col("{collection}").where("n", "==", 1).order_by("__name__", "asc").limit(2).get().map {{ |r| r["__name__"] }},
]"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(2),
            Value::Int(2),
            Value::from(vec![
                Value::from(format!("{collection}/d2")),
                Value::from(format!("{collection}/d3")),
            ]),
        ])
    );
}

#[test]
fn emulator_multi_filter_count_and_pages_match_in_memory_for_default_and_unlimited_budgets() {
    // #525: candidate narrowing sends only one server filter. Aggregation and
    // page pushdown must therefore not treat the remaining complete filters
    // as already evaluated; otherwise count() over-counts and a pushed page
    // is sliced before local filtering. Timestamp equality is included because
    // build_where expands it into range bounds, which cannot be combined with
    // the __name__ ORDER BY added by path-page pushdown.
    if emulator().is_none() {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    }
    let collection = test_collection("multi_complete_filters");
    let script = format!(
        r#"set("{collection}/a", {{kind: "match", active: false, ts: timestamp(100)}})
set("{collection}/b", {{kind: "match", active: true, ts: timestamp(100)}})
set("{collection}/c", {{kind: "other", active: true, ts: timestamp(100)}})
set("{collection}/d", {{kind: "match", active: true, ts: timestamp(200)}})
q = col("{collection}").where("kind", "==", "match").where("active", "==", true)
tq = col("{collection}").where("kind", "==", "match").where("ts", "==", timestamp(100))
r = col("{collection}").where("kind", "==", "match").where("active", ">", false)
[
  q.get().len(),
  q.count(),
  q.limit(1).get().map {{ |row| row["__name__"] }},
  q.offset(1).limit(1).get().map {{ |row| row["__name__"] }},
  tq.get().len(),
  tq.count(),
  tq.limit(1).get().map {{ |row| row["__name__"] }},
  tq.offset(1).limit(1).get().map {{ |row| row["__name__"] }},
  r.get().len(),
  r.count(),
]"#
    );
    let expected = Value::from(vec![
        Value::Int(2),
        Value::Int(2),
        Value::from(vec![Value::from(format!("{collection}/b"))]),
        Value::from(vec![Value::from(format!("{collection}/d"))]),
        Value::Int(2),
        Value::Int(2),
        Value::from(vec![Value::from(format!("{collection}/a"))]),
        Value::from(vec![Value::from(format!("{collection}/b"))]),
        Value::Int(2),
        Value::Int(2),
    ]);
    for limits in [RuntimeLimits::default(), RuntimeLimits::unlimited()] {
        assert_parity_ok_with_limits(&script, || emulator().unwrap(), limits, expected.clone());
    }
}

#[test]
fn emulator_unpaged_count_matches_get_len_for_local_filters() {
    // Same contract as `unpaged_count_matches_get_len_for_local_and_multi_and_filters`.
    // Reproduces the array_contains case from issue #253: get().len() must equal
    // count() when filters are evaluated locally.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("count_local");
    let script = format!(
        r#"set("{collection}/a", {{v: 1, tags: []}})
set("{collection}/z", {{v: 1, tags: ["x"]}})
set("{collection}/m", {{v: 2, tags: ["x"], active: true}})
[
  col("{collection}").where("tags", "array_contains", "x").get().len(),
  col("{collection}").where("tags", "array_contains", "x").count(),
  col("{collection}").where("v", "==", 1).where("tags", "array_contains", "x").get().len(),
  col("{collection}").where("v", "==", 1).where("tags", "array_contains", "x").count(),
  col("{collection}").where("tags", "array_contains", "x").order_by("v", "desc").offset(1).limit(1).count(),
]"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(2),
            Value::Int(2),
            Value::Int(1),
            Value::Int(1),
            Value::Int(2),
        ])
    );
}

#[test]
fn emulator_unpaged_count_matches_get_len_when_order_by_field_is_missing() {
    // Shared with `unpaged_count_matches_get_len_when_order_by_field_is_missing`.
    // `order_by` is an implicit existence filter: `count()` must drop
    // documents that lack any ordered field (#402). With `order_by` present
    // the emulator skips the `COUNT(*)` aggregation RPC and falls back to
    // the local matcher.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let collection = test_collection("count_order_by_existence");
    let script = format!(
        r#"set("{collection}/1", {{n: 1}})
set("{collection}/2", {{m: 1}})
q = col("{collection}").order_by("n")
[q.get().len(), q.count()]"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(1)]));
}

#[test]
fn emulator_count_and_path_page_handle_large_payloads() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let run = unique("payload");
    let payload = "x".repeat(32 * 1024);
    let script = format!(
        r#"set("users/{run}/rows/z", {{kind: "match", payload: "{payload}"}})
set("users/{run}/rows/a", {{kind: "match", payload: "{payload}"}})
set("users/{run}/rows/m", {{kind: "match", payload: "{payload}"}})
set("users/{run}/rows/other", {{kind: "skip", payload: "{payload}"}})
[
  col("users/{run}/rows").where("kind", "==", "match").order_by("payload", "asc").offset(99).limit(1).count(),
  col("users/{run}/rows").where("kind", "==", "match").offset(1).limit(1).get().map {{ |r| [r["__name__"], len(r["payload"])] }},
]"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    // `map` は行ごとにブロックの値を 1 つ返すため、2 番目の要素は行の配列。
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(3),
            Value::from(vec![Value::from(vec![
                Value::from(format!("users/{run}/rows/m")),
                Value::Int((32 * 1024) as i64),
            ])]),
        ])
    );
}

#[test]
fn emulator_membership_null_and_empty_array_queries_match_in_memory() {
    // This is the parity matrix for the filters that must not be delegated
    // wholesale to Firestore.  In particular, null is a value in flare and
    // an array may contain null elements.
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let run = unique("qparity");
    let script = format!(
        r#"set("users/{run}/rows/n1", {{v: 1, tags: [1, nil]}})
set("users/{run}/rows/n2", {{v: nil, tags: [nil]}})
set("users/{run}/rows/n3", {{v: "1", tags: []}})
set("users/{run}/rows/n4", {{tags: [2]}})
set("users/{run}/rows/n5", {{v: 2, tags: [1, 2]}})
[
  col("users/{run}/rows").where("v", "!=", nil).get().len(),
  col("users/{run}/rows").where("v", "!=", 1).get().len(),
  col("users/{run}/rows").where("v", "not-in", [1]).get().len(),
  col("users/{run}/rows").where("v", "in", [nil]).get().len(),
  col("users/{run}/rows").where("v", "not-in", []).get().len(),
  col("users/{run}/rows").where("v", "not-in", [1, nil]).get().len(),
  col("users/{run}/rows").where("tags", "array_contains", nil).get().len(),
  col("users/{run}/rows").where("tags", "array_contains_any", [nil]).get().len(),
  col("users/{run}/rows").where("tags", "array_contains_any", []).get().len(),
  col("users/{run}/rows").where("v", "in", []).get().len(),
  col("users/{run}/rows").where("v", "!=", 1).where("v", "!=", 2).get().len(),
  col("users/{run}/rows").where("v", "in", [1, 2]).where("v", "not-in", [2]).get().len(),
  col("users/{run}/rows").where("tags", "array_contains_any", [1]).where("tags", "array_contains_any", [2]).get().len(),
]"#
    );
    assert_parity_ok(
        &script,
        fs,
        Value::from(vec![
            Value::Int(3),
            Value::Int(3),
            Value::Int(3),
            Value::Int(1),
            Value::Int(4),
            Value::Int(0),
            Value::Int(2),
            Value::Int(2),
            Value::Int(0),
            Value::Int(0),
            Value::Int(2),
            Value::Int(1),
            Value::Int(1),
        ]),
    );
}

#[test]
fn emulator_query_encodes_doc_refs_and_ignores_external_references() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let project = std::env::var("FIRESTORE_PROJECT_ID").unwrap_or_else(|_| "flare-test".into());
    let collection = format!("ref_queries_{}", unique("run"));
    let local = reference_value(&project, "(default)", "users/owner");
    let other_project = reference_value("other-project", "(default)", "users/owner");
    let other_database = reference_value(&project, "other", "users/owner");
    let matching_fields = HashMap::from([
        ("owner".to_string(), local.clone()),
        ("members".to_string(), array_value([local.clone()])),
        ("meta".to_string(), map_value([("owner", local.clone())])),
    ]);
    let external_fields = HashMap::from([
        ("owner".to_string(), other_project.clone()),
        ("members".to_string(), array_value([other_database.clone()])),
        (
            "meta".to_string(),
            map_value([("owner", other_database.clone())]),
        ),
        ("other_project".to_string(), other_project),
        ("other_database".to_string(), other_database),
    ]);
    seed_reference_documents(
        &project,
        &collection,
        [("matching", matching_fields), ("external", external_fields)],
    );

    let script = format!(
        r#"owner = doc("users/owner")
[
  col("{collection}").where("owner", "==", owner).get().len(),
  col("{collection}").where("owner", "in", [owner]).get().len(),
  col("{collection}").where("members", "array_contains", owner).get().len(),
  col("{collection}").where("meta", "==", {{owner: owner}}).get().len(),
  col("{collection}").where("other_project", "==", owner).get().len(),
  col("{collection}").where("other_database", "==", owner).get().len(),
]"#
    );
    let out = run_script_with_firestore(&script, fs).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(1),
            Value::Int(1),
            Value::Int(1),
            Value::Int(1),
            Value::Int(0),
            Value::Int(0),
        ])
    );
}

fn run_on_shared_runtime(
    rt: &mut flare::runtime::Runtime<FirestoreEmulator>,
    source: &str,
) -> Result<flare::Value, Box<dyn std::error::Error>> {
    rt.run(source)
}

#[test]
fn emulator_failed_transaction_aborts_and_restarts() {
    // 失敗した transaction は rollback RPC で中断され、子スコープの local も
    // 残らない。同じ接続で新しい transaction を開始できる
    // ("already in transaction" にならない)。
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let mut rt = flare::runtime::Runtime::new(fs);
    let path = format!("{}/transaction", test_collection("failed_transaction"));
    let failing = run_on_shared_runtime(
        &mut rt,
        &format!("transaction {{ tx_local = 1\nset(\"{path}\", {{x: tx_local}})\nundefined_var }}"),
    );
    assert!(failing.is_err());
    // The comment above claims the failed transaction's local does not
    // survive: verify it directly. A scope-cleanup regression would leave
    // `tx_local` defined here instead of erroring.
    let leaked = run_on_shared_runtime(&mut rt, "tx_local").unwrap_err();
    assert!(
        format!("{leaked}").contains("undefined variable: tx_local"),
        "{leaked}"
    );
    let out = run_on_shared_runtime(
        &mut rt,
        &format!(
            "transaction {{ tx_local = 2\nset(\"{path}\", {{x: tx_local}}) }}\nget(\"{path}\")"
        ),
    )
    .unwrap();
    assert_eq!(out, map! {"x" => Value::Int(2)});
}

#[test]
fn emulator_set_rejects_unsupported_values_recursively() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let mut rt = Runtime::new(fs);
    let run = unique("write_set");
    let cases = [
        format!("fn f() {{ 1 }}\nset(\"users/{run}/docs/func\", {{value: f}})"),
        format!("set(\"users/{run}/docs/collection\", {{value: col(\"users\")}})"),
        format!("set(\"users/{run}/docs/group\", {{value: col_group(\"members\")}})"),
        format!(
            "set(\"users/{run}/docs/query\", {{value: col(\"users\").where(\"x\", \"==\", 1)}})"
        ),
        format!("set(\"users/{run}/docs/nested\", {{value: {{nested: [col(\"users\")]}}}})"),
    ];
    for source in cases {
        let err = rt.run(&source).unwrap_err();
        assert_runtime_write_error(err);
    }

    // `doc()` fields are writable on both backends: in-memory stores the
    // `DocRef`, the emulator encodes it as a `ReferenceValue` using the
    // enclosing project's default database (spec §6).
    rt.run(&format!(
        "set(\"users/{run}/docs/doc\", {{value: doc(\"users/ref\")}})"
    ))
    .unwrap();
    assert_eq!(
        rt.run(&format!("get(\"users/{run}/docs/doc\")[\"value\"]"))
            .unwrap(),
        Value::DocRef(flare::value::DocRef {
            path: "users/ref".to_string(),
        }),
    );
}

#[test]
fn emulator_update_rejects_unsupported_values_before_staging() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let mut rt = Runtime::new(fs);
    let run = unique("write_update");
    let path = format!("users/{run}");
    rt.run(&format!("set(\"{path}\", {{value: 1}})")).unwrap();
    let err = rt
        .run(&format!("fn f() {{ 1 }}\nupdate(\"{path}\", {{value: f}})"))
        .unwrap_err();
    assert_runtime_write_error(err);
    assert_eq!(
        rt.run(&format!("get(\"{path}\")")).unwrap(),
        map! {"value" => Value::Int(1)}
    );
}

#[test]
fn emulator_batch_with_unsupported_value_persists_nothing() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let mut rt = Runtime::new(fs);
    let run = unique("write_batch");
    let good = format!("users/{run}/docs/good");
    let bad = format!("users/{run}/docs/bad");
    let err = rt
        .run(&format!(
            "batch {{ set(\"{good}\", {{ok: true}})\nset(\"{bad}\", {{value: col(\"users\")}}) }}"
        ))
        .unwrap_err();
    assert_runtime_write_error(err);
    assert_eq!(rt.run(&format!("get(\"{good}\")")).unwrap(), Value::Nil);
    assert_eq!(rt.run(&format!("get(\"{bad}\")")).unwrap(), Value::Nil);
}

#[test]
fn emulator_documented_values_and_direct_transforms_remain_writable() {
    let Some(fs) = emulator() else {
        eprintln!("skip: no emulator");
        return;
    };
    let mut rt = Runtime::new(fs);
    let path = format!("users/{}/docs/allowed", unique("write_allowed"));
    let source = format!(
        "set(\"{path}\", {{int: 1, str: \"s\", bool: true, \"nil\": nil, array: [1, {{nested: timestamp(2)}}], map: {{ok: false}}, ts: timestamp(3), tags: array_union([\"a\"]), items: [\"x\"], remove_me: true, count: 10}})\nupdate(\"{path}\", {{tags: array_union([\"b\"]), items: array_remove([\"x\"]), remove_me: delete_field(), count: increment(2), updated_at: server_timestamp()}})\nget(\"{path}\")"
    );
    let out = rt.run(&source).unwrap();
    let Value::Map(fields) = out else {
        panic!("expected document map");
    };
    assert_eq!(fields.get("int"), Some(&Value::Int(1)));
    assert_eq!(fields.get("str"), Some(&Value::from("s")));
    assert_eq!(fields.get("bool"), Some(&Value::Bool(true)));
    assert_eq!(fields.get("nil"), Some(&Value::Nil));
    assert!(matches!(fields.get("ts"), Some(Value::Timestamp(_))));
    assert_eq!(
        fields.get("tags"),
        Some(&Value::from(vec![Value::from("a"), Value::from("b")]))
    );
    assert_eq!(fields.get("items"), Some(&Value::from(vec![])));
    assert!(!fields.contains_key("remove_me"));
    assert_eq!(fields.get("count"), Some(&Value::Int(12)));
    assert!(matches!(
        fields.get("updated_at"),
        Some(Value::Timestamp(_))
    ));
}

#[test]
fn firestore_emulator_rejects_remote_host() {
    let err = match FirestoreEmulator::new("192.168.1.1:8080".into(), "project".into()) {
        Ok(_) => panic!("expected remote emulator host to fail"),
        Err(err) => err,
    };
    assert!(
        err.to_string()
            .contains("emulator host must be a loopback address"),
        "{err}"
    );
}

#[test]
fn emulator_replacement_set_transform_on_existing_doc_matches_in_memory() {
    // Spec §6: a replacement `set` with transforms (`increment` /
    // `array_union` / `array_remove`) resolves against an EMPTY base on both
    // backends, even when a prior document exists. The emulator takes a
    // transform out of the Update payload and applies it to the replaced
    // document, which Firestore has already cleared for every field named in
    // the write. A quick probe against the emulator confirmed this: after
    // `set("d", {n: 5, tags: ["a"]}); set("d", {n: increment(5), tags: array_union(["b"])})`,
    // the server returns `{n: 5, tags: ["b"]}`.
    let Some(fs) = emulator() else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let run = unique("replace_transform");
    let path = format!("users/{run}/docs/x");
    let script = format!(
        r#"set("{path}", {{n: 5, tags: ["a"], removable: ["x"]}})
set("{path}", {{n: increment(5), tags: array_union(["b"]), removable: array_remove(["x"])}})
get("{path}")"#
    );
    assert_parity_ok(
        &script,
        fs,
        map! {
            "n" => Value::Int(5),
            "tags" => Value::from(vec![Value::from("b")]),
            "removable" => Value::from(vec![]),
        },
    );
}

#[test]
fn emulator_document_that_nests_too_deeply_cannot_be_rescued() {
    if emulator().is_none() {
        eprintln!("skip: no emulator");
        return;
    }
    let project = std::env::var("FIRESTORE_PROJECT_ID").unwrap_or_else(|_| "demo-flare".into());
    let collection = test_collection("deep_document");
    let deep = (0..3).fold(int_value(0), |inner, _| map_value([("n", inner)]));
    let document = ("document", HashMap::from([("deep".to_string(), deep)]));
    seed_reference_documents(&project, &collection, [document]);

    for read in [
        format!(r#"get("{collection}/document")"#),
        format!(r#"col("{collection}").get()"#),
        format!(r#"transaction {{ get("{collection}/document") }}"#),
    ] {
        let error = run_script_with_firestore_and_limits(
            &format!(r#"try {{ {read} }} rescue {{ "rescued" }}"#),
            emulator().unwrap(),
            RuntimeLimits::default().with_max_value_depth(2),
        )
        .unwrap_err();
        let error = error.downcast_ref::<FlareError>().unwrap();
        assert_eq!(error.kind, ErrorKind::Budget, "{read}");
        assert_eq!(error.message, "value nesting limit exceeded (max 2)");
    }
}

#[test]
fn emulator_stops_receiving_a_result_that_is_too_large() {
    if emulator().is_none() {
        eprintln!("skip: no emulator");
        return;
    }
    let project = std::env::var("FIRESTORE_PROJECT_ID").unwrap_or_else(|_| "demo-flare".into());
    let collection = test_collection("value_budget");
    let blob = || ("blob".to_string(), string_value("x".repeat(40_000)));
    // Whoever receives `c` fails, because it is nested too deeply.
    let deep = (0..3).fold(int_value(0), |inner, _| map_value([("n", inner)]));
    seed_reference_documents(
        &project,
        &collection,
        [
            ("a", HashMap::from([("n".into(), int_value(1)), blob()])),
            ("b", HashMap::from([("n".into(), int_value(2)), blob()])),
            (
                "c",
                HashMap::from([("n".into(), int_value(3)), ("deep".into(), deep)]),
            ),
        ],
    );
    let run = |query: &str| {
        let limits = RuntimeLimits::default()
            .with_max_value_bytes(60_000)
            .with_max_value_depth(3);
        let script = format!(r#"col("{collection}"){query}"#);
        run_script_with_firestore_and_limits(&script, emulator().unwrap(), limits)
    };

    let error = run(".get()").unwrap_err();
    let error = error.downcast_ref::<FlareError>().unwrap();
    assert_eq!(error.kind, ErrorKind::Budget);
    assert_eq!(error.message, "value byte limit exceeded (max 60000)");

    // `a` and `b` are too much together, but none of these returns both.
    let without_c = r#".where("n", "<", 3)"#;
    for (query, documents) in [
        (".limit(1).get().len()", 1),
        (".offset(1).get().len()", 1),
        (r#".order_by("missing").get().len()"#, 0),
        (".count()", 2),
    ] {
        let result = run(&format!("{without_c}{query}")).unwrap();
        assert_eq!(result, Value::Int(documents), "{query}");
    }
}
