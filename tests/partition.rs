use flare::{run_script, run_script_with_limits, ErrorKind, FlareError, RuntimeLimits, Value};

#[test]
fn split_once_in_input_order_and_keep_original_values() {
    let actual = run_script(
        r#"
        rows = [0, nil, 1, false, "", 1, []]
        [rows.partition { |item| item }, rows, [].partition { |item| raise("unused") },
         [2, 4].partition { |item| item % 2 == 0 }, [3].partition { |item| false }]
    "#,
    )
    .unwrap();
    let expected = run_script(
        r#"[
        [[0, 1, "", 1, []], [nil, false]], [0, nil, 1, false, "", 1, []],
        [[], []], [[2, 4], []], [[], [3]]
    ]"#,
    )
    .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn partition_visits_each_row_once_and_stops_on_return_or_error() {
    let result = run_script(
        r#"
        set("log/a", {n: 0})
        parts = [0,1,2,3].partition { |x|
            raise("wrong order") if get("log/a").n != x
            update("log/a", {n: increment(1)})
            x % 2 == 0
        }
        [parts, get("log/a").n]
    "#,
    )
    .unwrap();
    assert_eq!(result, run_script("[[[0,2],[1,3]],4]").unwrap());
    assert_eq!(
        run_script(
            r#"
        fn stop() {
            [2,3].partition { |x| return 7 if x == 2; raise("late") }
            0
        }
        stop()
    "#
        )
        .unwrap(),
        Value::Int(7)
    );
    let err = run_script(r#"[1,2].partition { |x| raise("first") if x == 1; raise("late") }"#)
        .unwrap_err();
    assert!(err.to_string().contains("first"), "{err}");
}

#[test]
fn partition_validates_the_call_even_on_empty_input() {
    for (suffix, expected) in [
        ("()", "block"),
        (" { || false }", "block expects"),
        (" { |k,v| true }", "block expects"),
        ("(raise('early')) { |x| x }", "too many positional"),
        ("(key: raise('early')) { |x| x }", "unknown keyword"),
    ] {
        let err = run_script(&format!("[].partition{suffix}")).unwrap_err();
        assert!(err.to_string().contains(expected), "{suffix}: {err}");
    }
}

#[test]
fn partition_counts_visits_and_both_groups_in_the_result() {
    let script = r#"["a","b"].partition { |x| x == "a" }"#;
    let limits = RuntimeLimits::default()
        .with_max_loop_iterations(2)
        .with_max_value_nodes(5)
        .with_max_value_depth(2)
        .with_max_value_bytes(2);
    assert_eq!(
        run_script_with_limits(script, limits).unwrap(),
        run_script(r#"[["a"],["b"]]"#).unwrap()
    );
    for (input, limits, message) in [
        (script, limits.with_max_loop_iterations(1), "loop iteration"),
        (script, limits.with_max_value_nodes(4), "value node"),
        (script, limits.with_max_value_depth(1), "value nesting"),
        (
            "[].partition { |x| x }",
            limits.with_max_value_nodes(2),
            "value node",
        ),
        (
            "xs=[1,2]; ys=xs.partition { |x| x }",
            RuntimeLimits::default().with_max_live_binding_nodes(7),
            "live binding node",
        ),
    ] {
        let err = run_script_with_limits(input, limits).unwrap_err();
        assert_eq!(
            err.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Budget
        );
        assert!(err.to_string().contains(message), "{input}: {err}");
    }
}
