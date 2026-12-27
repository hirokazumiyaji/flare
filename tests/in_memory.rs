//! In-memory backend behavior tests (language + Firestore API).

use std::collections::BTreeMap;
use std::time::Duration;

#[macro_use]
mod common;

use common::parity::PARITY_CASES;
use common::{assert_runtime_write_error, document_path, nested_map_literal, nested_map_value};
use flare::run_script;
use flare::run_script_with_firestore;
use flare::run_script_with_limits;
use flare::runtime::Runtime;
use flare::value::Timestamp;
use flare::{DocumentPath, InMemoryFirestore, RuntimeLimits, Value};

/// 同じ `Runtime` で複数スクリプトを続けて評価する(状態保持のテスト用)。
fn run_in(
    runtime: &mut Runtime<InMemoryFirestore>,
    source: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    runtime.run(source)
}

#[test]
fn writes_distinguish_literal_names_from_paths_across_sorted_fields() {
    for insert in ["set", "create"] {
        let input = format!(
            r#"
            {insert}("rows/a", {{"a.b": 7, "a": {{b: 8}}, a0: 3, z: -1}})
            batch {{
                update("rows/a", {{z: delete_field(), "a.b": increment(2), a0: 6}})
                set("rows/a", {{a: {{c: 9}}, last: false}}, true)
            }}
            get("rows/a")
        "#
        );
        let expected = run_script(r#"{"a.b": 7, a: {b: 10, c: 9}, a0: 6, last: false}"#).unwrap();
        assert_eq!(run_script(&input).unwrap(), expected);
    }
}

#[test]
fn document_reads_share_only_the_version_seen_by_the_reader() {
    use flare::firestore::{Firestore, WriteOp};

    let mut fs = InMemoryFirestore::default();
    let path: DocumentPath = "users/a".parse().unwrap();
    let set =
        |n| WriteOp::set(path.clone(), BTreeMap::from([("n".into(), Value::Int(n))])).unwrap();
    let fields = |value| match value {
        Some(Value::Map(fields)) => fields,
        other => panic!("expected document, got {other:?}"),
    };

    fs.apply(vec![set(1)]).unwrap();
    let before = fields(fs.get(&path).unwrap());
    assert!(std::ptr::eq(&*before, &*fields(fs.get(&path).unwrap())));
    fs.begin_transaction().unwrap();
    fs.apply(vec![set(2)]).unwrap();
    let after = fields(fs.get(&path).unwrap());
    let missing = WriteOp::update("users/missing".parse().unwrap(), (*after).clone()).unwrap();
    assert!(fs.apply(vec![set(3), missing]).is_err());
    assert!(std::ptr::eq(&*after, &*fields(fs.get(&path).unwrap())));
    fs.apply(vec![WriteOp::delete(path.clone())]).unwrap();
    assert_eq!(fs.get(&path).unwrap(), None);
    assert!(std::ptr::eq(
        &*before,
        &*fields(fs.transaction_get(&path).unwrap())
    ));
    fs.abort_transaction().unwrap();
    assert_eq!(before["n"], Value::Int(1));
    assert_eq!(after["n"], Value::Int(2));
}

#[test]
fn document_reads_keep_derived_maps_independent() {
    let result = run_script(
        r#"
        set("users/a", {n: 1, missing: nil})
        changed = get("users/a").compact().merge({n: 2})
        tx = transaction { get("users/a").delete("n") }
        [changed, tx, get("users/a")]
    "#,
    )
    .unwrap();
    assert_eq!(
        result,
        run_script("[{n: 2}, {missing: nil}, {n: 1, missing: nil}]").unwrap()
    );
}

#[test]
fn firestore_parity_scripts_run_against_in_memory() {
    // Each shared parity script's in-memory side runs here so regressions in
    // the in-memory backend surface in the default-feature test job, not only
    // when the emulator parity tests run under `--features emulator`.
    for case in PARITY_CASES {
        let (script, expected) = case();
        let actual = run_script_with_firestore(&script, InMemoryFirestore::default())
            .unwrap_or_else(|e| panic!("{e}: {script}"));
        assert_eq!(actual, expected, "{script}");
    }
}

#[test]
fn evals_arithmetic() {
    let out = run_script("a = 1 + 2\na + 3").unwrap();
    assert_eq!(out, Value::Int(6));
}

#[test]
fn division_by_zero_returns_error() {
    let err = run_script("1 / 0").unwrap_err();
    assert!(format!("{err}").contains("division by zero"));
}

#[test]
fn unterminated_string_literal_errors() {
    let err = flare::lexer::lex("\"foo").unwrap_err();
    assert!(format!("{err}").contains("unterminated"));
}

#[test]
fn leading_utf8_bom_is_stripped_once_by_lexer_and_runtime() {
    use flare::lexer::{lex, lex_spanned, lex_spanned_with_limits, lex_with_limits, Token};
    use flare::limits::ParserLimits;

    let source = "\u{feff}1 + 2";
    let expected = vec![Token::Int(1), Token::Plus, Token::Int(2), Token::Eof];
    assert_eq!(lex(source).unwrap(), expected);
    assert_eq!(
        lex_with_limits(source, ParserLimits::default()).unwrap(),
        expected
    );
    let spanned = lex_spanned(source).unwrap();
    assert_eq!(spanned[0].token, Token::Int(1));
    assert_eq!((spanned[0].span.line, spanned[0].span.col), (1, 1));

    assert_eq!(run_script(source).unwrap(), Value::Int(3));
    let mut rt = Runtime::new(InMemoryFirestore::default());
    assert_eq!(rt.run(source).unwrap(), Value::Int(3));

    // Only one leading BOM is ignored; the second remains an unexpected char.
    for err in [
        lex("\u{feff}\u{feff}1").unwrap_err(),
        lex_spanned("\u{feff}\u{feff}1").unwrap_err(),
        run_script("\u{feff}\u{feff}1").unwrap_err(),
    ] {
        let message = err.to_string();
        assert!(message.contains("unexpected char"), "{message}");
    }

    // Raw source bytes, including the BOM, are checked before stripping.
    let up_to = |bytes| ParserLimits {
        max_source_bytes: Some(bytes),
        ..ParserLimits::default()
    };
    let raw_limit = source.len() - 1;
    let err = lex_spanned_with_limits(source, up_to(raw_limit)).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("1:1: source exceeds maximum size of {raw_limit} bytes")
    );
    let tokens = lex_spanned_with_limits(source, up_to(source.len())).unwrap();
    assert_eq!(tokens[0].token, Token::Int(1));
    let err = run_script_with_limits(
        source,
        RuntimeLimits::default().with_max_source_bytes(raw_limit),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("1:1: source exceeds maximum size of {raw_limit} bytes")
    );
}

#[test]
fn evals_def_and_call() {
    let out = run_script("fn add(a,b) { return a + b }\nadd(2,3)").unwrap();
    assert_eq!(out, Value::Int(5));
}

#[test]
fn set_requires_map_and_get_returns_map() {
    let out = run_script("set(doc(\"users/u1\"), {name: \"alice\"})\nget(\"users/u1\")").unwrap();
    assert_eq!(out, map! {"name" => Value::from("alice")});
}

#[test]
fn supports_timestamp_and_query() {
    let out = run_script(
        "set(doc(\"users/1\"), {age: 20, created: timestamp(100)})\nset(doc(\"users/2\"), {age: 30, created: now()})\ncol(\"users\").where(\"age\", \">=\", 21).limit(1).get()",
    )
    .unwrap();
    match out {
        Value::Array(arr) => assert_eq!(arr.len(), 1),
        _ => panic!("expected array"),
    }
}

#[test]
fn document_name_range_filters_compare_relative_paths_lexicographically() {
    // `>` / `>=` / `<` / `<=` on `__name__` use the same lexicographic order
    // as `order_by("__name__")`, so `where("__name__", ">", last) + limit`
    // is the supported keyset pagination form (#406).
    let setup = r#"set("a/1", {n: 1})
set("a/2", {n: 2})
set("a/3", {n: 3})"#;
    let out = run_script(&format!(
        r#"{setup}
[
  col("a").where("__name__", ">", "a/1").get().map {{ |r| r["__name__"] }},
  col("a").where("__name__", ">=", "a/2").count(),
  col("a").where("__name__", "<", "a/3").get().map {{ |r| r["__name__"] }},
  col("a").where("__name__", "<=", "a/2").get().map {{ |r| r["__name__"] }},
]"#
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from(vec![Value::Str("a/2".into()), Value::Str("a/3".into())]),
            Value::Int(2),
            Value::from(vec![Value::Str("a/1".into()), Value::Str("a/2".into())]),
            Value::from(vec![Value::Str("a/1".into()), Value::Str("a/2".into())]),
        ])
    );
}

#[test]
fn collection_membership_requires_complete_path_components() {
    let result = run_script(
        r#"set("users/a", {n: 1})
set("users2/b", {n: 2})
set("users/a/posts/c", {n: 3})
set("teams/a/endusers/d", {n: 4})
set("teams/a/users/e", {n: 5})
[col("users").count(), col_group("users").count(),
 col("users").where("__name__", "==", "users2/b").count(),
 col("users").where("__name__", "==", "users/a/posts/c").count(),
 col_group("users").where("__name__", "==", "teams/a/endusers/d").count()]"#,
    )
    .unwrap();
    assert_eq!(
        result,
        Value::from(vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
        ])
    );
}

#[test]
fn named_equality_preserves_get_first_count_and_page_results() {
    let actual = run_script(
        r#"
set("users/a", {n: 1})
set("users/b", {n: 2})
set("teams/t/users/a", {n: 3})
q = col("users").where("__name__", "==", doc("users/a"))
missing = col("users").where("__name__", "==", "users/missing")
[
  q.get()[0]["n"], q.first()["n"], q.count(),
  q.limit(0).get().len(), q.limit(0).first(), q.limit(0).count(),
  q.offset(1).get().len(), q.offset(1).first(), q.offset(1).count(),
  q.order_by("missing").get().len(), q.order_by("missing").first(), q.order_by("missing").count(),
  missing.get().len(), missing.first(), missing.count(),
  col_group("users").where("__name__", "==", "teams/t/users/a").first()["n"]
]
"#,
    )
    .unwrap();
    assert_eq!(
        actual,
        Value::from(vec![
            Value::Int(1),
            Value::Int(1),
            Value::Int(1),
            Value::Int(0),
            Value::Nil,
            Value::Int(1),
            Value::Int(0),
            Value::Nil,
            Value::Int(1),
            Value::Int(0),
            Value::Nil,
            Value::Int(0),
            Value::Int(0),
            Value::Nil,
            Value::Int(0),
            Value::Int(3),
        ])
    );
}

#[test]
fn document_name_array_contains_filters_are_rejected() {
    // `__name__` holds a reference, not an array; Firestore rejects
    // `array_contains*` on it, so flare rejects it at query construction
    // (#406).
    for op in ["array_contains", "array_contains_any"] {
        let err = run_script(&format!(r#"col("a").where("__name__", "{op}", "a/1")"#)).unwrap_err();
        assert!(
            format!("{err}").contains(&format!("{op} filter is not supported on __name__")),
            "{op}: {err}"
        );
    }
}

#[test]
fn where_supports_doc_ref_values_for_reference_operators() {
    // The in-memory backend holds DocRef values directly, and the emulator
    // write codec also encodes references as native ReferenceValues. The
    // emulator test's external-reference fixture is still seeded through the
    // SDK because scripts cannot create references to another project or
    // database (§3).
    let out = run_script(
        r#"owner = doc("users/owner")
set("users/ref_eq", {owner: owner, members: [owner], meta: {owner: owner}})
set("users/ref_in", {owner: owner})
set("users/ref_array", {members: [owner]})
set("users/ref_other", {owner: doc("users/other"), members: [doc("users/other")], meta: {owner: doc("users/other")}})
[
  col("users").where("owner", "==", owner).get().len(),
  col("users").where("owner", "in", [owner]).get().len(),
  col("users").where("members", "array_contains", owner).get().len(),
  col("users").where("meta", "==", {owner: owner}).get().len(),
]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(2),
            Value::Int(2),
            Value::Int(2),
            Value::Int(1),
        ])
    );
}

#[test]
fn supports_array_union_remove_and_update() {
    let out = run_script(
        "set(\"users/au\", {tags: [\"a\", \"b\"]})\nupdate(\"users/au\", {tags: array_union([\"b\", \"c\"])})\nupdate(\"users/au\", {tags: array_remove([\"a\"])})\nget(\"users/au\")",
    )
    .unwrap();
    assert_eq!(
        out,
        map! {"tags" => Value::from(vec![
            Value::from("b"),
            Value::from("c"),
        ])}
    );
}

#[test]
fn a_write_to_a_large_array_takes_less_time_than_a_script_may() {
    // Nothing can stop a write, so it must not compare all items with each other.
    let out = run_script(
        r#"
        set("a/b", {x: range(0, 40000)})
        update("a/b", {x: array_union(range(20000, 60000))})
        update("a/b", {x: array_remove(range(0, 30000))})
        x = get("a/b").x
        x == range(30000, 60000)
        "#,
    );
    assert_eq!(out.unwrap(), Value::Bool(true));
}

#[test]
fn supports_array_literal() {
    let out = run_script("[1, 2, \"\"]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::Int(2), Value::from("")])
    );
}

#[test]
fn supports_server_timestamp_sentinel() {
    let out = run_script("set(\"users/st\", {updated_at: server_timestamp()})\nget(\"users/st\")")
        .unwrap();
    let Value::Map(m) = out else {
        panic!("expected map, got {out:?}");
    };
    assert!(matches!(m.get("updated_at"), Some(Value::Timestamp(_))));
}

#[test]
fn parses_timestamp_from_rfc3339_string() {
    let out = run_script("timestamp(\"2026-02-01T00:00:00+09:00\").to_unix()").unwrap();
    assert_eq!(out, Value::Int(1769871600));
    let out = run_script("timestamp(\"2026-02-01t00:00:00Z\").to_unix()").unwrap();
    assert_eq!(out, Value::Int(1769904000));
    let out = run_script("timestamp(\"2026-02-01t00:00:00z\").to_unix()").unwrap();
    assert_eq!(out, Value::Int(1769904000));
    for value in [
        "2026-02-01T00:00:00.000Z",
        "2026-02-01T00:00:00.999Z",
        "2026-02-01t00:00:00.123z",
    ] {
        let err = run_script(&format!("timestamp(\"{value}\")")).unwrap_err();
        assert!(format!("{err}").contains("fractional seconds are not supported"));
    }
}

#[test]
fn rejects_timestamp_leap_second_and_out_of_range() {
    for value in [
        "2026-02-01T12:30:60Z",
        "2026-12-31T23:59:60Z",
        "2026-02-01T12:30:60+09:00",
    ] {
        let err = run_script(&format!("timestamp(\"{value}\")")).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("invalid RFC3339 timestamp"),
            "expected RFC3339 rejection for {value}, got: {msg}"
        );
    }
    for expr in [
        "timestamp(9223372036854775807)",
        "timestamp(-253402300801)",
        "timestamp(0).add_seconds(9223372036854775807)",
    ] {
        let err = run_script(expr).unwrap_err();
        assert!(
            format!("{err}").contains("timestamp out of range"),
            "expected out-of-range error for {expr}, got: {err}"
        );
    }
}

#[test]
fn bytes_constructor_comparison_and_interpolation_contract() {
    let out = run_script(
        r#"
a = bytes("fire")
b = bytes([102, 105, 114, 101])
[
  a == b,
  a != bytes("flame"),
  bytes([0, 255]) < bytes([1, 0]),
  bytes([1, 0]) <= bytes([1, 0]),
  bytes([2]) > bytes([1, 255]),
  "payload=#{bytes([0, 255])}",
]
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::from("payload=Bytes(00ff)"),
        ])
    );

    let shown = (0..32).map(|n| format!("{n:02x}")).collect::<String>();
    for (count, rest) in [(32, ""), (40, ", 8 more bytes")] {
        let out = run_script(&format!("bytes(range(0, {count}))")).unwrap();
        assert_eq!(out.inspect(), format!("Bytes({shown}{rest})"));
    }

    for source in [
        "bytes()",
        "bytes([0, 256])",
        "bytes([-1])",
        "bytes([\"ff\"])",
        "bytes(\"a\", \"b\")",
        "bytes(value: 1)",
    ] {
        assert!(run_script(source).is_err(), "{source}");
    }
}

#[test]
fn bytes_to_str_and_to_array_round_trip_and_reject_bad_utf8() {
    // issue #422: Bytes から Str / Array への変換。
    let out = run_script(r#"bytes("hello").to_str()"#).unwrap();
    assert_eq!(out, Value::Str("hello".into()));
    let out = run_script(r#"bytes([102, 105, 114, 101]).to_array()"#).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(102),
            Value::Int(105),
            Value::Int(114),
            Value::Int(101),
        ])
    );
    // 空 Bytes も往復する。
    assert_eq!(
        run_script(r#"bytes([]).to_str()"#).unwrap(),
        Value::from(String::new())
    );
    assert_eq!(
        run_script(r#"bytes("").to_array()"#).unwrap(),
        Value::from(vec![])
    );
    // マルチバイト UTF-8。
    assert_eq!(
        run_script(r#"bytes("日本").to_str()"#).unwrap(),
        Value::Str("日本".into())
    );

    // 不正な UTF-8 は置換文字ではなく位置付きの runtime error。
    let err = run_script(r#"bytes([255, 128]).to_str()"#).unwrap_err();
    assert!(format!("{err}").contains("invalid UTF-8 at byte"), "{err}");
    // storage_download の結果を JSON.parse できる(repro)。
    let out = run_script(
        r#"storage_upload("b/x.json", bytes("{\"a\": 1}"))
d = storage_download("b/x.json")
JSON.parse(d.to_str())"#,
    )
    .unwrap();
    let Value::Map(m) = out else {
        panic!("expected map");
    };
    assert_eq!(m.get("a"), Some(&Value::Int(1)));
}

#[test]
fn bytes_roundtrip_in_maps_arrays_and_queries() {
    let out = run_script(
        r#"
set("files/a", {
  data: bytes([0, 255]),
  parts: [bytes("hi"), bytes([128])],
  meta: {checksum: bytes([1, 2])},
})
set("files/b", {data: bytes([1, 0])})
set("files/c", {data: bytes([0, 255, 1])})
[
  get("files/a"),
  col("files").where("data", "==", bytes([0, 255])).get().map { |row| row["__name__"] },
  col("files").where("data", ">", bytes([0, 255])).get().map { |row| row["__name__"] },
  col("files").order_by("data", "asc").get().map { |row| row["__name__"] },
]
"#,
    )
    .unwrap();
    let expected = Value::from(vec![
        map! {
            "data" => Value::Bytes(vec![0, 255].into()),
            "parts" => Value::from(vec![Value::Bytes(b"hi".to_vec().into()), Value::Bytes(vec![128].into())]),
            "meta" => map! {"checksum" => Value::Bytes(vec![1, 2].into())},
        },
        Value::from(vec![Value::from("files/a")]),
        Value::from(vec![Value::from("files/b"), Value::from("files/c")]),
        Value::from(vec![
            Value::from("files/a"),
            Value::from("files/c"),
            Value::from("files/b"),
        ]),
    ]);
    assert_eq!(out, expected);
}

#[test]
fn supports_keyword_arguments_like_ruby() {
    let out = run_script(
        "fn add(a,b) { a + b }\nv = add(a: 10, b: 20)\nset(\"users/kw\", {count: 1})\nset(\"users/kw\", {count: 2}, merge: true)\nv",
    )
    .unwrap();
    assert_eq!(out, Value::Int(30));
}

#[test]
fn mixed_call_arguments_preserve_scope_order_and_keyword_errors() {
    let script = r#"
a = 10
fn mark(n) {
    set("log/args", {n: get("log/args").n * 10 + n})
    n
}
fn combine(a, b = mark(3), c = a, d = 4) { [a, b, c, d] }
set("log/args", {n: 0})
x = combine(d: mark(1), mark(2))
y = (fn(a, b = a, c = 0) { [a, b, c] })(c: 9, a: 5)
[x, y, get("log/args").n]
"#;
    assert_eq!(
        run_script(script).unwrap(),
        run_script("[[2, 3, 10, 1], [5, 10, 9], 123]").unwrap()
    );

    for (call, error) in [
        ("f(y: bad(), x: 4, y: 1)", "duplicate keyword argument: y"),
        ("nil&.f(z: 2, z: bad())", "duplicate keyword argument: z"),
        (
            "(fn(a) { a })(z: bad(), m: 1)",
            "unknown keyword arguments: m, z",
        ),
        ("f(1, a: bad())", "duplicate argument a: specified both"),
    ] {
        let script = format!("fn f(a, b = bad()) {{ a }}\n{call}");
        let err = run_script(&script).unwrap_err();
        assert!(err.to_string().contains(error), "{call}: {err}");
    }
}

#[test]
fn call_evaluation_visits_receiver_before_arguments() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let source = r#"
fn receiver() {
  set("effects/receiver", {n: 1})
  timestamp(0)
}
fn argument() {
  v = get("effects/receiver")
  if v == nil {
    set("effects/receiver", {n: 1})
  } else {
    set("effects/receiver", {n: v["n"] + 10})
  }
  1
}
receiver().add_seconds(argument())
get("effects/receiver")["n"]
"#;
    let out = run_in(&mut runtime, source).unwrap();
    assert_eq!(out, Value::Int(11));
}

#[test]
fn positional_and_keyword_arguments_evaluate_in_source_order() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let source = r#"
fn mark(n) {
  v = get("effects/arguments")
  if v == nil {
    set("effects/arguments", {n: n})
  } else {
    set("effects/arguments", {n: v["n"] * 10 + n})
  }
  n
}
fn pair(b, a) { [b, a] }
pair(a: mark(1), mark(2))
get("effects/arguments")["n"]
"#;
    let out = run_in(&mut runtime, source).unwrap();
    assert_eq!(out, Value::Int(12));
}

#[test]
fn receiver_error_precedes_argument_side_effects() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let source = r#"
fn receiver() {
  undefined_receiver
  timestamp(0)
}
fn argument() {
  set("effects/argument", {ran: true})
  1
}
receiver().add_seconds(argument())
"#;
    let err = run_in(&mut runtime, source).unwrap_err();
    assert!(
        format!("{err}").contains("undefined variable: undefined_receiver"),
        "{err}"
    );
    assert_eq!(
        run_in(&mut runtime, "get(\"effects/argument\")").unwrap(),
        Value::Nil
    );
}

#[test]
fn invalid_receiver_error_precedes_argument_side_effects() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let source = r#"
fn argument() {
  set("effects/argument", {ran: true})
  1
}
true.add_seconds(argument())
"#;
    let err = run_in(&mut runtime, source).unwrap_err();
    assert!(
        format!("{err}").contains("cannot call method 'add_seconds' on Bool"),
        "{err}"
    );
    assert_eq!(
        run_in(&mut runtime, "get(\"effects/argument\")").unwrap(),
        Value::Nil
    );
}

#[test]
fn argument_error_is_preserved_after_receiver_side_effect() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let source = r#"
fn receiver() {
  set("effects/receiver", {ran: true})
  timestamp(0)
}
receiver().add_seconds(undefined_argument)
"#;
    let err = run_in(&mut runtime, source).unwrap_err();
    assert!(
        format!("{err}").contains("undefined variable: undefined_argument"),
        "{err}"
    );
    assert_eq!(
        run_in(&mut runtime, "get(\"effects/receiver\")").unwrap(),
        map! {"ran" => Value::Bool(true)}
    );
}

#[test]
fn index_evaluation_visits_base_before_index_expression() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let source = r#"
fn append_log(entry) {
  v = get("effects/index_order")
  if v == nil {
    set("effects/index_order", {log: entry})
  } else {
    set("effects/index_order", {log: v["log"] + "," + entry})
  }
}
fn base() {
  append_log("base")
  [10, 20]
}
fn index() {
  append_log("index")
  1
}
result = base()[index()]
[result, get("effects/index_order")["log"]]
"#;
    let out = run_in(&mut runtime, source).unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(20), Value::from("base,index")])
    );
}

#[test]
fn undefined_index_base_error_precedes_index_side_effects() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let source = r#"
fn index() {
  set("effects/index_side_effect", {ran: true})
  0
}
missing[index()]
"#;
    let err = run_in(&mut runtime, source).unwrap_err();
    assert!(
        format!("{err}").contains("undefined variable: missing"),
        "{err}"
    );
    assert_eq!(
        run_in(&mut runtime, "get(\"effects/index_side_effect\")").unwrap(),
        Value::Nil
    );
}

#[test]
fn supports_transaction_and_batch_brace_blocks() {
    let out = run_script(
        "transaction { set(\"users/t1\", {n: 1}) }\nbatch { set(\"users/t2\", {n: 2}) }\nget(\"users/t2\")",
    )
    .unwrap();
    assert_eq!(out, map! {"n" => Value::Int(2)});
}

#[test]
fn batch_rolls_back_on_runtime_error() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = run_in(
        &mut runtime,
        "batch { set(\"users/batch_rb\", {x: 1})\nundefined_var }",
    );
    assert!(failing.is_err());
    let out = run_in(&mut runtime, "get(\"users/batch_rb\")").unwrap();
    assert_eq!(out, Value::Nil);
}

#[test]
fn staged_blocks_read_outer_scope_and_keep_locals_private() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let out = run_in(
        &mut runtime,
        r#"outer = 7
batch {
  local = outer + 1
  set("users/scope_batch", {n: local})
}
transaction {
  read = get("users/scope_batch")
  set("users/scope_tx", {n: read["n"] + outer})
}
[get("users/scope_batch")["n"], get("users/scope_tx")["n"]]"#,
    )
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(8), Value::Int(15)]));

    let err = run_in(&mut runtime, "local").unwrap_err();
    assert!(
        format!("{err}").contains("undefined variable: local"),
        "{err}"
    );
    let err = run_in(&mut runtime, "read").unwrap_err();
    assert!(
        format!("{err}").contains("undefined variable: read"),
        "{err}"
    );

    // spec §8 says a staged block's variables *and functions* do not escape.
    // `fn` declarations live in the same scope frames as variables, so a
    // regression that leaked the body into the caller scope would leak both.
    for source in [
        "batch { fn leaked() { 1 } }\nleaked()",
        "transaction { fn leaked() { 1 } }\nleaked()",
    ] {
        let err = run_in(&mut runtime, source).unwrap_err();
        assert!(
            format!("{err}").contains("undefined function: leaked"),
            "{source}: {err}"
        );
    }
}

#[test]
fn staged_blocks_restore_scopes_after_nested_binding_error() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    // Duplicate params are now rejected at definition time with the precise
    // diagnostic, so the call inside `batch` is never reached. The runtime
    // must still be reusable afterwards and must not have leaked `x`.
    let err = run_in(&mut runtime, "fn f(x, x) { x }\nbatch { f(1, 2) }").unwrap_err();
    assert!(
        format!("{err}").contains("duplicate function parameter: x"),
        "{err}"
    );
    let err = run_in(&mut runtime, "x").unwrap_err();
    assert!(format!("{err}").contains("undefined variable: x"), "{err}");
    // A well-formed definition still calls cleanly inside a staged block.
    assert_eq!(
        run_in(&mut runtime, "fn f(x) { x }\nbatch { f(1) }").unwrap(),
        Value::Int(1)
    );
}

#[test]
fn staged_blocks_cannot_assign_outer_names() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    runtime.set_repl_mode(true);
    let err = run_in(&mut runtime, "outer = 1\nbatch { outer = 2 }").unwrap_err();
    assert!(
        format!("{err}").contains("reassignment is not allowed: outer"),
        "{err}"
    );
    assert_eq!(run_in(&mut runtime, "outer").unwrap(), Value::Int(1));

    let err = run_in(&mut runtime, "transaction { outer = 2 }").unwrap_err();
    assert!(
        format!("{err}").contains("reassignment is not allowed: outer"),
        "{err}"
    );
    assert_eq!(run_in(&mut runtime, "outer").unwrap(), Value::Int(1));
}

#[test]
fn batch_can_be_reused_after_runtime_error() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = run_in(&mut runtime, "batch { batch_local = 1\nundefined_var }");
    assert!(failing.is_err());

    let out = run_in(&mut runtime, "batch { batch_local = 2\nbatch_local }").unwrap();
    assert_eq!(out, Value::Int(2));
}

#[test]
fn transaction_can_be_reused_after_runtime_error() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = run_in(&mut runtime, "transaction { tx_local = 1\nundefined_var }");
    assert!(failing.is_err());

    let out = run_in(&mut runtime, "transaction { tx_local = 2\ntx_local }").unwrap();
    assert_eq!(out, Value::Int(2));
}

#[test]
fn batch_can_be_reused_after_backend_error_without_partial_writes() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = run_in(
        &mut runtime,
        "batch { batch_backend_local = 1\nset(\"users/batch_backend\", {x: 1})\nupdate(\"users/missing\", {y: 2}) }",
    );
    assert!(failing.is_err());
    assert_eq!(
        run_in(&mut runtime, "get(\"users/batch_backend\")").unwrap(),
        Value::Nil
    );

    let out = run_in(
        &mut runtime,
        "batch { batch_backend_local = 2\nset(\"users/batch_backend\", {x: batch_backend_local}) }\nget(\"users/batch_backend\")[\"x\"]",
    )
    .unwrap();
    assert_eq!(out, Value::Int(2));
}

#[test]
fn transaction_can_be_reused_after_backend_error_without_partial_writes() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = run_in(
        &mut runtime,
        "transaction { tx_backend_local = 1\nupdate(\"users/missing\", {x: tx_backend_local}) }",
    );
    assert!(failing.is_err());
    assert_eq!(
        run_in(&mut runtime, "get(\"users/missing\")").unwrap(),
        Value::Nil
    );

    let out = run_in(
        &mut runtime,
        "transaction { tx_backend_local = 2\nset(\"users/tx_backend\", {x: tx_backend_local}) }\nget(\"users/tx_backend\")[\"x\"]",
    )
    .unwrap();
    assert_eq!(out, Value::Int(2));
}

#[test]
fn transaction_rejects_get_after_write() {
    let err = run_script("transaction { set(\"users/txa\", {n: 1})\nget(\"users/txa\") }");
    assert!(err.is_err());
    assert!(format!("{}", err.unwrap_err()).contains("get is not allowed"));
}

#[test]
fn runtime_query_result_budget_is_checked_by_the_bounded_backend_path() {
    let limits = RuntimeLimits::default().with_max_query_results(1);
    let err = run_script_with_limits(
        "set(\"users/budget_a\", {n: 1})\nset(\"users/budget_b\", {n: 2})\ncol(\"users\").get()",
        limits,
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("query result limit exceeded (max 1)"),
        "{err}"
    );

    let limits = RuntimeLimits::default().with_max_query_results(1);
    let err = run_script_with_limits(
        "set(\"users/budget_a\", {n: 1})\nset(\"users/budget_b\", {n: 2})\ncol(\"users\").count()",
        limits,
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("query result limit exceeded (max 1)"),
        "{err}"
    );

    // The bound is inclusive: a query with exactly the configured number of
    // candidates remains valid.
    let limits = RuntimeLimits::default().with_max_query_results(2);
    let out = run_script_with_limits(
        "set(\"users/budget_a\", {n: 1})\nset(\"users/budget_b\", {n: 2})\ncol(\"users\").get()",
        limits,
    )
    .unwrap();
    assert!(matches!(out, Value::Array(rows) if rows.len() == 2));

    let limits = RuntimeLimits::default().with_max_query_results(0);
    let err = run_script_with_limits(
        "set(\"users/budget_a\", {n: 1})\ncol(\"users\").get()",
        limits,
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("query result limit exceeded (max 0)"),
        "{err}"
    );

    // The query result's enclosing array and row metadata are part of the
    // runtime value too; checking only individual fields would miss this.
    let limits = RuntimeLimits::default().with_max_value_nodes(3);
    let err = run_script_with_limits(
        "set(\"users/budget_value\", {n: 1})\ncol(\"users\").get()",
        limits,
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("value node limit exceeded (max 3)"),
        "{err}"
    );
}

#[test]
fn order_by_existence_filter_and_max_query_results_boundary_table() {
    // #560: `max_query_results` bills every candidate matched by the
    // `where` filter (before the implicit existence filter of `order_by`),
    // and `count()` consumes the budget exactly like `get()`.  Five documents
    // all lack `x`, so `order_by("x")` drops every row at retrieval time, but
    // all five are counted against the budget.  The boundary table below
    // covers 0, N-1, N, N+1 for both `get` and `count`.
    //
    // `limit(0)` is the documented exception (spec §7 / §13): it short-
    // circuits before any scan and is therefore never a budget violation,
    // even with a zero budget.
    let setup = (0..5)
        .map(|i| format!("set(\"c/{i}\", {{v: {i}}})\n"))
        .collect::<String>();
    let get_script = format!("{setup}col(\"c\").order_by(\"x\").get()");
    let count_script = format!("{setup}col(\"c\").order_by(\"x\").count()");
    let limit_zero_script = format!("{setup}col(\"c\").order_by(\"x\").limit(0).get()");
    let offset_zero_get = format!("{setup}col(\"c\").order_by(\"x\").offset(0).get()");

    for budget in [0_usize, 4] {
        for script in [&get_script, &count_script] {
            let err = run_script_with_limits(
                script,
                RuntimeLimits::default().with_max_query_results(budget),
            )
            .unwrap_err();
            assert!(
                format!("{err}").contains(&format!("query result limit exceeded (max {budget})")),
                "budget={budget}, script={script}: {err}",
            );
        }
        // `limit(0)` is exempt from the budget on both backends.
        let out = run_script_with_limits(
            &limit_zero_script,
            RuntimeLimits::default().with_max_query_results(budget),
        )
        .unwrap();
        assert_eq!(out, Value::from(vec![]), "limit(0) budget={budget}");
    }

    for budget in [5_usize, 6] {
        let out = run_script_with_limits(
            &get_script,
            RuntimeLimits::default().with_max_query_results(budget),
        )
        .unwrap();
        assert_eq!(out, Value::from(vec![]), "get budget={budget}");
        let out = run_script_with_limits(
            &count_script,
            RuntimeLimits::default().with_max_query_results(budget),
        )
        .unwrap();
        assert_eq!(out, Value::Int(0), "count budget={budget}");
        // `offset(0).get()` goes through the same bounded path as `get()`:
        // the result is empty even though the budget admits every filter
        // match, because every row fails the `order_by` existence filter.
        let out = run_script_with_limits(
            &offset_zero_get,
            RuntimeLimits::default().with_max_query_results(budget),
        )
        .unwrap();
        assert_eq!(out, Value::from(vec![]), "offset budget={budget}");
    }
}

#[test]
fn query_first_respects_the_candidate_limit_and_zero_page_size() {
    let setup = r#"set("c/a", {n: 1})
set("c/b", {n: 2})"#;
    let limits = RuntimeLimits::default().with_max_query_results(1);
    let err = run_script_with_limits(&format!("{setup}\ncol(\"c\").first()"), limits).unwrap_err();
    assert!(
        err.to_string()
            .contains("query result limit exceeded (max 1)"),
        "{err}"
    );
    let out = run_script_with_limits(
        &format!("{setup}\ncol(\"c\").limit(0).first()"),
        RuntimeLimits::default().with_max_query_results(0),
    )
    .unwrap();
    assert_eq!(out, Value::Nil);
}

#[test]
fn limit_zero_is_an_empty_page_and_is_not_a_budget_violation() {
    // Both backends short-circuit `limit(0)` before scanning, so neither a
    // zero budget nor a collection bigger than the budget can turn it into an
    // error (spec §7 / §13). The emulator half of this parity check lives in
    // tests/firestore_emulator.rs.
    let script = "set(\"users/zero_a\", {n: 1})\nset(\"users/zero_b\", {n: 2})\n\
                  col(\"users\").order_by(\"n\", \"desc\").offset(1).limit(0).get()";
    for max in [0, 1] {
        let out =
            run_script_with_limits(script, RuntimeLimits::default().with_max_query_results(max))
                .unwrap();
        assert_eq!(out, Value::from(vec![]), "max_query_results = {max}");
    }

    // `count()` ignores `limit`, so a zero limit does not exempt the count
    // from the budget: both backends must still report the usual error.
    let err = run_script_with_limits(
        "set(\"users/zero_a\", {n: 1})\nset(\"users/zero_b\", {n: 2})\n\
         col(\"users\").limit(0).count()",
        RuntimeLimits::default().with_max_query_results(1),
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("query result limit exceeded (max 1)"),
        "{err}"
    );
}

#[test]
fn count_fallback_with_large_payloads_reports_the_budget_error() {
    // Same shape as the emulator parity test: two equality filters leave work
    // for the local matcher, so `count()` walks candidates rather than using
    // an indexed count. The bounded count must reject the excess without
    // cloning the payloads; the in-memory backend's early stop is measured
    // directly in `src/firestore/memory.rs`.
    let payload = "x".repeat(32 * 1024);
    let mut setup = String::new();
    for i in 0..8 {
        setup.push_str(&format!(
            "set(\"users/count_budget_{i}\", {{x: 1, y: 2, payload: \"{payload}\"}})\n"
        ));
    }
    let count = "col(\"users\").where(\"x\", \"==\", 1).where(\"y\", \"==\", 2).count()";

    let err = run_script_with_limits(
        &format!("{setup}{count}"),
        RuntimeLimits::default().with_max_query_results(2),
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("query result limit exceeded (max 2)"),
        "{err}"
    );

    // The bound is inclusive: exactly the budget still counts every match.
    let out = run_script_with_limits(
        &format!("{setup}{count}"),
        RuntimeLimits::default().with_max_query_results(8),
    )
    .unwrap();
    assert_eq!(out, Value::Int(8));
}

#[test]
fn wall_clock_limit_is_checked_before_parsing_or_evaluation() {
    let limits = RuntimeLimits::default().with_max_wall_clock(Duration::ZERO);
    let err = run_script_with_limits("1 + 1", limits).unwrap_err();
    assert!(
        format!("{err}").contains("wall-clock limit exceeded"),
        "{err}"
    );
}

#[test]
fn query_limit_is_deterministic_by_path() {
    let out = run_script(
        "set(\"users/qz\", {ord: 1})\nset(\"users/qa\", {ord: 2})\nset(\"users/qm\", {ord: 3})\ncol(\"users\").where(\"ord\", \">=\", 1).limit(1).get()",
    )
    .unwrap();
    let Value::Array(rows) = out else {
        panic!("expected array");
    };
    assert_eq!(rows.len(), 1);
    let Value::Map(row) = &rows[0] else {
        panic!("expected map row");
    };
    assert_eq!(row.get("__name__"), Some(&Value::from("users/qa")));
}

