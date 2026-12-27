use flare::{
    run_script, run_script_with_limits, ErrorKind, FlareError, InMemoryFirestore, Runtime,
    RuntimeLimits, Value,
};

#[test]
fn one_uses_element_or_block_truthiness() {
    for (items, expected) in [
        ("[]", false),
        ("[nil, false]", false),
        ("[true]", true),
        ("[nil, 0, false]", true),
        (r#"[false, "", nil]"#, true),
        ("[[]]", true),
        ("[{}]", true),
        ("[true, true]", false),
        ("[nil, 0, false, 1]", false),
        (r#"[0, "", [], {}]"#, false),
    ] {
        for suffix in ["", "()", " { |item| item }"] {
            let source = format!("{items}.one?{suffix}");
            assert_eq!(
                run_script(&source).unwrap(),
                Value::Bool(expected),
                "{source}"
            );
        }
    }
    for (source, expected) in [
        ("[1, 2, 3].one? { |n| n > 2 }", true),
        ("[1, 2, 3].one? { |n| n > 1 }", false),
        ("[1, 2, 3].one? { |n| n > 3 }", false),
        ("if [nil, 0].one? { true } else { false }", true),
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::Bool(expected),
            "{source}"
        );
    }
}

#[test]
fn one_validates_arguments_and_optional_block_even_on_empty_arrays() {
    for items in ["[]", "[true]"] {
        for (suffix, expected) in [
            (r#"(raise("evaluated"))"#, "too many positional"),
            (r#"(key: raise("evaluated"))"#, "unknown keyword"),
            (r#"(raise("evaluated")) { |x| x }"#, "too many positional"),
            (r#"(key: raise("evaluated")) { |x| x }"#, "unknown keyword"),
            (
                r#" { || raise("evaluated") }"#,
                "block expects 0 argument(s), got 1",
            ),
            (" { |a, b| a }", "block expects 2 argument(s), got 1"),
        ] {
            let source = format!("{items}.one?{suffix}");
            let error = run_script(&source).unwrap_err();
            assert!(error.to_string().contains(expected), "{source}: {error}");
        }
    }
}

#[test]
fn one_visits_items_once_in_order_and_stops_on_the_second_hit() {
    let source = r#"set("trace/one", {seen: ""})
items = [0, 2, 3, 4]
answer = items.one? { |item|
  update("trace/one", {seen: get("trace/one").seen + item.to_s})
  if item == 4 { raise("late") }
  item > 1
}
[answer, get("trace/one").seen, items]"#;
    assert_eq!(
        run_script(source).unwrap(),
        run_script(r#"[false, "023", [0, 2, 3, 4]]"#).unwrap()
    );
}

#[test]
fn one_propagates_return_and_errors_after_the_first_hit() {
    for body in ["return 42", r#"raise("stopped")"#] {
        let source = format!(
            r#"set("trace/one", {{seen: ""}})
fn check() {{
  [1, 2, 3].one? {{ |item|
    update("trace/one", {{seen: get("trace/one").seen + item.to_s}})
    if item == 2 {{ {body} }}
    true
  }}
  raise("not reached")
}}
check()"#
        );
        let mut rt = Runtime::new(InMemoryFirestore::default());
        let result = rt.run(&source);
        if body.starts_with("return") {
            assert_eq!(result.unwrap(), Value::Int(42));
        } else {
            assert!(result.unwrap_err().to_string().contains("stopped"));
        }
        assert_eq!(rt.usage().loop_iterations, 2);
        assert_eq!(
            rt.run(r#"get("trace/one").seen"#).unwrap(),
            Value::from("12")
        );
    }
}

#[test]
fn one_charges_only_visited_items_and_keeps_budget_errors_uncatchable() {
    for suffix in ["", " { |item| item }"] {
        for (items, visited, expected) in [
            ("[]", 0, false),
            ("[nil, false]", 2, false),
            ("[nil, 0, false]", 3, true),
            ("[false, 1, true, 3]", 3, false),
        ] {
            let source = format!("{items}.one?{suffix}");
            let mut rt = Runtime::with_limits(
                InMemoryFirestore::default(),
                RuntimeLimits::default().with_max_loop_iterations(visited),
            );
            assert_eq!(rt.run(&source).unwrap(), Value::Bool(expected), "{source}");
            assert_eq!(rt.usage().loop_iterations, visited);
            if visited > 0 {
                rt.set_limits(RuntimeLimits::default().with_max_loop_iterations(visited - 1));
                let error = rt
                    .run(&format!("try {{ {source} }} rescue {{ nil }}"))
                    .unwrap_err();
                assert!(error.to_string().contains("loop iteration limit exceeded"));
                assert_eq!(
                    error.downcast_ref::<FlareError>().unwrap().kind,
                    ErrorKind::Budget
                );
            }
        }
    }
}

#[test]
fn one_evaluates_the_receiver_once_and_preserves_eager_receiver_evaluation() {
    let source = r#"set("calls/one", {count: 0})
fn rows() {
  update("calls/one", {count: increment(1)})
  [{paid: false}, {paid: true}]
}
answer = rows().one? { |row| row.paid }
[answer, get("calls/one").count]"#;
    assert_eq!(
        run_script(source).unwrap(),
        Value::from(vec![Value::Bool(true), Value::Int(1)])
    );
    let error = run_script(r#"[true, true, raise("receiver evaluated")].one?"#).unwrap_err();
    assert!(error.to_string().contains("receiver evaluated"), "{error}");
    assert_eq!(
        run_script_with_limits(
            "[1, 2, 3].one? { |item| copy = item; item > 2 }",
            RuntimeLimits::default().with_max_live_binding_nodes(2),
        )
        .unwrap(),
        Value::Bool(true)
    );
}
