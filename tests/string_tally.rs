use std::collections::BTreeMap;

use flare::runtime::Runtime;
use flare::{
    run_script, run_script_with_limits, ErrorKind, FlareError, InMemoryFirestore, RuntimeLimits,
    Value,
};

#[test]
fn tally_counts_strings_and_sorts_map_keys() {
    let expected = Value::from(BTreeMap::from([
        ("".to_string(), Value::Int(2)),
        ("a".to_string(), Value::Int(1)),
        ("東京".to_string(), Value::Int(3)),
    ]));
    for suffix in ["tally", "tally()"] {
        let source = format!(r#"["東京", "", "a", "東京", "", "東京"].{suffix}"#);
        assert_eq!(run_script(&source).unwrap(), expected);
    }
    assert_eq!(
        run_script("[].tally").unwrap(),
        Value::from(BTreeMap::new())
    );
    assert_eq!(
        run_script(r#"["東京", "", "a", "東京"].tally.keys()"#).unwrap(),
        Value::from(vec![Value::from(""), Value::from("a"), Value::from("東京")])
    );
}

#[test]
fn tally_matches_group_by_counts_and_leaves_source_unchanged() {
    assert_eq!(
        run_script(
            r#"
items = ["paid", "new", "paid", "new", "paid"]
counts = items.tally
[counts == items.group_by { |item| item }.transform_values { |group| group.size }, items]
"#,
        )
        .unwrap(),
        Value::from(vec![
            Value::Bool(true),
            Value::from(vec![
                Value::from("paid"),
                Value::from("new"),
                Value::from("paid"),
                Value::from("new"),
                Value::from("paid"),
            ]),
        ])
    );
}

#[test]
fn tally_rejects_non_strings_with_runtime_positions() {
    for value in ["1", "true", "false", "nil", "[]", "{}", r#"bytes("x")"#] {
        let source = format!("\n[\"ok\", {value}].tally");
        let error = run_script(&source).unwrap_err();
        let error = error.downcast_ref::<FlareError>().unwrap();
        assert_eq!(error.kind, ErrorKind::Runtime, "{source}: {error}");
        assert!(error.message.contains("tally expects strings"), "{error}");
        assert_eq!(error.span, Some(flare::Span::new(2, 1)), "{error}");
    }
}

#[test]
fn tally_rejects_arguments_keywords_and_blocks_even_when_empty() {
    for (source, expected) in [
        ("[].tally(1)", "too many positional arguments"),
        ("[].tally(key: 1)", "unknown keyword"),
        (
            "[].tally { raise(\"not called\") }",
            "does not take a block",
        ),
        ("[].tally { |item| item }", "does not take a block"),
    ] {
        let error = run_script(source).unwrap_err();
        assert!(error.to_string().contains(expected), "{source}: {error}");
    }
}

#[test]
fn tally_charges_each_item_once_and_empty_arrays_cost_no_iterations() {
    let mut runtime = Runtime::with_limits(
        InMemoryFirestore::default(),
        RuntimeLimits::default().with_max_loop_iterations(4),
    );
    runtime.run(r#"["a", "a", "b", "a"].tally"#).unwrap();
    assert_eq!(runtime.usage().loop_iterations, 4);
    let error = run_script_with_limits(
        r#"["a", "a", "b", "a"].tally"#,
        RuntimeLimits::default().with_max_loop_iterations(3),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("loop iteration limit exceeded"),
        "{error}"
    );
    assert!(run_script_with_limits(
        "[].tally",
        RuntimeLimits::default().with_max_loop_iterations(0)
    )
    .is_ok());
}

#[test]
fn tally_respects_value_limits_without_charging_repeated_keys() {
    assert!(run_script_with_limits(
        r#"["東京", "東京", ""].tally"#,
        RuntimeLimits::default()
            .with_max_value_nodes(4)
            .with_max_value_bytes(12)
            .with_max_string_bytes(6)
            .with_max_value_depth(1),
    )
    .is_ok());
    for (limits, expected) in [
        (
            RuntimeLimits::default().with_max_value_nodes(1),
            "value node limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_value_bytes(5),
            "value byte limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_string_bytes(5),
            "string size limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_value_depth(0),
            "value nesting limit exceeded",
        ),
    ] {
        let error = run_script_with_limits(r#"["東京"].tally"#, limits).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}