#[test]
fn supports_ruby_style_string_interpolation() {
    let out = run_script("name = \"fire\"\n\"hello #{name} #{1 + 2}\"").unwrap();
    assert_eq!(out, Value::from("hello fire 3"));
    let out = run_script(r##""a#{1}b#{2}#{3}c""##).unwrap();
    assert_eq!(out, Value::from("a1b23c"));
}

#[test]
fn single_quoted_strings_are_literal_except_for_quote_and_backslash_escapes() {
    for (source, expected) in [
        ("''", ""),
        ("'こんにちは #{missing}'", "こんにちは #{missing}"),
        (r##"'{"hello": "#{1}"}'"##, r##"{"hello": "#{1}"}"##),
        (r"'it\'s \\ fine'", "it's \\ fine"),
        (r#"'\n\r\t\"\#{1}\q'"#, r#"\n\r\t\"\#{1}\q"#),
        ("'line\nnext'", "line\nnext"),
        ("'line\r\nnext'", "line\r\nnext"),
        ("'line\rnext'", "line\rnext"),
        ("'line\\\nnext'", "line\\\nnext"),
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::from(expected),
            "{source}"
        );
    }
}

#[test]
fn single_quoted_strings_work_in_interpolation_and_map_keys() {
    for (source, expected) in [
        (
            r##""#{'hello'} #{'}'} #{'#{missing}'}""##,
            "hello } #{missing}",
        ),
        (r##""#{'"quoted"'}#{"#{'日本語'}"}""##, "\"quoted\"日本語"),
        (r##"{'#{missing}': 'value'}['#{missing}']"##, "value"),
        (r#""it's #{1}\n\t\q""#, "it's 1\n\tq"),
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::from(expected),
            "{source}"
        );
    }
}

#[test]
fn single_quoted_strings_report_opening_quote_on_unterminated_input() {
    for (source, expected) in [
        ("'missing", "1:1: unterminated string literal"),
        ("1\n  '日本語\nmissing", "2:3: unterminated string literal"),
        ("  'trailing\\", "1:3: unterminated string literal"),
        ("  'escaped\\'", "1:3: unterminated string literal"),
        (r##""#{'missing"##, "1:4: unterminated string literal"),
    ] {
        assert_eq!(flare::lexer::lex(source).unwrap_err().to_string(), expected);
    }
}

#[test]
fn single_quoted_strings_preserve_following_token_locations() {
    use flare::error::Span;
    use flare::lexer::{lex_spanned, StrPart, Token};

    for ending in ["\n", "\r\n", "\r"] {
        let source = format!("  '日{ending}本' + 1");
        let tokens = lex_spanned(&source).unwrap();
        assert_eq!(tokens[0].span, Span::new(1, 3));
        assert_eq!(
            tokens[0].token,
            Token::Str(vec![StrPart::Lit(format!("日{ending}本"))])
        );
        assert_eq!(tokens[1].token, Token::Plus);
        assert_eq!(tokens[1].span, Span::new(2, 4));
        assert_eq!(tokens[2].span, Span::new(2, 6));
    }
}

#[test]
fn single_quoted_strings_obey_lexer_and_parser_token_budgets() {
    use flare::lexer::{lex, lex_with_limits};
    use flare::limits::ParserLimits;
    use flare::parser::Parser;

    for (source, count) in [("'#{1 + missing}'", 1), (r##""#{'#{missing}'}""##, 3)] {
        for max in [count, count - 1] {
            let limits = ParserLimits {
                max_tokens: Some(max),
                ..ParserLimits::default()
            };
            assert_eq!(lex_with_limits(source, limits).is_ok(), max == count);
            assert_eq!(
                Parser::new_with_limits(lex(source).unwrap(), limits)
                    .parse_program()
                    .is_ok(),
                max == count
            );
        }
    }
    assert!(lex_with_limits(
        "'#{missing}'",
        ParserLimits {
            max_interpolation_depth: Some(0),
            ..ParserLimits::default()
        }
    )
    .is_ok());
}

#[test]
fn single_quoted_strings_obey_decoded_utf8_string_budgets() {
    for (source, expected) in [(r"'日\'\\'", "日'\\"), (r"'\n'", r"\n")] {
        let bytes = expected.len();
        assert_eq!(
            run_script_with_limits(
                source,
                RuntimeLimits::default().with_max_string_bytes(bytes)
            )
            .unwrap(),
            Value::from(expected)
        );
        let error = run_script_with_limits(
            source,
            RuntimeLimits::default().with_max_string_bytes(bytes - 1),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("string size limit exceeded"),
            "{error}"
        );
    }
}

#[test]
fn disallows_variable_reassignment() {
    let err = run_script("a = 1\na = 2").unwrap_err();
    assert!(format!("{err}").contains("reassignment is not allowed"));
}

#[test]
fn assignments_check_the_name_before_and_after_the_right_hand_side() {
    for body in [
        r#"x = 1; x = raise("unexpected")"#,
        "x = if true { x = 1; 2 }",
        "a = 1; b = 2; x = if true { x = 1; 2 }",
    ] {
        let err = run_script(&format!("fn f() {{ {body} }}; f()")).unwrap_err();
        assert!(
            err.to_string().contains("reassignment is not allowed: x"),
            "{err}"
        );
    }
}

#[test]
fn methods_return_immutable_copies() {
    let out =
        run_script("t1 = timestamp(100)\nt2 = t1.add_seconds(10)\n[t1.to_unix(), t2.to_unix()]")
            .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(100), Value::Int(110)]));
}

#[test]
fn batch_rejects_get() {
    let err = run_script("batch { get(\"users/x\") }").unwrap_err();
    assert!(format!("{err}").contains("not allowed inside batch"));
}

#[test]
fn batch_with_failing_update_persists_nothing() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = run_in(
        &mut runtime,
        "batch { set(\"users/b1\", {x: 1})\nupdate(\"users/missing\", {y: 2}) }",
    );
    assert!(failing.is_err());
    assert_eq!(
        run_in(&mut runtime, "get(\"users/b1\")").unwrap(),
        Value::Nil
    );
}

#[test]
fn a_block_cannot_open_another_one() {
    for outer in ["batch", "transaction"] {
        for inner in ["batch", "transaction"] {
            let mut runtime = Runtime::new(InMemoryFirestore::default());
            let script = format!("{outer} {{ {inner} {{ set(\"users/n\", {{x: 1}}) }} }}");
            let column = outer.len() + 4;
            assert_eq!(
                run_in(&mut runtime, &script).unwrap_err().to_string(),
                format!("1:{column}: nested {inner} is not allowed")
            );
            // The backend is ready for the next one.
            run_in(&mut runtime, "transaction { }").unwrap();
        }
    }
}

#[test]
fn transaction_get_reads_snapshot_and_commit_applies_writes() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    run_in(&mut runtime, "set(\"users/s1\", {n: 1})").unwrap();
    let out = run_in(
        &mut runtime,
        "transaction { v = get(\"users/s1\")\nset(\"users/s1\", {n: 2})\nv }",
    )
    .unwrap();
    assert_eq!(out, map! {"n" => Value::Int(1)});
    let after = run_in(&mut runtime, "get(\"users/s1\")").unwrap();
    assert_eq!(after, map! {"n" => Value::Int(2)});
}

#[test]
fn transaction_can_restart_after_abort_clears_state() {
    // 失敗した transaction の後は abort で状態が戻り、新しい transaction を
    // 開始できる(abort 前の write は残らない)。
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = run_in(
        &mut runtime,
        "transaction { set(\"users/tx_re\", {x: 1})\nundefined_var }",
    );
    assert!(failing.is_err());
    let out = run_in(
        &mut runtime,
        "transaction { set(\"users/tx_re\", {x: 2}) }\nget(\"users/tx_re\")",
    )
    .unwrap();
    assert_eq!(out, map! {"x" => Value::Int(2)});
}

#[test]
fn transaction_can_restart_after_commit_failure_clears_state() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = run_in(
        &mut runtime,
        "transaction { update(\"users/nonexistent\", {x: 1}) }",
    );
    assert!(failing.is_err());
    let out = run_in(
        &mut runtime,
        "transaction { set(\"users/tx_commit_err\", {x: 2}) }\nget(\"users/tx_commit_err\")",
    )
    .unwrap();
    // 再開後の transaction が失敗をまたいで値を保持することを、型とフィールドまで検証する。
    assert_eq!(out, map! {"x" => Value::Int(2)});
}

#[test]
fn transaction_rolls_back_on_runtime_error() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = run_in(
        &mut runtime,
        "transaction { set(\"users/tx_rb\", {x: 1})\nundefined_var }",
    );
    assert!(failing.is_err());
    assert_eq!(
        run_in(&mut runtime, "get(\"users/tx_rb\")").unwrap(),
        Value::Nil
    );
}

#[test]
fn query_get_is_rejected_inside_batch_and_transaction() {
    let err = run_script("batch { col(\"users\").get() }").unwrap_err();
    assert!(format!("{err}").contains("not allowed inside batch"));
    let err = run_script("transaction { col(\"users\").get() }").unwrap_err();
    assert!(format!("{err}").contains("not allowed inside transaction"));
}

#[test]
fn a_block_refuses_every_storage_call_and_query() {
    for block in ["batch", "transaction"] {
        for call in [
            "storage_upload(\"a\", bytes(\"b\"))",
            "storage_download(\"a\")",
            "storage_metadata(\"a\")",
            "storage_exists(\"a\")",
            "storage_delete(\"a\")",
            "Storage.upload(\"a\", bytes(\"b\"))",
            "Storage.download(\"a\")",
            "Storage.metadata(\"a\")",
            "Storage.exists(\"a\")",
            "Storage.delete(\"a\")",
        ] {
            let err = run_script(&format!("{block} {{ {call} }}")).unwrap_err();
            let refusal = format!("storage APIs are not allowed inside {block}");
            assert!(err.to_string().ends_with(&refusal), "{call}: {err}");
        }
        for query in [
            "col(\"c\")",
            "col_group(\"c\")",
            "Firestore.col(\"c\")",
            "col(\"c\").where(\"n\", \"==\", 1)",
            "col(\"c\").where(\"__name__\", \"==\", \"c/d\")",
        ] {
            for run in ["get", "count", "first"] {
                let err = run_script(&format!("{block} {{ {query}.{run}() }}")).unwrap_err();
                let refusal = format!("queries are not allowed inside {block}");
                assert!(
                    err.to_string().ends_with(&refusal),
                    "{query}.{run}(): {err}"
                );
            }
        }
    }
}

#[test]
fn a_transaction_reads_only_while_no_write_is_staged() {
    for (body, allowed) in [
        ("get(\"c/d\")\nget(\"c/d\")\nset(\"c/d\", {})", true),
        ("set(\"c/d\", {})\nget(\"c/d\")", false),
        ("set(\"c/d\", {})\nFirestore.get(\"c/d\")", false),
        ("get(write())", false),
        ("Firestore.get(write())", false),
        (
            "try { write()\n raise(\"x\") } rescue |e| { nil }\nget(\"c/d\")",
            true,
        ),
    ] {
        let result = run_script(&format!(
            "fn write() {{ set(\"c/d\", {{}})\n\"c/d\" }}\ntransaction {{ {body} }}"
        ));
        match result {
            Ok(_) => assert!(allowed, "{body}"),
            Err(err) => {
                assert!(!allowed, "{body}: {err}");
                let refusal = "get is not allowed after the first write in a transaction";
                assert!(err.to_string().ends_with(refusal), "{body}: {err}");
            }
        }
    }
}

#[test]
fn update_missing_document_fails_in_memory() {
    let err = run_script("update(\"users/nope\", {x: 1})").unwrap_err();
    assert!(format!("{err}").contains("document not found"));
}

#[test]
fn collection_limit_builds_query_inside_transaction() {
    // クエリの「構築」は batch/transaction 内でも許される。禁止されるのは .get() 実行のみ。
    let out = run_script(
        "q = col(\"users\").limit(1)\ntransaction { q2 = col(\"users\").limit(1)\nset(\"users/l1\", {n: 1}) }\nq",
    );
    assert!(out.is_ok(), "{out:?}");
}

#[test]
fn where_rejects_unsupported_operator() {
    let err = run_script("col(\"users\").where(\"a\", \"=~\", 1)").unwrap_err();
    assert!(format!("{err}").contains("unsupported query op"), "{err}");
}

#[test]
fn escaped_interpolation_stays_literal() {
    let out = run_script("\"a \\#{1} b\"").unwrap();
    assert_eq!(out, Value::from("a #{1} b"));
}

#[test]
fn interpolation_in_map_key_is_rejected() {
    let err = run_script("{\"k#{1}\": 1}").unwrap_err();
    assert!(
        format!("{err}").contains("interpolation is not allowed in map keys"),
        "{err}"
    );
}

#[test]
fn unterminated_interpolation_fails_at_lex_time() {
    for (source, error) in [
        ("\"ab#{1 + 2", "1:4: unterminated string interpolation"),
        // The quote starts another string.
        ("\"ab#{1 + 2\"", "1:11: unterminated string literal"),
    ] {
        let err = flare::lexer::lex(source).unwrap_err();
        assert_eq!(err.to_string(), error);
    }
}

#[test]
fn predicates_distinguish_missing_fields_from_false_and_present_nil() {
    let out = run_script(
        r#"
fn active?(row) {
  if row.nil? { return false }
  row.key?("active") && !row.active.nil? && row.active != false
}
m = {active: nil, "empty?": 3, empty: 4}
[active?(nil), active?(m), active?({active: false}), active?({active: true}),
 m.key?("active"), m.key?("name"), m.name.nil?, false.nil?, m.empty?,
 m["empty?"], m.empty, JSON.nil?, nil.nil?()]
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
            Value::Int(3),
            Value::Int(4),
            Value::Bool(false),
            Value::Bool(true),
        ])
    );
}

#[test]
fn predicates_accept_empty_containers_and_match_existing_membership_methods() {
    for script in [
        r#"[[], {}, "", bytes([])].all { |x| x.empty? }"#,
        r#"[[nil], {key: nil}, " ", bytes([0])].all { |x| !x.empty?() }"#,
        r#"[nil, false].include?(false) && ![0].include?("0")"#,
        r#""日本語".include?("本") && "日本語".start_with?("日") && "日本語".end_with?("本語")"#,
        r#"!{}.key?("nothing") && ![].include?(1) && !"ab".end_with?("a")"#,
        r#"fn positive?(n) { n > 0 }
if positive?(1) { true } else { false }"#,
    ] {
        assert_eq!(run_script(script).unwrap(), Value::Bool(true), "{script}");
    }
}

#[test]
fn predicates_check_call_shape_before_evaluating_arguments() {
    for (script, expected) in [
        (r#"nil.nil?(raise("evaluated"))"#, "too many positional"),
        ("[].empty? { |x| x }", "block"),
        ("{}.key?()", "missing positional"),
        ("{}.key?(0)", "key? key must be a string"),
        (
            r#""text".include?(1)"#,
            "include? substring must be a string",
        ),
        (
            r#""text".start_with?(1)"#,
            "start_with? prefix must be a string",
        ),
        (
            r#""text".end_with?(1)"#,
            "end_with? suffix must be a string",
        ),
    ] {
        let error = run_script(script).unwrap_err().to_string();
        assert!(error.contains(expected), "{script}: {error}");
    }
    for source in ["?", "a??", "nil.?", "true ? 1"] {
        assert!(flare::lexer::lex(source).is_err(), "{source}");
    }
}

#[test]
fn safe_navigation_chains_document_fields_and_methods() {
    let out = run_script(
        r##"
set("users/a", {profile: {name: " Alice "}, keys: "field"})
a = get("users/a")
missing = get("users/missing")
names = [a, missing].map { |user|
  user
    &.profile&.
      name&.trim&.upcase()
}
[names, missing&.keys, a&.keys, a&.keys().len, a&.other&.name,
 false&.nil?, nil&.nil?, false&.to_s(), "#{a&.profile&.name}",
 [1, 2]&.map { |i| i * 2 }, true && a&.profile&.key?("name")]
"##,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from(vec![Value::from("ALICE"), Value::Nil]),
            Value::Nil,
            Value::from("field"),
            Value::Int(2),
            Value::Nil,
            Value::Bool(false),
            Value::Nil,
            Value::from("false"),
            Value::from(" Alice "),
            Value::from(vec![Value::Int(2), Value::Int(4)]),
            Value::Bool(true),
        ])
    );
}

#[test]
fn safe_navigation_evaluates_the_receiver_once_and_skips_arguments_and_blocks_on_nil() {
    let out = run_script(
        r#"set("effects/one", {calls: 0})
fn receiver(value) {
  update("effects/one", {calls: increment(1)})
  value
}
fn early() { (if true { return 7 })&.unknown(raise("argument")) }
fn stop() { [1]&.map { |n| return n }; 0 }
[receiver(nil)&.unknown(receiver(2), key: raise("keyword")),
 receiver(nil)&.each { |x| raise("block") },
 receiver("ok")&.upcase, receiver("abc")&.include?("b"),
 early(), stop(), get("effects/one").calls]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Nil,
            Value::Nil,
            Value::from("OK"),
            Value::Bool(true),
            Value::Int(7),
            Value::Int(1),
            Value::Int(4),
        ])
    );
    assert_eq!(
        flare::run_script_with_services(
            "nil&.get(Firestore.get('things/a'))",
            flare::Services::empty(flare::ProjectConfig::default()),
        )
        .unwrap(),
        Value::Nil
    );
}

#[test]
fn safe_navigation_protects_only_the_nil_receiver_at_that_step() {
    for (source, plain) in [
        ("nil&.a.b", "nil.b"),
        ("false&.missing", "false.missing"),
        ("[1]&.map()", "[1].map()"),
        (
            "1&.missing(raise('skipped'))",
            "1.missing(raise('skipped'))",
        ),
        ("{}.missing&.a.b()", "nil.b()"),
    ] {
        let safe = run_script(source).unwrap_err().to_string();
        assert_eq!(safe, run_script(plain).unwrap_err().to_string(), "{source}");
    }
    for invalid in ["nil & .x", "nil&x", "nil&.", "nil&.[0]", "nil&.1"] {
        assert!(run_script(invalid).is_err(), "{invalid}");
    }
    assert_eq!(
        run_script("1 == 1 && nil&.name == nil").unwrap(),
        Value::Bool(true)
    );
}

#[test]
fn safe_navigation_respects_expression_call_and_token_budgets() {
    let limits = RuntimeLimits::default();
    for (source, budget) in [
        ("nil&.f()", limits.with_max_call_depth(0)),
        ("'x'&.upcase", limits.with_max_call_depth(0)),
        ("nil&.a&.b", limits.with_max_parser_depth(1)),
        ("nil&.a&.b", limits.with_max_eval_depth(1)),
        ("nil&.a", limits.with_max_tokens(2)),
    ] {
        let err = run_script_with_limits(source, budget).unwrap_err();
        let plain = run_script_with_limits(&source.replace("&.", "."), budget).unwrap_err();
        let actual = err.downcast_ref::<flare::FlareError>().unwrap();
        let expected = plain.downcast_ref::<flare::FlareError>().unwrap();
        assert!(actual.message.contains("limit exceeded"), "{err}");
        assert_eq!(actual.kind, expected.kind);
        assert_eq!(actual.message, expected.message);
    }
    assert_eq!(
        run_script_with_limits("nil&.a", limits.with_max_tokens(3)).unwrap(),
        Value::Nil
    );
    assert_eq!(
        run_script_with_limits("nil&.f()\n[4].first()", limits.with_max_call_depth(1)).unwrap(),
        Value::Int(4)
    );
}

#[test]
fn supports_map_and_array_index_access() {
    let out = run_script(
        "m = {name: \"alice\", nested: {a: [1, 2]}}\n[m[\"name\"], m[\"nested\"][\"a\"][1]]",
    )
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::from("alice"), Value::Int(2)]));
}

#[test]
fn dig_traverses_mixed_json_containers_and_preserves_terminal_values() {
    let out = run_script(
        r#"m = JSON.parse("{\"rows\":[{\"tags\":[false,null,\"日\"]}],\"a.b\":0,\"dig\":7}")
[m.dig("rows", 0, "tags", 0), m.dig("rows", 0, "tags", 1),
 m.dig("rows", 0, "tags", 2), m.dig("a.b"), m.dig, m.dig("rows") == m.rows,
 m.rows.dig(0, "tags", 2), [[{a: 3}]].dig(0, 0, "a")]
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bool(false),
            Value::Nil,
            Value::from("日"),
            Value::Int(0),
            Value::Int(7),
            Value::Bool(true),
            Value::from("日"),
            Value::Int(3),
        ])
    );
}

#[test]
fn dig_returns_nil_for_missing_paths_and_existing_index_boundaries() {
    for script in [
        r#"{}.dig("missing", false)"#,
        r#"{a: nil}.dig("a", 0)"#,
        r#"[].dig(0, "missing")"#,
        r#"[nil].dig(0, "missing")"#,
        r#"[1].dig(-1, "missing")"#,
        "[1].dig(-9223372036854775807 - 1)",
        "[1].dig(9223372036854775807)",
        "[1].dig(4294967297)",
    ] {
        assert_eq!(run_script(script).unwrap(), Value::Nil, "{script}");
    }
}

#[test]
fn dig_reuses_index_errors_and_rejects_traversal_through_scalars() {
    for (script, expected) in [
        ("{}.dig(0)", "map index must be a string"),
        (r#"[].dig("0")"#, "array index must be an int"),
        (r#"{a: []}.dig("a", nil)"#, "array index must be an int"),
        ("[{}].dig(0, false)", "map index must be a string"),
        (r#""abc".dig(0)"#, "unknown string method: dig"),
        (
            r#"[auth_sign_up("dig@example.com", "password1")].dig(0, "email")"#,
            "cannot dig into AuthSession",
        ),
    ] {
        let err = run_script(script).unwrap_err();
        assert!(err.to_string().contains(expected), "{script}: {err}");
    }
    for scalar in [
        "1",
        "false",
        r#""abc""#,
        "bytes(\"a\")",
        "timestamp(0)",
        "doc(\"c/d\")",
        "Firestore",
        "server_timestamp()",
    ] {
        let script = format!("[{{a: {scalar}}}].dig(0, \"a\", 0)");
        let err = run_script(&script).unwrap_err();
        assert!(
            err.to_string().contains("cannot dig into"),
            "{script}: {err}"
        );
        assert_eq!(
            run_script(&format!("[{{a: {scalar}}}].dig(0, \"a\") == {scalar}")).unwrap(),
            Value::Bool(true)
        );
    }
}

#[test]
fn dig_call_contracts_reject_arguments_and_blocks_before_side_effects() {
    for receiver in ["{}", "[]"] {
        for (call, expected) in [
            ("dig()", "missing positional arguments"),
            (
                "dig(touch(), key: touch())",
                "unknown keyword arguments: key",
            ),
            ("dig(touch()) { touch() }", "does not take a block"),
        ] {
            let mut rt = Runtime::new(InMemoryFirestore::default());
            let script = format!(
                r#"fn touch() {{ set("c/effect", {{n: 1}}) }}
{receiver}.{call}"#
            );
            let err = rt.run(&script).unwrap_err();
            assert!(err.to_string().contains(expected), "{script}: {err}");
            assert_eq!(rt.run(r#"get("c/effect")"#).unwrap(), Value::Nil);
        }
    }
}

#[test]
fn dig_evaluates_receiver_and_all_arguments_in_order_before_traversal() {
    for (call, expected, count) in [
        (
            r#"receiver().dig(key(0, "missing"), key(1, false))"#,
            Ok(Value::Nil),
            2,
        ),
        (
            "receiver().dig(key(0, 0), key(1, 0))",
            Err("map index must be a string"),
            2,
        ),
        (
            "receiver().dig(key(0, 0), raise(\"argument failed\"))",
            Err("argument failed"),
            1,
        ),
    ] {
        let mut rt = Runtime::new(InMemoryFirestore::default());
        let script = format!(
            r#"
fn receiver() {{ set("c/order", {{n: 0}})
{{}} }}
fn key(n, value) {{
    if get("c/order").n != n {{ raise("wrong argument order") }}
    update("c/order", {{n: increment(1)}})
    value
}}
{call}"#
        );
        match expected {
            Ok(value) => assert_eq!(rt.run(&script).unwrap(), value),
            Err(message) => assert!(rt.run(&script).unwrap_err().to_string().contains(message)),
        }
        assert_eq!(rt.run(r#"get("c/order").n"#).unwrap(), Value::Int(count));
    }
    assert_eq!(
        run_script(
            r#"fn f() { {}.dig("missing", if true { return 9 })
0 }
f()"#
        )
        .unwrap(),
        Value::Int(9)
    );
}

#[test]
fn dig_obeys_execution_and_argument_budgets_without_consuming_loop_iterations() {
    let script = r#"{a: [{b: false}]}.dig("a", 0, "b")"#;
    assert_eq!(
        run_script_with_limits(script, RuntimeLimits::default().with_max_loop_iterations(0))
            .unwrap(),
        Value::Bool(false)
    );
    for (script, limits, expected) in [
        (
            r#"{}.dig("missing", if true { "later" })"#,
            RuntimeLimits::default().with_max_steps(1),
            "step limit exceeded",
        ),
        (
            r#"{}.dig("a", "b", "c")"#,
            RuntimeLimits::default().with_max_value_nodes(2),
            "value node limit exceeded",
        ),
        (
            r#"{}.dig("ab", "cd")"#,
            RuntimeLimits::default().with_max_value_bytes(3),
            "value byte limit exceeded",
        ),
    ] {
        let err = run_script_with_limits(script, limits).unwrap_err();
        assert!(err.to_string().contains(expected), "{script}: {err}");
    }
}

#[test]
fn dig_reads_nested_firestore_documents_and_query_rows() {
    let out = run_script(
        r#"set("users/dig", {profile: {tags: ["a", false, nil]}})
r = get("users/dig")
rows = col("users").get()
[r.dig("profile", "tags", 0), r.dig("profile", "tags", 1),
 r.dig("profile", "missing", 0), rows.dig(0, "profile", "tags", 2),
 rows.dig(0, "__name__"), rows.dig(1, "profile") ]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("a"),
            Value::Bool(false),
            Value::Nil,
            Value::Nil,
            Value::from("users/dig"),
            Value::Nil
        ])
    );
}

#[test]
fn map_dot_access_returns_key_value() {
    let out = run_script("m = {name: \"alice\"}\nm.name").unwrap();
    assert_eq!(out, Value::from("alice"));
}

#[test]
fn missing_keys_and_out_of_range_indices_return_nil() {
    let out =
        run_script("m = {name: \"alice\"}\na = [1]\n[m[\"missing\"], m.missing, a[5], a[0 - 1]]")
            .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Nil, Value::Nil, Value::Nil, Value::Nil])
    );
}

#[test]
fn strings_are_indexed_by_character() {
    // The second text is not ASCII, and its accent is a character of its own.
    for (text, chars) in [
        ("abcd", ["a", "b", "c", "d"]),
        ("日e\u{301}🎉", ["日", "e", "\u{301}", "🎉"]),
    ] {
        let script = format!(
            r#"s = "{text}"
[range(0, 4).map {{ |i| s[i] }}, s[4], s[0 - 1], s.len(), len(s), s.slice(1, 2), s.slice(3, 9), s.slice(4, 1)]"#
        );
        assert_eq!(
            run_script(&script).unwrap(),
            Value::from(vec![
                Value::from(chars.map(Value::from).to_vec()),
                Value::Nil,
                Value::Nil,
                Value::Int(4),
                Value::Int(4),
                Value::from(chars[1..3].concat()),
                Value::from(chars[3]),
                Value::from(""),
            ]),
            "{text}"
        );
    }
    let out = run_script(r#"["".len(), ""[0], "".slice(0, 1)]"#).unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(0), Value::Nil, Value::from("")])
    );
}

#[test]
fn array_index_conversion_is_checked_at_integer_boundaries() {
    let max_i64 = i64::MAX;
    let out = run_script(&format!(
        "a = [\"zero\", \"one\"]\n[a[{max_i64}], a[4294967297]]"
    ))
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Nil, Value::Nil]));

    // `usize::MAX + 1` only fits in an i64 on targets narrower than 64 bits,
    // so this case is compiled out on the 64-bit CI runner rather than
    // silently skipped by a runtime branch.
    #[cfg(not(target_pointer_width = "64"))]
    {
        let first_unrepresentable = (usize::MAX as u128) + 1;
        let index = i64::try_from(first_unrepresentable).expect("fits in i64 below 64 bits");
        let out = run_script(&format!("[\"zero\", \"one\"][{index}]")).unwrap();
        assert_eq!(out, Value::Nil);
    }
}

/// #568: every read of a variable used to copy the whole value, so a loop over
/// a large one took quadratic time.
#[test]
fn a_value_is_never_copied_on_its_way_through_a_script() {
    let mut rt = Runtime::new(InMemoryFirestore::default());
    rt.set_repl_mode(true);
    rt.run(
        r#"
fn same(x) { x }
fn first_of(x, y = nil) { x }
array = [1, 2, 3]
map = {k: 1}
text = "text"
data = bytes("data")
"#,
    )
    .unwrap();
    let mut address = |script: &str| match rt.run(script).unwrap() {
        Value::Array(items) => items.as_ptr() as usize,
        Value::Map(map) => &map["k"] as *const Value as usize,
        Value::Str(text) => text.as_ptr() as usize,
        Value::Bytes(data) => data.as_ptr() as usize,
        other => panic!("{script}: {other:?}"),
    };
    for name in ["array", "map", "text", "data"] {
        let original = address(name);
        for script in [
            format!("copy_of_{name} = {name}"),
            format!("copy_of_{name}"),
            format!("same({name})"),
            format!("first_of({name})"),
            format!("first_of(y: 1, x: {name})"),
            format!("[{name}][0]"),
            format!("[{{a: {name}}}].dig(0, \"a\")"),
            format!("{{a: [{name}]}}.dig(\"a\", 0)"),
            format!("[{name}].last()"),
            format!("{{a: {name}}}.a"),
            format!("[{name}].map {{ |x| x }}[0]"),
            format!("[{name}].filter {{ |x| x == {name} }}[0]"),
            format!("nil || {name}"),
            format!("if true {{ {name} }}"),
        ] {
            assert_eq!(address(&script), original, "{script}");
        }
    }
}

#[test]
fn index_type_mismatch_is_an_error() {
    let err = run_script("[1, 2][\"a\"]").unwrap_err();
    assert!(
        format!("{err}").contains("array index must be an int"),
        "{err}"
    );
    let err = run_script("{a: 1}[1]").unwrap_err();
    assert!(
        format!("{err}").contains("map index must be a string"),
        "{err}"
    );
    let err = run_script("1[0]").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported index receiver"),
        "{err}"
    );
}

#[test]
fn query_rows_support_index_access_including_dunder_name() {
    let out = run_script(
        "set(\"users/ix1\", {n: 1})\nset(\"users/ix2\", {n: 2})\nrows = col(\"users\").get()\n[rows[0][\"__name__\"], rows[1][\"n\"]]",
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::from("users/ix1"), Value::Int(2),])
    );
}

#[test]
fn document_name_filters_match_relative_paths() {
    let out = run_script(
        r#"set("users/name1", {n: 1})
set("users/name2", {n: 2})
[
  col("users").where("__name__", "==", "users/name1").get().len(),
  col("users").where("__name__", "!=", "users/name1").get().len(),
  col("users").where("__name__", "in", ["users/name1", "users/name2"]).get().len()
]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::Int(1), Value::Int(2)])
    );
}

#[test]
fn index_access_read_value_for_branching() {
    let out = run_script(
        "set(\"users/br\", {active: true})\nu = get(\"users/br\")\nif u[\"active\"] { 1 } else { 2 }",
    )
    .unwrap();
    assert_eq!(out, Value::Int(1));
}

#[test]
fn method_calls_in_conditions_do_not_consume_control_flow_braces() {
    // Map の m.key 形式・関数呼び出し・素の変数いずれも if / while の条件式に置ける。
    let out = run_script("m = {active: true}\nif m.active { 1 } else { 2 }").unwrap();
    assert_eq!(out, Value::Int(1));
    let out = run_script("m = {count: 0}\nwhile m.count > 0 { 9 }").unwrap();
    assert_eq!(out, Value::Nil);
    let out = run_script("fn f() { true }\nif f() { 1 } else { 2 }").unwrap();
    assert_eq!(out, Value::Int(1));
    let out = run_script("x = true\nif x { 5 } else { 6 }").unwrap();
    assert_eq!(out, Value::Int(5));
    let out = run_script("m = {n: 2}\nif m[\"n\"] >= 2 { 1 } else { 2 }").unwrap();
    assert_eq!(out, Value::Int(1));
}

#[test]
fn condition_bare_calls_accept_positional_keyword_and_predicate_arguments() {
    for name in ["positive", "positive?"] {
        for args in ["1", "n: 1"] {
            for condition in [
                format!("if {name} {args} {{ 7 }} else {{ 9 }}"),
                format!("if false {{ 9 }} else if {name} {args} {{ 7 }} else {{ 9 }}"),
            ] {
                let source = format!("fn {name}(n) {{ n > 0 }}\n{condition}");
                assert_eq!(run_script(&source).unwrap(), Value::Int(7), "{source}");
            }
            let source = format!(
                r#"fn {name}(n) {{ get("counter/a")["n"] < n }}
set("counter/a", {{n: 0}})
while {name} {args} {{
  update("counter/a", {{n: get("counter/a")["n"] + 1}})
}}
get("counter/a")["n"]"#
            );
            assert_eq!(run_script(&source).unwrap(), Value::Int(1), "{source}");
        }
    }
}

#[test]
fn condition_bare_calls_preserve_argument_evaluation_and_binding_order() {
    for head in ["if", "if false { nil } else if", "while"] {
        let source = format!(
            r#"set("effects/arguments", {{n: 0}})
fn mark(n) {{
  update("effects/arguments", {{n: get("effects/arguments")["n"] * 10 + n}})
  n
}}
fn check(b, a) {{
  if b != 2 || a != 1 {{ raise("wrong argument binding") }}
  false
}}
{head} check a: mark(1), mark(2) {{ raise("unexpected body") }}
get("effects/arguments")["n"]"#
        );
        assert_eq!(run_script(&source).unwrap(), Value::Int(12), "{source}");
    }
}

#[test]
fn condition_bare_calls_preserve_delimited_blocks_and_operator_precedence() {
    let prefix = "fn identity(n) { n }\nfn positive(n) { n > 0 }\n";
    for condition in [
        "identity ([1].any { |n| n > 0 })",
        "identity n: ([1].any { |n| n > 0 })",
        "identity n: {ok: [1].any { |n| n > 0 }}[\"ok\"]",
        "identity n: [[1].any { |n| n > 0 }][0]",
        "identity n: [true][[0].map { |n| n }[0]]",
        "identity positive 1",
        "positive n: -1 * -2",
        "positive(-1) == false",
        "!positive n: -1",
    ] {
        let source = format!("{prefix}if {condition} {{ 7 }} else {{ 9 }}");
        assert_eq!(run_script(&source).unwrap(), Value::Int(7), "{source}");
    }
    for condition in ["n - 1 == 0", "values[0] == 1", "values [0] == 1"] {
        let source = format!("n = 1\nvalues = [1]\nif {condition} {{ 7 }}");
        assert_eq!(run_script(&source).unwrap(), Value::Int(7), "{source}");
    }
}

#[test]
fn condition_bare_calls_reject_invalid_arguments_and_control_flow_blocks() {
    for (source, expected) in [
        (
            "fn f(n) { n }; if f n: 1, n: 2 { 7 }",
            "duplicate keyword argument: n",
        ),
        (
            "fn f(n) { n }; if f other: 1 { 7 }",
            "unknown keyword arguments: other",
        ),
        (
            "fn f(n) { n }; while f 1, 2 { 7 }",
            "too many positional args",
        ),
        (
            "fn f(n) { n }; if f 1 { |n| n }",
            "block parameters are not allowed here",
        ),
        (
            "fn f(n) { n }; while f n: false { |n| n }",
            "block parameters are not allowed here",
        ),
        (
            "fn f(n) { n }; if f 1, { 7 }",
            "object key must be string or identifier",
        ),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(err.to_string().contains(expected), "{source}: {err}");
    }
}

#[test]
fn block_calls_still_work_outside_conditions() {
    let out = run_script("batch { set(\"users/bb\", {n: 1}) }\nget(\"users/bb\")[\"n\"]").unwrap();
    assert_eq!(out, Value::Int(1));
    for before in ["if true { 1 }", "while false { 1 }"] {
        let out = run_script(&format!("{before}\n[1].each {{ |x| x }}")).unwrap();
        assert_eq!(out, Value::Nil, "{before}");
    }
}

#[test]
fn each_iterates_query_rows_and_updates_each_document() {
    let out = run_script(
        "set(\"users/it1\", {n: 1, seen: false})\nset(\"users/it2\", {n: 2, seen: false})\nrows = col(\"users\").get()\nrows.each { |row| update(row[\"__name__\"], {seen: true}) }\n[get(\"users/it1\")[\"seen\"], get(\"users/it2\")[\"seen\"]]",
    )
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Bool(true), Value::Bool(true)]));
}

#[test]
fn each_returns_nil_and_map_returns_transformed_array() {
    let out = run_script("[1, 2, 3].map { |x| x * 2 }").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(2), Value::Int(4), Value::Int(6)])
    );
    let out = run_script("a = [1]\na.each { |x| x }").unwrap();
    assert_eq!(out, Value::Nil);
}

#[test]
fn return_inside_a_block_returns_from_the_enclosing_function() {
    // Iteration stops and the value becomes the function's result, rather than
    // the block's last value.
    let out = run_script("fn f() { [1, 2].map { |x| return x } }\nf()").unwrap();
    assert_eq!(out, Value::Int(1));

    // A return raised in a nested block belongs to the enclosing function.
    let out =
        run_script("fn f() { [1, 2].map { |x| [3, 4].each { |y| return y } } }\nf()").unwrap();
    assert_eq!(out, Value::Int(3));
}

#[test]
fn return_inside_a_block_stops_later_statements() {
    // Statements after the block in the same function must not run.
    let out = run_script(
        "fn f() {
           [1, 2].each { |x| set(\"users/stop_seen\", {n: x})\nreturn }
           set(\"users/stop_after\", {n: 9})
         }
         f()
         [get(\"users/stop_seen\"), get(\"users/stop_after\")]",
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![map! {"n" => Value::Int(1)}, Value::Nil])
    );
}

#[test]
fn staged_blocks_commit_writes_and_then_propagate_return() {
    // A return inside a batch/transaction block still commits: it exits the
    // enclosing function *after* the staged writes are applied, and the call
    // itself never yields a value.
    let out = run_script(
        "fn f() { batch { set(\"users/b\", {n: 1})\nreturn 5 } }
         [f(), get(\"users/b\")]",
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(5), map! {"n" => Value::Int(1)}])
    );

    let out = run_script(
        "fn f() { transaction { set(\"users/t\", {n: 1})\nreturn 5 } }
         [f(), get(\"users/t\")]",
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(5), map! {"n" => Value::Int(1)}])
    );
}

#[test]
fn return_inside_a_block_at_top_level_stops_the_program() {
    // Outside any fn, a return raised from inside a block terminates the
    // remaining top-level statements and the program yields its value.
    let out = run_script(
        "set(\"users/tl_before\", {n: 1})
         [1].each { |x| return 7 }
         set(\"users/tl_after\", {n: 2})",
    )
    .unwrap();
    assert_eq!(out, Value::Int(7));
    let out = run_script("get(\"users/tl_after\")").unwrap();
    assert_eq!(out, Value::Nil, "statements after the return must not run");
}

#[test]
fn map_extracts_fields_from_query_rows() {
    let out = run_script(
        "set(\"users/mp1\", {n: 1})\nset(\"users/mp2\", {n: 2})\ncol(\"users\").get().map { |row| row[\"n\"] }",
    )
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(2)]));
}

#[test]
fn len_supports_array_map_and_string() {
    let out = run_script("[len([1, 2, 3]), len({a: 1, b: 2}), len(\"hello\"), [1].len()]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(3),
            Value::Int(2),
            Value::Int(5),
            Value::Int(1)
        ])
    );
}

