use flare::runtime::Runtime;
use flare::{
    run_script, run_script_with_limits, ErrorKind, FlareError, InMemoryFirestore, RuntimeLimits,
    Value,
};

#[test]
fn extrema_handle_empty_singleton_and_duplicate_values() {
    for (source, expected) in [
        ("[].min", "nil"),
        ("[].max()", "nil"),
        ("[].minmax", "[nil, nil]"),
        ("[7].min", "7"),
        ("[7].max", "7"),
        ("[7].minmax()", "[7, 7]"),
        ("[4, -2, 4, 0, -2].min", "-2"),
        ("[4, -2, 4, 0, -2].max", "4"),
        ("[4, -2, 4, 0, -2].minmax", "[-2, 4]"),
    ] {
        assert_eq!(run_script(source).unwrap(), run_script(expected).unwrap());
    }
}

#[test]
fn extrema_use_sort_total_order_for_mixed_and_nested_values() {
    for values in [
        r#"[{a: 1}, [2], "東京", bytes("a"), true, -3, nil, false]"#,
        "[[1, 3], [1], [1, 2], []]",
        "[{b: 0}, {a: 2}, {a: 1}, {}]",
        r#"["東京", "", "a", "東京"]"#,
        r#"[bytes("b"), bytes("a"), bytes("")]"#,
    ] {
        let source = format!(
            "values = {values}\nsorted = values.sort\n[values.min == sorted.first, values.max == sorted.last, values.minmax == [sorted.first, sorted.last], values == {values}]"
        );
        assert_eq!(
            run_script(&source).unwrap(),
            Value::from(vec![Value::Bool(true); 4]),
            "{values}"
        );
    }
}

#[test]
fn extrema_keep_first_values_when_order_compares_equal() {
    for method in ["min", "max"] {
        let source = format!("[col(\"first\"), col(\"last\")].{method} == col(\"first\")");
        assert_eq!(run_script(&source).unwrap(), Value::Bool(true));
    }
    assert_eq!(
        run_script(r#"[col("first"), col("last")].minmax == [col("first"), col("first")]"#)
            .unwrap(),
        Value::Bool(true)
    );
}

#[test]
fn extrema_reject_arguments_keywords_and_blocks_with_positions() {
    for method in ["min", "max", "minmax"] {
        for (suffix, expected) in [
            ("(1)", "too many positional arguments"),
            ("(key: 1)", "unknown keyword"),
            (" { raise(\"not called\") }", "does not take a block"),
            (" { |a, b| a }", "does not take a block"),
        ] {
            let source = format!("\n[].{method}{suffix}");
            let error = run_script(&source).unwrap_err();
            let error = error.downcast_ref::<FlareError>().unwrap();
            assert_eq!(error.kind, ErrorKind::Runtime, "{source}: {error}");
            assert!(error.message.contains(expected), "{source}: {error}");
            assert_eq!(error.span, Some(flare::Span::new(2, 1)));
        }
    }
}

#[test]
fn extrema_do_not_consume_loop_iterations() {
    for method in ["min", "max", "minmax"] {
        let mut runtime = Runtime::with_limits(
            InMemoryFirestore::default(),
            RuntimeLimits::default().with_max_loop_iterations(0),
        );
        runtime.run(&format!("[3, 1, 2].{method}")).unwrap();
        assert_eq!(runtime.usage().loop_iterations, 0);
    }
}

#[test]
fn minmax_checks_amplified_result_size() {
    for (limits, expected) in [
        (
            RuntimeLimits::default().with_max_value_nodes(2),
            "value node limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_value_bytes(4),
            "value byte limit exceeded",
        ),
    ] {
        let error = run_script_with_limits(r#"["abcd"].minmax"#, limits).unwrap_err();
        let error = error.downcast_ref::<FlareError>().unwrap();
        assert_eq!(error.kind, ErrorKind::Budget, "{error}");
        assert!(error.message.contains(expected), "{error}");
    }
    assert_eq!(
        run_script_with_limits(
            r#"["abcd"].minmax"#,
            RuntimeLimits::default()
                .with_max_value_nodes(3)
                .with_max_value_bytes(8)
                .with_max_value_depth(1),
        )
        .unwrap(),
        Value::from(vec![Value::from("abcd"); 2])
    );
}
