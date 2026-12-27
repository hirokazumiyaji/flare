use flare::{
    run_script, run_script_with_limits, ErrorKind, FlareError, InMemoryFirestore, Runtime,
    RuntimeLimits, Value,
};

#[test]
fn projections_preserve_existing_values_and_sorted_literal_keys() {
    let value = run_script(
        r#"
        row = {z: [nil, false], "a.b": 1, a: {b: 2}, n: nil, f: false, "日本": 3}
        picked = row.slice("z", "n", "missing", "f", "a.b", "日本", "z")
        kept = row.except("a", "missing", "a", "日本")
        [picked, kept, picked.keys(), picked.has_key("missing"), picked.has_key("n"),
         row, row.slice(), row.except(), {}.slice("a"), {}.except("a")]
        "#,
    )
    .unwrap();
    let expected = run_script(
        r#"[
        {"a.b": 1, f: false, n: nil, z: [nil, false], "日本": 3},
        {"a.b": 1, f: false, n: nil, z: [nil, false]},
        ["a.b", "f", "n", "z", "日本"], false, true,
        {z: [nil, false], "a.b": 1, a: {b: 2}, n: nil, f: false, "日本": 3}, {},
        {z: [nil, false], "a.b": 1, a: {b: 2}, n: nil, f: false, "日本": 3}, {}, {}]"#,
    )
    .unwrap();
    assert_eq!(value, expected);
    assert_eq!(
        run_script(r#"{a: 1}.except("a").slice("a")"#).unwrap(),
        run_script("{}").unwrap()
    );
}