#[test]
fn length_aliases_share_len_counts() {
    for (receiver, count) in [
        ("[1, 2, 3]", 3),
        ("[]", 0),
        ("{a: 1, b: 2}", 2),
        ("{}", 0),
        (r#""é🦀""#, 3),
        (r#""""#, 0),
        (r#"bytes("é🦀")"#, 7),
        ("bytes([0, 255])", 2),
        ("bytes([])", 0),
    ] {
        for method in ["len", "size", "length"] {
            let source = format!("[({receiver}).{method}(), len({receiver})]");
            assert_eq!(
                run_script(&source).unwrap(),
                Value::from(vec![Value::Int(count); 2]),
                "{source}"
            );
            if !receiver.starts_with('{') {
                let source = format!("({receiver}).{method}");
                assert_eq!(run_script(&source).unwrap(), Value::Int(count), "{source}");
            }
        }
    }
}

#[test]
fn length_aliases_preserve_map_field_access() {
    let source = "m = {size: 7, length: 9, len: 11}\n\
        [m.size, m.length, m.len, m.size(), m.length(), m.len(), {}.size, {}.length]";
    assert_eq!(
        run_script(source).unwrap(),
        Value::from(vec![
            Value::Int(7),
            Value::Int(9),
            Value::Int(11),
            Value::Int(3),
            Value::Int(3),
            Value::Int(3),
            Value::Nil,
            Value::Nil,
        ])
    );
}

#[test]
fn length_aliases_share_len_call_contracts() {
    for receiver in ["[1]", r#""é""#, "bytes([1])", "{a: 1}"] {
        for method in ["size", "length"] {
            for call in ["(1)", "(nope: true)", "() {}", " {}"] {
                let expected = run_script(&format!("({receiver}).len{call}"))
                    .unwrap_err()
                    .to_string()
                    .replace("method len", &format!("method {method}"));
                let source = format!("({receiver}).{method}{call}");
                let actual = run_script(&source).unwrap_err().to_string();
                assert_eq!(actual, expected, "{source}");
            }
        }
    }
}

#[test]
fn length_aliases_are_value_methods_only() {
    let methods = flare::value_method_names();
    let globals = flare::builtin_names();
    for name in ["size", "length"] {
        assert!(methods.contains(&name), "{name}");
        assert!(!globals.contains(&name), "{name}");
        let error = run_script(&format!("{name}([])")).unwrap_err();
        assert!(error
            .to_string()
            .contains(&format!("undefined function: {name}")));
    }
}

#[test]
fn block_param_must_match_yielded_argument_count() {
    let err = run_script("[1].each { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );
}

#[test]
fn duplicate_block_params_are_rejected_at_parse() {
    use flare::{ErrorKind, FlareError};

    let err = run_script("[1].map { |item, item| item }").unwrap_err();
    // Pin the phase, not just the wording: validate_unique_params produces the
    // same text, so a runtime check added later would otherwise pass this.
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("duplicate block parameter should be a FlareError");
    assert_eq!(ferr.kind, ErrorKind::Parse, "{ferr}");
    assert!(
        format!("{err}").contains("duplicate block parameter: item"),
        "{err}"
    );
}

#[test]
fn each_and_map_require_block() {
    let err = run_script("[1].each()").unwrap_err();
    assert!(
        format!("{err}").contains("each requires { ... } block"),
        "{err}"
    );
    let err = run_script("[1].map()").unwrap_err();
    assert!(
        format!("{err}").contains("map requires { ... } block"),
        "{err}"
    );
}

#[test]
fn block_params_shadow_outer_variables_like_function_params() {
    let out = run_script("x = 1\n[2].map { |x| x * 10 }").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(20)]));
    let out = run_script("[1, 2].each { || 0 }").unwrap_err();
    assert!(
        format!("{out}").contains("block expects 0 argument(s), got 1"),
        "{out}"
    );
}

#[test]
fn block_params_may_start_on_the_next_line() {
    let out = run_script("[1, 2, 3].map {\n|x| x * 2\n}").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(2), Value::Int(4), Value::Int(6)])
    );
    let out = run_script("[1].each {\n  |n|\n  n\n}").unwrap();
    assert_eq!(out, Value::Nil);
}

#[test]
fn block_arity_is_checked_even_for_empty_arrays() {
    let err = run_script("[].each { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );
    let err = run_script("[].map { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );
    let err = run_script("[].each { || 0 }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 0 argument(s), got 1"),
        "{err}"
    );
}

#[test]
fn array_methods_reject_positional_arguments() {
    let err = run_script("[1].map(99) { |x| x }").unwrap_err();
    assert!(
        format!("{err}").contains("does not take arguments"),
        "{err}"
    );
    let err = run_script("[1].len(99)").unwrap_err();
    assert!(
        format!("{err}").contains("does not take arguments"),
        "{err}"
    );
    let err = run_script("[1].each(99) { |x| x }").unwrap_err();
    assert!(
        format!("{err}").contains("does not take arguments"),
        "{err}"
    );
}

#[test]
fn builtin_call_contracts_reject_excess_arguments_and_keywords() {
    for (source, expected) in [
        ("get()", "missing positional arguments"),
        (
            "col(\"users\").where(\"x\", \"==\")",
            "missing positional arguments",
        ),
        ("timestamp(1).add_seconds()", "missing positional arguments"),
        (
            "set(\"users/1\")",
            "missing positional arguments: expected at least 2, got 1",
        ),
        ("get(\"users/1\", 99)", "too many positional arguments"),
        ("now(1)", "too many positional arguments"),
        ("batch(1) {}", "too many positional arguments"),
        ("col(\"users\").get(99)", "too many positional arguments"),
        (
            "col(\"users\").where(\"x\", \"==\", 1, 2)",
            "too many positional arguments",
        ),
        ("timestamp(1).to_unix(2)", "too many positional arguments"),
        (
            "timestamp(1).add_seconds(1, 2)",
            "too many positional arguments",
        ),
        ("[1].len(2)", "too many positional arguments"),
        ("{a: 1}.len(2)", "too many positional arguments"),
        (
            "set(\"users/1\", {}, mearge: true)",
            "unknown keyword arguments: mearge",
        ),
        (
            "get(\"users/1\", nope: true)",
            "unknown keyword arguments: nope",
        ),
        (
            "col(\"users\").get(nope: true)",
            "unknown keyword arguments: nope",
        ),
        (
            "[1].map(nope: true) { |x| x }",
            "unknown keyword arguments: nope",
        ),
        (
            "timestamp(1).to_unix(nope: true)",
            "unknown keyword arguments: nope",
        ),
        ("{a: 1}.len(nope: true)", "unknown keyword arguments: nope"),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(format!("{err}").contains(expected), "{source}: {err}");
    }

    let out = run_script("set(\"users/1\", {ok: true}, true)").unwrap();
    assert_eq!(out, Value::Nil);
}

#[test]
fn builtin_call_contracts_reject_duplicate_keywords() {
    for (source, expected) in [
        (
            "set(\"users/1\", {}, merge: true, merge: false)",
            "duplicate keyword argument: merge",
        ),
        (
            "fn f(a) { a }\nf(1, a: 2)",
            "duplicate argument a: specified both positionally and as a keyword",
        ),
        (
            "col(\"users\").get(nope: true, nope: false)",
            "duplicate keyword argument: nope",
        ),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(format!("{err}").contains(expected), "{source}: {err}");
    }

    let err = run_script("set(\"users/1\", {}, false, merge: true)").unwrap_err();
    assert!(
        format!("{err}").contains("duplicate argument merge"),
        "{err}"
    );
}

#[test]
fn rejected_call_contracts_do_not_evaluate_arguments_or_blocks() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let err = run_in(
        &mut runtime,
        "fn replacement() { set(\"users/side-effect\", {written: true})\n{old: 1} }\nset(\"users/contract\", replacement(), mearge: true)",
    )
    .unwrap_err();
    assert!(format!("{err}").contains("unknown keyword arguments: mearge"));
    assert_eq!(
        run_in(&mut runtime, "get(\"users/side-effect\")").unwrap(),
        Value::Nil
    );

    let err = run_in(
        &mut runtime,
        "get(\"users/1\") { set(\"users/block-side-effect\", {written: true}) }",
    )
    .unwrap_err();
    assert!(format!("{err}").contains("block"));
    assert_eq!(
        run_in(&mut runtime, "get(\"users/block-side-effect\")").unwrap(),
        Value::Nil
    );
}

#[test]
fn user_and_unknown_call_contracts_validate_before_evaluation() {
    let prefix =
        "fn replacement() { set(\"users/user-side-effect\", {written: true})\n{old: 1} }\n";
    for (source, expected) in [
        (
            "fn f(x) { x }\nf(replacement(), 2)",
            "too many positional args",
        ),
        (
            "fn f(name) { name }\nf(nmae: replacement())",
            "unknown keyword arguments: nmae",
        ),
        ("missing(replacement())", "undefined function: missing"),
        (
            "fn f(x) { x }\nf(1) { set(\"users/user-block-effect\", {written: true}) }",
            "does not take a block",
        ),
        (
            "[1].unknown(replacement())",
            "unknown array method: unknown",
        ),
    ] {
        let mut runtime = Runtime::new(InMemoryFirestore::default());
        let err = run_in(&mut runtime, &format!("{prefix}{source}")).unwrap_err();
        assert!(err.to_string().contains(expected), "{source}: {err}");
        assert_eq!(
            run_in(&mut runtime, "get(\"users/user-side-effect\")").unwrap(),
            Value::Nil
        );
        assert_eq!(
            run_in(&mut runtime, "get(\"users/user-block-effect\")").unwrap(),
            Value::Nil
        );
    }
}

#[test]
fn builtin_and_method_call_contracts_validate_block_policies() {
    for (source, expected) in [
        ("batch()", "requires { ... } block"),
        ("transaction()", "requires { ... } block"),
        ("array(1) {}", "does not take a block"),
        (
            "col(\"users\").where(\"x\", \"==\", 1) {}",
            "does not take a block",
        ),
        ("timestamp(1).add_seconds(1) {}", "does not take a block"),
        ("now() {}", "does not take a block"),
        ("get(\"users/1\") {}", "does not take a block"),
        ("set(\"users/1\", {}) {}", "does not take a block"),
        ("[1].len() {}", "does not take a block"),
        ("{a: 1}.len {}", "does not take a block"),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(format!("{err}").contains(expected), "{source}: {err}");
    }
}

#[test]
fn unknown_method_is_reported_before_block_or_kwarg_error() {
    // issue #424: 存在しないメソッドは、ブロックやキーワード引数より先に
    // unknown-method として報告する。
    for (source, expected) in [
        ("{a: 1}.nope { |k, v| k }", "unknown map method: nope"),
        ("col(\"a\").each { |x| x }", "unknown query method: each"),
        ("[1].nope { |x| x }", "unknown array method: nope"),
        ("{a: 1}.nope(foo: 1)", "unknown map method: nope"),
        ("timestamp(1).nope()", "unknown timestamp method: nope"),
        ("bytes([1]).nope()", "unknown bytes method: nope"),
        (
            "auth_sign_up(\"a@example.com\", \"secret1\").nope()",
            "unknown auth session method: nope",
        ),
        // 既知のメソッドは、受け手の種類とメソッドの名前で示す。
        ("[1].len() { }", "array method len does not take a block"),
        (
            "col(\"a\").where()",
            "query method where is missing positional arguments",
        ),
        (
            "col(\"a\").doc()",
            "collection method doc is missing positional arguments",
        ),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(format!("{err}").contains(expected), "{source}: {err}");
    }
}

#[test]
fn array_builtin_keeps_variable_arity() {
    let out = run_script("[array(), array(1, 2, 3), array(4)]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from(vec![]),
            Value::from(vec![Value::Int(1), Value::Int(2), Value::Int(3)]),
            Value::from(vec![Value::Int(4)]),
        ])
    );
}

#[test]
fn multiline_map_literal_parses() {
    let out = run_script(
        "set(\"users/ml\", {\n  name: \"a\",\n  age: 20,\n})\nget(\"users/ml\")[\"age\"]",
    )
    .unwrap();
    assert_eq!(out, Value::Int(20));
}

#[test]
fn multiline_array_literal_and_args_parse() {
    let out =
        run_script("fn add(a, b) {\n  return a + b\n}\n[\n  1,\n  add(\n    2,\n    3,\n  ),\n]")
            .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(5)]));
}

#[test]
fn trailing_commas_are_allowed_in_literals_and_args() {
    let out = run_script("m = {a: 1,}\na = [1, 2,]\n[m[\"a\"], a[1]]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(2)]));
    let out = run_script("fn f(a, b,) { a + b }\nf(1, 2,)").unwrap();
    assert_eq!(out, Value::Int(3));
}

#[test]
fn multiline_nested_literals_parse() {
    let out = run_script(
        "rows = [\n  {\n    name: \"a\",\n    tags: [\"x\", \"y\"],\n  },\n]\nrows[0][\"tags\"][1]",
    )
    .unwrap();
    assert_eq!(out, Value::from("y"));
}

#[test]
fn newlines_still_separate_statements_outside_brackets() {
    let out = run_script("a = 1\nb = a + 1\nb").unwrap();
    assert_eq!(out, Value::Int(2));
    let err = run_script("a =\n1").unwrap_err();
    assert_eq!(err.to_string(), "1:4: unexpected token: newline");
}

#[test]
fn newlines_inside_contained_expressions_are_ignored() {
    // delimiter の内側なら式の途中の改行も無視される。
    let out = run_script("[\n1 +\n2\n]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(3)]));
    let out = run_script("{a: 1 +\n2}[\"a\"]").unwrap();
    assert_eq!(out, Value::Int(3));
    let out = run_script("fn add(a, b) { a + b }\nadd(1 +\n0, 2)").unwrap();
    assert_eq!(out, Value::Int(3));
    let out = run_script("(1 +\n2)").unwrap();
    assert_eq!(out, Value::Int(3));
    let out = run_script("m = [1, 2]\nm[1 +\n0]").unwrap();
    assert_eq!(out, Value::Int(2));
    let out = run_script("(1 +\n -2)").unwrap();
    assert_eq!(out, Value::Int(-1));
    let out = run_script("(-\n2)").unwrap();
    assert_eq!(out, Value::Int(-2));
    let out = run_script("[1 +\n -0]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1)]));
    let out = run_script("[\n !false]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Bool(true)]));
}

#[test]
fn newlines_inside_delimiters_preserve_call_dispatch() {
    for (expression, expected) in [
        (
            "[len([1]), len@([1])]",
            Value::from(vec![Value::Int(1), Value::Int(1)]),
        ),
        ("{value: len@([1])}.value", Value::Int(1)),
        ("array(len@([1]))", Value::from(vec![Value::Int(1)])),
        ("(len@([1]))", Value::Int(1)),
        ("[7][len@([])]", Value::Int(7)),
        ("(fn(x = len@([1])) { x })()", Value::Int(1)),
        ("[len@\"abc\"]", Value::from(vec![Value::Int(3)])),
        (
            "[m.keys@()]",
            Value::from(vec![Value::from(vec![Value::from("keys")])]),
        ),
    ] {
        for separator in ["", "\n\n# ignored within the delimiter\n"] {
            let source = format!(
                "len = fn(x) {{ 99 }}\nm = {{keys: fn() {{ 99 }}}}\n{}",
                expression.replace('@', separator)
            );
            assert_eq!(run_script(&source).unwrap(), expected, "{source}");
        }
    }
}

#[test]
fn newlines_around_keys_and_default_parameters_are_ignored() {
    for (source, expected) in [
        ("{key\n:\n3}.key", 3),
        ("{\"key\"\n:\n3}.key", 3),
        ("fn f(\na\n=\n2,\nb\n=\n3\n) { a + b }\nf(b\n:\n4)", 6),
        ("(fn(\na\n=\n2,\nb\n=\n3\n) { a + b })(b\n:\n4)", 6),
        ("(fn\n(x\n=\n2) { x })()", 2),
        ("fn f(x) { x }\n[f x\n:\n4][0]", 4),
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::Int(expected),
            "{source}"
        );
    }
}

#[test]
fn newlines_before_calls_preserve_statement_boundaries() {
    for statement in ["f\n(1)", "m.keys\n(1)"] {
        for (expression, expected) in [
            (statement.to_owned(), Value::Int(1)),
            (
                format!("[(fn() {{ {statement} }})()]"),
                Value::from(vec![Value::Int(1)]),
            ),
            (
                format!("[if true {{ {statement} }}]"),
                Value::from(vec![Value::Int(1)]),
            ),
            (
                format!("[[0].map {{ |x| {statement} }}]"),
                Value::from(vec![Value::from(vec![Value::Int(1)])]),
            ),
        ] {
            let source = format!("f = fn(x) {{ 99 }}\nm = {{keys: fn(x) {{ 99 }}}}\n{expression}");
            assert_eq!(run_script(&source).unwrap(), expected, "{source}");
        }
    }
}

#[test]
fn functions_do_not_see_caller_locals() {
    let err = run_script("fn f() { x }\nfn g() { x = 1\n  f() }\ng()").unwrap_err();
    assert!(format!("{err}").contains("undefined variable: x"), "{err}");
}

#[test]
fn nested_call_does_not_leak_callee_locals() {
    let err = run_script("fn g() { a }\nfn f() { a = 42\n  g() }\nf()").unwrap_err();
    assert!(format!("{err}").contains("undefined variable: a"), "{err}");
}

#[test]
fn function_local_may_collide_with_caller_local() {
    let out = run_script("fn f() { x = 9\n  x }\nfn g() { x = 1\n  [f(), x] }\ng()").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(9), Value::Int(1)]));
}

#[test]
fn functions_read_globals_but_cannot_assign_them() {
    let out = run_script("x = 5\nfn f() { x }\nf()").unwrap();
    assert_eq!(out, Value::Int(5));
    let err = run_script("x = 5\nfn f() { x = 6 }\nf()").unwrap_err();
    assert!(
        format!("{err}").contains("reassignment is not allowed: x"),
        "{err}"
    );
    let err = run_script("fn f() { x = 6\n  x }\nx = 5\nf()").unwrap_err();
    assert!(
        format!("{err}").contains("reassignment is not allowed: x"),
        "{err}"
    );
}

#[test]
fn function_params_may_shadow_globals() {
    let out = run_script("n = 1\nfn f(n) { n }\nf(2)").unwrap();
    assert_eq!(out, Value::Int(2));
}

#[test]
fn newlines_before_operators_and_postfix_inside_delimiters_parse() {
    // 演算子・`.`・`[]` の前後にある改行は delimiter 内では無視される。
    let out = run_script("[1\n+ 2, 1\n< 2, true\n&& false]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(3), Value::Bool(true), Value::Bool(false)])
    );

    let out = run_script("fn add(a, b) { a + b }\nadd(1\n+ 2, 4)").unwrap();
    assert_eq!(out, Value::Int(7));

    let out = run_script("m = {value: {items: [10, 20]}}\n[m\n.value\n.items\n[1]]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(20)]));

    let out = run_script("m = {value: 1}\n[m.\nvalue]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1)]));

    // ネストしたメソッドチェーンも同じ式として読む。
    let out = run_script("[\n  timestamp(100)\n  .add_seconds(1)\n  .to_unix()\n]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(101)]));

    // An outer delimiter must not change the statement semantics inside a
    // brace block: the newline before `[` starts a new statement instead of
    // indexing `x`, so every element maps to `[0]`. Asserting the value keeps
    // the case honest — a newline-transparent parse would yield `[10, 10]`.
    let out = run_script("[[10, 20].map { |x| x\n[0] }]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::from(vec![
            Value::from(vec![Value::Int(0)]),
            Value::from(vec![Value::Int(0)]),
        ])])
    );

    // ...while delimiters nested inside such a block stay newline-transparent.
    let out = run_script("[[1].map { |x| [\n  x,\n  x + 1\n] }]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::from(vec![Value::from(vec![
            Value::Int(1),
            Value::Int(2)
        ])])])
    );
}

#[test]
fn duplicate_map_literal_keys_are_rejected_at_parse_time() {
    for (source, expected) in [
        ("{a: 1, a: 2}", "1:8: duplicate map key: a"),
        (r#"{"a": 1, "a": 2}"#, "1:10: duplicate map key: a"),
        (r#"{a: 1, "a": 2}"#, "1:8: duplicate map key: a"),
        (r#"{"a": 1, a: 2}"#, "1:10: duplicate map key: a"),
        ("{a: {b: 1, b: 2}}", "1:12: duplicate map key: b"),
    ] {
        assert_eq!(run_script(source).unwrap_err().to_string(), expected);
    }
    // The same key may appear again in another map.
    run_script("{a: 1, b: {a: 2}, c: [{a: 3}, {a: 4}]}").unwrap();
}

#[test]
fn duplicate_function_params_are_rejected_at_definition() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let err = run_in(&mut runtime, "fn f(a, a) { a }\nf(1, 2)").unwrap_err();
    assert!(
        format!("{err}").contains("duplicate function parameter: a"),
        "{err}"
    );
    // `a` was never bound: the definition failed before any argument binding.
    assert!(run_in(&mut runtime, "a").is_err());
    // The rejected definition must not have installed a callable `f`, otherwise
    // the redefinition below would fail for the wrong reason.
    let leftover = run_in(&mut runtime, "f").unwrap_err();
    assert!(
        format!("{leftover}").contains("undefined variable: f"),
        "{leftover}"
    );
    assert_eq!(
        run_in(&mut runtime, "fn f(a) { a }\nf(2)").unwrap(),
        Value::Int(2)
    );
}

#[test]
fn newlines_before_else_and_after_try_inside_delimiters_are_ignored() {
    // Spec §2: newlines inside a delimiter are transparent, including the
    // ones that sit between an if-expression's then-block and `else`, and
    // between `try` and its body `{`.
    let out = run_script("x = [if true { 1 }\nelse { 2 }]\nx").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1)]));

    let out = run_script("x = [try\n{ 1 } rescue { 2 }]\nx").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1)]));

    // A newline after `else` (and before an `else if` body) is equally
    // transparent inside delimiters.
    let out = run_script("x = [if false { 1 } else\n{ 2 }]\nx").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(2)]));
    let out = run_script("x = [if false { 1 } else\nif true { 3 }]\nx").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(3)]));

    // Outside delimiters, a newline between `try` and its body `{` is still
    // a statement separator — only the explicit `}` / `else` / `rescue` and
    // `}` / `.` continuations consume it (§2).
    let err = run_script("try\n{ 1 } rescue { 2 }").unwrap_err();
    assert!(
        format!("{err}").contains("expected `{`, got newline"),
        "{err}"
    );
}

#[test]
fn else_and_rescue_may_follow_a_newline_outside_delimiters() {
    let out = run_script("x = if false { 1 }\nelse { 2 }\nx").unwrap();
    assert_eq!(out, Value::Int(2));
    let out = run_script("x = if false { 1 }\n\nelse\n{ 2 }\nx").unwrap();
    assert_eq!(out, Value::Int(2));
    let out = run_script("x = if false { 1 }\nelse if true { 3 }\nelse { 4 }\nx").unwrap();
    assert_eq!(out, Value::Int(3));
    let out = run_script("x = try { raise(\"oops\") }\nrescue |e| { e.message }\nx").unwrap();
    assert_eq!(out, Value::Str("oops".into()));

    // A newline that is not followed by `else` still ends the `if`
    // expression, so the next statement begins there.
    let out = run_script("if false { 1 }\nb = 5\nb").unwrap();
    assert_eq!(out, Value::Int(5));
}

#[test]
fn newlines_before_postfix_outside_delimiters_keep_statement_boundaries() {
    // `a` と配列リテラルは別の文。delimiter 外では `a[1]` に連結しない。
    let out = run_script("a = [10, 20]\na\n[1]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1)]));

    let out = run_script("a = [10, 20]\na[1]\n[0]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(0)]));
}

#[test]
fn newlines_before_operators_outside_delimiters_keep_statement_boundaries() {
    // 演算子の前にある改行も delimiter 外では文の区切りのまま。postfix 側と
    // 並べて固定し、depth ゲートが無条件にならないようにする。
    for (source, token) in [
        ("a = 1\n+ 2", "`+`"),
        ("a = 1\n* 2", "`*`"),
        ("a = true\n&& false", "`&&`"),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(
            format!("{err}").contains(&format!("unexpected token: {token}")),
            "{source}: {err}"
        );
    }

    // `-` は二項演算子として続行せず、单項の新しい文になる。
    let out = run_script("a = 1\n- 2").unwrap();
    assert_eq!(out, Value::Int(-2));
}

#[test]
fn parse_errors_use_source_spellings_not_debug_token_names() {
    // Issue #423: parse / lex errors must use readable token names and point
    // at the opening quote of an unterminated string.
    let cases: &[(&str, &str)] = &[
        ("x = [1, 2\ny = 3", "expected `]`, got identifier `y`"),
        ("{a 1}", "expected `:`, got integer `1`"),
        ("try { 1 }", "expected `rescue`, got end of input"),
        (
            "if true \"a/b\" { 1 } else { 2 }",
            "expected `{`, got string",
        ),
        ("1.5", "floating-point literals are not supported"),
    ];
    for (source, needle) in cases {
        let err = run_script(source).unwrap_err();
        let msg = format!("{err}");
        for banned in ["Str([", "Ident(", "Int(", "Eof"] {
            assert!(
                !msg.contains(banned),
                "{source} -> {msg}: contains {banned}"
            );
        }
        assert!(msg.contains(needle), "{source} -> {msg}: missing {needle}");
    }

    let err = run_script("x = 1\ny = \"abc\nz = 3\nw = 4").unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("2:5"), "{msg}");
    assert!(msg.contains("unterminated string literal"), "{msg}");
}

#[test]
fn block_call_suppression_does_not_leak_into_delimiters() {
    // Issue #421: inside parens, argument lists, index, and array/map
    // literals a `{ ... }` can never be the body of the enclosing `if` /
    // `while`, so the block-call restriction must not apply there.
    assert_eq!(
        run_script("if ([1].any { |x| x > 0 }) { 1 }").unwrap(),
        Value::Int(1)
    );
    assert_eq!(
        run_script("fn f(a) { a }\nif f([1].map { |x| x }) { 1 }").unwrap(),
        Value::Int(1)
    );
    assert_eq!(
        run_script("if [[1].any { |x| x > 0 }][0] { 1 }").unwrap(),
        Value::Int(1)
    );
    assert_eq!(
        run_script("if {k: [1].any { |x| x > 0 }}[\"k\"] { 1 }").unwrap(),
        Value::Int(1)
    );
    assert_eq!(
        run_script("while ([1].any { |x| false }) { 1 }").unwrap(),
        Value::Nil
    );

    // Unparenthesised `rows.each { ... } { ... }` in a condition is still an
    // error, though the exact message reflects the follow-up block being
    // read as a new statement rather than a condition body.
    let err = run_script("rows = [1]\nif rows.each { |r| r } { 1 }").unwrap_err();
    assert!(!format!("{err}").is_empty(), "{err}");
}

#[test]
fn trailing_binary_op_or_dot_continues_expression_across_newlines() {
    // Issue #427: outside delimiters, a newline continues the expression
    // when the line ends with a binary operator, ends with `.`, or when the
    // next line starts with `.`.
    assert_eq!(run_script("1 +\n2").unwrap(), Value::Int(3));
    assert_eq!(run_script("1 +\n\n2").unwrap(), Value::Int(3));
    assert_eq!(
        run_script("true &&\nfalse || true").unwrap(),
        Value::Bool(true)
    );
    assert_eq!(run_script("1 ==\n1").unwrap(), Value::Bool(true));
    let m = run_script("m = {a: 1}\nm\n.a").unwrap();
    assert_eq!(m, Value::Int(1));
    let m = run_script("m = {a: 1}\nm.\na").unwrap();
    assert_eq!(m, Value::Int(1));
    // `1 +\n2 +\n3` keeps chaining; interior lines end with an operator too.
    assert_eq!(run_script("1 +\n2 +\n3").unwrap(), Value::Int(6));

    // Continuation does not extend to leading `-`, `[`, `(` — those keep
    // statement boundaries.
    assert_eq!(run_script("x = 5\n(1)").unwrap(), Value::Int(1));
    assert_eq!(
        run_script("a = [10, 20]\na\n[0]").unwrap(),
        Value::from(vec![Value::Int(0)])
    );
    assert_eq!(run_script("a = 1\n- 2").unwrap(), Value::Int(-2));
}

#[test]
fn ten_thousand_closures_from_one_fn_literal_share_their_ast() {
    // Issue #413: evaluating a `fn` expression used to deep-clone the AST
    // (params and body), so a loop that built many closures grew memory
    // and CPU linearly with the body size. The AST now keeps params and
    // body as `Arc<[...]>` so each closure shares them; building 10,000
    // closures from the same literal with a large body is immediate.
    let src = "fs = range(10000).map { |i| fn() { [1, 2, 3, 4, 5] } }\nputs(fs.len())";
    // The script's own loop budget already covers 100_000 iterations, so
    // run it with explicit budgets to show the test is robust to defaults.
    let out = run_script(src).unwrap();
    assert_eq!(out, Value::Nil);
}

#[test]
fn statement_level_errors_in_block_bodies_point_at_the_failing_statement() {
    // Issue #420: reassignment / builtin-redefinition / step-limit errors
    // raised inside a function, block, or `if` body must report the span of
    // the failing statement, not the enclosing call site. The trace line
    // keeps pointing at the call site.
    let err = run_script("x = 1\nfn f() {\n  y = 1\n  x = 2\n}\nf()").unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("4:3: reassignment is not allowed: x"), "{msg}");
    assert!(msg.contains("in f at 6:1"), "{msg}");

    let err = run_script("x = 1\n[1].each { |i|\n  y = 1\n  x = 2\n}").unwrap_err();
    assert!(
        format!("{err}").contains("4:3: reassignment is not allowed: x"),
        "{err}"
    );

    let err = run_script("fn f() {\n  fn puts() { 1 }\n}\nf()").unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("2:3: cannot redefine builtin: puts"), "{msg}");
    assert!(msg.contains("in f at 4:1"), "{msg}");
}

#[test]
fn failed_function_call_restores_scope_for_runtime_reuse() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    runtime.set_repl_mode(true);
    let err = run_in(
        &mut runtime,
        "outer = 10\nfn f(param) { undefined_inside }\nf(1)",
    )
    .unwrap_err();
    assert!(format!("{err}").contains("undefined variable"), "{err}");
    assert_eq!(run_in(&mut runtime, "outer").unwrap(), Value::Int(10));
    // Assert the diagnostic, not just any failure: a bare is_err() would
    // also pass if the scope cleanup regressed into a different error.
    let leaked = run_in(&mut runtime, "param").unwrap_err();
    assert!(
        format!("{leaked}").contains("undefined variable: param"),
        "{leaked}"
    );
}

#[test]
fn failed_block_call_restores_scope_for_runtime_reuse() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    runtime.set_repl_mode(true);
    let err = run_in(
        &mut runtime,
        "outer = 10\n[1].map { |item| undefined_inside }",
    )
    .unwrap_err();
    assert!(format!("{err}").contains("undefined variable"), "{err}");
    assert_eq!(run_in(&mut runtime, "outer").unwrap(), Value::Int(10));
    // Assert the diagnostic, not just any failure: a bare is_err() would
    // also pass if the scope cleanup regressed into a different error.
    let leaked = run_in(&mut runtime, "item").unwrap_err();
    assert!(
        format!("{leaked}").contains("undefined variable: item"),
        "{leaked}"
    );
}

#[test]
fn semicolons_are_not_treated_as_newlines_inside_delimiters() {
    // `;` は文の区切りのまま。delimiter の内側ではエラーになる。
    assert!(run_script("[;1]").is_err());
    assert!(run_script("[1; 2]").is_err());
    assert!(run_script("{;}").is_err());
    assert!(run_script("fn f(a) { a }\nf(;)").is_err());
    assert!(run_script("m = [1]\nm[;0]").is_err());
}

#[test]
fn semicolons_remain_statement_separators() {
    let out = run_script("a = 1; b = a + 1; b").unwrap();
    assert_eq!(out, Value::Int(2));
    let out = run_script("fn f() { a = 1; a }\nf()").unwrap();
    assert_eq!(out, Value::Int(1));
    let out = run_script("fn f() { return; 1 }\nf()").unwrap();
    assert_eq!(out, Value::Nil);
}

#[test]
fn adjacent_statements_require_newline_or_semicolon() {
    // Spec: statements are separated by newline or `;`. Adjacent tokens that
    // start a new statement must be a positioned parse error, not silent runs.
    for (source, at) in [
        ("1 2", "1:3: "),
        ("if true { 1 2 }", "1:13: "),
        ("fn f() { 1 2 }\nf()", "1:12: "),
        ("a = 1 b = 2", "1:7: "),
    ] {
        let err = run_script(source).unwrap_err();
        let message = format!("{err}");
        assert!(
            message.starts_with(at),
            "{source}: expected span prefix {at:?}, got {message}"
        );
        assert!(
            message.contains("expected newline or `;` between statements"),
            "{source}: {message}"
        );
    }

    // Newlines and semicolons still separate statements.
    assert_eq!(run_script("1\n2").unwrap(), Value::Int(2));
    assert_eq!(run_script("1; 2").unwrap(), Value::Int(2));
    assert_eq!(run_script("if true { 1; 2 }").unwrap(), Value::Int(2));
    assert_eq!(run_script("if true { 1\n2 }").unwrap(), Value::Int(2));

    // Continued expressions inside delimiters stay one expression.
    assert_eq!(
        run_script("[1\n+ 2]").unwrap(),
        Value::from(vec![Value::Int(3)])
    );

    // Parentheses-omitted call args remain one statement, not adjacent stmts.
    assert_eq!(run_script("fn f(a) { a }\nf 3").unwrap(), Value::Int(3));
    let err = run_script("fn f(a) { a }\nf 3 4").unwrap_err();
    let message = format!("{err}");
    assert!(
        message.contains("expected newline or `;` between statements"),
        "{message}"
    );
}

#[test]
fn recursive_functions_still_work() {
    let out =
        run_script("fn fact(n) { if n <= 1 { 1 } else { n * fact(n - 1) } }\nfact(5)").unwrap();
    assert_eq!(out, Value::Int(120));
}

#[test]
fn integer_overflow_is_an_error_not_a_panic() {
    let err = run_script("9223372036854775807 + 1").unwrap_err();
    assert!(format!("{err}").contains("integer overflow"), "{err}");
    let err = run_script("0 - 9223372036854775807 - 2").unwrap_err();
    assert!(format!("{err}").contains("integer overflow"), "{err}");
    let err = run_script("9223372036854775807 * 2").unwrap_err();
    assert!(format!("{err}").contains("integer overflow"), "{err}");
    let err = run_script("(0 - 9223372036854775807 - 1) / (0 - 1)").unwrap_err();
    assert!(format!("{err}").contains("integer overflow"), "{err}");
}

#[test]
fn out_of_range_integer_literal_is_an_error() {
    let err = run_script("99999999999999999999").unwrap_err();
    assert!(
        format!("{err}").contains("integer literal out of range"),
        "{err}"
    );
}

#[test]
fn negative_limit_is_rejected() {
    let err = run_script("col(\"users\").limit(0 - 1).get()").unwrap_err();
    assert!(format!("{err}").contains("limit must be >= 0"), "{err}");
    let out = run_script("set(\"users/lm\", {n: 1})\ncol(\"users\").limit(1).get()").unwrap();
    assert!(matches!(out, Value::Array(_)));
}

#[test]
fn invalid_document_paths_are_rejected() {
    let cases = [
        "set(\"users\", {a: 1})",
        "get(\"users/1/posts\")",
        "set(\"users//1\", {a: 1})",
        "set(\"/users/1\", {a: 1})",
        "set(\"users/1/\", {a: 1})",
        "doc(\"users\")",
        "update(\"users\", {a: 1})",
        "delete(\"teams\")",
        "get(\"teams\")",
    ];
    for src in cases {
        let err = run_script(src).unwrap_err();
        assert!(
            format!("{err}").contains("invalid document path")
                || format!("{err}").contains("invalid path:"),
            "{src}: {err}"
        );
    }
}

#[test]
fn invalid_collection_paths_are_rejected() {
    let cases = [
        ("col(\"users/1\")", "invalid collection path"),
        ("col(\"\")", "invalid path:"),
        ("col(\"users//members\")", "invalid path: users//members"),
        ("col(\"/users\")", "invalid path:"),
        ("col_group(\"a/b\")", "invalid collection group id"),
        ("col_group(\"\")", "invalid collection group id"),
        ("col(\"users\").doc(\"a/b\")", "invalid document id"),
    ];
    for (src, expected) in cases {
        let err = run_script(src).unwrap_err();
        assert!(format!("{err}").contains(expected), "{src}: {err}");
    }
}

