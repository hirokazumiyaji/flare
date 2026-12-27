use flare::{run_script, run_script_with_limits, ErrorKind, FlareError, RuntimeLimits, Value};

#[test]
fn take_and_drop_split_at_a_clamped_count() {
    let scripts = [
        ("[].take(3)", "[]"),
        ("[].drop(0)", "[]"),
        ("[1,2].take(0)", "[]"),
        ("[1,2].drop(0)", "[1,2]"),
        ("[nil,false,[1]].take(2)", "[nil,false]"),
        ("[nil,false,[1]].drop(2)", "[[1]]"),
        ("[1,2].take(2)", "[1,2]"),
        ("[1,2].drop(2)", "[]"),
        ("[1,2].take(9223372036854775807)", "[1,2]"),
        ("[1,2].drop(9223372036854775807)", "[]"),
        ("[1,2,3].drop(1).take(1)", "[2]"),
        ("{take: 7, drop: 9}.take", "7"),
        ("{take: 7, drop: 9}.drop", "9"),
    ];
    for (call, expected) in scripts {
        assert_eq!(
            run_script(call).unwrap(),
            run_script(expected).unwrap(),
            "{call}"
        );
    }
}

#[test]
fn window_counts_are_checked_even_on_empty_arrays() {
    for method in ["take", "drop"] {
        for (suffix, expected) in [
            ("()", "missing positional"),
            ("(nil)", "non-negative int"),
            ("('2')", "non-negative int"),
            ("(-1)", "non-negative int"),
            ("(raise('early'), 2)", "too many positional"),
            ("(raise('early'), n: 1)", "unknown keyword"),
            ("(raise('early')) { |x| x }", "does not take a block"),
        ] {
            let script = format!("[].{method}{suffix}");
            let err = run_script(&script).unwrap_err();
            assert!(err.to_string().contains(expected), "{script}: {err}");
        }
    }
}

#[test]
fn windows_evaluate_count_once_and_preserve_the_source() {
    let actual = run_script(r#"
        set("counts/a", {n: 0})
        fn count() {
            update("counts/a", {n: increment(1)})
            get("counts/a").n
        }
        xs = [nil, 2, false]
        [xs.take(count()), xs.drop(count()), xs, xs.take(4).compact, xs.drop(0).compact, get("counts/a").n]
    "#).unwrap();
    let expected = run_script("[[nil], [false], [nil,2,false], [2,false], [2,false], 2]").unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn shared_and_partial_arrays_are_charged_as_logical_values() {
    for (call, nodes) in [
        ("take(9)", 6),
        ("drop(0)", 6),
        ("take(1)", 5),
        ("drop(1)", 5),
    ] {
        let limits = RuntimeLimits::default().with_max_loop_iterations(0);
        let source = format!("x=[1,2]; y=x.{call}; y.size");
        let actual =
            run_script_with_limits(&source, limits.with_max_live_binding_nodes(nodes)).unwrap();
        assert_eq!(actual, Value::Int(nodes as i64 - 4));
        let err = run_script_with_limits(&source, limits.with_max_live_binding_nodes(nodes - 1))
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Budget
        );
        assert!(err.to_string().contains("live binding node"), "{err}");
    }
}
