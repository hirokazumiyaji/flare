use flare::{run_script, run_script_with_limits, ErrorKind, FlareError, RuntimeLimits, Value};

#[test]
fn map_filters_keep_original_fields_and_distinguish_bare_names() {
    let value = run_script(
        r#"
        row = {select: 0, reject: false, memo: nil, "_key": 1, "日本": [nil]}
        public = row.reject { |key, value| key.start_with?("_") }
        present = row.select { |key, value| value }
        [public, present, row, row.select, row.reject, {}.select, {}.reject]
    "#,
    )
    .unwrap();
    let expected = run_script(
        r#"[
        {select: 0, reject: false, memo: nil, "日本": [nil]},
        {select: 0, "_key": 1, "日本": [nil]},
        {select: 0, reject: false, memo: nil, "_key": 1, "日本": [nil]},
        0, false, nil, nil
    ]"#,
    )
    .unwrap();
    assert_eq!(value, expected);
}

#[test]
fn filtering_visits_keys_in_order_and_propagates_control_flow() {
    for method in ["select", "reject"] {
        let actual = run_script(&format!(
            r#"
            set("log/a", {{keys: ""}})
            {{z: nil, a: false, b: 1}}.{method} {{ |k,v|
                update("log/a", {{keys: get("log/a").keys + k}})
                v
            }}
            get("log/a").keys
        "#
        ))
        .unwrap();
        assert_eq!(actual, Value::from("abz"));
        let value = run_script(&format!(
            r#"
            fn stop() {{
                {{b: 2, a: 1}}.{method} {{ |k,v| return v if k == "a"; raise("late") }}
                0
            }}
            stop()
        "#
        ))
        .unwrap();
        assert_eq!(value, Value::Int(1));
        let err =
            run_script(&format!(r#"{{a: 1}}.{method} {{ |k,v| raise("stop") }}"#)).unwrap_err();
        assert!(err.to_string().contains("stop"), "{err}");
    }
}

#[test]
fn map_filter_checks_the_call_on_empty_maps() {
    for method in ["select", "reject"] {
        assert_eq!(
            run_script(&format!("{{}}.{method} {{ |k,v| raise('unused') }}")).unwrap(),
            run_script("{}").unwrap()
        );
        for (suffix, expected) in [
            ("()", "block"),
            (" { |v| v }", "block expects"),
            (" { |k,v,i| i }", "block expects"),
            ("(raise('early')) { |k,v| v }", "too many positional"),
            ("(key: raise('early')) { |k,v| v }", "unknown keyword"),
        ] {
            let err = run_script(&format!("{{}}.{method}{suffix}")).unwrap_err();
            assert!(
                err.to_string().contains(expected),
                "{method}{suffix}: {err}"
            );
        }
    }
}

#[test]
fn map_filters_count_all_visits_and_only_retained_bindings() {
    let limits = RuntimeLimits::default()
        .with_max_loop_iterations(4)
        .with_max_live_binding_nodes(9);
    for (method, test) in [("select", "v"), ("reject", "v == false")] {
        let script =
            format!("r={{a: 0, b: false, c: 2, d: 3}}; s=r.{method} {{ |k,v| {test} }}; s");
        assert_eq!(
            run_script_with_limits(&script, limits).unwrap(),
            run_script("{a: 0, c: 2, d: 3}").unwrap()
        );
        for (limit, message) in [
            (limits.with_max_loop_iterations(3), "loop iteration"),
            (limits.with_max_live_binding_nodes(8), "live binding node"),
        ] {
            let err = run_script_with_limits(&script, limit).unwrap_err();
            assert_eq!(
                err.downcast_ref::<FlareError>().unwrap().kind,
                ErrorKind::Budget
            );
            assert!(err.to_string().contains(message), "{err}");
        }
    }
}