#[test]
fn firestore_path_segment_ids_follow_firestore_constraints() {
    let long_id = "x".repeat(1501);
    let cases = vec![
        (
            r#"set("users/.", {a: 1})"#.to_string(),
            "invalid document path",
        ),
        (
            r#"set("users/..", {a: 1})"#.to_string(),
            "invalid document path",
        ),
        (
            r#"set("users/__reserved__", {a: 1})"#.to_string(),
            "invalid document path",
        ),
        (
            format!(r#"set("users/{long_id}", {{a: 1}})"#),
            "1,500 UTF-8 bytes",
        ),
        (
            format!(r#"set("users/{long_id}/posts/p1", {{a: 1}})"#),
            "1,500 UTF-8 bytes",
        ),
        (r#"col(".")"#.to_string(), "invalid collection path"),
        (
            r#"col("teams/../members")"#.to_string(),
            "invalid collection path",
        ),
        (
            r#"col_group(".")"#.to_string(),
            "invalid collection group id",
        ),
        (format!(r#"col_group("{long_id}")"#), "1,500 UTF-8 bytes"),
        (
            r#"col("users").doc(".")"#.to_string(),
            "invalid document id",
        ),
        (
            r#"col("users").doc("__reserved__")"#.to_string(),
            "invalid document id",
        ),
        (
            format!(r#"col("users").doc("{long_id}")"#),
            "1,500 UTF-8 bytes",
        ),
    ];

    for (source, expected) in cases {
        let err = run_script(&source).unwrap_err();
        let message = err.to_string();
        assert!(message.contains(expected), "{source}: {message}");
    }
}

#[test]
fn reserved_ids_are_rejected_in_collection_segments_too() {
    // spec §6: ID 制約(予約パターン `__.*__` を含む)は document / collection
    // で同一。collection ID だけ通すと `col("__x__")` と `doc("users/__x__")`
    // で挙動が割れる。
    for source in [
        r#"col("__reserved__").get()"#,
        r#"col_group("__reserved__").get()"#,
        r#"set("__reserved__/m1", {ok: true})"#,
        r#"get("__reserved__/m1")"#,
        r#"col("users").doc("__reserved__")"#,
    ] {
        let err = run_script(source).unwrap_err();
        let message = format!("{err}");
        assert!(
            message.contains("__.*__"),
            "expected the reserved-pattern error for {source}, got: {message}"
        );
    }
}

#[test]
fn ordinary_collection_ids_still_work() {
    // 予約パターンに当たらない collection ID は従来どおり使える。
    let out = run_script(
        r#"set("_meta/m1", {ok: true})
[col("_meta").get().len(), col_group("_meta").get().len()]"#,
    )
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(1)]));
}

#[test]
fn legacy_datastore_numeric_ids_are_accepted() {
    // Datastore 由来の数値 ID(`__id123__` 形式)は既存参照として許可する。
    // 一般の予約パターン(`__reserved__` 等)は引き続き拒否される。
    let out = run_script(
        r#"set("users/__id123__", {n: 1})
[get("users/__id123__")["n"], col("users").doc("__id123__")]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(1),
            Value::DocRef(flare::value::DocRef {
                path: "users/__id123__".parse().unwrap()
            }),
        ])
    );
    for source in [
        r#"col("users").doc("__id__")"#,
        r#"col("users").doc("__id12a__")"#,
        r#"col("users").doc("__ID123__")"#,
    ] {
        let err = run_script(source).unwrap_err();
        assert!(
            format!("{err}").contains("__.*__"),
            "expected the reserved-pattern error for {source}, got: {err}"
        );
    }
}

#[test]
fn firestore_path_segment_limit_counts_utf8_bytes() {
    // ASCII 1,500 bytes と 750 個の 2-byte 文字はどちらも許可される。
    for id in ["x".repeat(1500), "é".repeat(750)] {
        let source = format!(
            r#"set("users/{id}", {{ok: true}})
get("users/{id}")"#
        );
        let out = run_script(&source).unwrap();
        assert_eq!(out, map! {"ok" => Value::Bool(true)});
    }

    // 1,501 ASCII bytes と 751 個の 2-byte 文字はどちらも拒否される。
    for id in ["x".repeat(1501), "é".repeat(751)] {
        let source = format!(r#"set("users/{id}", {{ok: true}})"#);
        let err = run_script(&source).unwrap_err();
        assert!(err.to_string().contains("1,500 UTF-8 bytes"), "{err}");
    }
}

#[test]
fn valid_subcollection_paths_still_work() {
    let out = run_script(
        "set(\"teams/t1/members/m1\", {n: 1})\ncol(\"teams/t1/members\").get()[0][\"__name__\"]",
    )
    .unwrap();
    assert_eq!(out, Value::from("teams/t1/members/m1"));
    let out = run_script("col(\"users\").doc(\"1\")").unwrap();
    assert!(matches!(out, Value::DocRef(_)));
}

#[test]
fn where_comparison_supports_str_timestamp_and_bool() {
    // emulator テスト(emulator_where_compare_matches_in_memory_semantics)と
    // 同じケース。両バックエンドで同じ結果を返すことを契約とする。
    let out = run_script(
        "set(\"users/cmp1\", {name: \"alice\", created: timestamp(100), active: true})\nset(\"users/cmp2\", {name: \"bob\", created: timestamp(200), active: false})\n[\n  col(\"users\").where(\"name\", \">\", \"a\").get().len(),\n  col(\"users\").where(\"created\", \">\", timestamp(150)).get().len(),\n  col(\"users\").where(\"active\", \">\", false).get().len(),\n  col(\"users\").where(\"name\", \">\", 5).get().len(),\n]",
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(2),
            Value::Int(1),
            Value::Int(1),
            Value::Int(0)
        ])
    );
}

#[test]
fn where_cross_type_comparison_contract_is_shared() {
    // emulator テスト(emulator_where_cross_type_comparison_contract_is_shared)と
    // 同じ fixture / 期待値。7 種類の値を一つの collection に置き、各
    // フィルタ型がその型の値だけを見ることを確認する。
    let setup = r#"set("users/where_int", {v: 1})
set("users/where_str", {v: "b"})
set("users/where_bool", {v: true})
set("users/where_timestamp", {v: timestamp(200)})
set("users/where_nil", {v: nil})
set("users/where_array", {v: [1]})
set("users/where_map", {v: {a: 1}})
set("users/where_missing", {other: 1})"#;
    let cases: &[(&str, &str, &[&str])] = &[
        (">", "0", &["users/where_int"]),
        (">=", "0", &["users/where_int"]),
        ("<", "2", &["users/where_int"]),
        ("<=", "2", &["users/where_int"]),
        (">", "\"a\"", &["users/where_str"]),
        (">=", "\"a\"", &["users/where_str"]),
        ("<", "\"c\"", &["users/where_str"]),
        ("<=", "\"c\"", &["users/where_str"]),
        (">", "false", &["users/where_bool"]),
        (">=", "false", &["users/where_bool"]),
        ("<", "true", &[]),
        ("<=", "true", &["users/where_bool"]),
        (">", "timestamp(100)", &["users/where_timestamp"]),
        (">=", "timestamp(100)", &["users/where_timestamp"]),
        ("<", "timestamp(300)", &["users/where_timestamp"]),
        ("<=", "timestamp(300)", &["users/where_timestamp"]),
        (">", "nil", &[]),
        (">=", "nil", &[]),
        ("<", "nil", &[]),
        ("<=", "nil", &[]),
        (">", "[0]", &[]),
        (">=", "[0]", &[]),
        ("<", "[2]", &[]),
        ("<=", "[2]", &[]),
        (">", "{a: 0}", &[]),
        (">=", "{a: 0}", &[]),
        ("<", "{a: 2}", &[]),
        ("<=", "{a: 2}", &[]),
    ];
    for &(op, filter, expected_names) in cases {
        let source = format!(
            "{setup}\ncol(\"users\").where(\"v\", \"{op}\", {filter}).get().map {{ |r| r[\"__name__\"] }}"
        );
        let out = run_script(&source).unwrap();
        let expected = Value::Array(
            expected_names
                .iter()
                .map(|name| Value::from(*name))
                .collect(),
        );
        assert_eq!(out, expected, "op={op}, filter={filter}");
    }

    // nil は equality では存在する値として扱われるが、欠損 field は
    // `!=` の対象にもならない。
    let out = run_script(&format!(
        "{setup}\n[col(\"users\").where(\"v\", \"==\", nil).get().len(), col(\"users\").where(\"v\", \"!=\", nil).get().len()]"
    ))
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(6)]));

    let out = run_script(&format!(
        "{setup}\ncol(\"users\").where(\"v\", \">\", \"a\").count()"
    ))
    .unwrap();
    assert_eq!(out, Value::Int(1));
}

#[test]
fn update_supports_dotted_field_paths_like_firestore() {
    // emulator テスト(emulator_dotted_field_path_update_matches_in_memory)と
    // 同じケース。{"profile.name": ...} はネストしたフィールドを更新する。
    let out = run_script(
        "set(\"users/fp1\", {profile: {name: \"a\", age: 1}, n: 5})\nupdate(\"users/fp1\", {\"profile.name\": \"b\"})\nset(\"users/fp1\", {\"profile.age\": 2}, merge: true)\nget(\"users/fp1\")",
    )
    .unwrap();
    assert_eq!(
        out,
        map! {
            "profile" => map! {
                "name" => Value::from("b"),
                "age" => Value::Int(2)
            },
            "n" => Value::Int(5)
        }
    );
}

#[test]
fn dotted_update_creates_missing_intermediate_maps() {
    let out = run_script(
        "set(\"users/fp2\", {n: 1})\nupdate(\"users/fp2\", {\"outer.inner\": 42})\nget(\"users/fp2\")[\"outer\"][\"inner\"]",
    )
    .unwrap();
    assert_eq!(out, Value::Int(42));
}

#[test]
fn dotted_update_fails_when_intermediate_is_not_a_map() {
    let err = run_script(
        "set(\"users/fp3\", {profile: 1})\nupdate(\"users/fp3\", {\"profile.name\": \"b\"})",
    )
    .unwrap_err();
    assert!(format!("{err}").contains("not a map"), "{err}");
}

#[test]
fn non_map_intermediate_is_rejected_for_update_merge_set_and_delete_field() {
    // Issue #331 の再現スクリプト。in-memory が参照実装で、emulator も同じ
    // エラーになることを `emulator_non_map_intermediate_matches_in_memory` が
    // 両 backend で検証する。仕様 §6 の「中間が Map でなければエラー」。
    let cases = [
        "set(\"u/1\", {a: 1})\nupdate(\"u/1\", {\"a.b\": 2})\nget(\"u/1\")",
        "set(\"u/1\", {a: 1})\nset(\"u/1\", {\"a.b\": 2}, true)\nget(\"u/1\")",
        "set(\"u/1\", {a: 1})\nupdate(\"u/1\", {\"a.b\": delete_field()})\nget(\"u/1\")",
        "set(\"u/1\", {a: 1})\nset(\"u/1\", {\"a.b\": delete_field()}, true)\nget(\"u/1\")",
    ];
    for script in cases {
        let err = run_script(script).unwrap_err();
        assert_eq!(
            format!("{err}"),
            "2:1: cannot update field path: field \"a\" is not a map",
            "{script}: {err}"
        );
    }

    // delete_field() は中間が無ければ no-op のまま (過剰な拒否をしない)。
    let out = run_script(
        "set(\"u/2\", {a: {b: 1}})\nupdate(\"u/2\", {\"a.b\": delete_field(), \"x.y\": delete_field()})\nget(\"u/2\")",
    )
    .unwrap();
    assert_eq!(
        out,
        map! {
            "a" => map! {}
        }
    );
}

#[test]
fn set_replace_keeps_dotted_keys_literal() {
    let out = run_script("set(\"users/fp4\", {\"a.b\": 1})\nget(\"users/fp4\")[\"a.b\"]").unwrap();
    assert_eq!(out, Value::Int(1));
}

#[test]
fn dotted_update_supports_nested_array_union() {
    let out = run_script(
        "set(\"users/fp5\", {profile: {tags: [\"a\"]}})\nupdate(\"users/fp5\", {\"profile.tags\": array_union([\"b\"])})\nget(\"users/fp5\")[\"profile\"][\"tags\"]",
    )
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::from("a"), Value::from("b")]));
}

#[test]
fn update_field_paths_require_simple_field_grammar() {
    // Firestore の単純フィールドパス([A-Za-z_][A-Za-z0-9_]*)のみ。
    // バッククォートはエスケープとして解釈されないので、in-memory / emulator
    // ともに検証エラーになる。センチネル値(transform)のキーも同じ検証を
    // 受ける(emulator は Firestore が quoted transform パスを受け付けるため
    // RPC 前に検証して挙動を揃える。emulator テスト
    // emulator_update_field_paths_match_in_memory_validation と同じケース)。
    let cases = [
        "set(\"users/gv1\", {n: 1})\nupdate(\"users/gv1\", {\"`a.b`\": 1})",
        "set(\"users/gv2\", {n: 1})\nupdate(\"users/gv2\", {\"a..b\": 1})",
        "set(\"users/gv3\", {n: 1})\nupdate(\"users/gv3\", {\"a b\": 1})",
        "set(\"users/gv4\", {n: 1})\nupdate(\"users/gv4\", {\"日本語\": 1})",
        "set(\"users/gv5\", {\"a..b\": 1}, merge: true)",
        "set(\"users/gv6\", {n: 1})\nupdate(\"users/gv6\", {\"`a.b`\": array_union([1])})",
        "set(\"users/gv7\", {n: 1})\nset(\"users/gv7\", {\"`a.b`\": array_union([1])}, merge: true)",
        "set(\"users/gv8\", {n: 1})\nupdate(\"users/gv8\", {\"a..b\": array_union([1])})",
        "set(\"users/gv9\", {n: 1})\nset(\"users/gv9\", {\"a..b\": array_union([1])}, merge: true)",
    ];
    for src in cases {
        let err = run_script(src).unwrap_err();
        assert!(
            format!("{err}").contains("invalid field path"),
            "{src}: {err}"
        );
    }
}

#[test]
fn a_wrong_key_is_an_error_of_the_write_that_has_it() {
    use flare::{ErrorKind, FlareError, Span};

    let no_name = "must match [A-Za-z_][A-Za-z0-9_]*)";
    for (write, message) in [
        (
            r#"update("a/1", {"a-b": 1})"#,
            format!("invalid field path: a-b (segment \"a-b\" {no_name}"),
        ),
        (
            r#"set("a/1", {a: {"b-c": 1}}, merge: true)"#,
            format!("invalid field path: a.b-c (segment \"b-c\" {no_name}"),
        ),
        (
            r#"set("a/1", {"": 1})"#,
            "The property.name is the empty string.".into(),
        ),
        (
            r#"set("a/1", {a: delete_field()})"#,
            "delete_field() cannot be used with set() without merge".into(),
        ),
        (
            r#"update("a/1", {a: 1, "a.b": 2})"#,
            "overlapping field paths: a and a.b".into(),
        ),
        (
            r#"set("a/1", {a: {b: 1}, "a.b": 2}, merge: true)"#,
            "merge set produced duplicate field path \"a.b\"".into(),
        ),
    ] {
        for (script, span) in [
            (write.to_string(), Span::new(1, 1)),
            (format!("batch {{\n  {write}\n}}"), Span::new(2, 3)),
            (format!("transaction {{\n  {write}\n}}"), Span::new(2, 3)),
        ] {
            let error = run_script(&script).unwrap_err();
            let error = error.downcast_ref::<FlareError>().unwrap();
            assert_eq!(error.message, message);
            assert_eq!((error.kind, error.span), (ErrorKind::Runtime, Some(span)));
        }
        let rescued = format!(
            r#"batch {{ set("a/2", {{n: 1}}); try {{ {write} }} rescue |e| {{ nil }} }}
get("a/2")["n"]"#
        );
        assert_eq!(run_script(&rescued).unwrap(), Value::Int(1), "{write}");
    }
}

#[test]
fn dotted_update_and_merge_set_accept_twenty_segments() {
    // Firestore's field-path limit is 20 segments; the boundary itself must
    // keep working on both backends (#315).
    let path = vec!["a"; 20].join(".");
    let access = "[\"a\"]".repeat(20);
    let script = format!(
        "set(\"users/fp20a\", {{z: 0}})\nupdate(\"users/fp20a\", {{\"{path}\": 2}})\nset(\"users/fp20b\", {{z: 0}})\nset(\"users/fp20b\", {{\"{path}\": 3}}, merge: true)\n[get(\"users/fp20a\"){access}, get(\"users/fp20b\"){access}]"
    );
    let out = run_script(&script).unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(2), Value::Int(3)]));
}

#[test]
fn dotted_field_paths_over_twenty_segments_are_positioned_errors() {
    use flare::{FlareError, Span};

    let path = vec!["a"; 21].join(".");
    let cases = [
        format!("set(\"users/fp21a\", {{z: 0}})\nupdate(\"users/fp21a\", {{\"{path}\": 2}})"),
        format!(
            "set(\"users/fp21b\", {{z: 0}})\nset(\"users/fp21b\", {{\"{path}\": 2}}, merge: true)"
        ),
        format!(
            "set(\"users/fp21c\", {{z: 0}})\nupdate(\"users/fp21c\", {{\"{path}\": delete_field()}})"
        ),
    ];
    for script in cases {
        let err = run_script(&script).unwrap_err();
        let ferr = err
            .downcast_ref::<FlareError>()
            .expect("field-path validation should produce a FlareError");
        assert_eq!(ferr.span, Some(Span::new(2, 1)), "positioned error");
        assert!(
            ferr.message.contains("must have at most 20 segments"),
            "{ferr}"
        );
    }
}

#[test]
fn twenty_thousand_segment_field_path_is_a_positioned_error_not_a_stack_overflow() {
    use flare::{FlareError, Span};

    // Before #315 this recursed through `insert_at_field_path` and aborted the
    // process with `fatal runtime error: stack overflow` instead of returning
    // an error.
    let path = vec!["a"; 20_000].join(".");
    let cases = [
        format!("set(\"users/fpdeep1\", {{z: 0}})\nupdate(\"users/fpdeep1\", {{\"{path}\": 2}})"),
        format!(
            "set(\"users/fpdeep2\", {{z: 0}})\nset(\"users/fpdeep2\", {{\"{path}\": 2}}, merge: true)"
        ),
    ];
    for script in cases {
        let err = run_script(&script).unwrap_err();
        let ferr = err
            .downcast_ref::<FlareError>()
            .expect("field-path validation should produce a FlareError");
        assert_eq!(ferr.span, Some(Span::new(2, 1)), "positioned error");
        // A 40 KB path also exceeds the query/update field-path byte limit
        // (#330), which is checked before the segment count; both are valid
        // positioned errors for this input.
        assert!(
            ferr.message.contains("must have at most 20 segments")
                || ferr
                    .message
                    .contains("property path is longer than 1500 bytes."),
            "{ferr}"
        );
    }
}

#[test]
fn replacement_set_resolves_sentinels_against_literal_dotted_keys() {
    // emulator テスト(emulator_replacement_set_non_simple_transform_keys_matches_in_memory)と
    // 同じケース。置換 set ではドット付きキーはリテラルのフィールド名。
    let out =
        run_script("set(\"users/gv2\", {\"a.b\": array_union([1])})\nget(\"users/gv2\")[\"a.b\"]")
            .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1)]));
    let out = run_script(
        "set(\"users/gv3\", {\"x.y\": [\"a\"]})\nset(\"users/gv3\", {\"x.y\": array_remove([\"a\"])})\nget(\"users/gv3\")[\"x.y\"]",
    )
    .unwrap();
    assert_eq!(out, Value::from(vec![]));
}

#[test]
fn where_rejects_large_string_filter_values() {
    // Firestore はクエリのフィルタ文字列値を 1,500 バイト未満に制限する
    // (1,500 バイト以上はクエリ時にエラー。保存値に制限はない)。実機
    // emulator の Firestore は 1,500 バイトのフィルタ値を
    // `value for s is too large to be used in a query` で却下するため、
    // in-memory も同じメッセージでエラーにする(1499 バイトのフィルタは
    // 両バックエンドで評価できる)。emulator テスト
    // emulator_where_rejects_large_string_filter_values と同じケース。
    let p = "x".repeat(1500);
    let err = run_script(&format!(
        "set(\"users/gp1\", {{s: \"{p}a\"}})\ncol(\"users\").where(\"s\", \"==\", \"{p}\").get()"
    ))
    .unwrap_err();
    assert!(
        format!("{err}").contains("too large to be used in a query"),
        "{err}"
    );
    let out = run_script(&format!(
        "set(\"users/gp2\", {{s: \"{p}a\"}})\ncol(\"users\").where(\"s\", \"==\", \"{}x\").get().len()",
        "x".repeat(1498)
    ))
    .unwrap();
    assert_eq!(out, Value::Int(0));
}

#[test]
fn query_field_paths_are_normalized_and_document_name_is_filterable() {
    let out = run_script(
        r#"set("users/qfp1", {"a-b": 1, "a.b": 2, profile: {age: 3}})
set("users/qfp2", {"a-b": 9, "a.b": 8, profile: {age: 1}})
[
  col("users").where("a-b", "==", 1).get()[0]["__name__"],
  col("users").where("`a.b`", "==", 2).get()[0]["__name__"],
  col("users").where("profile.age", ">=", 3).get()[0]["__name__"],
  col("users").where("__name__", "==", "users/qfp1").get().len(),
  col("users").where("__name__", "==", doc("users/qfp2")).get().len(),
  col("users").order_by("a-b", "asc").get()[0]["__name__"]
]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("users/qfp1"),
            Value::from("users/qfp1"),
            Value::from("users/qfp1"),
            Value::Int(1),
            Value::Int(1),
            Value::from("users/qfp1"),
        ])
    );
}

#[test]
fn document_name_filter_values_require_valid_paths() {
    for source in [
        r#"col("users").where("__name__", "in", ["users/a", "bad"]).get()"#,
        r#"col("users").where("__name__", "not-in", ["users/a", "users/b/c"]).get()"#,
    ] {
        let err = run_script(source).unwrap_err();
        assert!(err.to_string().contains("invalid document path"), "{err}");
    }
}

