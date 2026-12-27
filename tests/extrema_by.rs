use flare::runtime::Runtime;
use flare::{run_script, ErrorKind, FlareError, InMemoryFirestore, RuntimeLimits, Value};

#[test]
fn extrema_return_original_rows_and_keep_the_first_tie() {
    for (name, expected) in [("min_by", "low"), ("max_by", "high")] {
        let source = format!(
            r#"rows = [{{id: "low", score: -2}}, {{id: "high", score: 8}},
                       {{id: "later-low", score: -2}}, {{id: "later-high", score: 8}}]
rows.{name} {{ |row| row.score }}.id"#
        );
        assert_eq!(run_script(&source).unwrap(), Value::from(expected));
        for (rows, key, expected) in [
            ("[]", "raise(\"empty\")", "nil"),
            ("[7]", "nil", "7"),
            ("[3, 2]", "false", "3"),
            ("[3, 2]", "[nil, {a: 1}]", "3"),
        ] {
            let source = format!("{rows}.{name} {{ |row| {key} }}");
            assert_eq!(run_script(&source).unwrap().inspect(), expected, "{source}");
        }
    }
}

#[test]
fn extrema_use_the_same_total_order_as_sort_by() {
    for (rows, minimum, maximum) in [
        ("[-2, -9, 4]", "-9", "4"),
        (r#"["z", "a", "m"]"#, r#""a""#, r#""z""#),
        ("[true, false]", "false", "true"),
        (
            r#"[{a: 1}, [1], "z", true, 4, nil, false]"#,
            "nil",
            r#"{"a" => 1}"#,
        ),
        ("[[2], [1, 9], [1]]", "[1]", "[2]"),
        (
            "[{a: 2}, {a: 1, b: 9}, {a: 1}]",
            r#"{"a" => 1}"#,
            r#"{"a" => 2}"#,
        ),
    ] {
        for (name, expected) in [("min_by", minimum), ("max_by", maximum)] {
            let source = format!("{rows}.{name} {{ |row| row }}");
            assert_eq!(run_script(&source).unwrap().inspect(), expected, "{source}");
        }
    }
}

#[test]
fn extrema_evaluate_each_key_once_in_input_order() {
    for (name, expected) in [("min_by", "1"), ("max_by", "3")] {
        let source = format!(
            r#"set("trace/a", {{seen: ""}})
answer = [3, 1, 2].{name} {{ |row|
  update("trace/a", {{seen: get("trace/a").seen + row.to_s()}})
  row
}}
[answer, get("trace/a").seen]"#
        );
        assert_eq!(
            run_script(&source).unwrap().inspect(),
            format!(r#"[{expected}, "312"]"#)
        );
    }
}

#[test]
fn extrema_propagate_return_and_errors_without_visiting_later_items() {
    for name in ["min_by", "max_by"] {
        for body in ["return 42", r#"raise("stopped")"#] {
            let source = format!(
                r#"set("trace/a", {{seen: ""}})
fn choose() {{
  [1, 2, 3].{name} {{ |row|
    update("trace/a", {{seen: get("trace/a").seen + row.to_s()}})
    if row == 2 {{ {body} }}
    row
  }}
  0
}}
choose()"#
            );
            let mut rt = Runtime::new(InMemoryFirestore::default());
            let result = rt.run(&source);
            if body.starts_with("return") {
                assert_eq!(result.unwrap(), Value::Int(42));
            } else {
                assert!(result.unwrap_err().to_string().contains("stopped"));
            }
            assert_eq!(rt.run(r#"get("trace/a").seen"#).unwrap(), Value::from("12"));
        }
    }
}

#[test]
fn extrema_validate_contracts_even_on_empty_arrays() {
    for name in ["min_by", "max_by"] {
        for (suffix, expected) in [
            ("", "requires { ... } block"),
            ("()", "requires { ... } block"),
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
}

#[test]
fn extrema_charge_one_loop_iteration_per_visit_and_do_not_accumulate_keys() {
    for name in ["min_by", "max_by"] {
        let mut rt = Runtime::with_limits(
            InMemoryFirestore::default(),
            RuntimeLimits::default().with_max_loop_iterations(2),
        );
        rt.run(&format!("[2, 1].{name} {{ |x| x }}")).unwrap();
        assert_eq!(rt.usage().loop_iterations, 2);
        let error = rt
            .run(&format!(
                "try {{ [2, 1, 3].{name} {{ |x| x }} }} rescue {{ nil }}"
            ))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Budget
        );
        assert!(error.to_string().contains("loop iteration limit exceeded"));
        assert_eq!(rt.usage().loop_iterations, 2);

        rt.set_limits(
            RuntimeLimits::default()
                .with_max_value_nodes(32)
                .with_max_value_bytes(64),
        );
        let source = format!(
            r#"key = ["12345678901234567890123456789012"]
range(0, 20).{name} {{ |x| key }}"#
        );
        assert_eq!(rt.run(&source).unwrap(), Value::Int(0));
    }
}