#[test]
fn bare_fields_and_other_slice_methods_keep_their_results() {
    let value = run_script(
        r#"row = {slice: 7, except: false}
        [row.slice, row.except, {}.slice, {}.except,
         row.slice("slice").slice, row.except("slice").except,
         [1, 2, 3].slice(1, 2), "日🙂本".slice(1, 1)]"#,
    )
    .unwrap();
    assert_eq!(
        value,
        run_script(r#"[7, false, nil, nil, 7, false, [2, 3], "🙂"]"#).unwrap()
    );
}

#[test]
fn every_key_must_be_a_string_even_on_an_empty_map() {
    for method in ["slice", "except"] {
        for receiver in ["{}", "{a: 1}"] {
            for key in ["nil", "false", "0", "[]", "{}", "bytes([1])"] {
                let source = format!(r#"{receiver}.{method}("a", {key})"#);
                let error = run_script(&source).unwrap_err();
                let error = error.downcast_ref::<FlareError>().unwrap();
                assert_eq!(error.kind, ErrorKind::Runtime, "{source}: {error}");
                assert!(error.span.is_some(), "{source}: {error}");
                assert!(
                    error.message.contains("key must be a string"),
                    "{source}: {error}"
                );
            }
        }
    }
}

#[test]
fn keywords_and_blocks_are_rejected_before_arguments_run() {
    for method in ["slice", "except"] {
        for (suffix, expected) in [
            ("(missing, key: missing)", "unknown keyword arguments: key"),
            ("(missing) { missing }", "does not take a block"),
            ("() { |x| missing }", "does not take a block"),
        ] {
            let source = format!("{{}}.{method}{suffix}");
            let error = run_script(&source).unwrap_err();
            assert!(error.to_string().contains(expected), "{source}: {error}");
        }
    }
}

#[test]
fn receiver_and_keys_run_once_in_order_before_type_validation() {
    for method in ["slice", "except"] {
        let mut rt = Runtime::new(InMemoryFirestore::default());
        let source = format!(
            r#"
            fn receiver() {{ set("calls/order", {{n: 0}}); {{a: 1}} }}
            fn key(n, value) {{
                if get("calls/order").n != n {{ raise("wrong order") }}
                update("calls/order", {{n: increment(1)}})
                value
            }}
            receiver().{method}(key(0, false), key(1, "a"), key(2, "a"))
            "#
        );
        let error = rt.run(&source).unwrap_err();
        assert!(
            error.to_string().contains("key must be a string"),
            "{error}"
        );
        assert_eq!(rt.run(r#"get("calls/order").n"#).unwrap(), Value::Int(3));
        assert_eq!(
            run_script(&format!(
                r#"fn stop() {{ {{}}.{method}(if true {{ return 9 }}); 0 }}; stop()"#
            ))
            .unwrap(),
            Value::Int(9)
        );
    }
}

#[test]
fn projections_obey_argument_result_and_live_binding_limits() {
    for method in ["slice", "except"] {
        assert!(run_script_with_limits(
            &format!(r#"{{a: nil, b: false}}.{method}("a", "missing")"#),
            RuntimeLimits::default().with_max_loop_iterations(0)
        )
        .is_ok());
        for (args, limits, expected) in [
            (
                r#""a", "a", "a""#,
                RuntimeLimits::default().with_max_value_nodes(2),
                "value node",
            ),
            (
                r#""ab", "cd""#,
                RuntimeLimits::default().with_max_value_bytes(3),
                "value byte",
            ),
        ] {
            let error =
                run_script_with_limits(&format!("{{}}.{method}({args})"), limits).unwrap_err();
            assert_eq!(
                error.downcast_ref::<FlareError>().unwrap().kind,
                ErrorKind::Budget
            );
            assert!(error.to_string().contains(expected), "{error}");
        }
        let mut rt = Runtime::new(InMemoryFirestore::default());
        rt.set_repl_mode(true);
        rt.run("row = {a: nil, b: false}").unwrap();
        rt.set_limits(
            RuntimeLimits::default()
                .with_max_value_nodes(2)
                .with_max_value_bytes(1),
        );
        let retained = if method == "slice" {
            r#""a""#
        } else {
            r#""b""#
        };
        assert_eq!(
            rt.run(&format!("row.{method}({retained})")).unwrap(),
            run_script("{a: nil}").unwrap()
        );
        let both = if method == "slice" { r#""a", "b""# } else { "" };
        let error = rt.run(&format!("row.{method}({both})")).unwrap_err();
        assert_eq!(
            error.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Budget
        );
        rt.set_limits(RuntimeLimits::default().with_max_live_binding_nodes(4));
        let error = rt
            .run(&format!("copy = row.{method}({retained})"))
            .unwrap_err();
        assert!(error.to_string().contains("live binding node"), "{error}");
        rt.set_limits(RuntimeLimits::default());
        rt.run(r#"row = {a: ["xy"], b: false}"#).unwrap();
        for (limits, expected) in [
            (
                RuntimeLimits::default().with_max_value_nodes(2),
                "value node",
            ),
            (
                RuntimeLimits::default().with_max_value_bytes(2),
                "value byte",
            ),
            (
                RuntimeLimits::default().with_max_value_depth(1),
                "value nesting",
            ),
        ] {
            rt.set_limits(limits);
            let error = rt.run(&format!("row.{method}({retained})")).unwrap_err();
            assert_eq!(
                error.downcast_ref::<FlareError>().unwrap().kind,
                ErrorKind::Budget
            );
            assert!(error.to_string().contains(expected), "{method}: {error}");
        }
    }
}

#[test]
fn firestore_rows_can_keep_or_discard_fields_without_creating_missing_fields() {
    let value = run_script(
        r#"
        set("sales/a", {team: "east", amount: nil, paid: false, memo: "private"})
        row = col("sales").get().first()
        [row.slice("team", "amount", "paid", "missing"), row.except("__name__", "memo"), row.__name__]
        "#,
    )
    .unwrap();
    assert_eq!(value, run_script(r#"[{team: "east", amount: nil, paid: false}, {team: "east", amount: nil, paid: false}, "sales/a"]"#).unwrap());
}