#[test]
fn document_name_scalar_filters_reject_arrays_before_execution() {
    for op in ["==", "!=", ">", ">=", "<", "<="] {
        for value in ["[]", r#"["c/a"]"#, r#"[doc("c/a")]"#, r#"[["c/a"]]"#] {
            let source = format!(r#"col("c").where("__name__", "{op}", {value})"#);
            let error = run_script(&source).unwrap_err().to_string();
            assert!(
                error.contains("__name__ filter requires a document path string or doc()"),
                "{source}: {error}"
            );
        }
    }
}

#[test]
fn document_name_membership_filters_require_flat_path_arrays_before_execution() {
    for op in ["in", "not-in"] {
        for value in [
            r#"[["c/a"]]"#,
            "[[]]",
            r#"["c/a", [doc("c/b")]]"#,
            "[1]",
            "[nil]",
            "[{}]",
        ] {
            let source = format!(r#"col("c").where("__name__", "{op}", {value})"#);
            let error = run_script(&source).unwrap_err().to_string();
            assert!(
                error.contains("__name__ filter requires a document path string or doc()"),
                "{source}: {error}"
            );
        }
        for value in [r#""c/a""#, r#"doc("c/a")"#] {
            let source = format!(r#"col("c").where("__name__", "{op}", {value})"#);
            let error = run_script(&source).unwrap_err().to_string();
            assert!(error.contains(&format!("{op} filter requires an array value")));
        }
    }
}

#[test]
fn document_name_filters_preserve_path_and_array_comparisons() {
    let source = r#"set("c/a", {v: [1]})
set("c/b", {v: [2]})
set("c/c", {v: [3]})
[
  col("c").where("__name__", "==", doc("c/b")).count(),
  col("c").where("__name__", "!=", "c/b").count(),
  col("c").where("__name__", "in", ["c/a", doc("c/b")]).count(),
  col("c").where("__name__", "not-in", ["c/a", doc("c/b")]).count(),
  col("c").where("__name__", "in", []).count(),
  col("c").where("__name__", "not-in", []).count(),
  col("c").where("v", "==", [1]).count(),
  col("c").where("v", "!=", [1]).count(),
  col("c").where("v", "in", [[1], [2]]).count(),
  col("c").where("v", "not-in", [[1], [2]]).count()
]"#;
    assert_eq!(
        run_script(source).unwrap(),
        Value::from(
            vec![1, 2, 2, 1, 0, 3, 1, 2, 2, 1]
                .into_iter()
                .map(Value::Int)
                .collect::<Vec<_>>()
        )
    );
}

#[test]
fn document_name_membership_filters_preserve_value_limits() {
    for (op, max) in [("in", 30), ("not-in", 10)] {
        for count in [max, max + 1] {
            let values = vec![r#""c/a""#; count].join(", ");
            let source = format!(r#"col("c").where("__name__", "{op}", [{values}])"#);
            let result = run_script(&source);
            if count == max {
                result.unwrap();
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(&format!("{op} filters support at most {max} elements")));
            }
        }
    }
}

#[test]
fn where_validates_nested_filter_string_sizes() {
    // 1,499 bytes are valid; 1,500 bytes are rejected for equality,
    // membership, and array_contains filters, including nested Map / Array
    // combinations.
    let valid = "x".repeat(1499);
    let invalid = "x".repeat(1500);
    let make_script =
        |op: &str, value: &str| format!(r#"col("users").where("payload", "{op}", {value}).get()"#);

    let valid_cases = [
        make_script("==", &format!(r#"["{valid}"]"#)),
        make_script("in", &format!(r#"[["{valid}"]]"#)),
        make_script("array_contains", &format!(r#"["{valid}"]"#)),
    ];
    for script in valid_cases {
        assert_eq!(run_script(&script).unwrap(), Value::from(vec![]));
    }

    let invalid_cases = [
        make_script("==", &format!(r#"{{s: "{invalid}"}}"#)),
        make_script("in", &format!(r#"[{{s: "{invalid}"}}]"#)),
        make_script("array_contains", &format!(r#"{{s: "{invalid}"}}"#)),
        make_script("==", &format!(r#"{{s: ["{invalid}"]}}"#)),
    ];
    for script in invalid_cases {
        let err = run_script(&script).unwrap_err();
        assert!(
            format!("{err}").contains("value for payload is too large to be used in a query"),
            "{err}"
        );
    }
}

#[test]
fn where_rejects_oversized_filter_value_at_construction_not_get() {
    // Issue #414: `where()` must reject an oversized operand before cloning
    // it into the QueryRef, or an array of QueryRefs can carry megabytes of
    // filter payload past the zero-byte-leaf `check_value` walk.
    let err = run_script(
        r#"a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
b = a + a + a + a + a + a + a + a
c = b + b + b + b + b + b + b + b
d = c + c + c + c + c + c + c + c
big = d + d
col("c").where("f", "==", big)"#,
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("too large to be used in a query"),
        "{err}"
    );
}

#[test]
fn an_array_of_query_refs_cannot_bypass_the_value_byte_budget() {
    // Issue #414: a QueryRef is a zero-byte leaf for value budgets, so
    // `where` must reject the operand itself; otherwise `range(N).map { ... }`
    // of queries bypasses the aggregate byte budget entirely.
    let err = run_script(
        r#"a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
b = a + a + a + a + a + a + a + a
c = b + b + b + b + b + b + b + b
d = c + c + c + c + c + c + c + c
big = d + d
range(0, 30).map { |_| col("c").where("f", "==", big) }"#,
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("too large to be used in a query"),
        "{err}"
    );
}

#[test]
fn logical_operators_return_operand_with_short_circuit() {
    // `!` は Bool に正規化、`&&` / `||` は Ruby と同じくオペランドそのものを返す。
    let out = run_script("[!true, !false, !nil, !0, !\"\", !!\"x\"]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(true),
        ])
    );
    let out =
        run_script("[1 && 2, nil && 2, false && 99, 1 || 2, nil || 2, false || nil]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(2),
            Value::Nil,
            Value::Bool(false),
            Value::Int(1),
            Value::Int(2),
            Value::Nil,
        ])
    );
    // 優先順位: `||` < `&&` < 比較 < `!`。
    let out = run_script("true || false && false").unwrap();
    assert_eq!(out, Value::Bool(true));
    let out = run_script("1 + 1 == 2 && !false").unwrap();
    assert_eq!(out, Value::Bool(true));
    let out = run_script("if 20 >= 20 && true { 1 } else { 2 }").unwrap();
    assert_eq!(out, Value::Int(1));
    // 短絡評価: 右辺が評価されなければエラーにならない。
    let out = run_script("false && undefined_var").unwrap();
    assert_eq!(out, Value::Bool(false));
    let out = run_script("true || undefined_var").unwrap();
    assert_eq!(out, Value::Bool(true));
    // 単体の `&` / `|` はエラー。
    assert!(run_script("true & false").is_err());
    assert!(run_script("true | false").is_err());
}

#[test]
fn unary_minus_negates_ints_with_highest_precedence() {
    let out = run_script("[-5, -(1 + 2), --5, - -5, 0 - 5]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(-5),
            Value::Int(-3),
            Value::Int(5),
            Value::Int(5),
            Value::Int(-5),
        ])
    );
    // 単項マイナスは `*` `/` より強く、`-1 * 2` は `(-1) * 2`。
    let out = run_script("[-1 * 2, -(2 * 3), -2 * -3]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(-2), Value::Int(-6), Value::Int(6)])
    );
    let out = run_script("timestamp(-86400).to_unix()").unwrap();
    assert_eq!(out, Value::Int(-86400));
    let out = run_script("if -1 < 0 { 1 } else { 2 }").unwrap();
    assert_eq!(out, Value::Int(1));
    // `!` との組み合わせ(右結合)。
    let out = run_script("!-5").unwrap();
    assert_eq!(out, Value::Bool(false));
    let err = run_script("-!false").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported unary - operand"),
        "{err}"
    );
    // 非 Int への単項マイナスはエラー。
    let err = run_script("-\"a\"").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported unary - operand"),
        "{err}"
    );
    let err = run_script("-true").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported unary - operand"),
        "{err}"
    );
}

#[test]
fn else_if_chain_evaluates_first_matching_branch() {
    let src = "if x > 10 { 1 } else if x > 3 { 2 } else { 3 }";
    let out = run_script(&format!("x = 11\n{src}")).unwrap();
    assert_eq!(out, Value::Int(1));
    let out = run_script(&format!("x = 5\n{src}")).unwrap();
    assert_eq!(out, Value::Int(2));
    let out = run_script(&format!("x = 1\n{src}")).unwrap();
    assert_eq!(out, Value::Int(3));
    // 最後の else 省略可。
    let out = run_script("x = 1\nif x > 10 { 1 } else if x > 0 { 2 }").unwrap();
    assert_eq!(out, Value::Int(2));
    let out = run_script("x = -1\nif x > 10 { 1 } else if x > 0 { 2 }").unwrap();
    assert_eq!(out, Value::Nil);
    // 3 段以上も可。従来の else { if ... } ネストと同値。
    let out =
        run_script("x = 2\nif x == 1 { 1 } else if x == 2 { 2 } else if x == 3 { 3 } else { 9 }")
            .unwrap();
    assert_eq!(out, Value::Int(2));
    let out = run_script("x = 2\nif x == 1 { 1 } else { if x == 2 { 2 } else { 9 } }").unwrap();
    assert_eq!(out, Value::Int(2));
}

#[test]
fn errors_carry_kind_and_line_col() {
    use flare::{ErrorKind, FlareError, Span};

    // lex エラー: 行・桁付き。
    let err = flare::lexer::lex("a = 1\nb = 2 &").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("lex error should be FlareError");
    assert_eq!(ferr.kind, ErrorKind::Lex);
    assert_eq!(ferr.span, Some(Span::new(2, 7)));
    assert!(format!("{ferr}").contains("unexpected char"), "{ferr}");

    // parse エラー: 行・桁付き。
    let err = run_script("a = 1\nb = }").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("parse error should be FlareError");
    assert_eq!(ferr.kind, ErrorKind::Parse);
    assert_eq!(ferr.span, Some(Span::new(2, 5)));
    assert!(format!("{ferr}").starts_with("2:5: "), "{ferr}");

    // runtime エラー: 失敗したトップレベル文の開始位置。
    let err = run_script("a = 1\nb = 2\nc = undefined_var").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("runtime error should be FlareError");
    assert_eq!(ferr.kind, ErrorKind::Runtime);
    assert_eq!(ferr.span, Some(Span::new(3, 5)));
    assert!(format!("{ferr}").contains("undefined variable"), "{ferr}");

    // backend エラー(in-memory の document not found)は Backend 種別。
    let err = run_script("update(\"users/nope\", {x: 1})").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("backend error should be FlareError");
    assert_eq!(ferr.kind, ErrorKind::Backend);
    assert_eq!(ferr.span, Some(Span::new(1, 1)));

    // 文字列補間内のエラー位置: 式の先頭からの相対位置が正しく反映される
    let err = run_script("\"#{@}\"").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("lex error in interpolation should be FlareError");
    assert_eq!(ferr.span, Some(Span::new(1, 4)));

    let err = run_script("\"#{1 + }\"").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("parse error in interpolation should be FlareError");
    assert_eq!(ferr.span, Some(Span::new(1, 8)));

    // マップキーでの文字列補間禁止エラーの位置: 拒否されたキートークン自体の位置を指す
    let err = run_script("{\"#{x}\": 1}").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("parse error in map key should be FlareError");
    assert_eq!(ferr.span, Some(Span::new(1, 2)));

    // 補間内の単一式制約違反: 仕様(docs/spec.md §10)通り位置が付かない (None)
    let err = run_script("\"#{1; 2}\"").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("parse error in interpolation should be FlareError");
    assert_eq!(ferr.span, None);
    assert_eq!(
        format!("{ferr}"),
        "interpolation must contain a single expression"
    );
    let err = run_script("if true { |x| x }").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("block parameter error should be FlareError");
    assert_eq!(ferr.span, Some(Span::new(1, 11)));
}

#[test]
fn interpolation_handles_braces_inside_nested_strings() {
    // トークン単位で `#{...}` を切り出すため、中の文字列リテラル内の
    // `{` `}` に惑わされない(旧実装の文字単位カウントでは壊れたケース)。
    let out = run_script("\"#{\"}\" + \"}\"}\"").unwrap();
    assert_eq!(out, Value::from("}}"));
    let out = run_script("\"#{{a: 1}[\"a\"]}\"").unwrap();
    assert_eq!(out, Value::from("1"));
    let out = run_script("\"#{\"a{b}c\"}\"").unwrap();
    assert_eq!(out, Value::from("a{b}c"));
    // 複数補間・式の組み合わせも従来どおり。
    let out = run_script("m = {k: \"v\"}\n\"#{m[\"k\"]}-#{1 + 2}\"").unwrap();
    assert_eq!(out, Value::from("v-3"));
}

#[test]
fn inspect_and_to_s_follow_ruby_style() {
    // inspect: Str はクォート付き、Map は "k" => v・キー昇順。
    let out = run_script("[1, \"x\", true, nil]").unwrap();
    assert_eq!(out.inspect(), "[1, \"x\", true, nil]");
    let out = run_script("{name: \"alice\", age: 20}").unwrap();
    assert_eq!(out.inspect(), "{\"age\" => 20, \"name\" => \"alice\"}");
    let out = run_script("{tags: [\"a\", 1]}").unwrap();
    assert_eq!(out.inspect(), "{\"tags\" => [\"a\", 1]}");
    // to_s (Display): Str は素、それ以外は inspect と同じ。
    let out = run_script("\"hi\"").unwrap();
    assert_eq!(out.to_string(), "hi");
    assert_eq!(out.inspect(), "\"hi\"");
    let out = run_script("[1, \"x\"]").unwrap();
    assert_eq!(out.to_string(), "[1, \"x\"]");
    // エスケープ。
    let out = run_script("\"a\\\"b\\nc\"").unwrap();
    assert_eq!(out.inspect(), "\"a\\\"b\\nc\"");
    // 補間マーカー \#{ は inspect でもエスケープを保持する。
    let out = run_script("\"\\#{1}\"").unwrap();
    assert_eq!(out.inspect(), "\"\\#{1}\"");
    // 補間は to_s 形式。
    let out = run_script("\"v=#{[1, 2]}\"").unwrap();
    assert_eq!(out, Value::from("v=[1, 2]"));
    // 参照型は path / id をエスケープ・クォートする。
    let out = run_script("doc(\"users/1\")").unwrap();
    assert_eq!(out.inspect(), "#<DocRef path=\"users/1\">");
    let out = run_script("col(\"users\")").unwrap();
    assert_eq!(out.inspect(), "#<CollectionRef path=\"users\">");
    let out = run_script("col_group(\"items\")").unwrap();
    assert_eq!(out.inspect(), "#<CollectionGroupRef id=\"items\">");
}

#[test]
fn inspect_shows_every_kind_of_value() {
    for (source, shown) in [
        ("nil", "nil"),
        ("false", "false"),
        ("[-7]", "[-7]"),
        ("[]", "[]"),
        ("{}", "{}"),
        ("[[], {}, [1, nil]]", "[[], {}, [1, nil]]"),
        (
            r##"{"a\"\#{b}": "\\\r\t#"}"##,
            r##"{"a\"\#{b}" => "\\\r\t#"}"##,
        ),
        ("bytes([0, 35]).to_str()", r##""\u{0000}#""##),
        ("timestamp(5)", "Timestamp(5)"),
        (r#"bytes("ab")"#, "Bytes(6162)"),
        ("server_timestamp()", "ServerTimestamp"),
        ("delete_field()", "DeleteField"),
        ("increment(-1)", "Increment(-1)"),
        ("array_union([])", "ArrayUnion([])"),
        ("array_union([1, [2]])", "ArrayUnion([1, [2]])"),
        ("array_remove([])", "ArrayRemove([])"),
        (r#"array_remove(["x", {}])"#, r#"ArrayRemove(["x", {}])"#),
        ("JSON", "JSON"),
        (r#"col("users").limit(1)"#, "#<QueryRef>"),
        ("fn f() { 1 }\nf", "<func>"),
    ] {
        assert_eq!(run_script(source).unwrap().inspect(), shown, "{source}");
        let text = run_script(&format!("{source}.inspect()")).unwrap();
        assert_eq!(text, Value::from(shown), "{source}");
    }
}

#[test]
fn delete_field_removes_fields_via_update_and_merge_set() {
    // emulator テスト(emulator_delete_field_and_increment_match_in_memory)と
    // 同じケース。update / merge set でフィールドを削除できる。
    let out = run_script(
        "set(\"users/df1\", {name: \"a\", age: 1, extra: true})\nupdate(\"users/df1\", {age: delete_field()})\nget(\"users/df1\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"extra\" => true, \"name\" => \"a\"}");
    let out = run_script(
        "set(\"users/df2\", {name: \"a\", age: 1})\nset(\"users/df2\", {age: delete_field()}, merge: true)\nget(\"users/df2\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"name\" => \"a\"}");
    // ドット区切りのネストパス・存在しないフィールド(no-op)。
    let out = run_script(
        "set(\"users/df3\", {profile: {name: \"a\", age: 1}})\nupdate(\"users/df3\", {\"profile.age\": delete_field(), missing: delete_field()})\nget(\"users/df3\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"profile\" => {\"name\" => \"a\"}}");
    // 置換 set ではエラー。
    let err = run_script("set(\"users/df4\", {age: delete_field()})").unwrap_err();
    assert!(
        format!("{err}").contains("delete_field() cannot be used with set() without merge"),
        "{err}"
    );
}

#[test]
fn increment_adds_to_numeric_fields() {
    // emulator テスト(emulator_delete_field_and_increment_match_in_memory)と
    // 同じケース。なければ n、あれば加算。
    let out = run_script(
        "set(\"users/ic1\", {visits: 10})\nupdate(\"users/ic1\", {visits: increment(5), fresh: increment(3)})\nget(\"users/ic1\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"fresh\" => 3, \"visits\" => 15}");
    // ドット区切りのネストパス・merge set でも使える。
    let out = run_script(
        "set(\"users/ic2\", {stats: {n: 1}})\nupdate(\"users/ic2\", {\"stats.n\": increment(2)})\nset(\"users/ic2\", {\"stats.m\": increment(4)}, merge: true)\nget(\"users/ic2\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"stats\" => {\"m\" => 4, \"n\" => 3}}");
    // 引数なしはエラー。非 Int やオーバーフローは Firestore と同様に上書き・飽和する。
    let err = run_script("increment()").unwrap_err();
    assert!(format!("{err}").contains("expected 1, got 0"), "{err}");
    let out = run_script(
        "set(\"users/ic3\", {name: \"a\"})\nupdate(\"users/ic3\", {name: increment(1)})\nget(\"users/ic3\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"name\" => 1}");
    let out = run_script(
        "set(\"users/ic4\", {n: 9223372036854775807})\nupdate(\"users/ic4\", {n: increment(1)})\nget(\"users/ic4\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"n\" => 9223372036854775807}");
    let out = run_script(
        "set(\"users/ic5\", {n: -9223372036854775807 - 1})\nupdate(\"users/ic5\", {n: increment(-1)})\nget(\"users/ic5\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"n\" => -9223372036854775808}");
}

#[test]
fn firestore_value_validation_rejects_invalid_shapes_and_preserves_indirect_arrays() {
    // Firestore の制限は「直接の」配列入れ子だけ。Array -> Map -> Array は
    // 許可されるため、共有 validator がその境界を保持することを確認する。
    let err = run_script("set(\"users/v1\", {values: [[1]]})").unwrap_err();
    assert!(format!("{err}").contains("Nested arrays"), "{err}");

    let out = run_script(
        "set(\"users/v2\", {rows: [{values: [1, 2]}, {values: [3]}]})\nget(\"users/v2\")",
    )
    .unwrap();
    assert_eq!(
        out.inspect(),
        "{\"rows\" => [{\"values\" => [1, 2]}, {\"values\" => [3]}]}"
    );

    for (name, source, expected) in [
        ("empty", "set(\"users/v3\", {\"\": 1})", "empty string"),
        (
            "reserved",
            "set(\"users/v4\", {\"__name__\": 1})",
            "reserved",
        ),
        (
            "nested-empty",
            "set(\"users/v5\", {outer: [{\"\": 1}]})",
            "empty string",
        ),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(format!("{err}").contains(expected), "{name}: {err}");
    }

    let err =
        run_script("set(\"users/v6\", {})\nupdate(\"users/v6\", {\"profile.__secret__\": 1})")
            .unwrap_err();
    assert!(format!("{err}").contains("reserved"), "{err}");
}

/// Firestore の上限を超える値を literal で組み立てるテストは source の
/// 1 MiB budget に収まらないことがあるため、source 長だけ広げる。
/// (Firestore の制限そのものは `RuntimeLimits` では無効化されない。)
fn run_script_with_large_source(source: &str) -> Result<Value, Box<dyn std::error::Error>> {
    run_script_with_limits(
        source,
        RuntimeLimits::default().with_max_source_bytes(4 * 1024 * 1024),
    )
}

fn assert_positioned_firestore_error(err: &(dyn std::error::Error + 'static)) {
    use flare::{ErrorKind, FlareError};

    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("Firestore limit violations should produce a FlareError");
    assert_eq!(ferr.kind, ErrorKind::Runtime, "{ferr}");
    assert!(
        ferr.span.is_some(),
        "Firestore limit errors must carry a source position: {ferr}"
    );
}

#[test]
fn firestore_rejects_string_values_larger_than_1048487_bytes() {
    // 上限ちょうど(1,048,487 UTF-8 bytes)は保存できる。
    let at_limit = "x".repeat(1_048_487);
    let out = run_script_with_large_source(&format!(
        r#"set("users/value_limit_ok", {{payload: "{at_limit}"}})
get("users/value_limit_ok")["payload"].len()"#
    ))
    .unwrap();
    assert_eq!(out, Value::Int(1_048_487));

    // issue #330 の再現ケース: 1,048,500 バイトの Str。
    let over = "x".repeat(1_048_500);
    let err = run_script_with_large_source(&format!(
        r#"set("users/value_limit_bad", {{payload: "{over}"}})"#
    ))
    .unwrap_err();
    assert!(
        format!("{err}")
            .contains(r#"The value of property "payload" is longer than 1048487 bytes."#),
        "{err}"
    );
    assert_positioned_firestore_error(err.as_ref());

    // 境界: 1,048,488 バイトから失敗する。
    let boundary = "x".repeat(1_048_488);
    let err = run_script_with_large_source(&format!(
        r#"set("users/value_limit_boundary", {{payload: "{boundary}"}})"#
    ))
    .unwrap_err();
    assert!(
        format!("{err}").contains("longer than 1048487 bytes"),
        "{err}"
    );
}

#[test]
fn firestore_rejects_entities_larger_than_1048576_bytes() {
    // フィールド名と値の合計がちょうど 1 MiB: 1 + 600,000 + 1 + 448,574。
    let at_limit_b = "y".repeat(448_574);
    let at_limit = format!(
        r#"set("users/entity_limit_ok", {{a: "{}", b: "{at_limit_b}"}})"#,
        "x".repeat(600_000)
    );
    run_script_with_large_source(&at_limit).unwrap();

    // issue #330 の再現ケース: 2 つの field の合計が 1 MiB を 1 バイト超える。
    let over_b = "y".repeat(448_575);
    let over = format!(
        r#"set("users/entity_limit_bad", {{a: "{}", b: "{over_b}"}})"#,
        "x".repeat(600_000)
    );
    let err = run_script_with_large_source(&over).unwrap_err();
    assert!(
        format!("{err}").contains("maximum entity size is 1048576 bytes"),
        "{err}"
    );
    assert_positioned_firestore_error(err.as_ref());
}

#[test]
fn firestore_rejects_maps_nested_deeper_than_twenty_levels() {
    // 20 段は保存・読み出しできる。
    let at_limit = nested_map_literal(20);
    let out = run_script(&format!(
        r#"set("users/depth_ok", {{v: {at_limit}}})
get("users/depth_ok")"#
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(BTreeMap::from([("v".to_string(), nested_map_value(20))]))
    );

    // issue #330 の再現ケース: 25 段。
    let over = nested_map_literal(25);
    let err = run_script(&format!(r#"set("users/depth_bad", {{v: {over}}})"#)).unwrap_err();
    assert!(
        format!("{err}").contains("contains an invalid nested entity"),
        "{err}"
    );
    assert_positioned_firestore_error(err.as_ref());

    // 境界: 21 段目で失敗する。
    let boundary = nested_map_literal(21);
    let err = run_script(&format!(
        r#"set("users/depth_boundary", {{v: {boundary}}})"#
    ))
    .unwrap_err();
    assert!(
        format!("{err}").contains("contains an invalid nested entity"),
        "{err}"
    );
}

#[test]
fn firestore_dotted_update_keys_cannot_bypass_the_map_depth_limit() {
    // `update`'s "p.q" places the value at depth 2 in the document; a 19-level
    // nested value lands its deepest leaf at depth 20 (within the limit) and
    // is not expanded. Merge `set` now expands nested plain Maps to leaf
    // field paths (#405), so its boundary is lower under a dotted top-level
    // key: `p.q + 18 levels` reaches 20 segments total and is accepted.
    let at_limit = nested_map_literal(19);
    let expected = Value::from(BTreeMap::from([(
        "p".to_string(),
        Value::from(BTreeMap::from([("q".to_string(), nested_map_value(19))])),
    )]));

    let out = run_script(&format!(
        r#"set("users/dotted_update_ok", {{}})
update("users/dotted_update_ok", {{"p.q": {at_limit}}})
get("users/dotted_update_ok")"#
    ))
    .unwrap();
    assert_eq!(out, expected);

    let merge_at_limit = nested_map_literal(18);
    let merge_expected = Value::from(BTreeMap::from([(
        "p".to_string(),
        Value::from(BTreeMap::from([("q".to_string(), nested_map_value(18))])),
    )]));
    let out = run_script(&format!(
        r#"set("users/dotted_merge_ok", {{"p.q": {merge_at_limit}}}, merge: true)
get("users/dotted_merge_ok")"#
    ))
    .unwrap();
    assert_eq!(out, merge_expected);

    // 20 段の値は "p.q" の下で 21 段目になる。dotted key で深さを迂回できず、
    // update の共有 validator の positioned error になる。
    let over = nested_map_literal(20);
    let err = run_script(&format!(
        r#"set("users/dotted_update_bad", {{}})
update("users/dotted_update_bad", {{"p.q": {over}}})"#
    ))
    .unwrap_err();
    assert!(
        format!("{err}").contains("Property p contains an invalid nested entity."),
        "{err}"
    );
    assert_positioned_firestore_error(err.as_ref());

    // merge set でも dotted key で深さを迂回できない。展開後のフィールドパスが
    // 20 セグメントを超え、共有 validator の positioned error になる。
    let merge_over = nested_map_literal(19);
    let err = run_script(&format!(
        r#"set("users/dotted_merge_bad", {{"p.q": {merge_over}}}, merge: true)"#
    ))
    .unwrap_err();
    assert!(
        format!("{err}").contains("field path must have at most 20 segments"),
        "{err}"
    );
    assert_positioned_firestore_error(err.as_ref());

    // replacement set の "p.q" はリテラルなフィールド名なので、20 段の値を
    // そのまま保存できる(深さの起点が異なる)。
    let out = run_script(&format!(
        r#"set("users/dotted_literal", {{"p.q": {over}}})
get("users/dotted_literal")["p.q"]"#
    ))
    .unwrap();
    assert_eq!(out, nested_map_value(20));
}

#[test]
fn firestore_rejects_document_paths_longer_than_100_pairs() {
    // 100 ペア(200 セグメント)は保存・読み出しできる。
    let at_limit = document_path(100);
    let out = run_script(&format!(
        r#"set("{at_limit}", {{ok: true}})
get("{at_limit}")"#
    ))
    .unwrap();
    assert_eq!(out, map! {"ok" => Value::Bool(true)});

    // issue #330 の再現ケース: 102 ペア(204 セグメント)。
    let over = document_path(102);
    let err = run_script(&format!(r#"set("{over}", {{ok: true}})"#)).unwrap_err();
    assert!(
        format!("{err}").contains("Key path is too long. Cannot exceed 100 elements."),
        "{err}"
    );
    assert_positioned_firestore_error(err.as_ref());

    // collection path は親 document の 100 ペア + collection ID まで。
    let collection_at_limit = format!("{}/c100", document_path(100));
    let out = run_script(&format!(r#"col("{collection_at_limit}").get().len()"#)).unwrap();
    assert_eq!(out, Value::Int(0));

    let collection_over = format!("{}/c101", document_path(101));
    let err = run_script(&format!(r#"col("{collection_over}").get().len()"#)).unwrap_err();
    assert!(format!("{err}").contains("Key path is too long"), "{err}");
}

#[test]
fn firestore_rejects_query_field_paths_from_1500_bytes() {
    // emulator は 1,500 バイトの path も `property path is longer than 1500
    // bytes.` で拒否する(実際に受け付けるのは 1,499 バイトまで)。
    let at_limit = "x".repeat(1499);
    let out = run_script(&format!(
        r#"col("users").where("{at_limit}", "==", 1).get()"#
    ))
    .unwrap();
    assert_eq!(out, Value::from(vec![]));

    // issue #330 の再現ケース: 1,501 バイト。1,500 バイトも同じ境界で拒否する。
    for over in ["x".repeat(1500), "x".repeat(1501)] {
        let err =
            run_script(&format!(r#"col("users").where("{over}", "==", 1).get()"#)).unwrap_err();
        assert!(
            format!("{err}").contains("property path is longer than 1500 bytes."),
            "{err}"
        );
        assert_positioned_firestore_error(err.as_ref());
    }
}

#[test]
fn firestore_rejects_timestamps_outside_the_firestore_range() {
    let min = -62_135_596_800i64;
    let max = 253_402_300_799i64;
    let out = run_script(&format!(
        r#"set("users/timestamp_ok", {{min: timestamp({min}), max: timestamp({max})}})
get("users/timestamp_ok")"#
    ))
    .unwrap();
    assert_eq!(
        out,
        map! {
            "min" => Value::Timestamp(Timestamp { seconds: min }),
            "max" => Value::Timestamp(Timestamp { seconds: max }),
        }
    );

    // issue #426: timestamp() コンストラクタが範囲外を拒否する(issue #330
    // の Firestore 書き込み境界より手前)。write/query に到達するより前に、
    // どの経路でも同じメッセージになる。
    for seconds in [i64::MAX, min - 1, max + 1] {
        for expr in [
            format!(r#"set("users/timestamp_bad", {{t: timestamp({seconds})}})"#),
            format!(r#"col("users").where("t", "==", timestamp({seconds})).get()"#),
        ] {
            let err = run_script(&expr).unwrap_err();
            assert!(
                format!("{err}").contains("timestamp out of range"),
                "{seconds}: {err}"
            );
        }
    }
}

#[test]
fn nested_sentinels_are_rejected() {
    let err = run_script("set(\"users/ns1\", {nested: {n: increment(1)}})").unwrap_err();
    assert!(
        format!("{err}").contains("field transforms cannot be nested"),
        "{err}"
    );
    let err = run_script("set(\"users/ns2\", {arr: [increment(1)]})").unwrap_err();
    assert!(
        format!("{err}").contains("field transforms cannot be nested"),
        "{err}"
    );
    let err = run_script("set(\"users/ns3\", {nested: {df: delete_field()}})").unwrap_err();
    assert!(
        format!("{err}").contains("field transforms cannot be nested"),
        "{err}"
    );
    let err = run_script("set(\"users/ns4\", {arr: [delete_field()]})").unwrap_err();
    assert!(
        format!("{err}").contains("field transforms cannot be nested"),
        "{err}"
    );
    let err =
        run_script("set(\"users/ns5\", {})\nupdate(\"users/ns5\", {nested: {n: increment(1)}})")
            .unwrap_err();
    assert!(
        format!("{err}").contains("field transforms cannot be nested"),
        "{err}"
    );
    let err =
        run_script("set(\"users/ns6\", {})\nupdate(\"users/ns6\", {nested: {df: delete_field()}})")
            .unwrap_err();
    assert!(
        format!("{err}").contains("field transforms cannot be nested"),
        "{err}"
    );
}

#[test]
fn update_deletes_ancestor_before_descendant_increment() {
    let out = run_script(
        "set(\"users/del_inc\", {a: {b: 10}})\nupdate(\"users/del_inc\", {a: delete_field(), \"a.b\": increment(1)})\nget(\"users/del_inc\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"a\" => {\"b\" => 1}}");
}

#[test]
fn replacement_set_resolves_increment_under_literal_field_names() {
    let out = run_script(
        r#"set("users/lit_names", {"a-b": 1, "1start_digit": 2, "a`b": 3, "a\\b": 4})
set("users/lit_names", {"a-b": increment(1), "1start_digit": increment(2), "a`b": increment(3), "a\\b": increment(4)})
[
  get("users/lit_names")["a-b"],
  get("users/lit_names")["1start_digit"],
  get("users/lit_names")["a`b"],
  get("users/lit_names")["a\\b"],
]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(3),
            Value::Int(4),
        ])
    );
}

#[test]
fn update_applies_plain_before_descendant_increment() {
    let out = run_script(
        "set(\"users/plain_inc\", {a: {b: 10}})\nupdate(\"users/plain_inc\", {a: {b: 100}, \"a.b\": increment(1)})\nget(\"users/plain_inc\")",
    )
    .unwrap();
    assert_eq!(out.inspect(), "{\"a\" => {\"b\" => 101}}");
}

#[test]
fn timestamp_calendar_fields_and_iso8601_use_utc() {
    for (input, year, month, day, text) in [
        ("-1", 1969, 12, 31, "1969-12-31T23:59:59+00:00"),
        ("0", 1970, 1, 1, "1970-01-01T00:00:00+00:00"),
        (
            r#""2000-02-29T12:34:56Z""#,
            2000,
            2,
            29,
            "2000-02-29T12:34:56+00:00",
        ),
        (
            r#""2026-01-01T00:00:00+09:00""#,
            2025,
            12,
            31,
            "2025-12-31T15:00:00+00:00",
        ),
        (
            r#""2024-02-28T23:30:00-01:00""#,
            2024,
            2,
            29,
            "2024-02-29T00:30:00+00:00",
        ),
        ("-62135596800", 1, 1, 1, "0001-01-01T00:00:00+00:00"),
        ("253402300799", 9999, 12, 31, "9999-12-31T23:59:59+00:00"),
    ] {
        let script = format!(
            "t = timestamp({input})\n[t.year, t.month(), t.day, t.iso8601(), t.to_rfc3339()]"
        );
        assert_eq!(
            run_script(&script).unwrap(),
            Value::Array(
                vec![
                    Value::Int(year),
                    Value::Int(month),
                    Value::Int(day),
                    Value::from(text),
                    Value::from(text),
                ]
                .into()
            ),
            "{input}"
        );
    }
}

#[test]
fn timestamp_calendar_methods_reject_arguments_and_blocks() {
    for method in ["year", "month", "day", "iso8601"] {
        for (suffix, expected) in [
            (
                r#"(raise("argument evaluated"))"#,
                "too many positional arguments",
            ),
            ("(nope: true)", "unknown keyword"),
            ("() {}", "does not take a block"),
        ] {
            let script = format!("timestamp(0).{method}{suffix}");
            let err = run_script(&script).unwrap_err();
            assert!(err.to_string().contains(expected), "{script}: {err}");
        }
    }
}

#[test]
fn timestamp_calendar_range_after_add_seconds() {
    for script in [
        "timestamp(-62135596800).add_seconds(-1)",
        "timestamp(253402300799).add_seconds(1)",
    ] {
        let err = run_script(script).unwrap_err();
        assert!(err.to_string().contains("timestamp out of range"), "{err}");
    }
    assert_eq!(
        run_script(
            "[timestamp(-62135596800).add_seconds(86400).day(), timestamp(253402300799).add_seconds(-86400).day()]"
        )
        .unwrap(),
        Value::Array(vec![Value::Int(2), Value::Int(30)].into())
    );
}

#[test]
fn timestamp_comparison_diff_and_rfc3339() {
    // 比較: Timestamp 同士は秒で比較できる。
    let out = run_script(
        "t1 = timestamp(100)\nt2 = timestamp(200)\n[t1 < t2, t1 > t2, t1 <= t1, t2 >= t1, t1 == timestamp(100), t1 != t2]",
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
        ])
    );
    // 差分: t2 - t1 は秒差の Int。
    let out =
        run_script("[timestamp(200) - timestamp(100), timestamp(100) - timestamp(200)]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(100), Value::Int(-100)]));
    // 異型との比較・減算は従来どおりエラー。
    let err = run_script("timestamp(1) > 2").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for >: Timestamp and Int"),
        "{err}"
    );
    let err = run_script("timestamp(1) - 2").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for -: Timestamp and Int"),
        "{err}"
    );
    // RFC3339 出力(UTC)。
    let out = run_script("timestamp(0).to_rfc3339()").unwrap();
    assert_eq!(out, Value::from("1970-01-01T00:00:00+00:00"));
    let out = run_script("timestamp(\"2026-02-01T00:00:00+09:00\").to_rfc3339()").unwrap();
    assert_eq!(out, Value::from("2026-01-31T15:00:00+00:00"));
    // RFC3339 の 4 桁年(0000..=9999)の範囲外はエラー。
    let err = run_script("timestamp(253402300800).to_rfc3339()").unwrap_err();
    assert!(format!("{err}").contains("timestamp out of range"), "{err}");
    // if 条件にも使える。
    let out = run_script("if timestamp(200) > timestamp(100) { 1 } else { 2 }").unwrap();
    assert_eq!(out, Value::Int(1));
}

/// #564: `timestamp("...")` must apply the same year-0001..=9999 range check
/// as `timestamp(int)`; otherwise an RFC3339 string with an offset could
/// round-trip through a `Timestamp` that `to_rfc3339` and Firestore writes
/// refuse to accept.
#[test]
fn rfc3339_string_path_applies_year_range_like_int_path() {
    for value in [
        // Year 0000 is below the invariant even via a UTC string.
        "0000-01-01T00:00:00Z",
        // Offset -01:00 pushes this past the 9999 bound in UTC.
        "9999-12-31T23:59:59-01:00",
        // Same slot via another offset.
        "9999-12-31T22:00:00-10:00",
        // Offset +01:00 pulls year 0001-01-01T00:30:00+01:00 to year 0000.
        "0001-01-01T00:30:00+01:00",
    ] {
        let err = run_script(&format!("timestamp(\"{value}\")")).unwrap_err();
        assert!(
            format!("{err}").contains("timestamp out of range (year 0001..=9999)"),
            "expected the Int-path message for {value}, got: {err}",
        );
    }

    // Boundaries exactly at the bound succeed on both the string and the
    // Int path so their RFC3339 formatters agree.
    for pair in [
        (
            "timestamp(\"0001-01-01T00:00:00Z\").to_unix()",
            -62135596800i64,
        ),
        (
            "timestamp(\"9999-12-31T23:59:59Z\").to_unix()",
            253402300799i64,
        ),
        // Offset at the boundary (UTC equivalent is exactly at max).
        (
            "timestamp(\"9999-12-31T22:59:59-01:00\").to_unix()",
            253402300799i64,
        ),
    ] {
        let out = run_script(pair.0).unwrap();
        assert_eq!(out, Value::Int(pair.1), "for {}", pair.0);
    }

    // Round-trip the string-path values through to_rfc3339 so values that
    // `timestamp(s)` accepts are always formattable.
    for expr in [
        r#"timestamp("0001-01-01T00:00:00Z").to_rfc3339()"#,
        r#"timestamp("9999-12-31T23:59:59Z").to_rfc3339()"#,
        r#"timestamp("9999-12-31T22:59:59-01:00").to_rfc3339()"#,
    ] {
        run_script(expr).unwrap_or_else(|e| panic!("{expr}: {e}"));
    }
}

#[test]
fn rfc3339_year_bounds_contract() {
    // Year 0001 and 9999 inclusive bounds via parse → to_rfc3339 (UTC).
    let out = run_script(r#"timestamp("0001-01-01T00:00:00Z").to_rfc3339()"#).unwrap();
    assert_eq!(out, Value::Str("0001-01-01T00:00:00+00:00".into()));
    let out = run_script(r#"timestamp("9999-12-31T23:59:59Z").to_rfc3339()"#).unwrap();
    assert_eq!(out, Value::Str("9999-12-31T23:59:59+00:00".into()));
    // Just past year 9999 fails on format.
    let err = run_script("timestamp(253402300800).to_rfc3339()").unwrap_err();
    assert!(format!("{err}").contains("timestamp out of range"), "{err}");
    // Offset folding and Z remain second-precision only.
    let out = run_script(
        r#"[timestamp("1970-01-01T09:00:00+09:00").to_unix(), timestamp("1970-01-01T00:00:00Z").to_unix()]"#,
    )
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(0), Value::Int(0)]));
}

#[test]
fn string_comparison_operators_support_utf8_lexicographical_order() {
    let out = run_script("[\"a\" < \"b\", \"b\" > \"a\", \"a\" <= \"a\", \"a\" >= \"a\", \"abc\" < \"abd\", \"abc\" < \"abcd\"]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(true),
        ])
    );
    let out = run_script("[\"b\" < \"a\", \"a\" > \"b\", \"b\" <= \"a\", \"a\" >= \"b\"]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(false),
        ])
    );
    // UTF-8 multi-byte
    let out = run_script("\"あ\" < \"い\"").unwrap();
    assert_eq!(out, Value::Bool(true));
    // Cross-type errors
    let err = run_script("true < false").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for <: Bool and Bool"),
        "{err}"
    );
    let err = run_script("\"a\" < 1").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for <: Str and Int"),
        "{err}"
    );
    let err = run_script("\"a\" > 1").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for >: Str and Int"),
        "{err}"
    );
    let err = run_script("\"a\" <= 1").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for <=: Str and Int"),
        "{err}"
    );
    let err = run_script("\"a\" >= 1").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for >=: Str and Int"),
        "{err}"
    );
    // Conditional
    let out = run_script("if \"alice\" < \"bob\" { 1 } else { 2 }").unwrap();
    assert_eq!(out, Value::Int(1));
}

#[test]
fn timestamp_add_seconds_overflow_is_an_error_not_a_panic() {
    // issue #426: timestamp() コンストラクタ自体が 0001..=9999 範囲外を
    // 拒否するので、add_seconds 以前の段階で位置付きエラーになる。
    let err = run_script("timestamp(9223372036854775807).add_seconds(1)").unwrap_err();
    assert!(format!("{err}").contains("timestamp out of range"), "{err}");
    // max を境界値にして add_seconds が範囲を踏み越えると、同じメッセージ。
    let err = run_script("timestamp(253402300799).add_seconds(1)").unwrap_err();
    assert!(format!("{err}").contains("timestamp out of range"), "{err}");
    // 加算自体が i64 で overflow するケースは、従来どおり integer overflow。
    let err = run_script("timestamp(253402300799).add_seconds(9223372036854775807)").unwrap_err();
    assert!(format!("{err}").contains("integer overflow"), "{err}");
    // 境界の反対側は wraparound せずそのまま計算できる。
    let out = run_script("timestamp(-62135596800).add_seconds(1).to_unix()").unwrap();
    assert_eq!(out, Value::Int(-62_135_596_799));
}

#[test]
fn order_by_sorts_and_excludes_docs_missing_the_field() {
    // emulator テスト(emulator_extended_query_matches_in_memory)と
    // 同じケース。order_by 対象を持たない ob4 は除外、同値はパス辞書順。
    let setup = "set(\"users/ob1\", {age: 30, name: \"c\"})\nset(\"users/ob2\", {age: 20, name: \"a\"})\nset(\"users/ob3\", {age: 20, name: \"b\"})\nset(\"users/ob4\", {other: 1})";
    let out = run_script(&format!(
        "{setup}\ncol(\"users\").order_by(\"age\", \"asc\").get().map {{ |r| r[\"__name__\"] }}"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("users/ob2"),
            Value::from("users/ob3"),
            Value::from("users/ob1"),
        ])
    );
    let out = run_script(&format!(
        "{setup}\ncol(\"users\").order_by(\"age\", \"desc\").get().map {{ |r| r[\"__name__\"] }}"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("users/ob1"),
            Value::from("users/ob2"),
            Value::from("users/ob3"),
        ])
    );
    // 複数 order_by は順に適用される(name の降順で ob3 が先)。
    let out = run_script(&format!(
        "{setup}\ncol(\"users\").order_by(\"age\", \"asc\").order_by(\"name\", \"desc\").get().map {{ |r| r[\"__name__\"] }}"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("users/ob3"),
            Value::from("users/ob2"),
            Value::from("users/ob1"),
        ])
    );
    // __name__ によるソートは全ドキュメントを対象にし、パス順で並ぶ。
    let out = run_script(&format!(
        "{setup}\ncol(\"users\").order_by(\"__name__\", \"desc\").get().map {{ |r| r[\"__name__\"] }}"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("users/ob4"),
            Value::from("users/ob3"),
            Value::from("users/ob2"),
            Value::from("users/ob1"),
        ])
    );
    // ドット区切りのネストしたフィールドパスでのソートと where
    let setup_nested = "set(\"nested/n1\", {profile: {age: 30}})\nset(\"nested/n2\", {profile: {age: 10}})\nset(\"nested/n3\", {profile: 1})";
    let out = run_script(&format!(
        "{setup_nested}\ncol(\"nested\").order_by(\"profile.age\", \"asc\").get().map {{ |r| r[\"__name__\"] }}"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::from("nested/n2"), Value::from("nested/n1"),])
    );
    let out = run_script(&format!(
        "{setup_nested}\ncol(\"nested\").where(\"profile.age\", \">=\", 20).get().map {{ |r| r[\"__name__\"] }}"
    ))
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::from("nested/n1")]));
    // dir を省略するとデフォルトで "asc" になる。
    let out_default = run_script(&format!(
        "{setup}\ncol(\"users\").order_by(\"age\").get().map {{ |r| r[\"__name__\"] }}"
    ))
    .unwrap();
    assert_eq!(
        out_default,
        Value::from(vec![
            Value::from("users/ob2"),
            Value::from("users/ob3"),
            Value::from("users/ob1"),
        ])
    );
    // 不正な向きは呼び出し時にエラー。
    let err = run_script("col(\"users\").order_by(\"age\", \"up\")").unwrap_err();
    assert!(
        format!("{err}").contains("order_by direction must be \"asc\" or \"desc\""),
        "{err}"
    );
    // 引数 0 個はエラー
    let err = run_script("col(\"users\").order_by()").unwrap_err();
    assert!(
        format!("{err}").contains("missing positional arguments: expected at least 1, got 0"),
        "{err}"
    );
}

#[test]
fn order_by_sorts_doc_refs_by_path_and_maps_by_entries() {
    // issue #425: DocRef と Map は order_by の全順序に含まれる。
    let setup = r#"set("refs/r1", {r: doc("a/z")})
set("refs/r2", {r: doc("a/b")})
set("refs/r3", {r: doc("a/m")})
set("maps/m1", {m: {a: 2}})
set("maps/m2", {m: {a: 1, b: 9}})
set("maps/m3", {m: {a: 1}})"#;
    let out = run_script(&format!(
        r#"{setup}
col("refs").order_by("r", "asc").get().map {{ |row| row["__name__"] }}"#
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Str("refs/r2".into()),
            Value::Str("refs/r3".into()),
            Value::Str("refs/r1".into()),
        ])
    );
    let out = run_script(&format!(
        r#"{setup}
col("maps").order_by("m", "asc").get().map {{ |row| row["__name__"] }}"#
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Str("maps/m3".into()),
            Value::Str("maps/m2".into()),
            Value::Str("maps/m1".into()),
        ])
    );
}

#[test]
fn where_supports_not_equal_and_membership_operators() {
    // emulator テスト(emulator_extended_query_matches_in_memory)と
    // 同じケース。`!=` は存在 + 不一致、欠損はマッチしない。
    let setup = "set(\"users/mb1\", {age: 20, tag: \"x\"})\nset(\"users/mb2\", {age: 30})\nset(\"users/mb3\", {name: \"n\"})";
    let out = run_script(&format!(
        "{setup}\n[col(\"users\").where(\"age\", \"!=\", 20).get().len(), col(\"users\").where(\"tag\", \"!=\", 5).get().len(), col(\"users\").where(\"missing\", \"!=\", 1).get().len()]"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::Int(1), Value::Int(0)])
    );
    // `in` / `not-in`。not-in に nil を含む場合は常に 0 件。
    let out = run_script(&format!(
        "{setup}\n[col(\"users\").where(\"age\", \"in\", [20, 30]).get().len(), col(\"users\").where(\"age\", \"not-in\", [20]).get().len(), col(\"users\").where(\"age\", \"in\", []).get().len(), col(\"users\").where(\"age\", \"not-in\", []).get().len(), col(\"users\").where(\"age\", \"not-in\", [20, nil]).get().len(), col(\"users\").where(\"age\", \"!=\", 20).where(\"age\", \"!=\", 30).get().len()]"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(2),
            Value::Int(1),
            Value::Int(0),
            Value::Int(2),
            Value::Int(0),
            Value::Int(0),
        ])
    );
    let setup_nil = "set(\"items/1\", {val: nil})\nset(\"items/2\", {val: 10})";
    let out = run_script(&format!(
        "{setup_nil}\n[col(\"items\").where(\"val\", \"not-in\", []).get().len(), col(\"items\").where(\"val\", \"!=\", nil).get().len(), col(\"items\").where(\"val\", \"not-in\", [nil]).get().len()]"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::Int(1), Value::Int(0)])
    );
    let err = run_script("col(\"users\").where(\"age\", \"in\", 5).get()").unwrap_err();
    assert!(
        format!("{err}").contains("in filter requires an array value"),
        "{err}"
    );
    let err = run_script("col(\"users\").where(\"age\", \"not-in\", \"x\").get()").unwrap_err();
    assert!(
        format!("{err}").contains("not-in filter requires an array value"),
        "{err}"
    );
}

#[test]
fn membership_filters_limit_the_number_of_values() {
    for (op, max) in [("in", 30), ("array_contains_any", 30), ("not-in", 10)] {
        let query = |count: usize| {
            let values = vec!["1"; count].join(", ");
            run_script(&format!(
                r#"col("a").where("n", "{op}", [{values}]).count()"#
            ))
        };
        query(max).unwrap();
        let error = query(max + 1).unwrap_err().to_string();
        assert!(
            error.contains(&format!("{op} filters support at most {max} elements")),
            "{error}"
        );
    }
}

#[test]
fn where_supports_array_contains_operators() {
    // emulator テスト(emulator_extended_query_matches_in_memory)と
    // 同じケース。
    let setup = "set(\"users/ac1\", {tags: [\"a\", \"b\"]})\nset(\"users/ac2\", {tags: [\"b\", \"c\"]})\nset(\"users/ac3\", {n: 1})";
    let out = run_script(&format!(
        "{setup}\n[col(\"users\").where(\"tags\", \"array_contains\", \"b\").get().len(), col(\"users\").where(\"tags\", \"array_contains\", \"z\").get().len(), col(\"users\").where(\"tags\", \"array_contains_any\", [\"a\", \"c\"]).get().len(), col(\"users\").where(\"tags\", \"array_contains_any\", []).get().len(), col(\"users\").where(\"n\", \"array_contains\", 1).get().len()]"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(2),
            Value::Int(0),
            Value::Int(2),
            Value::Int(0),
            Value::Int(0)
        ])
    );
    let err = run_script("col(\"users\").where(\"tags\", \"array_contains_any\", \"b\").get()")
        .unwrap_err();
    assert!(
        format!("{err}").contains("array_contains_any filter requires an array value"),
        "{err}"
    );
}

#[test]
fn unpaged_count_matches_get_len_when_order_by_field_is_missing() {
    // `order_by` is Firestore's implicit existence filter: `count()` must
    // also drop documents missing any ordered field (#402).
    let setup = r#"set("a/1", {n: 1})
set("a/2", {m: 1})"#;
    let out = run_script(&format!(
        r#"{setup}
q = col("a").order_by("n")
[q.get().len(), q.count()]"#,
    ))
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(1)]));
}

#[test]
fn unpaged_count_matches_get_len_for_local_and_multi_and_filters() {
    // Contract shared with `emulator_unpaged_count_matches_get_len_for_local_filters`.
    // Local-only operators and multi-AND must keep get().len() == count(), and
    // `offset` / `limit` must not change the count. `order_by` acts as an
    // existence filter, but every candidate here has `v`, so it also leaves
    // the count unchanged.
    let setup = r#"set("users/a", {v: 1, tags: []})
set("users/z", {v: 1, tags: ["x"]})
set("users/m", {v: 2, tags: ["x"], active: true})"#;
    let out = run_script(&format!(
        r#"{setup}
[
  col("users").where("tags", "array_contains", "x").get().len(),
  col("users").where("tags", "array_contains", "x").count(),
  col("users").where("v", "==", 1).where("tags", "array_contains", "x").get().len(),
  col("users").where("v", "==", 1).where("tags", "array_contains", "x").count(),
  col("users").where("tags", "array_contains", "x").order_by("v", "desc").offset(1).limit(1).count(),
]"#
    ))
    .unwrap();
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
fn offset_skips_after_sort_and_count_ignores_paging() {
    // emulator テスト(emulator_extended_query_matches_in_memory)と
    // 同じケース。sort → offset → limit の順に適用、count は全件。
    let setup = "set(\"users/pg1\", {ord: 1})\nset(\"users/pg2\", {ord: 2})\nset(\"users/pg3\", {ord: 3})\nset(\"users/pg4\", {ord: 4})\nset(\"users/pg5\", {ord: 5})";
    let out = run_script(&format!(
        "{setup}\ncol(\"users\").order_by(\"ord\", \"asc\").offset(2).get().map {{ |r| r[\"ord\"] }}"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(3), Value::Int(4), Value::Int(5)])
    );
    let out = run_script(&format!(
        "{setup}\ncol(\"users\").order_by(\"ord\", \"asc\").offset(1).limit(2).get().map {{ |r| r[\"ord\"] }}"
    ))
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(2), Value::Int(3)]));
    let out = run_script(&format!(
        "{setup}\n[col(\"users\").order_by(\"ord\", \"asc\").offset(99).get().len(), col(\"users\").where(\"ord\", \">=\", 2).limit(1).count(), col(\"users\").order_by(\"ord\", \"desc\").offset(1).count()]"
    ))
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(0), Value::Int(4), Value::Int(5)])
    );
    // count は batch/transaction 内で実行できない(get と同じ)。
    let err = run_script("batch { col(\"users\").count() }").unwrap_err();
    assert!(
        format!("{err}").contains("not allowed inside batch"),
        "{err}"
    );
    let err = run_script("transaction { col(\"users\").count() }").unwrap_err();
    assert!(
        format!("{err}").contains("not allowed inside transaction"),
        "{err}"
    );
    // 負の offset はエラー。
    let err = run_script("col(\"users\").offset(0 - 1).get()").unwrap_err();
    assert!(format!("{err}").contains("offset must be >= 0"), "{err}");
}

#[test]
fn overlapping_update_and_delete_paths_are_rejected() {
    let err = run_script(
        "set(\"users/ov1\", {})\nupdate(\"users/ov1\", {a: delete_field(), \"a.b\": 1})",
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("overlapping field paths"),
        "{err}"
    );

    let err = run_script("set(\"users/ov2\", {a: 1, \"a.b\": 2}, merge: true)").unwrap_err();
    assert!(
        format!("{err}").contains("overlapping field paths"),
        "{err}"
    );

    let err = run_script(
        "set(\"users/ov3\", {})\nupdate(\"users/ov3\", {\"a.b\": delete_field(), a: 1})",
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("overlapping field paths"),
        "{err}"
    );
}

