use flare::{run_script, run_script_with_limits, ErrorKind, FlareError, RuntimeLimits, Value};

#[test]
fn flat_map_expands_one_level_and_preserves_order_and_input() {
    let source = r#"
rows = [[1, [2]], [], nil, false, {a: 3}, "x", 0, [1]]
result = rows.flat_map { |row| row }
result == [1, [2], nil, false, {a: 3}, "x", 0, 1] &&
  rows == [[1, [2]], [], nil, false, {a: 3}, "x", 0, [1]]
"#;
    assert_eq!(run_script(source).unwrap(), Value::Bool(true));
    assert_eq!(
        run_script(
            r#"
set("calls/a", {n: 0})
result = [1, 2, 3].flat_map { |n|
  update("calls/a", {n: increment(1)})
  [n, get("calls/a").n]
}
result == [1, 1, 2, 2, 3, 3] && get("calls/a").n == 3
"#
        )
        .unwrap(),
        Value::Bool(true)
    );
}

#[test]
fn flat_map_checks_call_contract_even_on_empty_input() {
    for (source, expected) in [
        ("[].flat_map()", "requires"),
        ("[].flat_map { true }", "block expects"),
        ("[].flat_map { |a, b| a }", "block expects"),
        (
            r#"[].flat_map(raise("not called")) { |n| n }"#,
            "too many positional arguments",
        ),
        (
            r#"[].flat_map(extra: raise("not called")) { |n| n }"#,
            "unknown keyword",
        ),
    ] {
        let err = run_script(source).unwrap_err();
        assert!(err.to_string().contains(expected), "{source}: {err}");
    }
    assert_eq!(
        run_script_with_limits(
            r#"[].flat_map { |n| raise("not called") }"#,
            RuntimeLimits::default().with_max_loop_iterations(0),
        )
        .unwrap(),
        Value::from(Vec::<Value>::new())
    );
}

#[test]
fn flat_map_propagates_return_and_errors_before_later_items() {
    assert_eq!(
        run_script(
            r#"
fn stop() {
  [1, 2, 3].flat_map { |n|
    if n == 2 { return 42 }
    if n == 3 { raise("too late") }
    [n]
  }
  0
}
stop()
"#
        )
        .unwrap(),
        Value::Int(42)
    );
    let err = run_script(r#"[1, 2, 3].flat_map { |n| if n == 2 { raise("stop here") }; [n] }"#)
        .unwrap_err();
    assert!(err.to_string().contains("stop here"), "{err}");
}

#[test]
fn flat_map_counts_source_items_including_empty_results() {
    let source = "[1].each { |n| n }; [1, 2].flat_map { |n| [] }";
    assert_eq!(
        run_script_with_limits(source, RuntimeLimits::default().with_max_loop_iterations(3))
            .unwrap(),
        Value::from(Vec::<Value>::new())
    );
    let err = run_script_with_limits(source, RuntimeLimits::default().with_max_loop_iterations(2))
        .unwrap_err();
    assert!(
        err.to_string().contains("loop iteration limit exceeded"),
        "{err}"
    );
}

#[test]
fn flat_map_charges_flattened_output_at_value_budget_boundaries() {
    for (source, accepted, rejected, expected) in [
        (
            "[1, 2, 3].flat_map { |n| [n, n] }",
            RuntimeLimits::default().with_max_value_nodes(7),
            RuntimeLimits::default().with_max_value_nodes(6),
            "value node limit exceeded",
        ),
        (
            r#"[1, 2].flat_map { |n| ["é"] }"#,
            RuntimeLimits::default().with_max_value_bytes(4),
            RuntimeLimits::default().with_max_value_bytes(3),
            "value byte limit exceeded",
        ),
        (
            "[1].flat_map { |n| [[n]] }",
            RuntimeLimits::default().with_max_value_depth(2),
            RuntimeLimits::default().with_max_value_depth(1),
            "value nesting limit exceeded",
        ),
        (
            "[1].flat_map { |n| {a: n} }",
            RuntimeLimits::default().with_max_value_depth(2),
            RuntimeLimits::default().with_max_value_depth(1),
            "value nesting limit exceeded",
        ),
    ] {
        assert!(run_script_with_limits(source, accepted).is_ok(), "{source}");
        let err = run_script_with_limits(source, rejected).unwrap_err();
        assert!(err.to_string().contains(expected), "{source}: {err}");
        assert_eq!(
            err.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Budget
        );
    }
}

#[test]
fn flat_map_stops_at_output_limits_before_later_blocks() {
    for (result, limits, expected) in [
        (
            "{value: n}",
            RuntimeLimits::default().with_max_value_depth(1),
            "value nesting limit exceeded",
        ),
        (
            "[n, n]",
            RuntimeLimits::default().with_max_value_nodes(6),
            "value node limit exceeded",
        ),
        (
            r#"["ab"]"#,
            RuntimeLimits::default().with_max_value_bytes(3),
            "value byte limit exceeded",
        ),
    ] {
        let source = format!(
            r#"[0, 1, 2, 3].flat_map {{ |n| if n == 3 {{ raise("too late") }}; {result} }}"#
        );
        let err = run_script_with_limits(&source, limits).unwrap_err();
        assert!(err.to_string().contains(expected), "{source}: {err}");
    }
}
