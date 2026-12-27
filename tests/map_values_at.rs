use flare::{
    run_script, run_script_with_limits, ErrorKind, FlareError, InMemoryFirestore, Runtime,
    RuntimeLimits, Value,
};

#[test]
fn requested_order_repeats_and_literal_keys_preserve_values_and_the_source() {
    let value = run_script(
        r#"
        row = {a: {b: 2}, "a.b": 1, z: [nil, false], n: nil, f: false, "日本": 3, "": 4}
        [row.values_at("z", "missing", "n", "f", "a.b", "日本", "z", "", "a"),
         row.values_at(), {}.values_at(), {}.values_at("missing", "missing"), row]
        "#,
    )
    .unwrap();
    let expected = run_script(
        r#"[[[nil, false], nil, nil, false, 1, 3, [nil, false], 4, {b: 2}],
        [], [], [nil, nil],
        {a: {b: 2}, "a.b": 1, z: [nil, false], n: nil, f: false, "日本": 3, "": 4}]"#,
    )
    .unwrap();
    assert_eq!(value, expected);
}

#[test]
fn bare_values_at_keeps_reading_fields_and_existing_values_keeps_key_order() {
    assert_eq!(
        run_script(
            r#"row = {values_at: false, b: 2, a: 1}
            [row.values_at, {}.values_at, row.values_at("values_at"), row.values(), row.values_at("b", "a")]"#
        )
        .unwrap(),
        run_script("[false, nil, [false], [1, 2, false], [2, 1]]").unwrap()
    );
}

#[test]
fn csv_rows_keep_requested_column_order_and_missing_cells() {
    assert_eq!(
        run_script(
            r#"rows = [{team: "east", amount: 5}, {team: "west", paid: false}]
            CSV.generate(rows.map { |row| row.values_at("team", "amount", "paid") })"#
        )
        .unwrap(),
        Value::from("east,5,\nwest,,false\n")
    );
}

#[test]
fn every_key_requires_a_string_and_type_errors_can_be_rescued() {
    for receiver in ["{}", "{a: 1}"] {
        for key in ["nil", "false", "0", "[]", "{}", "bytes([1])"] {
            let source = format!(r#"{receiver}.values_at("a", {key})"#);
            let error = run_script(&source).unwrap_err();
            let error = error.downcast_ref::<FlareError>().unwrap();
            assert_eq!(error.kind, ErrorKind::Runtime, "{source}: {error}");
            assert!(error.span.is_some(), "{source}: {error}");
            assert!(
                error.message.contains("values_at key must be a string"),
                "{source}: {error}"
            );
        }
    }
    assert_eq!(
        run_script("try { {}.values_at(nil) } rescue { 9 }").unwrap(),
        Value::Int(9)
    );
}

#[test]
fn keywords_and_blocks_are_rejected_before_arguments_run() {
    for (suffix, expected) in [
        ("(missing, key: missing)", "unknown keyword arguments: key"),
        ("(missing) { missing }", "does not take a block"),
        ("() { |x| missing }", "does not take a block"),
    ] {
        let source = format!("{{}}.values_at{suffix}");
        let error = run_script(&source).unwrap_err();
        assert!(error.to_string().contains(expected), "{source}: {error}");
    }
}

#[test]
fn receiver_and_all_arguments_run_once_in_order_before_key_validation() {
    for (first, expected) in [
        ("false", Err("values_at key must be a string")),
        (r#""a""#, Ok(vec![Value::Int(1), Value::Nil, Value::Int(1)])),
    ] {
        let mut rt = Runtime::new(InMemoryFirestore::default());
        let source = format!(
            r#"
            fn receiver() {{ set("calls/order", {{n: 0}}); {{a: 1}} }}
            fn key(n, value) {{
                if get("calls/order").n != n {{ raise("wrong order") }}
                update("calls/order", {{n: increment(1)}})
                value
            }}
            receiver().values_at(key(0, {first}), key(1, "missing"), key(2, "a"))
            "#
        );
        match expected {
            Ok(values) => assert_eq!(rt.run(&source).unwrap(), Value::from(values)),
            Err(message) => assert!(rt.run(&source).unwrap_err().to_string().contains(message)),
        }
        assert_eq!(rt.run(r#"get("calls/order").n"#).unwrap(), Value::Int(3));
    }
    assert_eq!(
        run_script("fn stop() { {}.values_at(false, if true { return 9 }); 0 }; stop()").unwrap(),
        Value::Int(9)
    );
    let error = run_script(r#"{}.values_at(false, raise("argument failed"))"#).unwrap_err();
    assert!(error.to_string().contains("argument failed"), "{error}");
}

#[test]
fn repeated_values_and_missing_values_count_toward_output_limits() {
    let source = r#"{a: ["xy"]}.values_at("a", "a")"#;
    assert_eq!(
        run_script_with_limits(
            source,
            RuntimeLimits::default()
                .with_max_value_nodes(5)
                .with_max_value_bytes(4)
                .with_max_loop_iterations(0)
        )
        .unwrap(),
        run_script(r#"[["xy"], ["xy"]]"#).unwrap()
    );
    for (source, limits, expected) in [
        (
            source,
            RuntimeLimits::default().with_max_value_nodes(4),
            "value node",
        ),
        (
            source,
            RuntimeLimits::default().with_max_value_bytes(3),
            "value byte",
        ),
        (
            r#"{}.values_at("a", "a", "a")"#,
            RuntimeLimits::default().with_max_value_nodes(3),
            "value node",
        ),
        (
            r#"{}.values_at("ab", "cd")"#,
            RuntimeLimits::default().with_max_value_bytes(3),
            "value byte",
        ),
        (
            r#"{}.values_at("a", "a", "a")"#,
            RuntimeLimits::default().with_max_value_nodes(2),
            "value node",
        ),
    ] {
        let error = run_script_with_limits(&format!("try {{ {source} }} rescue {{ 0 }}"), limits)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Budget
        );
        assert!(error.to_string().contains(expected), "{source}: {error}");
    }
}

#[test]
fn repeated_shared_values_cost_live_binding_space_and_keep_depth_limits() {
    let source = r#"row = {a: ["xy"]}; copy = row.values_at("a", "a")"#;
    assert!(run_script_with_limits(
        source,
        RuntimeLimits::default()
            .with_max_live_binding_nodes(8)
            .with_max_live_binding_bytes(7)
    )
    .is_ok());
    for limits in [
        RuntimeLimits::default().with_max_live_binding_nodes(7),
        RuntimeLimits::default().with_max_live_binding_bytes(6),
    ] {
        let error = run_script_with_limits(source, limits).unwrap_err();
        assert!(error.to_string().contains("live binding"), "{error}");
    }
    let mut rt = Runtime::new(InMemoryFirestore::default());
    rt.set_repl_mode(true);
    rt.run(r#"row = {a: ["xy"]}"#).unwrap();
    rt.set_limits(RuntimeLimits::default().with_max_value_depth(1));
    let error = rt.run(r#"row.values_at("a")"#).unwrap_err();
    assert!(error.to_string().contains("value nesting"), "{error}");
}