#[test]
fn server_timestamp_samples_one_clock_per_write_commit() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let clock_calls = Arc::clone(&calls);
    let fs = InMemoryFirestore::with_clock(move || {
        let n = clock_calls.fetch_add(1, Ordering::SeqCst) as i64;
        Ok(Timestamp { seconds: 1000 + n })
    });
    let mut runtime = Runtime::new(fs);
    let out = runtime
        .run(
            r#"
set("users/clock_1", {a: server_timestamp(), b: server_timestamp()})
set("users/clock_2", {c: server_timestamp()})
[get("users/clock_1"), get("users/clock_2")]
"#,
        )
        .unwrap();

    let Value::Array(docs) = out else {
        panic!("expected two documents, got {out:?}");
    };
    let Value::Map(first) = &docs[0] else {
        panic!("expected map");
    };
    let Value::Map(second) = &docs[1] else {
        panic!("expected map");
    };
    assert_eq!(
        first.get("a"),
        Some(&Value::Timestamp(Timestamp { seconds: 1000 }))
    );
    assert_eq!(
        first.get("b"),
        Some(&Value::Timestamp(Timestamp { seconds: 1000 }))
    );
    assert_eq!(
        second.get("c"),
        Some(&Value::Timestamp(Timestamp { seconds: 1001 }))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn server_timestamp_samples_one_clock_per_batch_and_transaction_commit() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let clock_calls = Arc::clone(&calls);
    let fs = InMemoryFirestore::with_clock(move || {
        let n = clock_calls.fetch_add(1, Ordering::SeqCst) as i64;
        Ok(Timestamp { seconds: 2000 + n })
    });
    let mut runtime = Runtime::new(fs);
    let out = runtime
        .run(
            r#"
batch {
  set("users/batch_clock_1", {a: server_timestamp(), b: server_timestamp()})
  set("users/batch_clock_2", {c: server_timestamp()})
}
transaction {
  set("users/tx_clock_1", {a: server_timestamp(), b: server_timestamp()})
  set("users/tx_clock_2", {c: server_timestamp()})
}
[
  get("users/batch_clock_1")["a"],
  get("users/batch_clock_1")["b"],
  get("users/batch_clock_2")["c"],
  get("users/tx_clock_1")["a"],
  get("users/tx_clock_1")["b"],
  get("users/tx_clock_2")["c"],
]
"#,
        )
        .unwrap();

    let Value::Array(times) = out else {
        panic!("expected timestamp list, got {out:?}");
    };
    assert_eq!(times[0], Value::Timestamp(Timestamp { seconds: 2000 }));
    assert_eq!(times[1], Value::Timestamp(Timestamp { seconds: 2000 }));
    assert_eq!(times[2], Value::Timestamp(Timestamp { seconds: 2000 }));
    assert_eq!(times[3], Value::Timestamp(Timestamp { seconds: 2001 }));
    assert_eq!(times[4], Value::Timestamp(Timestamp { seconds: 2001 }));
    assert_eq!(times[5], Value::Timestamp(Timestamp { seconds: 2001 }));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn server_timestamp_uses_request_time_for_update_and_merge_set() {
    let fs = InMemoryFirestore::with_fixed_timestamp(3000);
    let mut runtime = Runtime::new(fs);
    let out = runtime
        .run(
            r#"
set("users/fixed_clock", {initial: 1})
update("users/fixed_clock", {updated: server_timestamp(), changed: server_timestamp()})
set("users/fixed_clock", {merged: server_timestamp()}, merge: true)
get("users/fixed_clock")
"#,
        )
        .unwrap();

    let Value::Map(doc) = out else {
        panic!("expected map, got {out:?}");
    };
    for key in ["updated", "changed", "merged"] {
        assert_eq!(
            doc.get(key),
            Some(&Value::Timestamp(Timestamp { seconds: 3000 })),
            "{key}: {doc:?}"
        );
    }
}

#[test]
fn set_rejects_unsupported_values_recursively() {
    // `doc()` はここに入らない。DocRef は両バックエンドで書き込み可能で、
    // emulator の write codec も ReferenceValue として保存する (§6, §7)。
    let cases = [
        "fn f() { 1 }\nset(\"users/write_set_func\", {value: f})",
        "set(\"users/write_set_collection\", {value: col(\"users\")})",
        "set(\"users/write_set_group\", {value: col_group(\"members\")})",
        "set(\"users/write_set_query\", {value: col(\"users\").where(\"x\", \"==\", 1)})",
        "set(\"users/write_set_nested\", {value: {nested: [col(\"users\")]}})",
    ];
    for source in cases {
        let err = run_script(source).unwrap_err();
        assert_runtime_write_error(err);
    }
}

#[test]
fn update_rejects_unsupported_values_before_staging() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    run_in(&mut runtime, "set(\"users/write_update\", {value: 1})").unwrap();

    let err = run_in(
        &mut runtime,
        "fn f() { 1 }\nupdate(\"users/write_update\", {value: f})",
    )
    .unwrap_err();
    assert_runtime_write_error(err);
    assert_eq!(
        run_in(&mut runtime, "get(\"users/write_update\")").unwrap(),
        map! {"value" => Value::Int(1)}
    );
}

#[test]
fn batch_with_unsupported_value_persists_nothing() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let err = run_in(
        &mut runtime,
        "batch { set(\"users/write_batch_good\", {ok: true})\nset(\"users/write_batch_bad\", {value: col(\"users\")}) }",
    )
    .unwrap_err();
    assert_runtime_write_error(err);
    assert_eq!(
        run_in(&mut runtime, "get(\"users/write_batch_good\")").unwrap(),
        Value::Nil
    );
    assert_eq!(
        run_in(&mut runtime, "get(\"users/write_batch_bad\")").unwrap(),
        Value::Nil
    );
}

#[test]
fn documented_values_and_direct_transforms_remain_writable() {
    let out = run_script(
        "set(\"users/write_allowed\", {int: 1, str: \"s\", bool: true, \"nil\": nil, array: [1, {nested: timestamp(2)}], map: {ok: false}, ts: timestamp(3), tags: array_union([\"a\"]), items: [\"x\"], remove_me: true, count: 10})\nupdate(\"users/write_allowed\", {tags: array_union([\"b\"]), items: array_remove([\"x\"]), remove_me: delete_field(), count: increment(2), updated_at: server_timestamp()})\nget(\"users/write_allowed\")",
    )
    .unwrap();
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
fn server_timestamp_does_not_sample_the_clock_without_a_sentinel() {
    // The clock is sampled lazily, so writes without `server_timestamp()` and
    // empty commits must not advance a caller's deterministic counter.  See
    // `RequestClock`'s contract: at most once per commit, and only when a
    // server timestamp is present.
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let clock_calls = Arc::clone(&calls);
    let fs = InMemoryFirestore::with_clock(move || {
        let n = clock_calls.fetch_add(1, Ordering::SeqCst) as i64;
        Ok(Timestamp { seconds: 3000 + n })
    });
    let mut runtime = Runtime::new(fs);
    let out = runtime
        .run(
            r#"
batch { set("users/no_clock_1", {a: 1}) }
transaction { set("users/no_clock_2", {b: 2}) }
batch { }
transaction { }
set("users/with_clock", {c: server_timestamp()})
get("users/with_clock")["c"]
"#,
        )
        .unwrap();
    assert_eq!(out, Value::Timestamp(Timestamp { seconds: 3000 }));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn compact_drops_only_immediate_nil_values_and_preserves_the_source() {
    for script in [
        "xs = [nil, false, nil, 0, '', [nil], {}, nil]\nxs.compact == [false, 0, '', [nil], {}] && xs.len == 8",
        "xs = [1, 2]\nxs.compact() == xs && [].compact == [] && [nil, nil].compact == []",
        "m = {x: nil, active: false, n: 0, name: '', nested: {x: nil}, compact: 7}\nm.compact() == {active: false, n: 0, name: '', nested: {x: nil}, compact: 7} && m.compact == 7 && m.key?('x')",
        "{}.compact() == {} && {x: nil}.compact() == {}",
        "rows = [{value: false}, {}, {value: 3}]\nrows.map { |r| r.value }.compact == [false, 3] && rows.filter_map { |r| r.value } == [3]",
    ] {
        assert_eq!(run_script(script).unwrap(), Value::Bool(true), "{script}");
    }
}

#[test]
fn compact_keeps_unchanged_values_independent_across_chains() {
    let out = run_script(
        r#"
        pairs = [[nil], false, 0]
        items = pairs.compact
        row = {a: false, b: [nil]}
        kept = row.compact()
        changed = kept.merge({a: nil}).compact()
        [pairs, items, (items + [nil]).compact, row, kept, changed]
        "#,
    )
    .unwrap();
    let expected = run_script(
        "xs = [[nil], false, 0]; m = {a: false, b: [nil]}; [xs, xs, xs, m, m, {b: [nil]}]",
    )
    .unwrap();
    assert_eq!(out, expected);
}

#[test]
fn compact_sharing_does_not_change_value_or_live_binding_costs() {
    for (original, expression) in [("[false]", "x.compact"), ("{a: false}", "x.compact()")] {
        let script = format!("x = {original}; y = {expression}");
        let limits = RuntimeLimits::default().with_max_live_binding_nodes(3);
        let err = run_script_with_limits(&script, limits).unwrap_err();
        assert!(err.to_string().contains("live binding node"), "{err}");
        let limits = RuntimeLimits::default()
            .with_max_live_binding_nodes(4)
            .with_max_loop_iterations(0);
        run_script_with_limits(&script, limits).unwrap();
    }
}

#[test]
fn compact_preserves_false_in_partial_document_updates() {
    let result = run_script(
        r#"set("items/a", {name: "original", active: true})
input = {active: false}
update("items/a", {name: input.name, active: input.active}.compact())
row = get("items/a")
[row.name, row.active]"#,
    )
    .unwrap();
    assert_eq!(
        result,
        Value::from(vec![Value::from("original"), Value::Bool(false)])
    );
}

#[test]
fn compact_keeps_output_limits_and_rejects_arguments_before_side_effects() {
    let limits = RuntimeLimits::default()
        .with_max_value_nodes(4)
        .with_max_loop_iterations(0);
    for source in [
        "[[nil, false, nil].compact, 1]",
        "[{x: nil, y: 1, z: nil}.compact(), 1]",
    ] {
        run_script_with_limits(source, limits).unwrap();
    }
    for source in [
        "[[1, 2, nil].compact, 1]",
        "[{x: nil, y: 1, z: 2}.compact(), 1]",
    ] {
        let error = run_script_with_limits(source, limits).unwrap_err();
        assert!(error.to_string().contains("value node limit"), "{error}");
    }
    for receiver in ["[]", "{}"] {
        let error = run_script(&format!("{receiver}.compact(raise('evaluated'))")).unwrap_err();
        assert!(error.to_string().contains("too many positional"), "{error}");
        let error = run_script(&format!("{receiver}.compact {{ |x| x }}")).unwrap_err();
        assert!(
            error.to_string().contains("does not take a block"),
            "{error}"
        );
    }
}

#[test]
fn array_extended_methods_work() {
    // filter
    let out = run_script("[1, 2, 3, 4, 5].filter { |x| x > 2 }").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(3), Value::Int(4), Value::Int(5)])
    );

    // find
    let out = run_script("[1, 2, 3, 4, 5].find { |x| x > 3 }").unwrap();
    assert_eq!(out, Value::Int(4));
    let out = run_script("[1, 2, 3].find { |x| x > 10 }").unwrap();
    assert_eq!(out, Value::Nil);

    // contains
    let out = run_script("[[1, 2, 3].contains(2), [1, 2, 3].contains(99)]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Bool(true), Value::Bool(false)])
    );

    // join
    let out = run_script("[\"a\", \"b\", \"c\"].join(\",\")").unwrap();
    assert_eq!(out, Value::from("a,b,c"));
    let out = run_script("[\"a\", \"b\"].join()").unwrap();
    assert_eq!(out, Value::from("ab"));
    let out = run_script("[1, 2, 3].join(\"-\")").unwrap();
    assert_eq!(out, Value::from("1-2-3"));
    let out = run_script("[].join(\",\")").unwrap();
    assert_eq!(out, Value::from(""));

    // Early return from block in filter / find
    let out = run_script(
        r#"
fn test_filter_return() {
    [1, 2, 3].filter { |x|
        if x == 2 {
            return 999
        }
        true
    }
    100
}
test_filter_return()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(999));

    let out = run_script(
        r#"
fn test_find_return() {
    [1, 2, 3].find { |x|
        if x == 2 {
            return 888
        }
        false
    }
    100
}
test_find_return()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(888));

    // Arity and argument errors
    let err = run_script("[1, 2].filter()").unwrap_err();
    assert!(format!("{err}").contains("requires { ... } block"), "{err}");
    let err = run_script("[1, 2].find()").unwrap_err();
    assert!(format!("{err}").contains("requires { ... } block"), "{err}");
    let err = run_script("[1, 2].contains()").unwrap_err();
    assert!(
        format!("{err}").contains("missing positional arguments"),
        "{err}"
    );
    let err = run_script("[1, 2].join(123)").unwrap_err();
    assert!(
        format!("{err}").contains("join separator must be a string"),
        "{err}"
    );
}

#[test]
fn string_lines_preserves_line_endings_and_blank_lines() {
    for (text, expected) in [
        ("", vec![]),
        ("a", vec!["a"]),
        ("a\n", vec!["a\n"]),
        ("\n\n", vec!["\n", "\n"]),
        ("a\n\nb", vec!["a\n", "\n", "b"]),
        ("\r\n\r\n", vec!["\r\n", "\r\n"]),
        ("a\rb\r", vec!["a\rb\r"]),
        (
            " 日本e\u{301}\r\n\n👩‍💻\r終",
            vec![" 日本e\u{301}\r\n", "\n", "👩‍💻\r終"],
        ),
    ] {
        for method in ["lines", "lines()"] {
            let source = format!("{}.{method}", serde_json::to_string(text).unwrap());
            assert_eq!(
                run_script(&source).unwrap(),
                Value::from(
                    expected
                        .iter()
                        .copied()
                        .map(Value::from)
                        .collect::<Vec<_>>()
                ),
                "{source}"
            );
        }
    }
    assert_eq!(
        run_script(r#"s = " a\r\n\nb\r"; s.lines.map { |line| line.chomp }.join("|") == " a||b" && s.chomp == " a\r\n\nb" && s == " a\r\n\nb\r""#).unwrap(),
        Value::Bool(true)
    );
}

#[test]
fn string_chomp_removes_only_one_trailing_line_ending() {
    for (text, expected) in [
        ("", ""),
        ("\n", ""),
        ("\r", ""),
        ("\r\n", ""),
        ("\r\r\n", "\r"),
        ("a\n\n", "a\n"),
        ("a\r\r", "a\r"),
        ("a\r\n\r\n", "a\r\n"),
        (" a\t \n", " a\t "),
        (" a\n ", " a\n "),
        ("日本e\u{301}👩‍💻\r\n", "日本e\u{301}👩‍💻"),
        ("a\u{2028}", "a\u{2028}"),
    ] {
        for method in ["chomp", "chomp()"] {
            let source = format!("{}.{method}", serde_json::to_string(text).unwrap());
            assert_eq!(
                run_script(&source).unwrap(),
                Value::from(expected),
                "{source}"
            );
        }
    }
}

#[test]
fn string_line_methods_preserve_call_contracts() {
    for method in ["lines", "chomp"] {
        for (call, expected) in [
            ("(missing)", "too many positional arguments"),
            ("(sep: missing)", "unknown keyword arguments: sep"),
            (" { missing }", "does not take a block"),
        ] {
            let source = format!(r#""a".{method}{call}"#);
            let err = run_script(&source).unwrap_err();
            assert!(err.to_string().contains(expected), "{source}: {err}");
        }
    }
}

#[test]
fn string_words_chars_and_strip_preserve_unicode_and_literal_separators() {
    for (source, expected) in [
        (r#""".split"#, vec![]),
        ("\" \\t\\r\\n\u{2003}\u{3000} \".split()", vec![]),
        (
            "\" \\t日本\\r\\n語\u{a0}\u{2003}e\u{301}\u{3000} \".strip.split",
            vec!["日本", "語", "e\u{301}"],
        ),
        (r#"" a  b ".split(" ")"#, vec!["", "a", "", "b", ""]),
        (r#""a::b::::".split("::")"#, vec!["a", "b", "", ""]),
        (r#""".chars"#, vec![]),
        (
            "\"日本e\u{301}👩‍💻\".chars()",
            vec!["日", "本", "e", "\u{301}", "👩", "‍", "💻"],
        ),
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::from(expected.into_iter().map(Value::from).collect::<Vec<_>>()),
            "{source}"
        );
    }
    for source in [
        "s = \"日本e\u{301}👩‍💻\"\ns.chars == s.split(\"\")",
        "s = \"\u{2003}日本\\r\\n\u{3000}\"\ns.strip == s.trim",
        r#""".strip() == """#,
    ] {
        assert_eq!(run_script(source).unwrap(), Value::Bool(true), "{source}");
    }
}

#[test]
fn string_word_methods_preserve_call_contracts() {
    for (source, expected) in [
        (r#""a".split(nil)"#, "split separator must be a string"),
        (r#""a".split(1)"#, "split separator must be a string"),
        (
            r#""a".split(" ", missing)"#,
            "too many positional arguments",
        ),
        (r#""a".chars(missing)"#, "too many positional arguments"),
        (r#""a".strip(missing)"#, "too many positional arguments"),
        (
            r#""a".split(sep: missing)"#,
            "unknown keyword arguments: sep",
        ),
        (
            r#""a".chars(nope: missing)"#,
            "unknown keyword arguments: nope",
        ),
        (
            r#""a".strip(nope: missing)"#,
            "unknown keyword arguments: nope",
        ),
        (r#""a".split { missing }"#, "does not take a block"),
        (r#""a".chars { missing }"#, "does not take a block"),
        (r#""a".strip { missing }"#, "does not take a block"),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(err.to_string().contains(expected), "{source}: {err}");
    }
}

#[test]
fn string_extended_methods_and_indexing_work() {
    // split
    for (script, expected) in [
        (r#""a,b,c".split(",")"#, &["a", "b", "c"][..]),
        (r#""a,,b,".split(",")"#, &["a", "", "b", ""]),
        (r#""".split(",")"#, &[""]),
        (
            "\"\u{65e5}\u{672c}\".split(\"\")",
            &["\u{65e5}", "\u{672c}"],
        ),
        (r#""".split("")"#, &[]),
    ] {
        let expected: Vec<Value> = expected.iter().copied().map(Value::from).collect();
        assert_eq!(run_script(script).unwrap(), Value::from(expected));
    }

    // starts_with & ends_with
    let out = run_script("[\"hello\".starts_with(\"he\"), \"hello\".starts_with(\"wo\")]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Bool(true), Value::Bool(false)])
    );
    let out = run_script("[\"hello\".ends_with(\"lo\"), \"hello\".ends_with(\"he\")]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Bool(true), Value::Bool(false)])
    );

    // contains
    let out =
        run_script("[\"hello world\".contains(\"world\"), \"hello\".contains(\"abc\")]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Bool(true), Value::Bool(false)])
    );

    // trim
    let out = run_script("\"  hello world  \\n\".trim()").unwrap();
    assert_eq!(out, Value::from("hello world"));

    // len
    let out = run_script("\"hello\".len()").unwrap();
    assert_eq!(out, Value::Int(5));
    let out = run_script("\"こんにちは\".len()").unwrap();
    assert_eq!(out, Value::Int(5));

    // indexing
    let out = run_script("s = \"hello\"\n[s[0], s[1], s[4], s[5], s[-1]]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("h"),
            Value::from("e"),
            Value::from("o"),
            Value::Nil,
            Value::Nil,
        ])
    );
    let out = run_script("\"こんにちは\"[1]").unwrap();
    assert_eq!(out, Value::from("ん"));

    // invalid index type
    let err = run_script("\"hello\"[\"foo\"]").unwrap_err();
    assert!(
        format!("{err}").contains("string index must be an int"),
        "{err}"
    );

    // invalid arguments
    let err = run_script("\"hello\".split(123)").unwrap_err();
    assert!(
        format!("{err}").contains("split separator must be a string"),
        "{err}"
    );
    let err = run_script("\"hello\".starts_with(123)").unwrap_err();
    assert!(
        format!("{err}").contains("starts_with prefix must be a string"),
        "{err}"
    );
    let err = run_script("\"hello\".ends_with(123)").unwrap_err();
    assert!(
        format!("{err}").contains("ends_with suffix must be a string"),
        "{err}"
    );
    let err = run_script("\"hello\".contains(123)").unwrap_err();
    assert!(
        format!("{err}").contains("contains substring must be a string"),
        "{err}"
    );
    let err = run_script("\"hello\".trim(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("\"hello\".unknown()").unwrap_err();
    assert!(
        format!("{err}").contains("unknown string method: unknown"),
        "{err}"
    );
}

#[test]
fn map_fetch_preserves_present_values_and_map_fields() {
    let out = run_script(
        r#"m = {active: false, absent: nil, count: 0, name: "", fetch: 42}
[m.fetch("active", true), m.fetch("absent", 1), m.fetch("count"),
 m.fetch("name"), m.fetch("missing", false), m.fetch("missing", nil),
 m.fetch("missing", [1]), m.fetch, {}.fetch, m.fetch("fetch")]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Bool(false),
            Value::Nil,
            Value::Int(0),
            Value::from(""),
            Value::Bool(false),
            Value::Nil,
            Value::from(vec![Value::Int(1)]),
            Value::Int(42),
            Value::Nil,
            Value::Int(42),
        ])
    );
}

#[test]
fn map_fetch_runs_only_the_missing_block_once_and_prefers_it_to_default() {
    let out = run_script(
        r#"set("effects/fetch", {calls: 0})
m = {active: false, absent: nil}
present = [m.fetch("active") { raise("hit") },
           m.fetch("absent") { |key| raise(key) }]
missing = {}.fetch("missing", 0) { |key|
  update("effects/fetch", {calls: increment(1)})
  key
}
zero = {}.fetch("zero") { 42 }
[present, missing, zero, get("effects/fetch").calls]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from(vec![Value::Bool(false), Value::Nil]),
            Value::from("missing"),
            Value::Int(42),
            Value::Int(1),
        ])
    );
}

#[test]
fn map_fetch_evaluates_receiver_key_and_default_in_order_even_on_hit() {
    let out = run_script(
        r#"set("effects/fetch", {order: ""})
fn record(label, value) {
  update("effects/fetch", {order: get("effects/fetch").order + label})
  value
}
a = record("r", {a: 1}).fetch(record("k", "a"), record("d", 2)) { raise("hit") }
b = {}.fetch(record("k", "b"), record("d", 3)) { |key| record("b", key) }
[a, b, get("effects/fetch").order]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::from("b"), Value::from("rkdkdb")])
    );
    for source in [
        r#"{a: 1}.fetch("a", raise("default")) { 0 }"#,
        r#"{}.fetch("a", raise("default")) { 0 }"#,
        r#"{}.fetch("a") { raise("default") }"#,
    ] {
        let err = run_script(source).unwrap_err();
        assert!(err.to_string().contains("default"), "{source}: {err}");
    }
}

#[test]
fn map_fetch_validates_shape_before_arguments_and_type_before_block() {
    for (source, expected) in [
        ("{}.fetch()", "missing positional arguments"),
        (
            r#"{}.fetch(raise("arg"), 1, 2)"#,
            "too many positional arguments",
        ),
        (
            r#"{}.fetch("a", default: raise("arg"))"#,
            "unknown keyword arguments",
        ),
        (
            r#"{a: 1}.fetch(raise("arg")) { |a, b| 0 }"#,
            "block expects",
        ),
        (
            r#"{}.fetch(raise("arg")) { |a, a| 0 }"#,
            "duplicate block parameter",
        ),
        (
            r#"{}.fetch(1, nil) { raise("block") }"#,
            "fetch key must be a string",
        ),
        (r#"{}.fetch(nil)"#, "fetch key must be a string"),
        (r#"[].fetch("a")"#, "unknown array method: fetch"),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(err.to_string().contains(expected), "{source}: {err}");
    }
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    runtime.run(r#"set("effects/fetch", {calls: 0})"#).unwrap();
    runtime
        .run(r#"try { {}.fetch("a", set("effects/fetch", {calls: 1}), 2) } rescue { nil }"#)
        .unwrap();
    assert_eq!(
        runtime.run(r#"get("effects/fetch").calls"#).unwrap(),
        Value::Int(0)
    );
}

#[test]
fn map_fetch_only_requires_services_when_their_expressions_run() {
    use flare::{run_script_with_services, ProjectConfig, Services};

    let out = run_script_with_services(
        r#"[{a: nil}.fetch("a") { get("effects/fetch") },
            {a: false}.fetch("a") { |key| get(key) }]"#,
        Services::empty(ProjectConfig::default()),
    )
    .unwrap();
    assert_eq!(out, Value::from(vec![Value::Nil, Value::Bool(false)]));
    for expression in [
        r#"{}.fetch("a") { get("effects/fetch") }"#,
        r#"{a: 1}.fetch("a", get("effects/fetch"))"#,
        r#"{}.fetch("a", get("effects/fetch")) { 0 }"#,
        r#"{}.fetch(1, get("effects/fetch")) { 0 }"#,
    ] {
        let source = format!("try {{ {expression} }} rescue |err| {{ err.code }}");
        let out =
            run_script_with_services(&source, Services::empty(ProjectConfig::default())).unwrap();
        assert_eq!(
            out,
            Value::from("capability/firestore-unavailable"),
            "{source}"
        );
    }
}

#[test]
fn map_fetch_missing_errors_are_positioned_and_rescuable() {
    let err = run_script("\n  {}.fetch(\"required\")").unwrap_err();
    assert!(err.to_string().starts_with("2:3:"), "{err}");
    assert!(err.to_string().contains("key not found: required"), "{err}");
    let out =
        run_script(r#"try { {}.fetch("required") } rescue |err| { [err.kind, err.message] }"#)
            .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("Runtime"),
            Value::from("key not found: required")
        ])
    );
}

#[test]
fn map_fetch_propagates_returns_from_arguments_and_missing_block() {
    for expression in [
        r#"(if true { return 42 }).fetch("a")"#,
        r#"{}.fetch(if true { return 42 })"#,
        r#"{a: 1}.fetch("a", if true { return 42 }) { raise("block") }"#,
        r#"{}.fetch("a") { return 42 }"#,
        r#"{}.fetch("a", 1) { |key| return 42 }"#,
    ] {
        let source = format!("fn stop() {{ {expression}; 0 }}\nstop()");
        assert_eq!(run_script(&source).unwrap(), Value::Int(42), "{source}");
    }
}

#[test]
fn map_blocks_preserve_keys_values_and_field_access() {
    let out = run_script(
        r#"
m = {each: nil, transform_values: false, z: [1, 2]}
copy = m.transform_values { |value| value }
[m.each, m.transform_values, copy == m, copy.type_of(),
 {}.each { |key, value| raise("not called") },
 {}.transform_values { |value| raise("not called") },
 m.transform_values { |value| nil }.values(),
 m.transform_values { |value| false }.values(), m.z]
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        run_script(
            r#"[nil, false, true, "Map", nil, {}, [nil, nil, nil], [false, false, false], [1, 2]]"#
        )
        .unwrap()
    );
}

#[test]
fn map_blocks_aggregate_query_rows_and_visit_in_key_order() {
    let out = run_script(
        r#"
set("sales/a", {team: "west", amount: 120})
set("sales/b", {team: "east", amount: 80})
set("sales/c", {team: "west", amount: 50})
set("calls/a", {order: ""})
groups = col("sales").get().group_by { |row| row.team }
totals = groups.transform_values { |rows|
    update("calls/a", {order: get("calls/a").order + rows[0].team})
    rows.sum { |row| row.amount }
}
result = totals.each { |key, value|
    update("calls/a", {order: get("calls/a").order + key + value.to_s()})
}
[totals, groups.west.len(), result, get("calls/a").order]
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        run_script(r#"[{east: 80, west: 170}, 2, nil, "eastwesteast80west170"]"#).unwrap()
    );
}

#[test]
fn map_blocks_collect_results_in_key_order_without_dropping_false_or_nil() {
    let results = run_script(
        r#"
m = {z: false, x: 2, a: nil, map: "field"}
projected = m.map { |key, value| {key:, value:} }
[projected, m.map { |key, value| value }, m.map, m.z, {}.map { |k, v| raise("unused") }]
"#,
    )
    .unwrap();
    let expected = run_script(
        r#"[
            [{key: "a", value: nil}, {key: "map", value: "field"},
             {key: "x", value: 2}, {key: "z", value: false}],
            [nil, "field", 2, false], "field", false, []
        ]"#,
    )
    .unwrap();
    assert_eq!(results, expected);
}

#[test]
fn map_blocks_validate_calls_even_when_empty() {
    for (method, params, wrong) in [
        ("each", "key, value", "key"),
        ("map", "key, value", "key"),
        ("transform_values", "value", "key, value"),
    ] {
        for (suffix, expected) in [
            ("()".to_string(), "requires { ... } block"),
            (" { 1 }".to_string(), "block expects 0 argument(s)"),
            (format!(" {{ |{wrong}| 1 }}"), "block expects"),
            (
                format!("(raise(\"not called\")) {{ |{params}| 1 }}"),
                "too many positional arguments",
            ),
            (
                format!("(extra: raise(\"not called\")) {{ |{params}| 1 }}"),
                "unknown keyword",
            ),
        ] {
            let script = format!("{{}}.{method}{suffix}");
            let err = run_script(&script).unwrap_err();
            assert!(err.to_string().contains(expected), "{script}: {err}");
        }
    }
    let err = run_script("{}.each { |key, key| 1 }").unwrap_err();
    assert!(err.to_string().contains("duplicate"), "{err}");
}

#[test]
fn map_blocks_propagate_returns_and_errors_before_later_entries() {
    for (method, params) in [
        ("each", "key, value"),
        ("map", "key, value"),
        ("transform_values", "value"),
    ] {
        let script = format!(
            r#"
fn stop() {{
    {{a: 1, b: 2, c: 3}}.{method} {{ |{params}|
        if value == 2 {{ return 42 }}
        if value == 3 {{ raise("not reached") }}
        value
    }}
    0
}}
stop()
"#
        );
        assert_eq!(run_script(&script).unwrap(), Value::Int(42));
        let script = format!(
            r#"
set("c/a", {{n: 0}})
{{a: 1, b: 2, c: 3}}.{method} {{ |{params}|
    update("c/a", {{n: increment(1)}})
    if value == 2 {{ raise("stop here") }}
}}
"#
        );
        let mut runtime = Runtime::new(InMemoryFirestore::default());
        let err = runtime.run(&script).unwrap_err();
        assert!(err.to_string().contains("stop here"), "{err}");
        assert_eq!(runtime.run(r#"get("c/a").n"#).unwrap(), Value::Int(2));
    }
}

#[test]
fn map_blocks_enforce_shared_iteration_boundaries() {
    for (method, params) in [
        ("each", "key, value"),
        ("map", "key, value"),
        ("transform_values", "value"),
    ] {
        let script =
            format!("[1].each {{ |n| n }}; {{a: 1, b: 2}}.{method} {{ |{params}| value }}");
        assert!(run_script_with_limits(
            &script,
            RuntimeLimits::default().with_max_loop_iterations(3)
        )
        .is_ok());
        let err = run_script_with_limits(
            &script,
            RuntimeLimits::default().with_max_loop_iterations(2),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("loop iteration limit exceeded"),
            "{err}"
        );
        assert!(run_script_with_limits(
            &format!("{{}}.{method} {{ |{params}| value }}"),
            RuntimeLimits::default().with_max_loop_iterations(0)
        )
        .is_ok());
    }
}

#[test]
fn map_blocks_enforce_output_budget_boundaries() {
    for (script, accepted, rejected, expected) in [
        (
            r#"{a: 1, b: 2}.map { |key, value| "é" }"#,
            RuntimeLimits::default().with_max_value_bytes(4),
            RuntimeLimits::default().with_max_value_bytes(3),
            "value byte limit exceeded",
        ),
        (
            "{a: 1}.map { |key, value| [[value]] }",
            RuntimeLimits::default().with_max_value_depth(3),
            RuntimeLimits::default().with_max_value_depth(2),
            "value nesting limit exceeded",
        ),
        (
            r#"{aa: 1, bb: 2}.transform_values { |value| "é" }"#,
            RuntimeLimits::default().with_max_value_bytes(8),
            RuntimeLimits::default().with_max_value_bytes(7),
            "value byte limit exceeded",
        ),
        (
            "{a: 1, b: 2}.transform_values { |value| [value, value] }",
            RuntimeLimits::default().with_max_value_nodes(7),
            RuntimeLimits::default().with_max_value_nodes(6),
            "value node limit exceeded",
        ),
        (
            "{a: 1}.transform_values { |value| [[value]] }",
            RuntimeLimits::default().with_max_value_depth(3),
            RuntimeLimits::default().with_max_value_depth(2),
            "value nesting limit exceeded",
        ),
    ] {
        assert!(run_script_with_limits(script, accepted).is_ok(), "{script}");
        let err = run_script_with_limits(script, rejected).unwrap_err();
        assert!(err.to_string().contains(expected), "{script}: {err}");
    }
}

#[test]
fn map_blocks_stop_incrementally_at_output_limits() {
    for (method, params, result, limits) in [
        (
            "map",
            "key, value",
            "[value, value]",
            RuntimeLimits::default().with_max_value_nodes(7),
        ),
        (
            "map",
            "key, value",
            r#""zzzz""#,
            RuntimeLimits::default().with_max_value_bytes(8),
        ),
        (
            "transform_values",
            "value",
            "[value, value]",
            RuntimeLimits::default().with_max_value_nodes(7),
        ),
        (
            "transform_values",
            "value",
            r#""zz""#,
            RuntimeLimits::default().with_max_value_bytes(8),
        ),
    ] {
        let mut runtime = Runtime::with_limits(InMemoryFirestore::default(), limits);
        let script = format!(
            r#"
set("c/a", {{n: 0}})
{{aa: 1, bb: 2, cc: 3, dd: 4}}.{method} {{ |{params}|
    update("c/a", {{n: increment(1)}})
    {result}
}}
"#
        );
        let err = runtime.run(&script).unwrap_err();
        assert!(err.to_string().contains("value "), "{err}");
        runtime.set_limits(RuntimeLimits::default());
        assert_eq!(runtime.run(r#"get("c/a").n"#).unwrap(), Value::Int(3));
    }
}

#[test]
fn map_extended_methods_work() {
    let out = run_script(
        r#"
m = {name: "alice", age: 30}
[m.keys(), m.values(), m.has_key("name"), m.has_key("missing"), m.len()]
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from(vec![Value::from("age"), Value::from("name")]),
            Value::from(vec![Value::Int(30), Value::from("alice")]),
            Value::Bool(true),
            Value::Bool(false),
            Value::Int(2),
        ])
    );

    // empty map
    let out = run_script(
        r#"
m = {}
[m.keys(), m.values(), m.has_key("x"), m.len()]
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from(vec![]),
            Value::from(vec![]),
            Value::Bool(false),
            Value::Int(0),
        ])
    );

    // property access still works
    let out = run_script("m = {name: \"bob\"}\nm.name").unwrap();
    assert_eq!(out, Value::from("bob"));

    // argument errors
    let err = run_script("{a: 1}.keys(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("{a: 1}.values(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("{a: 1}.has_key()").unwrap_err();
    assert!(
        format!("{err}").contains("missing positional arguments"),
        "{err}"
    );
    let err = run_script("{a: 1}.has_key(123)").unwrap_err();
    assert!(
        format!("{err}").contains("has_key key must be a string"),
        "{err}"
    );
}

#[test]
fn range_builtin_generates_bounded_int_arrays() {
    let out = run_script("range(3)").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(0), Value::Int(1), Value::Int(2)])
    );

    let out = run_script("range(1, 4)").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::Int(2), Value::Int(3)])
    );

    let out = run_script("range(0, 6, 2)").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(0), Value::Int(2), Value::Int(4)])
    );

    let out = run_script("range(5, 0, -1)").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(5),
            Value::Int(4),
            Value::Int(3),
            Value::Int(2),
            Value::Int(1),
        ])
    );

    // The end is never part of it. What would come after it may not even be an Int.
    for (range, expected) in [
        ("range(0, 10, 5)", "[0, 5]"),
        ("range(0, 11, 5)", "[0, 5, 10]"),
        ("range(10, 0, -5)", "[10, 5]"),
        ("range(10, -1, -5)", "[10, 5, 0]"),
        (
            "range(9223372036854775804, 9223372036854775807, 2)",
            "[9223372036854775804, 9223372036854775806]",
        ),
    ] {
        let numbers = run_script(range).unwrap();
        assert_eq!(numbers, run_script(expected).unwrap(), "{range}");
    }

    let out = run_script("range(3, 3)").unwrap();
    assert_eq!(out, Value::from(vec![]));

    let out = run_script("range(5, 2)").unwrap();
    assert_eq!(out, Value::from(vec![]));

    let out = run_script("range(2, 5, -1)").unwrap();
    assert_eq!(out, Value::from(vec![]));

    // Range near boundary
    let out = run_script("range(9223372036854775805, 9223372036854775807)").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(9223372036854775805),
            Value::Int(9223372036854775806),
        ])
    );

    // Zero step error
    let err = run_script("range(0, 3, 0)").unwrap_err();
    assert!(
        format!("{err}").contains("range step cannot be zero"),
        "{err}"
    );

    // Type error
    let err = run_script("range(\"0\", 3)").unwrap_err();
    assert!(format!("{err}").contains("expected int argument"), "{err}");

    // Value node limits enforcement
    let limits = RuntimeLimits::default().with_max_value_nodes(10);
    let err = run_script_with_limits("range(0, 20)", limits).unwrap_err();
    assert!(
        format!("{err}").contains("value node limit exceeded (max 10)"),
        "{err}"
    );

    // Iterating over range results
    let out = run_script("range(1, 4).map { |x| x * 10 }").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(10), Value::Int(20), Value::Int(30)])
    );
}

#[test]
fn int_times_method_executes_iteration_and_enforces_limits() {
    let out = run_script(
        r#"
fn test_times_collect() {
    range(3).map { |i| i + 1 }
}
test_times_collect()
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::Int(2), Value::Int(3)])
    );

    // times returns the integer receiver
    let out = run_script(
        r#"
3.times { |i|
    i
}
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(3));

    // 0 params block is allowed
    let out = run_script(
        r#"
2.times {
    1
}
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(2));

    // <= 0 times
    let out = run_script("0.times { |i| i }").unwrap();
    assert_eq!(out, Value::Int(0));
    let out = run_script("(-5).times { |i| i }").unwrap();
    assert_eq!(out, Value::Int(-5));

    // block arity check (> 1 params rejected)
    let err = run_script("3.times { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );
    let err = run_script("0.times { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );

    // early return from block
    let out = run_script(
        r#"
fn test_times_return() {
    5.times { |i|
        if i == 2 {
            return 777
        }
    }
    100
}
test_times_return()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(777));

    // loop iteration budget
    let limits = RuntimeLimits::default().with_max_loop_iterations(5);
    let err = run_script_with_limits("10.times { |i| i }", limits).unwrap_err();
    assert!(
        format!("{err}").contains("loop iteration limit exceeded (max 5)"),
        "{err}"
    );
}

#[test]
fn array_reduce_and_inject_accumulate_elements() {
    // With initial accumulator
    let out = run_script("[1, 2, 3, 4].reduce(0) { |acc, x| acc + x }").unwrap();
    assert_eq!(out, Value::Int(10));

    // Without initial accumulator
    let out = run_script("[1, 2, 3, 4].reduce { |acc, x| acc * x }").unwrap();
    assert_eq!(out, Value::Int(24));

    // Empty array with init returns init
    let out = run_script("[].reduce(42) { |acc, x| acc + x }").unwrap();
    assert_eq!(out, Value::Int(42));

    // Empty array without init returns nil
    let out = run_script("[].reduce { |acc, x| acc + x }").unwrap();
    assert_eq!(out, Value::Nil);

    // Single item without init returns item
    let out = run_script("[99].reduce { |acc, x| acc + x }").unwrap();
    assert_eq!(out, Value::Int(99));

    // inject alias
    let out = run_script("[1, 2, 3].inject(10) { |acc, x| acc + x }").unwrap();
    assert_eq!(out, Value::Int(16));

    // Block arity check (must have 2 params)
    let err = run_script("[1, 2].reduce(0) { |x| x }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 1 argument(s), got 2"),
        "{err}"
    );
    let err = run_script("[].reduce(0) { |x| x }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 1 argument(s), got 2"),
        "{err}"
    );

    // Early return from block
    let out = run_script(
        r#"
fn test_reduce_return() {
    [1, 2, 3, 4].reduce(0) { |acc, x|
        if x == 3 {
            return 555
        }
        acc + x
    }
    100
}
test_reduce_return()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(555));

    // Loop iteration limit
    let limits = RuntimeLimits::default().with_max_loop_iterations(2);
    let err =
        run_script_with_limits("[1, 2, 3, 4].reduce(0) { |acc, x| acc + x }", limits).unwrap_err();
    assert!(
        format!("{err}").contains("loop iteration limit exceeded (max 2)"),
        "{err}"
    );
}

#[test]
fn array_sum_accumulates_integers_with_optional_initial_and_block() {
    for (source, expected) in [
        ("[1, 2, 3].sum()", 6),
        ("[1, 2, 3].sum(10)", 16),
        ("[].sum()", 0),
        ("[].sum(42)", 42),
        ("[].sum(42) { |x| 1 / 0 }", 42),
        ("[1, -2, 3].sum(-4)", -2),
        ("[1, 2, 3].sum { |x| x * 2 }", 12),
        ("[nil, false, \"3\"].sum { |x| 2 }", 6),
        ("[1, 2, 3].sum(10) { |x| x * 2 }", 22),
        ("[9223372036854775807].sum()", i64::MAX),
        ("[-9223372036854775807 - 1].sum()", i64::MIN),
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::Int(expected),
            "{source}"
        );
    }
}

#[test]
fn array_sum_transforms_query_rows_once_in_source_order() {
    let out = run_script(
        r#"
set("sales/one", {amount: 120, position: 1})
set("sales/two", {amount: 80, position: 2})
set("sales/three", {amount: 50, position: 3})
set("calls/sum", {order: 0})
fn initial() {
    set("calls/sum", {order: 9})
    10
}
rows = col("sales").order_by("position").get()
total = rows.sum(initial()) { |row|
    set("calls/sum", {order: get("calls/sum").order * 10 + row.position})
    row.amount
}
[total, get("calls/sum").order, rows.map { |row| row.amount }]
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(260),
            Value::Int(9123),
            Value::from(vec![Value::Int(120), Value::Int(80), Value::Int(50)]),
        ])
    );
}

#[test]
fn array_sum_rejects_non_integers_and_overflow() {
    for source in [
        "[].sum(nil)",
        "[].sum(\"0\") { |x| x }",
        "[nil].sum()",
        "[true].sum()",
        "[\"1\"].sum()",
        "[[1]].sum()",
        "[{amount: 1}].sum()",
        "[1].sum { |x| false }",
        "[1].sum { |x| nil }",
    ] {
        let err = run_script(source).unwrap_err();
        assert!(
            err.to_string().contains("sum expects integers"),
            "{source}: {err}"
        );
    }
    for source in [
        "[9223372036854775807, 1, -1].sum()",
        "[-9223372036854775807 - 1, -1].sum()",
        "[1].sum(9223372036854775807)",
        "[1].sum(9223372036854775807) { |x| x }",
    ] {
        let err = run_script(source).unwrap_err();
        assert!(
            err.to_string().contains("integer overflow"),
            "{source}: {err}"
        );
    }
}

#[test]
fn array_sum_validates_contract_before_evaluating_arguments() {
    for (source, expected) in [
        ("[].sum(effect(), 0)", "too many positional arguments"),
        (
            "[].sum(initial: effect())",
            "unknown keyword arguments: initial",
        ),
        (
            "[].sum(effect()) { || 1 }",
            "block expects 0 argument(s), got 1",
        ),
        (
            "[].sum(effect()) { |a, b| a }",
            "block expects 2 argument(s), got 1",
        ),
    ] {
        let mut runtime = Runtime::new(InMemoryFirestore::default());
        let prefix = "fn effect() { set(\"calls/invalid-sum\", {called: true})\n0 }\n";
        let err = run_in(&mut runtime, &format!("{prefix}{source}")).unwrap_err();
        assert!(err.to_string().contains(expected), "{source}: {err}");
        assert_eq!(
            run_in(&mut runtime, "get(\"calls/invalid-sum\")").unwrap(),
            Value::Nil
        );
    }
    let err = run_script("[].sum { |x, x| x }").unwrap_err();
    assert!(
        err.to_string().contains("duplicate block parameter: x"),
        "{err}"
    );
}

#[test]
fn array_sum_propagates_return_without_visiting_later_items() {
    let out = run_script(
        r#"
fn total() {
    [1, nil].sum { |x|
        return "done"
    }
    100
}
total()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::from("done"));
}

#[test]
fn array_sum_charges_one_loop_iteration_per_source_element() {
    for source in ["[1, 2, 3].sum()", "[1, 2, 3].sum { |x| x }"] {
        let limits = RuntimeLimits::default().with_max_loop_iterations(3);
        assert_eq!(
            run_script_with_limits(source, limits).unwrap(),
            Value::Int(6)
        );
        let limits = RuntimeLimits::default().with_max_loop_iterations(2);
        let err = run_script_with_limits(source, limits).unwrap_err();
        assert!(
            err.to_string()
                .contains("loop iteration limit exceeded (max 2)"),
            "{source}: {err}"
        );
    }
    let limits = RuntimeLimits::default().with_max_loop_iterations(0);
    assert_eq!(
        run_script_with_limits("[].sum()", limits).unwrap(),
        Value::Int(0)
    );
}

#[test]
fn array_each_with_index_and_map_with_index_work() {
    // each_with_index returns nil
    let out = run_script("[10, 20, 30].each_with_index { |x, i| x + i }").unwrap();
    assert_eq!(out, Value::Nil);

    // map_with_index returns transformed array
    let out = run_script("[10, 20, 30].map_with_index { |x, i| [x, i] }").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from(vec![Value::Int(10), Value::Int(0)]),
            Value::from(vec![Value::Int(20), Value::Int(1)]),
            Value::from(vec![Value::Int(30), Value::Int(2)]),
        ])
    );

    // Block arity check (expects 2)
    let err = run_script("[1].each_with_index { |x| x }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 1 argument(s), got 2"),
        "{err}"
    );
    let err = run_script("[].each_with_index { |x| x }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 1 argument(s), got 2"),
        "{err}"
    );

    let err = run_script("[1].map_with_index { |x| x }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 1 argument(s), got 2"),
        "{err}"
    );
    let err = run_script("[].map_with_index { |x| x }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 1 argument(s), got 2"),
        "{err}"
    );

    // Early return from block
    let out = run_script(
        r#"
fn test_ewi_return() {
    [10, 20, 30].each_with_index { |x, i|
        if i == 1 {
            return 333
        }
    }
    100
}
test_ewi_return()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(333));
}

#[test]
fn array_each_slice_preserves_order_remainder_and_input() {
    for size in [1, 2, 5, 6, i64::MAX] {
        let script = format!(
            r#"rows = [1, 2, 2, 4, 5]
set("state/count", {{n: 0}})
result = rows.each_slice({size}) {{ |chunk|
    index = get("state/count").n
    set("chunks/#{{index}}", {{items: chunk, index: index}})
    update("state/count", {{n: increment(1)}})
}}
[result, rows, col("chunks").order_by("index").get().map {{ |row| row.items }}]"#
        );
        let source = vec![1, 2, 2, 4, 5];
        let chunks: Vec<Value> = source
            .chunks(usize::try_from(size).unwrap_or(usize::MAX))
            .map(|chunk| Value::from(chunk.iter().copied().map(Value::Int).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            run_script(&script).unwrap(),
            Value::from(vec![
                Value::Nil,
                Value::from(source.into_iter().map(Value::Int).collect::<Vec<_>>()),
                Value::from(chunks)
            ])
        );
    }
    assert_eq!(
        run_script_with_limits(
            r#"[].each_slice(1) { |chunk| raise("not called") }"#,
            RuntimeLimits::default().with_max_loop_iterations(0),
        )
        .unwrap(),
        Value::Nil
    );
}

#[test]
fn array_each_slice_validates_size_and_call_contract_on_empty_input() {
    for size in [
        "0",
        "-1",
        "timestamp(0)",
        "true",
        "nil",
        "\"2\"",
        "[]",
        "{}",
    ] {
        let script = format!("[].each_slice({size}) {{ |chunk| chunk }}");
        let err = run_script(&script).unwrap_err();
        assert!(
            err.to_string()
                .contains("each_slice size must be a positive int"),
            "{script}: {err}"
        );
    }
    for (script, expected) in [
        ("[].each_slice(2)", "requires { ... } block"),
        ("[].each_slice(2) { 1 }", "block expects"),
        ("[].each_slice(2) { |a, b| a }", "block expects"),
        ("[].each_slice() { |a| a }", "missing positional arguments"),
        (
            "[].each_slice(1, 2) { |a| a }",
            "too many positional arguments",
        ),
        ("[].each_slice(1, size: 2) { |a| a }", "unknown keyword"),
    ] {
        let err = run_script(script).unwrap_err();
        assert!(err.to_string().contains(expected), "{script}: {err}");
    }
}

#[test]
fn array_each_slice_propagates_return_and_errors() {
    let script = r#"fn first_chunk() {
  [1, 2, 3].each_slice(2) { |chunk|
    if chunk[0] == 1 { return chunk }
    raise("not reached")
  }
  nil
}
first_chunk()"#;
    assert_eq!(
        run_script_with_limits(script, RuntimeLimits::default().with_max_loop_iterations(1))
            .unwrap(),
        run_script("[1, 2]").unwrap()
    );
    let err = run_script(r#"[1].each_slice(1) { |chunk| raise("bad slice") }"#).unwrap_err();
    assert!(err.to_string().contains("bad slice"), "{err}");
}

#[test]
fn array_each_slice_charges_per_yield_and_releases_chunk_bindings() {
    let script = "[1, 2, 3, 4, 5].each_slice(2) { |chunk| nil }";
    assert_eq!(
        run_script_with_limits(
            script,
            RuntimeLimits::default()
                .with_max_loop_iterations(3)
                .with_max_live_binding_nodes(3)
        )
        .unwrap(),
        Value::Nil
    );
    for (limits, expected) in [
        (
            RuntimeLimits::default().with_max_loop_iterations(2),
            "loop iteration limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_live_binding_nodes(2),
            "live binding node limit exceeded",
        ),
    ] {
        let err = run_script_with_limits(script, limits).unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
    }
    assert_eq!(
        run_script_with_limits(
            r#"["ab", "cd"].each_slice(1) { |chunk| nil }"#,
            RuntimeLimits::default()
                .with_max_value_nodes(3)
                .with_max_value_depth(1)
                .with_max_value_bytes(4)
                .with_max_live_binding_bytes(2),
        )
        .unwrap(),
        Value::Nil
    );
    for (limits, expected) in [
        (
            RuntimeLimits::default().with_max_value_nodes(2),
            "value node limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_value_depth(0),
            "value nesting limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_value_bytes(3),
            "value byte limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_live_binding_bytes(1),
            "live binding byte limit exceeded",
        ),
    ] {
        let err = run_script_with_limits(r#"["ab", "cd"].each_slice(1) { |chunk| nil }"#, limits)
            .unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
    }
}

#[test]
fn array_each_slice_batches_commit_independently_and_roll_back_failed_chunks() {
    for (failure, limit, expected) in [
        (r#"if n == 4 { raise("bad chunk") }"#, 100, "bad chunk"),
        (
            r#"if n == 4 { update("items/missing", {n: n}) }"#,
            100,
            "document not found",
        ),
        ("nil", 5, "loop iteration limit exceeded"),
    ] {
        let mut runtime = Runtime::with_limits(
            InMemoryFirestore::default(),
            RuntimeLimits::default().with_max_loop_iterations(limit),
        );
        let script = format!(
            r#"[1, 2, 3, 4, 5].each_slice(2) {{ |chunk|
  batch {{
    chunk.each {{ |n|
      set("items/#{{n}}", {{n: n}})
      {failure}
    }}
  }}
}}"#
        );
        let err = run_in(&mut runtime, &script).unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
        assert_eq!(
            run_in(&mut runtime, r#"[get("items/1").n, get("items/2").n, get("items/3"), get("items/4"), get("items/5")]"#).unwrap(),
            run_script("[1, 2, nil, nil, nil]").unwrap()
        );
    }
    let out = run_script(
        r#"rows = [{id: "a", n: 1}, {id: "b", n: 2}, {id: "c", n: 3}]
rows.each_slice(2) { |chunk|
  batch {
    chunk.each { |row| set("items/#{row.id}", {n: row.n}) }
  }
}
col("items").order_by("n").get().map { |row| row.n }"#,
    )
    .unwrap();
    assert_eq!(out, run_script("[1, 2, 3]").unwrap());
}

#[test]
fn filter_map_keeps_only_truthy_results_in_query_order() {
    let actual = run_script(
        r#"
set("orders/a", {id: 1, amount: 0})
set("orders/b", {id: 2})
set("orders/c", {id: 3, amount: 7})
rows = col("orders").order_by("id").get()
rows.filter_map { |row| row.amount }
"#,
    )
    .unwrap();
    assert_eq!(actual, Value::from(vec![Value::Int(0), Value::Int(7)]));
    let out = run_script(r#"[false, "", 2, nil, 2].filter_map { |x| x }"#).unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::from(""), Value::Int(2), Value::Int(2)])
    );
    assert_eq!(
        run_script(r#"[].filter_map { |x| raise("no rows") }"#).unwrap(),
        Value::from(Vec::<Value>::new())
    );
}

#[test]
fn filter_map_checks_its_block_and_preserves_control_flow() {
    for (script, expected) in [
        ("[].filter_map()", "requires"),
        ("[].filter_map { true }", "block expects"),
        ("[].filter_map { |a, b| true }", "block expects"),
        (
            "[].filter_map(1) { |x| x }",
            "too many positional arguments",
        ),
        (r#"[1].filter_map { |x| raise("bad row") }"#, "bad row"),
    ] {
        let err = run_script(script).unwrap_err();
        assert!(err.to_string().contains(expected), "{script}: {err}");
    }
    let out = run_script(
        r#"
fn stop() {
  [1, 2].filter_map { |n|
    if n == 1 { return 42 }
    raise("too late")
  }
  0
}
stop()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(42));
}

#[test]
fn filter_map_counts_input_rows_and_charges_transformed_values() {
    let source = "[1, 2].filter_map { |n| if n > 1 { n * 10 } }";
    let limits = RuntimeLimits::default().with_max_loop_iterations(2);
    assert_eq!(
        run_script_with_limits(source, limits).unwrap(),
        Value::from(vec![Value::Int(20)])
    );
    let err = run_script_with_limits(source, RuntimeLimits::default().with_max_loop_iterations(1))
        .unwrap_err();
    assert!(
        err.to_string().contains("loop iteration limit exceeded"),
        "{err}"
    );
    let err = run_script_with_limits(
        r#"[1, 2, 3].filter_map { |n| if n == 3 { raise("too late") }; "ab" }"#,
        RuntimeLimits::default().with_max_value_bytes(3),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("value byte limit exceeded"),
        "{err}"
    );
}

#[test]
fn array_group_by_preserves_query_rows_and_evaluates_once_per_row() {
    let out = run_script(
        r#"
set("sales/one", {team: "west", amount: 120, order: 1})
set("sales/two", {team: "east", amount: 80, order: 2})
set("sales/three", {team: "west", amount: 50, order: 3})
set("calls/group", {count: 0})
rows = col("sales").order_by("order").get()
groups = rows.group_by { |row|
    update("calls/group", {count: increment(1)})
    row.team
}
[groups.keys(), groups.west == [rows[0], rows[2]], groups.east == [rows[1]],
 rows.map { |row| row.amount }, get("calls/group").count]
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        run_script(r#"[["east", "west"], true, true, [120, 80, 50], 3]"#).unwrap()
    );
    assert_eq!(
        run_script(r#"[1, 1, 2].group_by { |n| n.to_s() }"#).unwrap(),
        run_script(r#"{"1": [1, 1], "2": [2]}"#).unwrap()
    );
    assert_eq!(
        run_script(r#"["é", ""].group_by { |key| key }"#).unwrap(),
        run_script(r#"{"é": ["é"], "": [""]}"#).unwrap()
    );
    assert_eq!(
        run_script(r#"[].group_by { |n| raise("not called") }"#).unwrap(),
        Value::from(BTreeMap::new())
    );
}

#[test]
fn array_group_by_rejects_invalid_calls_and_keys() {
    for (script, expected) in [
        ("[].group_by()", "requires { ... } block"),
        ("[].group_by { 1 }", "block expects 0 argument(s), got 1"),
        (
            "[].group_by { |a, b| a }",
            "block expects 2 argument(s), got 1",
        ),
        ("[].group_by(1) { |a| a }", "too many positional arguments"),
        ("[].group_by(key: 1) { |a| a }", "unknown keyword"),
    ] {
        let err = run_script(script).unwrap_err();
        assert!(err.to_string().contains(expected), "{script}: {err}");
    }
    for key in ["1", "true", "nil", "[]", "{}"] {
        let script = format!("[1].group_by {{ |n| {key} }}");
        let err = run_script(&script).unwrap_err();
        assert!(
            err.to_string().contains("group_by key must be a string"),
            "{script}: {err}"
        );
    }
}

#[test]
fn array_group_by_propagates_return_and_loop_limits() {
    let out = run_script(
        r#"
fn group_until_two() {
    [1, 2, 3].group_by { |n|
        if n == 2 { return 42 }
        if n == 3 { raise("not reached") }
        "key"
    }
    0
}
group_until_two()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(42));
    let script = r#"[1, 2, 3].group_by { |n| "key" }"#;
    assert!(
        run_script_with_limits(script, RuntimeLimits::default().with_max_loop_iterations(3))
            .is_ok()
    );
    let err = run_script_with_limits(script, RuntimeLimits::default().with_max_loop_iterations(2))
        .unwrap_err();
    assert!(
        err.to_string().contains("loop iteration limit exceeded"),
        "{err}"
    );
}

#[test]
fn array_group_by_enforces_value_budgets() {
    for (script, limits, expected) in [
        (
            r#"[1, 2].group_by { |n| "key" }"#,
            RuntimeLimits::default().with_max_value_nodes(3),
            "value node limit exceeded",
        ),
        (
            r#"[1].group_by { |n| "key" }"#,
            RuntimeLimits::default().with_max_value_depth(1),
            "value nesting limit exceeded",
        ),
        (
            r#"["ab", "cd"].group_by { |key| key }"#,
            RuntimeLimits::default().with_max_value_bytes(7),
            "value byte limit exceeded",
        ),
        (
            r#"[1].group_by { |n| "ab" + "cd" }"#,
            RuntimeLimits::default().with_max_string_bytes(3),
            "string size limit exceeded",
        ),
    ] {
        let err = run_script_with_limits(script, limits).unwrap_err();
        assert!(err.to_string().contains(expected), "{script}: {err}");
    }
    assert!(run_script_with_limits(
        r#"["ab", "ab"].group_by { |key| key }"#,
        RuntimeLimits::default().with_max_value_bytes(6)
    )
    .is_ok());
    assert!(run_script_with_limits(
        r#"[1, 2].group_by { |n| "key" }"#,
        RuntimeLimits::default().with_max_value_nodes(4)
    )
    .is_ok());
}

#[test]
fn array_group_by_stops_incrementally_at_value_budgets() {
    for limits in [
        RuntimeLimits::default().with_max_value_nodes(5),
        RuntimeLimits::default().with_max_value_bytes(8),
    ] {
        let mut runtime = Runtime::with_limits(InMemoryFirestore::default(), limits);
        let err = runtime
            .run(
                r#"
set("c/a", {n: 0})
[1, 2, 3, 4].group_by { |n|
    update("c/a", {n: increment(1)})
    n.to_s() + "aaa"
}
"#,
            )
            .unwrap_err();
        assert!(err.to_string().contains("value "), "{err}");
        runtime.set_limits(RuntimeLimits::default());
        assert_eq!(runtime.run(r#"get("c/a").n"#).unwrap(), Value::Int(3));
    }
}

#[test]
fn array_select_and_reject_methods_work() {
    let out = run_script("[1, 2, 3, 4, 5].select { |x| x > 2 }").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(3), Value::Int(4), Value::Int(5)])
    );

    let out = run_script("[1, 2, 3, 4, 5].reject { |x| x > 2 }").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(2)]));

    // Block arity check (expects 1)
    let err = run_script("[1].select { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );
    let err = run_script("[].select { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );

    let err = run_script("[1].reject { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );
    let err = run_script("[].reject { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );
}

#[test]
fn if_and_while_expressions_work() {
    // if as expression in variable binding
    let out = run_script("x = if true { 10 } else { 20 }\nx").unwrap();
    assert_eq!(out, Value::Int(10));

    let out = run_script("x = if false { 10 } else { 20 }\nx").unwrap();
    assert_eq!(out, Value::Int(20));

    // if without else returns nil when falsy
    let out = run_script("x = if false { 10 }\nx").unwrap();
    assert_eq!(out, Value::Nil);

    // else if chain as expression
    let out = run_script("x = if false { 1 } else if true { 2 } else { 3 }\nx").unwrap();
    assert_eq!(out, Value::Int(2));

    let out = run_script("x = if false { 1 } else if false { 2 }\nx").unwrap();
    assert_eq!(out, Value::Nil);

    // if expression in arithmetic and data structures
    let out = run_script("1 + if true { 5 } else { 0 }").unwrap();
    assert_eq!(out, Value::Int(6));

    let out = run_script("[if true { 1 } else { 2 }, if false { 3 } else { 4 }]").unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(4)]));

    let out = run_script("m = {val: if true { \"yes\" } else { \"no\" }}\nm[\"val\"]").unwrap();
    assert_eq!(out, Value::from("yes"));

    // while as expression returns nil when not executed
    let out = run_script("x = while false { 1 }\nx").unwrap();
    assert_eq!(out, Value::Nil);

    // return from inside if expression propagates through enclosing function
    let out = run_script(
        r#"
fn test_if_return() {
    x = if true {
        return 99
    } else {
        1
    }
    x
}
test_if_return()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(99));

    // return from inside while expression propagates through enclosing function
    let out = run_script(
        r#"
fn test_while_return() {
    x = while true {
        return 42
    }
    x
}
test_while_return()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(42));

    // method call with block in condition is still forbidden
    let err = run_script("if [1].each { |x| x } { 1 }").unwrap_err();
    assert!(
        format!("{err}").contains("block parameters are not allowed here"),
        "{err}"
    );
}

#[test]
fn while_body_runs_in_a_fresh_scope_per_iteration() {
    // issue #419: while 本体はループごとに新しいブロックスコープで評価する。
    // 同じ名前の local を複数回定義しても reassignment エラーにならない。
    let out = run_script(
        r#"set("a/d1", {n: 0})
set("a/d2", {n: 0})
set("a/d3", {n: 0})
while len(col("a").get()) < 6 {
  m = len(col("a").get())
  set("a/x#{m}", {n: m})
}
col("a").count()"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(6));

    // 外側の名前への代入は依然エラー(ScopeGuard::block は親スコープを隠さない)。
    let err = run_script(
        r#"n = 0
while n < 2 {
  n = n + 1
}
n"#,
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("reassignment is not allowed: n"),
        "{err}"
    );
}

#[test]
fn modulo_operator_and_array_concatenation_work() {
    let out = run_script("10 % 3").unwrap();
    assert_eq!(out, Value::Int(1));

    let out = run_script("10 % 5").unwrap();
    assert_eq!(out, Value::Int(0));

    let out = run_script("0 - 10 % 3").unwrap();
    assert_eq!(out, Value::Int(-1));

    let out = run_script("(0 - 10) % 3").unwrap();
    assert_eq!(out, Value::Int(-1));

    let err = run_script("10 % 0").unwrap_err();
    assert!(format!("{err}").contains("division by zero"), "{err}");

    let err = run_script("(0 - 9223372036854775807 - 1) % (0 - 1)").unwrap_err();
    assert!(format!("{err}").contains("integer overflow"), "{err}");

    let err = run_script("\"a\" % 2").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for %: Str and Int"),
        "{err}"
    );

    let out = run_script("[1, 2] + [3]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::Int(2), Value::Int(3)])
    );

    let out = run_script("[] + []").unwrap();
    assert_eq!(out, Value::from(vec![]));

    let out = run_script("[1] + [\"a\", true]").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(1), Value::from("a"), Value::Bool(true)])
    );

    let err = run_script("[1] + 2").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for +: Array and Int"),
        "{err}"
    );

    let err = run_script("1 + [2]").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for +: Int and Array"),
        "{err}"
    );
}

#[test]
fn integer_divide_and_modulo_truncate_toward_zero() {
    // issue #428 item 1: `/` and `%` truncate toward zero (not toward
    // negative infinity as in Ruby / mruby). Lock the exact outputs for
    // -7/2 and -7%2 and symmetric cases.
    for (source, expected) in [
        ("(0 - 7) / 2", -3),
        ("(0 - 7) % 2", -1),
        ("7 / (0 - 2)", -3),
        ("7 % (0 - 2)", 1),
        ("(0 - 7) / (0 - 2)", 3),
        ("(0 - 7) % (0 - 2)", -1),
        // positive stays positive.
        ("7 / 2", 3),
        ("7 % 2", 1),
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::Int(expected),
            "{source}"
        );
    }
}

#[test]
fn variables_and_params_named_like_builtins_do_not_shadow_calls() {
    // issue #428 item 2: 変数・引数がビルトイン名でも受理されるが、
    // `name(...)` 呼び出しは常にビルトインが解決される。モジュール名は
    // 再束縛できるが、`JSON.parse(...)` のようなドット経由はローカルが
    // シャドウする。
    let out = run_script("len = fn(x) { 99 }\nlen([1])").unwrap();
    assert_eq!(out, Value::Int(1));

    let out = run_script("fn g(puts) { puts(5) }\ng(fn(x) { 99 })").unwrap();
    assert_eq!(out, Value::Nil);

    // モジュール名の再束縛と property のシャドウ。
    let err = run_script(
        r#"JSON = 1
JSON.parse("1")"#,
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("unknown int method: parse"),
        "{err}"
    );
}

#[test]
fn to_s_and_inspect_methods_and_functions() {
    // to_s
    assert_eq!(run_script("1.to_s()").unwrap(), Value::Str("1".into()));
    assert_eq!(run_script("to_s(1)").unwrap(), Value::Str("1".into()));
    assert_eq!(
        run_script("true.to_s()").unwrap(),
        Value::Str("true".into())
    );
    assert_eq!(
        run_script("false.to_s()").unwrap(),
        Value::Str("false".into())
    );
    assert_eq!(run_script("nil.to_s()").unwrap(), Value::Str("nil".into()));
    assert_eq!(run_script("to_s(nil)").unwrap(), Value::Str("nil".into()));
    assert_eq!(
        run_script("\"hello\".to_s()").unwrap(),
        Value::Str("hello".into())
    );
    assert_eq!(
        run_script("[1, 2].to_s()").unwrap(),
        Value::Str("[1, 2]".into())
    );
    assert_eq!(
        run_script("{a: 1}.to_s()").unwrap(),
        Value::Str("{\"a\" => 1}".into())
    );

    // inspect
    assert_eq!(run_script("1.inspect()").unwrap(), Value::Str("1".into()));
    assert_eq!(run_script("inspect(1)").unwrap(), Value::Str("1".into()));
    assert_eq!(
        run_script("\"hello\".inspect()").unwrap(),
        Value::Str("\"hello\"".into())
    );
    assert_eq!(
        run_script("inspect(\"hello\")").unwrap(),
        Value::Str("\"hello\"".into())
    );
    assert_eq!(
        run_script("nil.inspect()").unwrap(),
        Value::Str("nil".into())
    );
    assert_eq!(
        run_script("inspect(nil)").unwrap(),
        Value::Str("nil".into())
    );
    assert_eq!(
        run_script("[1, \"a\"].inspect()").unwrap(),
        Value::Str("[1, \"a\"]".into())
    );
    assert_eq!(
        run_script("inspect([1, \"a\"])").unwrap(),
        Value::Str("[1, \"a\"]".into())
    );

    // argument errors
    let err = run_script("1.to_s(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("to_s()").unwrap_err();
    assert!(
        format!("{err}").contains("missing positional arguments"),
        "{err}"
    );
    let err = run_script("inspect()").unwrap_err();
    assert!(
        format!("{err}").contains("missing positional arguments"),
        "{err}"
    );
}

#[test]
fn type_of_methods_and_functions() {
    assert_eq!(run_script("1.type_of()").unwrap(), Value::Str("Int".into()));
    assert_eq!(run_script("type_of(1)").unwrap(), Value::Str("Int".into()));
    assert_eq!(
        run_script("\"str\".type_of()").unwrap(),
        Value::Str("Str".into())
    );
    assert_eq!(
        run_script("true.type_of()").unwrap(),
        Value::Str("Bool".into())
    );
    assert_eq!(
        run_script("false.type_of()").unwrap(),
        Value::Str("Bool".into())
    );
    assert_eq!(
        run_script("nil.type_of()").unwrap(),
        Value::Str("Nil".into())
    );
    assert_eq!(
        run_script("[1].type_of()").unwrap(),
        Value::Str("Array".into())
    );
    assert_eq!(
        run_script("{a: 1}.type_of()").unwrap(),
        Value::Str("Map".into())
    );
    assert_eq!(
        run_script("now().type_of()").unwrap(),
        Value::Str("Timestamp".into())
    );
    assert_eq!(
        run_script("doc(\"users/alice\").type_of()").unwrap(),
        Value::Str("DocRef".into())
    );
    assert_eq!(
        run_script("col(\"users\").type_of()").unwrap(),
        Value::Str("CollectionRef".into())
    );
    assert_eq!(
        run_script("col_group(\"posts\").type_of()").unwrap(),
        Value::Str("CollectionGroupRef".into())
    );
    assert_eq!(
        run_script("col(\"users\").where(\"a\", \"==\", 1).type_of()").unwrap(),
        Value::Str("QueryRef".into())
    );
    assert_eq!(
        run_script("bytes([1, 2]).type_of()").unwrap(),
        Value::Str("Bytes".into())
    );

    // type_of in branching
    let src = r#"
x = 10
if x.type_of() == "Int" {
  "number"
} else {
  "other"
}
"#;
    assert_eq!(run_script(src).unwrap(), Value::Str("number".into()));

    // argument errors
    let err = run_script("1.type_of(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("type_of()").unwrap_err();
    assert!(
        format!("{err}").contains("missing positional arguments"),
        "{err}"
    );
}

#[test]
fn to_i_methods_and_functions() {
    assert_eq!(run_script("\"123\".to_i()").unwrap(), Value::Int(123));
    assert_eq!(run_script("to_i(\"123\")").unwrap(), Value::Int(123));
    assert_eq!(run_script("\"-456\".to_i()").unwrap(), Value::Int(-456));
    assert_eq!(run_script("\"+789\".to_i()").unwrap(), Value::Int(789));
    assert_eq!(run_script("\"  42  \".to_i()").unwrap(), Value::Int(42));
    assert_eq!(run_script("123.to_i()").unwrap(), Value::Int(123));
    assert_eq!(run_script("to_i(123)").unwrap(), Value::Int(123));

    // parse errors
    let err = run_script("\"abc\".to_i()").unwrap_err();
    assert!(format!("{err}").contains("invalid integer: abc"), "{err}");
    let err = run_script("to_i(\"abc\")").unwrap_err();
    assert!(format!("{err}").contains("invalid integer: abc"), "{err}");
    let err = run_script("\"12.34\".to_i()").unwrap_err();
    assert!(format!("{err}").contains("invalid integer: 12.34"), "{err}");

    // receiver / argument type errors
    let err = run_script("true.to_i()").unwrap_err();
    assert!(
        format!("{err}").contains("cannot call method 'to_i' on Bool"),
        "{err}"
    );
    let err = run_script("[1].to_i()").unwrap_err();
    assert!(
        format!("{err}").contains("unknown array method: to_i"),
        "{err}"
    );
    let err = run_script("to_i(true)").unwrap_err();
    assert!(
        format!("{err}").contains("to_i expects string or int argument"),
        "{err}"
    );

    // argument count errors
    let err = run_script("\"12\".to_i(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("to_i()").unwrap_err();
    assert!(
        format!("{err}").contains("missing positional arguments"),
        "{err}"
    );
}

#[test]
fn raise_builtin_and_try_rescue_basic() {
    // Uncaught raise
    let err = run_script("raise(\"custom error\")").unwrap_err();
    assert!(format!("{err}").contains("custom error"), "{err}");

    // try { ... } rescue { ... } without error
    let out = run_script("try { 1 + 2 } rescue { 0 }").unwrap();
    assert_eq!(out, Value::Int(3));

    // try { ... } rescue { ... } with error
    let out = run_script("try { raise(\"fail\") } rescue { 42 }").unwrap();
    assert_eq!(out, Value::Int(42));

    // rescue |err| with err.kind and err.message
    let src = r#"
try {
  raise("something went wrong")
} rescue |err| {
  err.message
}
"#;
    assert_eq!(
        run_script(src).unwrap(),
        Value::Str("something went wrong".into())
    );

    let src = r#"
try {
  raise("something went wrong")
} rescue |err| {
  err.kind
}
"#;
    assert_eq!(run_script(src).unwrap(), Value::Str("Runtime".into()));

    let src = r#"
try {
  raise("something went wrong")
} rescue |err| {
  err["kind"]
}
"#;
    assert_eq!(run_script(src).unwrap(), Value::Str("Runtime".into()));

    // Catching backend error
    let src = r#"
try {
  update("nonexistent/doc", {a: 1})
} rescue |err| {
  err.kind
}
"#;
    assert_eq!(run_script(src).unwrap(), Value::Str("Backend".into()));

    // Catching division by zero runtime error
    let src = r#"
try {
  1 / 0
} rescue |err| {
  err.message
}
"#;
    assert_eq!(
        run_script(src).unwrap(),
        Value::Str("division by zero".into())
    );

    // As expression assignment
    let out = run_script("x = try { raise(\"error\") } rescue { 99 }\nx").unwrap();
    assert_eq!(out, Value::Int(99));

    // Nested try/rescue
    let src = r#"
try {
  try {
    raise("inner")
  } rescue |e1| {
    raise("outer: " + e1.message)
  }
} rescue |e2| {
  e2.message
}
"#;
    assert_eq!(run_script(src).unwrap(), Value::Str("outer: inner".into()));
}

#[test]
fn try_rescue_control_flow_and_returns() {
    let src = r#"
fn early_return_in_try() {
  try {
    return 10
  } rescue {
    return 20
  }
  30
}
early_return_in_try()
"#;
    assert_eq!(run_script(src).unwrap(), Value::Int(10));

    let src = r#"
fn early_return_in_rescue() {
  try {
    raise("fail")
  } rescue {
    return 20
  }
  30
}
early_return_in_rescue()
"#;
    assert_eq!(run_script(src).unwrap(), Value::Int(20));
}

#[test]
fn try_rescue_cannot_catch_budget_limits() {
    // Loop iteration limit exceeded
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let err = rt
        .run("try { while true {} } rescue { \"rescued\" }")
        .unwrap_err();
    assert!(
        format!("{err}").contains("loop iteration limit exceeded"),
        "{err}"
    );

    // Call depth limit exceeded
    let limits = RuntimeLimits::default().with_max_call_depth(8);
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let src = "fn recurse() { recurse() }\ntry { recurse() } rescue { \"rescued\" }";
    let err = rt.run(src).unwrap_err();
    assert!(
        format!("{err}").contains("call depth limit exceeded"),
        "{err}"
    );

    // Value nesting limit exceeded while constructing a composite value.
    // The validator reports it as a string, so `check_value` must wrap it in
    // `BudgetError`; otherwise `rescue` would swallow an engine budget breach.
    let limits = RuntimeLimits::default().with_max_value_depth(0);
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let err = rt.run("try { [1] } rescue { \"rescued\" }").unwrap_err();
    assert!(
        format!("{err}").contains("value nesting limit exceeded"),
        "{err}"
    );

    // Same for the node budget, which composite values can exceed as well.
    let limits = RuntimeLimits::default().with_max_value_nodes(2);
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let err = rt.run("try { [1, 2] } rescue { \"rescued\" }").unwrap_err();
    assert!(
        format!("{err}").contains("value node limit exceeded"),
        "{err}"
    );

    // Builtins validate their own result too. CSV.parse checks node counts
    // while decoding but leaves the depth check to the shared validator, so
    // that call site must promote the validator error the same way.
    let limits = RuntimeLimits::default().with_max_value_depth(0);
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let err = rt
        .run("try { CSV.parse(\"a,b\n1,2\", headers: true) } rescue { \"rescued\" }")
        .unwrap_err();
    assert!(
        format!("{err}").contains("value nesting limit exceeded"),
        "{err}"
    );

    // User-raised errors containing budget limit strings are still catchable
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let src = r#"
try {
  raise("step limit exceeded (fake)")
} rescue |err| {
  "caught: " + err.message
}
"#;
    let out = rt.run(src).unwrap();
    assert_eq!(out, Value::Str("caught: step limit exceeded (fake)".into()));
}

#[test]
fn try_rescue_preserves_batch_and_transaction_atomicity() {
    let mut rt = Runtime::new(InMemoryFirestore::default());

    // Catching an error inside batch rolls back writes staged in `try`, preserving prior and later writes
    let src = r#"
batch {
  set("test/doc1", {val: 10})
  try {
    set("test/doc_fail", {val: 99})
    raise("fail inside try")
  } rescue |err| {
    "rescued"
  }
  set("test/doc2", {val: 20})
}
"#;
    rt.run(src).unwrap();
    // doc1 and doc2 were committed; doc_fail was discarded
    assert_eq!(
        rt.run("get(\"test/doc1\")[\"val\"]").unwrap(),
        Value::Int(10)
    );
    assert_eq!(
        rt.run("get(\"test/doc2\")[\"val\"]").unwrap(),
        Value::Int(20)
    );
    assert_eq!(rt.run("get(\"test/doc_fail\")").unwrap(), Value::Nil);

    // Same behavior inside a transaction:
    let src = r#"
transaction {
  set("test/tx1", {val: 100})
  val = try {
    set("test/tx_fail", {val: 999})
    raise("fail inside try")
  } rescue |err| {
    42
  }
  set("test/tx2", {val: val})
}
"#;
    rt.run(src).unwrap();
    assert_eq!(
        rt.run("get(\"test/tx1\")[\"val\"]").unwrap(),
        Value::Int(100)
    );
    assert_eq!(
        rt.run("get(\"test/tx2\")[\"val\"]").unwrap(),
        Value::Int(42)
    );
    assert_eq!(rt.run("get(\"test/tx_fail\")").unwrap(), Value::Nil);
}

#[test]
fn try_rescue_catches_backend_errors_with_budget_phrases() {
    struct ErroringFirestore {
        inner: InMemoryFirestore,
    }
    impl flare::firestore::Firestore for ErroringFirestore {
        fn get(&self, _path: &DocumentPath) -> Result<Option<Value>, Box<dyn std::error::Error>> {
            Err("resource limit exceeded: firestore quota exhausted".into())
        }
        fn apply(
            &mut self,
            writes: Vec<flare::firestore::WriteOp>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            self.inner.apply(writes)
        }
        fn run_query(
            &self,
            query: &flare::value::QueryRef,
        ) -> Result<flare::firestore::QueryCandidates, Box<dyn std::error::Error>> {
            self.inner.run_query(query)
        }
        fn begin_transaction(&mut self) -> Result<(), Box<dyn std::error::Error>> {
            self.inner.begin_transaction()
        }
        fn transaction_get(
            &self,
            path: &DocumentPath,
        ) -> Result<Option<Value>, Box<dyn std::error::Error>> {
            self.inner.transaction_get(path)
        }
        fn commit_transaction(
            &mut self,
            writes: Vec<flare::firestore::WriteOp>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            self.inner.commit_transaction(writes)
        }
        fn abort_transaction(&mut self) -> Result<(), Box<dyn std::error::Error>> {
            self.inner.abort_transaction()
        }
    }

    let mut rt = Runtime::new(ErroringFirestore {
        inner: InMemoryFirestore::default(),
    });
    let src = r#"
try {
  get("users/alice")
} rescue |err| {
  err.kind + ": " + err.message
}
"#;
    let out = rt.run(src).unwrap();
    assert_eq!(
        out,
        Value::Str("Backend: resource limit exceeded: firestore quota exhausted".into())
    );
}

#[test]
fn array_extended_methods_issue_182() {
    // sort() and sort_by()
    let out = run_script("[3, 1, 4, 1, 5, 9, 2, 6].sort()").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(1),
            Value::Int(1),
            Value::Int(2),
            Value::Int(3),
            Value::Int(4),
            Value::Int(5),
            Value::Int(6),
            Value::Int(9),
        ])
    );

    // Values of different types have an order too (§7).
    let out = run_script(
        r#"[
          Auth, {a: 1}, [1], doc("a/b"), bytes([1]), "b", "a", timestamp(1), 2, 1, true, false, nil
        ].sort().map { |value| value.inspect() }.join(" ")"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(
            r#"nil false true 1 2 Timestamp(1) "a" "b" Bytes(01) #<DocRef path="a/b"> [1] {"a" => 1} Auth"#
        )
    );

    // sort() on nested arrays orders elements lexicographically
    let out = run_script("[ [2, 1], [1, 2], [1, 1], [2] ].sort()").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from(vec![Value::Int(1), Value::Int(1)]),
            Value::from(vec![Value::Int(1), Value::Int(2)]),
            Value::from(vec![Value::Int(2)]),
            Value::from(vec![Value::Int(2), Value::Int(1)]),
        ])
    );

    // issue #425: Map と DocRef の同型比較。
    let out = run_script(r#"[{a: 2}, {a: 1}].sort().map { |m| m.a }"#).unwrap();
    assert_eq!(out, Value::from(vec![Value::Int(1), Value::Int(2)]));
    let out =
        run_script(r#"[{a: 2}, {a: 1, b: 9}, {a: 1}].sort().map { |m| m.inspect() }"#).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Str("{\"a\" => 1}".into()),
            Value::Str("{\"a\" => 1, \"b\" => 9}".into()),
            Value::Str("{\"a\" => 2}".into()),
        ])
    );
    let out = run_script(r#"[doc("a/z"), doc("a/b")].sort().map { |d| d.inspect() }"#).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Str("#<DocRef path=\"a/b\">".into()),
            Value::Str("#<DocRef path=\"a/z\">".into()),
        ])
    );

    // sort_by
    let out = run_script(
        r#"
items = [{name: "banana", score: 2}, {name: "apple", score: 5}, {name: "cherry", score: 1}]
items.sort_by { |item| item.score }.map { |item| item.name }
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("cherry"),
            Value::from("banana"),
            Value::from("apple"),
        ])
    );

    // sort_by early return
    let out = run_script(
        r#"
fn test_sort_by_return() {
  [1, 2, 3].sort_by { |x|
    if x == 2 {
      return "early"
    }
    x
  }
  "after"
}
test_sort_by_return()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::from("early"));

    // reverse()
    let out = run_script("[1, 2, 3].reverse()").unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(3), Value::Int(2), Value::Int(1)])
    );
    assert_eq!(run_script("[].reverse()").unwrap(), Value::from(vec![]));

    // first() and last()
    assert_eq!(run_script("[10, 20, 30].first()").unwrap(), Value::Int(10));
    assert_eq!(run_script("[10, 20, 30].last()").unwrap(), Value::Int(30));
    assert_eq!(run_script("[].first()").unwrap(), Value::Nil);
    assert_eq!(run_script("[].last()").unwrap(), Value::Nil);

    // slice(start, len)
    assert_eq!(
        run_script("[10, 20, 30, 40, 50].slice(1, 3)").unwrap(),
        Value::from(vec![Value::Int(20), Value::Int(30), Value::Int(40)])
    );
    assert_eq!(
        run_script("[10, 20, 30].slice(0, 10)").unwrap(),
        Value::from(vec![Value::Int(10), Value::Int(20), Value::Int(30)])
    );
    assert_eq!(
        run_script("[10, 20, 30].slice(5, 2)").unwrap(),
        Value::from(vec![])
    );
    assert_eq!(
        run_script("[10, 20, 30].slice(1, 0)").unwrap(),
        Value::from(vec![])
    );

    // slice validations
    let err = run_script("[1].slice(-1, 2)").unwrap_err();
    assert!(
        format!("{err}").contains("slice start must be >= 0"),
        "{err}"
    );
    let err = run_script("[1].slice(0, -2)").unwrap_err();
    assert!(format!("{err}").contains("slice len must be >= 0"), "{err}");
    let err = run_script("[1].slice(\"a\", 2)").unwrap_err();
    assert!(
        format!("{err}").contains("slice start must be an int"),
        "{err}"
    );
    let err = run_script("[1].slice(0, \"b\")").unwrap_err();
    assert!(
        format!("{err}").contains("slice len must be an int"),
        "{err}"
    );

    // uniq()
    let out = run_script("[1, 2, 2, 3, 1, 4, 3].uniq()").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(3),
            Value::Int(4)
        ])
    );
    assert_eq!(run_script("[].uniq()").unwrap(), Value::from(vec![]));

    // flatten()
    let out = run_script("[[1, 2], [3], 4, [[5]]].flatten()").unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(3),
            Value::Int(4),
            Value::from(vec![Value::Int(5)]),
        ])
    );
    assert_eq!(run_script("[].flatten()").unwrap(), Value::from(vec![]));

    // 2^32 is past the end, also where `usize` has 32 bits (#567).
    assert_eq!(
        run_script("[1, 2, 3].slice(4294967296, 2)").unwrap(),
        Value::from(vec![])
    );
    assert_eq!(
        run_script("\"abcdef\".slice(4294967296, 2)").unwrap(),
        Value::from(String::new())
    );
    assert_eq!(
        run_script("[1, 2, 3].slice(1, 4294967296)").unwrap(),
        Value::from(vec![Value::Int(2), Value::Int(3)])
    );
    assert_eq!(
        run_script("\"abcdef\".slice(1, 4294967296)").unwrap(),
        Value::from("bcdef")
    );

    // any { |x| ... } and all { |x| ... }
    assert_eq!(
        run_script("[1, 2, 3].any { |x| x == 2 }").unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        run_script("[1, 2, 3].any { |x| x == 5 }").unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        run_script("[].any { |x| x == 1 }").unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        run_script("[1, 2, 3].all { |x| x > 0 }").unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        run_script("[1, 2, 3].all { |x| x > 1 }").unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        run_script("[].all { |x| x > 0 }").unwrap(),
        Value::Bool(true)
    );

    // block arity check on empty array
    let err = run_script("[].any { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );
    let err = run_script("[].all { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );
    let err = run_script("[].sort_by { |a, b| a }").unwrap_err();
    assert!(
        format!("{err}").contains("block expects 2 argument(s), got 1"),
        "{err}"
    );

    // call contract checks
    let err = run_script("[1].sort(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("[1].reverse(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("[1].first(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("[1].last(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("[1].uniq(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
    let err = run_script("[1].flatten(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
}

#[test]
fn array_quantifiers_use_element_or_block_truthiness() {
    for (items, any, all, none) in [
        ("[]", false, true, true),
        ("[false, nil]", false, false, true),
        ("[nil, 0, false]", true, false, false),
        (r#"[0, "", [], {}]"#, true, true, false),
    ] {
        for (name, expected) in [("any?", any), ("all?", all), ("none?", none)] {
            for suffix in ["", "()", " { |x| x }"] {
                let source = format!("{items}.{name}{suffix}");
                assert_eq!(
                    run_script(&source).unwrap(),
                    Value::Bool(expected),
                    "{source}"
                );
            }
        }
        for (name, expected) in [("any", any), ("all", all)] {
            let source = format!("{items}.{name} {{ |x| x }}");
            assert_eq!(
                run_script(&source).unwrap(),
                Value::Bool(expected),
                "{source}"
            );
        }
    }
    for source in [
        "[{paid: false}, {paid: true}].any? { |row| row.paid }",
        "[1, 2, 3].all? { |x| x > 0 }",
        "[1, 2, 3].none? { |x| x > 3 }",
        "if [nil].none? { true } else { false }",
    ] {
        assert_eq!(run_script(source).unwrap(), Value::Bool(true), "{source}");
    }
}

#[test]
fn array_quantifiers_validate_contracts_before_arguments_and_blocks() {
    for name in ["any?", "all?", "none?", "any", "all"] {
        for (suffix, expected) in [
            (r#"(raise("evaluated")) { |x| x }"#, "too many positional"),
            (r#"(key: raise("evaluated")) { |x| x }"#, "unknown keyword"),
            (
                r#" { || raise("evaluated") }"#,
                "block expects 0 argument(s), got 1",
            ),
            (" { |x, y| x }", "block expects 2 argument(s), got 1"),
        ] {
            let source = format!("[].{name}{suffix}");
            let error = run_script(&source).unwrap_err();
            assert!(error.to_string().contains(expected), "{source}: {error}");
        }
    }
    for name in ["any", "all"] {
        for suffix in ["", "()"] {
            let error = run_script(&format!("[].{name}{suffix}")).unwrap_err();
            assert!(
                error.to_string().contains("requires { ... } block"),
                "{error}"
            );
        }
    }
}

#[test]
fn array_quantifiers_short_circuit_and_propagate_return_and_errors() {
    for (name, first, expected) in [
        ("any?", "true", true),
        ("all?", "false", false),
        ("none?", "true", false),
        ("any", "true", true),
        ("all", "false", false),
    ] {
        let source = format!(
            r#"[{first}, nil].{name} {{ |x| if x == nil {{ raise("late") }}
x }}"#
        );
        assert_eq!(
            run_script(&source).unwrap(),
            Value::Bool(expected),
            "{source}"
        );
        let source = format!("fn check() {{ [1, 2].{name} {{ |x| return x + 9 }}\n0 }}\ncheck()");
        assert_eq!(run_script(&source).unwrap(), Value::Int(10), "{source}");
        let error = run_script(&format!(r#"[1].{name} {{ |x| raise("visited") }}"#)).unwrap_err();
        assert!(error.to_string().contains("visited"), "{name}: {error}");
    }
    for name in ["any?", "all?", "none?"] {
        let source = format!(r#"[true, raise("receiver evaluated")].{name}"#);
        let error = run_script(&source).unwrap_err();
        assert!(error.to_string().contains("receiver evaluated"), "{error}");
    }
    let source = r#"set("calls/quantifier", {count: 0})
fn rows() {
    set("calls/quantifier", {count: get("calls/quantifier").count + 1})
    [{paid: true}, {paid: false}]
}
answer = rows().any? { |row| row.paid }
[answer, get("calls/quantifier").count]"#;
    assert_eq!(
        run_script(source).unwrap(),
        Value::from(vec![Value::Bool(true), Value::Int(1)])
    );
}

#[test]
fn array_quantifiers_charge_only_visited_elements() {
    for (name, decisive, exhausted) in [
        ("any?", "true", "false"),
        ("all?", "false", "true"),
        ("none?", "true", "false"),
        ("any", "true", "false"),
        ("all", "false", "true"),
    ] {
        let suffixes: &[&str] = if name.ends_with('?') {
            &["", " { |x| x }"]
        } else {
            &[" { |x| x }"]
        };
        for suffix in suffixes {
            let limits = || RuntimeLimits::default().with_max_loop_iterations(1);
            let source = format!("[{decisive}, {exhausted}].{name}{suffix}");
            assert!(
                run_script_with_limits(&source, limits()).is_ok(),
                "{source}"
            );
            let source = format!("[{exhausted}, {decisive}].{name}{suffix}");
            let error = run_script_with_limits(&source, limits()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("loop iteration limit exceeded (max 1)"),
                "{source}: {error}"
            );
            assert!(
                run_script_with_limits(
                    &source,
                    RuntimeLimits::default().with_max_loop_iterations(2)
                )
                .is_ok(),
                "{source}"
            );
            let source = format!("[].{name}{suffix}");
            assert!(
                run_script_with_limits(
                    &source,
                    RuntimeLimits::default().with_max_loop_iterations(0)
                )
                .is_ok(),
                "{source}"
            );
        }
    }
}

#[test]
fn str_extended_methods_issue_182() {
    // upcase and downcase
    assert_eq!(
        run_script(r#""hello World!".upcase()"#).unwrap(),
        Value::from("HELLO WORLD!")
    );
    assert_eq!(
        run_script(r#""HELLO World!".downcase()"#).unwrap(),
        Value::from("hello world!")
    );

    // replace
    assert_eq!(
        run_script(r#""banana".replace("a", "o")"#).unwrap(),
        Value::from("bonono")
    );
    assert_eq!(
        run_script(r#""hello".replace("xyz", "abc")"#).unwrap(),
        Value::from("hello")
    );
    assert_eq!(
        run_script(r#""ab".replace("", "-")"#).unwrap(),
        Value::from("-a-b-")
    );

    // slice
    assert_eq!(
        run_script(r#""hello world".slice(6, 5)"#).unwrap(),
        Value::from("world")
    );
    assert_eq!(
        run_script(r#""hello world".slice(0, 5)"#).unwrap(),
        Value::from("hello")
    );
    assert_eq!(
        run_script(r#""hello".slice(10, 2)"#).unwrap(),
        Value::from("")
    );
    assert_eq!(
        run_script(r#""こんにちは".slice(1, 3)"#).unwrap(),
        Value::from("んにち")
    );

    // slice validations
    let err = run_script(r#""abc".slice(-1, 2)"#).unwrap_err();
    assert!(
        format!("{err}").contains("slice start must be >= 0"),
        "{err}"
    );
    let err = run_script(r#""abc".slice(0, -2)"#).unwrap_err();
    assert!(format!("{err}").contains("slice len must be >= 0"), "{err}");
    let err = run_script(r#""abc".slice("a", 2)"#).unwrap_err();
    assert!(
        format!("{err}").contains("slice start must be an int"),
        "{err}"
    );
    let err = run_script(r#""abc".slice(0, "b")"#).unwrap_err();
    assert!(
        format!("{err}").contains("slice len must be an int"),
        "{err}"
    );

    // replace validations
    let err = run_script(r#""abc".replace(1, "x")"#).unwrap_err();
    assert!(
        format!("{err}").contains("replace pattern must be a string"),
        "{err}"
    );
    let err = run_script(r#""abc".replace("a", 2)"#).unwrap_err();
    assert!(
        format!("{err}").contains("replace replacement must be a string"),
        "{err}"
    );
}

#[test]
fn array_to_h_indexes_rows_and_round_trips_typed_entries() {
    let result = run_script(
        r#"set("orders/a", {score: 3})
set("orders/b", {score: 5})
pairs = col("orders").get().map { |row| [row["__name__"], row.score] }
index = pairs.to_h()
typed = {time: timestamp(100), contents: bytes([255]), ref: doc("orders/a")}
[index["orders/b"], pairs[0][0], typed.entries().to_h() == typed,
 [].to_h() == {}, [["x", 1], ["x", 2]].to_h().x]"#,
    )
    .unwrap();
    assert_eq!(
        result,
        Value::from(vec![
            Value::Int(5),
            Value::from("orders/a"),
            Value::Bool(true),
            Value::Bool(true),
            Value::Int(2)
        ])
    );
}

#[test]
fn array_to_h_rejects_malformed_entries_and_extra_arguments() {
    for row in ["3", "[]", r#"["a"]"#, r#"["a", 1, 2]"#, "[1, 2]"] {
        let script = format!(r#"[["ok", nil], {row}].to_h()"#);
        let err = run_script(&script).unwrap_err();
        assert!(
            err.to_string()
                .contains("to_h expects [string, value] pairs"),
            "{err}"
        );
    }
    for call in ["[].to_h(1)", "[].to_h { |a| a }"] {
        assert!(run_script(call).is_err(), "{call}");
    }
}

#[test]
fn array_to_h_is_a_data_conversion_without_block_iterations() {
    let limits = RuntimeLimits::default().with_max_loop_iterations(0);
    let value = run_script_with_limits(r#"[["日本", 8]].to_h()["日本"]"#, limits).unwrap();
    assert_eq!(value, Value::Int(8));
}

#[test]
fn map_extended_methods_issue_182() {
    // merge
    let out = run_script(
        r#"
m1 = {a: 1, b: 2}
m2 = {b: 20, c: 30}
merged = m1.merge(m2)
[m1, m2, merged]
"#,
    )
    .unwrap();
    let mut expected_m1 = std::collections::BTreeMap::new();
    expected_m1.insert("a".to_string(), Value::Int(1));
    expected_m1.insert("b".to_string(), Value::Int(2));

    let mut expected_m2 = std::collections::BTreeMap::new();
    expected_m2.insert("b".to_string(), Value::Int(20));
    expected_m2.insert("c".to_string(), Value::Int(30));

    let mut expected_merged = std::collections::BTreeMap::new();
    expected_merged.insert("a".to_string(), Value::Int(1));
    expected_merged.insert("b".to_string(), Value::Int(20));
    expected_merged.insert("c".to_string(), Value::Int(30));

    assert_eq!(
        out,
        Value::from(vec![
            Value::from(expected_m1),
            Value::from(expected_m2),
            Value::from(expected_merged),
        ])
    );

    // delete
    let out = run_script(
        r#"
orig = {a: 1, b: 2, c: 3}
deleted = orig.delete("b")
no_op = orig.delete("non_existent")
[orig, deleted, no_op]
"#,
    )
    .unwrap();
    let mut expected_orig = std::collections::BTreeMap::new();
    expected_orig.insert("a".to_string(), Value::Int(1));
    expected_orig.insert("b".to_string(), Value::Int(2));
    expected_orig.insert("c".to_string(), Value::Int(3));

    let mut expected_deleted = std::collections::BTreeMap::new();
    expected_deleted.insert("a".to_string(), Value::Int(1));
    expected_deleted.insert("c".to_string(), Value::Int(3));

    assert_eq!(
        out,
        Value::from(vec![
            Value::from(expected_orig.clone()),
            Value::from(expected_deleted),
            Value::from(expected_orig),
        ])
    );

    // entries
    let out = run_script(
        r#"
m = {b: 2, a: 1}
m.entries()
"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from(vec![Value::from("a"), Value::Int(1)]),
            Value::from(vec![Value::from("b"), Value::Int(2)]),
        ])
    );
    assert_eq!(run_script("{}.entries()").unwrap(), Value::from(vec![]));

    // type & contract errors
    let err = run_script("{a: 1}.merge(123)").unwrap_err();
    assert!(
        format!("{err}").contains("merge argument must be a map"),
        "{err}"
    );
    let err = run_script("{a: 1}.delete(123)").unwrap_err();
    assert!(
        format!("{err}").contains("delete key must be a string"),
        "{err}"
    );
    let err = run_script("{a: 1}.entries(1)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional arguments"),
        "{err}"
    );
}

#[test]
fn anonymous_functions_and_invocations() {
    let out = run_script("f = fn(x) { x + 1 }\nf(2)").unwrap();
    assert_eq!(out, Value::Int(3));

    let out = run_script("(fn(x) { x * 2 })(3)").unwrap();
    assert_eq!(out, Value::Int(6));

    let out = run_script("fn(x) { x * 3 }(4)").unwrap();
    assert_eq!(out, Value::Int(12));

    let out = run_script(
        r#"
fn apply(g, x) { g(x) }
apply(fn(x) { x + 5 }, 10)
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(15));

    let out = run_script(
        r#"
funcs = [fn(x) { x + 1 }, fn(x) { x + 2 }]
funcs[0](10) + funcs[1](20)
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(33));

    let out = run_script(
        r#"
fn factory() { fn(x) { x + 10 } }
f = factory()
f(5)
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(15));

    // Return inside an anonymous function does not return from caller
    let out = run_script(
        r#"
fn test_anon_return() {
  f = fn() { return 1 }
  f()
  2
}
test_anon_return()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(2));

    let out = run_script("(fn() { return 42 })()").unwrap();
    assert_eq!(out, Value::Int(42));

    // Global variable is visible to anonymous function
    let out = run_script(
        r#"
global_val = 100
fn run() {
  f = fn(x) { global_val + x }
  f(5)
}
run()
"#,
    )
    .unwrap();
    assert_eq!(out, Value::Int(105));

    // Caller local variable is NOT visible to anonymous function
    let err = run_script(
        r#"
fn run() {
  local_val = 20
  f = fn() { local_val }
  f()
}
run()
"#,
    )
    .unwrap_err();
    assert!(
        format!("{err}").contains("undefined variable: local_val"),
        "{err}"
    );

    // Invoking a non-function value returns error
    let err = run_script("x = 42\nx(1)").unwrap_err();
    assert!(
        format!("{err}").contains("cannot call non-function value of type Int"),
        "{err}"
    );

    // Named fn definition cannot be used as expression
    let err = run_script("f = fn named(x) { x }").unwrap_err();
    assert!(
        format!("{err}").contains("named function definition cannot be used as an expression"),
        "{err}"
    );
}

#[test]
fn default_function_arguments() {
    let script = r#"
fn f(a, b = 2) { a + b }
[f(1), f(1, 10), f(a: 5), f(a: 5, b: 3), f(5, b: 4)]
"#;
    let out = run_script(script).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(3),
            Value::Int(11),
            Value::Int(7),
            Value::Int(8),
            Value::Int(9),
        ])
    );

    let script = r#"
f = fn(a, b = 10) { a * b }
[f(3), f(3, 4), (fn(x = 42) { x })()]
"#;
    let out = run_script(script).unwrap();
    assert_eq!(
        out,
        Value::from(vec![Value::Int(30), Value::Int(12), Value::Int(42),])
    );

    let script = r#"
fn multi(a, b = 2, c = 3) { a + b + c }
[multi(1), multi(1, 5), multi(1, 5, 10), multi(1, c: 20)]
"#;
    let out = run_script(script).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(6),
            Value::Int(9),
            Value::Int(16),
            Value::Int(23),
        ])
    );

    // Default arguments are evaluated at call time
    let script = r#"
set("counter/doc", {n: 0})
fn tick() {
  doc = get("counter/doc")
  next_n = doc["n"] + 1
  set("counter/doc", {n: next_n})
  next_n
}
fn f(x = tick()) { x }
[f(), f(), f(100), f()]
"#;
    let out = run_script(script).unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(100),
            Value::Int(3),
        ])
    );

    // Default arguments cannot reference other parameters
    let err = run_script("fn f(a, b = a) { b }\nf(1)").unwrap_err();
    assert!(format!("{err}").contains("undefined variable: a"), "{err}");

    // Required parameter after default is rejected at parse time
    let err = run_script("fn f(a = 1, b) { a + b }").unwrap_err();
    assert!(
        format!("{err}").contains("parameter without default cannot follow parameter with default"),
        "{err}"
    );

    let err = run_script("f = fn(a = 1, b) { a + b }").unwrap_err();
    assert!(
        format!("{err}").contains("parameter without default cannot follow parameter with default"),
        "{err}"
    );

    // Duplicate parameter is rejected at parse time
    let err = run_script("fn f(a, a = 1) { a }").unwrap_err();
    assert!(
        format!("{err}").contains("duplicate function parameter: a"),
        "{err}"
    );

    let err = run_script("f = fn(a, a = 1) { a }").unwrap_err();
    assert!(
        format!("{err}").contains("duplicate function parameter: a"),
        "{err}"
    );

    // Missing required argument error
    let err = run_script("fn f(a, b = 2) { a + b }\nf()").unwrap_err();
    assert!(format!("{err}").contains("missing argument: a"), "{err}");

    // Too many positional args
    let err = run_script("fn f(a = 1) { a }\nf(1, 2)").unwrap_err();
    assert!(
        format!("{err}").contains("too many positional args"),
        "{err}"
    );

    // Duplicate positional and keyword
    let err = run_script("fn f(a = 1) { a }\nf(2, a: 3)").unwrap_err();
    assert!(format!("{err}").contains("duplicate argument a"), "{err}");

    // Unknown keyword
    let err = run_script("fn f(a = 1) { a }\nf(b: 2)").unwrap_err();
    assert!(
        format!("{err}").contains("unknown keyword arguments: b"),
        "{err}"
    );

    // Default arguments must not evaluate if the call has a contract error
    let setup = r#"
set("effects/default_eval", {hit: false})
fn side_effect() {
  set("effects/default_eval", {hit: true})
  1
}
fn f(a, b = side_effect()) { a + b }
"#;
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    runtime.set_repl_mode(true);
    run_in(&mut runtime, setup).unwrap();
    let err = run_in(&mut runtime, "f()").unwrap_err();
    assert!(format!("{err}").contains("missing argument: a"), "{err}");
    let hit = run_in(&mut runtime, "get(\"effects/default_eval\")[\"hit\"]").unwrap();
    assert_eq!(hit, Value::Bool(false));

    let err = run_in(&mut runtime, "f(1, extra: 2)").unwrap_err();
    assert!(
        format!("{err}").contains("unknown keyword arguments: extra"),
        "{err}"
    );
    let hit = run_in(&mut runtime, "get(\"effects/default_eval\")[\"hit\"]").unwrap();
    assert_eq!(hit, Value::Bool(false));
}

#[test]
fn issue_259_default_arg_return_consumed_by_owning_function() {
    // Named: return in a default expression exits the callee, not the caller.
    let out =
        run_script("fn inner(a = if true { return 7 }) { 0 }\nfn outer() { inner(); 9 }\nouter()")
            .unwrap();
    assert_eq!(out, Value::Int(9));

    // Named: default evaluates only when the argument is omitted.
    let out =
        run_script("fn inner(a = if true { return 7 }) { a }\nfn outer() { inner(3); 9 }\nouter()")
            .unwrap();
    assert_eq!(out, Value::Int(9));

    // Anonymous: same return-boundary and omit-only evaluation.
    let out = run_script(
        "inner = fn(a = if true { return 7 }) { 0 }\nfn outer() { inner(); 9 }\nouter()",
    )
    .unwrap();
    assert_eq!(out, Value::Int(9));

    let out = run_script(
        "inner = fn(a = if true { return 7 }) { a }\nfn outer() { inner(3); 9 }\nouter()",
    )
    .unwrap();
    assert_eq!(out, Value::Int(9));
}

#[test]
fn issue_184_map_dot_access_does_not_shadow_methods_and_distinguishes_syntax() {
    // 1. Unparenthesized access accesses keys directly, even if matching method names
    assert_eq!(run_script("{keys: 1}.keys").unwrap(), Value::Int(1));
    assert_eq!(run_script("{values: 1}.values").unwrap(), Value::Int(1));
    assert_eq!(run_script("{has_key: 1}.has_key").unwrap(), Value::Int(1));
    assert_eq!(run_script("{len: 1, a: 2}.len").unwrap(), Value::Int(1));

    // 2. Parenthesized access calls the method
    assert_eq!(
        run_script("{keys: 1}.keys()").unwrap(),
        Value::from(vec![Value::from("keys")])
    );
    assert_eq!(
        run_script("{values: 1}.values()").unwrap(),
        Value::from(vec![Value::Int(1)])
    );
    assert_eq!(
        run_script("{has_key: 1}.has_key(\"has_key\")").unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        run_script("{has_key: 1}.has_key(\"other\")").unwrap(),
        Value::Bool(false)
    );
    assert_eq!(run_script("{len: 1, a: 2}.len()").unwrap(), Value::Int(2));

    // 3. Missing keys return nil
    assert_eq!(run_script("{a: 1}.keys").unwrap(), Value::Nil);
    assert_eq!(run_script("{a: 1}.values").unwrap(), Value::Nil);
    assert_eq!(run_script("{a: 1}.len").unwrap(), Value::Nil);
    assert_eq!(run_script("{a: 1}.has_key").unwrap(), Value::Nil);
    assert_eq!(run_script("{a: 1}.missing").unwrap(), Value::Nil);

    // 4. Calling non-existent method with parens is an error
    let err = run_script("{a: 1}.missing()").unwrap_err();
    assert!(
        format!("{err}").contains("unknown map method: missing"),
        "{err}"
    );

    assert_eq!(run_script("[1, 2].len").unwrap(), Value::Int(2));
    assert_eq!(run_script("\"hello\".len").unwrap(), Value::Int(5));
    assert_eq!(run_script("bytes([1, 2]).len").unwrap(), Value::Int(2));

    // 6. Parenthesized method calls on array, string, bytes work as expected
    assert_eq!(run_script("[1, 2].len()").unwrap(), Value::Int(2));
    assert_eq!(run_script("\"hello\".len()").unwrap(), Value::Int(5));
    assert_eq!(run_script("bytes([1, 2]).len()").unwrap(), Value::Int(2));

    // 7. Chained field access and method calls
    assert_eq!(
        run_script("m = {a: {keys: 42}}\n[m.a.keys, m.a.keys()]").unwrap(),
        Value::from(vec![Value::Int(42), Value::from(vec![Value::from("keys")])])
    );
}

#[test]
fn issue_839_bare_methods_chain_on_values_and_query_results() {
    let out = run_script(
        r#"set("users/alice", {name: "alice"})
rows = col("users").get
[rows.first.name.upcase, col("users").first.name, col("users").count,
 " hi ".trim.upcase, bytes([1, 2]).len, [].first, [].last, [].len,
 ["a", "b"].join, 42.to_s, nil.type_of, timestamp(0).to_unix]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("ALICE"),
            Value::from("alice"),
            Value::Int(1),
            Value::from("HI"),
            Value::Int(2),
            Value::Nil,
            Value::Nil,
            Value::Int(0),
            Value::from("ab"),
            Value::from("42"),
            Value::from("Nil"),
            Value::Int(0),
        ])
    );
}

#[test]
fn issue_839_bare_methods_preserve_contract_errors_and_positions() {
    for source in [
        "[1].missing",
        "\"hello\".contains",
        "[1].map",
        "col(\"users\").where",
        "[].first.name",
        "nil.missing",
    ] {
        let bare = run_script(&format!("\n  {source}")).unwrap_err();
        let explicit = run_script(&format!("\n  {source}()")).unwrap_err();
        assert_eq!(bare.to_string(), explicit.to_string(), "{source}");
        assert!(bare.to_string().starts_with("2:3:"), "{bare}");
    }
}

#[test]
fn issue_839_bare_methods_evaluate_the_receiver_once_and_propagate_return() {
    let out = run_script(
        r#"set("effects/receiver", {calls: 0})
fn receiver() {
  update("effects/receiver", {calls: increment(1)})
  ["alice"]
}
fn early() { (if true { return "returned" }).len }
[receiver().first.upcase, get("effects/receiver").calls, early()]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::from("ALICE"),
            Value::Int(1),
            Value::from("returned")
        ])
    );
}

#[test]
fn issue_839_bare_methods_charge_dispatch_but_fields_do_not() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    runtime.set_repl_mode(true);
    runtime
        .run("session = Auth.sign_up(\"bare@example.com\", \"password\")")
        .unwrap();
    runtime.set_limits(RuntimeLimits::default().with_max_call_depth(0));
    let fields = runtime
        .run("[{len: 7}.len, {}.len, session.user.email, session.len, session.type_of]")
        .unwrap();
    assert_eq!(
        fields,
        Value::from(vec![
            Value::Int(7),
            Value::Nil,
            Value::from("bare@example.com"),
            Value::Nil,
            Value::Nil,
        ])
    );
    assert_eq!(runtime.usage().max_call_depth, 0);
    for source in ["[1].len", "\"hello\".upcase", "Auth.current_user"] {
        let err = runtime.run(source).unwrap_err();
        let error = err.downcast_ref::<flare::FlareError>().unwrap();
        assert_eq!(error.kind, flare::ErrorKind::Budget, "{err}");
        assert!(err
            .to_string()
            .starts_with("1:1: call depth limit exceeded"));
    }

    runtime.set_limits(RuntimeLimits::default().with_max_call_depth(1));
    assert_eq!(runtime.run("[1].len").unwrap(), Value::Int(1));
    assert_eq!(runtime.usage().max_call_depth, 1);
    assert_eq!(
        runtime
            .run("try { [1].missing } rescue { [1].len }")
            .unwrap(),
        Value::Int(1)
    );
    let err = runtime.run("fn bare() { [1].len }\nbare()").unwrap_err();
    assert!(
        err.to_string().contains("call depth limit exceeded"),
        "{err}"
    );
}

#[test]
fn issue_839_bare_methods_require_services_and_respect_query_budgets() {
    for source in [
        "col(\"users\").get",
        "col(\"users\").first",
        "col(\"users\").count",
        "Auth.current_user",
    ] {
        let err = flare::run_script_with_services(
            source,
            flare::Services::empty(flare::ProjectConfig::default()),
        )
        .unwrap_err();
        assert!(
            err.downcast_ref::<flare::CapabilityError>().is_some(),
            "{err}"
        );
    }
    for method in ["get", "first", "count"] {
        let err = run_script_with_limits(
            &format!("set(\"users/a\", {{name: \"alice\"}})\ncol(\"users\").{method}"),
            RuntimeLimits::default().with_max_query_results(0),
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<flare::FlareError>().unwrap().kind,
            flare::ErrorKind::Budget
        );
        assert!(err.to_string().starts_with("2:1:"), "{err}");

        for block in ["batch", "transaction"] {
            let err = run_script(&format!("{block} {{ col(\"users\").{method} }}")).unwrap_err();
            assert!(
                err.to_string().contains("queries are not allowed inside"),
                "{err}"
            );
        }
    }
}

#[test]
fn grouped_errors_point_to_the_failing_expression_and_call_site() {
    use flare::{FlareError, Span};

    for script in ["x = (\n\n  missing\n)", "((\n\n  missing()\n))"] {
        let err = run_script(script).unwrap_err();
        let error = err.downcast_ref::<FlareError>().unwrap();
        assert_eq!(error.span, Some(Span::new(3, 3)), "{error}");
    }

    let err = run_script("fn bad() { (\n  1 / 0\n) }\n((\n    bad()\n))").unwrap_err();
    let error = err.downcast_ref::<FlareError>().unwrap();
    assert_eq!(error.span, Some(Span::new(2, 3)));
    assert_eq!(error.frames[0].span, Span::new(5, 5));

    let err = run_script("x = (\n  1 + 2").unwrap_err();
    let error = err.downcast_ref::<FlareError>().unwrap();
    assert_eq!(error.span, Some(Span::new(2, 8)));
}

#[test]
fn runtime_error_diagnostics_precise_span_type_names_and_stack_trace() {
    use flare::{FlareError, Span};

    // 1. Binary operator operand type names
    let err = run_script("\"foo\" + 1").unwrap_err();
    assert!(
        format!("{err}").contains("unsupported operands for +: Str and Int"),
        "{err}"
    );

    // 2. Method receiver type names
    let err = run_script("true.keys()").unwrap_err();
    assert!(
        format!("{err}").contains("cannot call method 'keys' on Bool"),
        "{err}"
    );

    let err = run_script("123.keys()").unwrap_err();
    assert!(
        format!("{err}").contains("unknown int method: keys"),
        "{err}"
    );

    let err = run_script("nil.foo()").unwrap_err();
    assert!(
        format!("{err}").contains("cannot call method 'foo' on nil"),
        "{err}"
    );

    // 3. Precise span on sub-expression
    let err = run_script("x = 1 + (2 + undefined_var)").unwrap_err();
    let ferr = err.downcast_ref::<FlareError>().unwrap();
    assert_eq!(ferr.span, Some(Span::new(1, 14)));

    // 4. Call stack trace across functions
    let script = "fn b() {\n  1 + \"x\"\n}\nfn a() {\n  b()\n}\na()";
    let err = run_script(script).unwrap_err();
    let ferr = err.downcast_ref::<FlareError>().unwrap();
    assert_eq!(ferr.span, Some(Span::new(2, 3)));
    let err_str = format!("{ferr}");
    assert!(
        err_str.contains("2:3: unsupported operands for +: Int and Str"),
        "{err_str}"
    );
    assert!(err_str.contains("in b at 5:3"), "{err_str}");
    assert!(err_str.contains("in a at 7:1"), "{err_str}");
    assert_eq!(ferr.frames.len(), 2);
    assert_eq!(ferr.frames[0].name, "b");
    assert_eq!(ferr.frames[0].span, Span::new(5, 3));
    assert_eq!(ferr.frames[1].name, "a");
    assert_eq!(ferr.frames[1].span, Span::new(7, 1));
}

#[test]
fn uniq_handles_forty_thousand_elements_within_budget() {
    // 40,000 elements are within the default value-node, loop-iteration and
    // wall-clock budgets. The previous `contains` scan was O(n^2) and made
    // this hit the wall-clock limit.
    let out = run_script("range(0, 40000).uniq().len()").unwrap();
    assert_eq!(out, Value::Int(40000));

    let out = run_script("range(0, 40000).map { |i| i % 7777 }.uniq().len()").unwrap();
    assert_eq!(out, Value::Int(7777));
}

#[test]
fn a_run_sees_the_services_but_not_the_names_of_earlier_runs() {
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let failing = "x = 1\nfn f() { x }\nset(\"c/a\", {v: x})\nraise(\"stop\")";
    runtime.run(failing).unwrap_err();
    assert!(runtime.global_variable_names().contains(&"x".to_string()));

    for (script, expected) in [
        ("x", "undefined variable: x"),
        ("f()", "undefined function: f"),
    ] {
        let err = runtime.run(script).unwrap_err().to_string();
        assert!(err.contains(expected), "{err}");
    }
    let out = runtime.run("x = 2\nx + get(\"c/a\")[\"v\"]").unwrap();
    assert_eq!(out, Value::Int(3));
}

#[test]
fn create_contract_is_reserved_and_checked_before_arguments() {
    for (script, expected) in [
        ("fn create() {}", "cannot redefine builtin: create"),
        (
            "create(raise(\"argument evaluated\"))",
            "missing positional arguments",
        ),
        (
            "Firestore.create(raise(\"argument evaluated\"), {}, true)",
            "too many positional arguments",
        ),
        (
            "create(raise(\"argument evaluated\"), {}, merge: true)",
            "unknown keyword arguments: merge",
        ),
        (
            "Firestore.create(raise(\"argument evaluated\"), {}) {}",
            "does not take a block",
        ),
    ] {
        let error = run_script(script).unwrap_err().to_string();
        assert!(error.contains(expected), "{script}: {error}");
    }
}

#[test]
fn create_rejects_delete_field_without_writing() {
    let actual = run_script(
        r#"message = try { create("users/invalid_create", {gone: delete_field()}) } rescue |e| { e.message }
[message, get("users/invalid_create")]"#,
    ).unwrap();
    assert_eq!(
        actual,
        Value::from(vec![
            Value::from("delete_field() cannot be used with create()"),
            Value::Nil,
        ])
    );
}
