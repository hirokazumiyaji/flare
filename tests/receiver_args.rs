use flare::{run_script, run_script_with_limits, ErrorKind, FlareError, RuntimeLimits, Value};

#[test]
fn receiver_args_accept_values_keywords_and_nested_calls() {
    for source in [
        r#""abc".split "b""#,
        r#""abc"&.split "b""#,
        r#"fn identity(x) { x }; "abc".split identity "b""#,
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::from(vec![Value::from("a"), Value::from("c")]),
            "{source}"
        );
    }
    for source in [
        r#"CSV.parse "a;b\n", delimiter: ";""#,
        r#"CSV&.parse delimiter: ";", "a;b\n""#,
    ] {
        assert_eq!(
            run_script(source).unwrap(),
            Value::from(vec![Value::from(vec![Value::from("a"), Value::from("b")])]),
            "{source}"
        );
    }
    for (source, expected) in [
        ("[true].contains true", Value::Bool(true)),
        ("[false]&.contains false", Value::Bool(true)),
        ("[nil].contains nil", Value::Bool(true)),
        ("[true].contains !false", Value::Bool(true)),
        (r#""abc".include? "b""#, Value::Bool(true)),
        (r#"{fetch: 8, a: 1}.fetch "a""#, Value::Int(1)),
        ("[1].contains(-1)", Value::Bool(false)),
        ("[[1]].contains([1])", Value::Bool(true)),
        ("{}.merge({a: 1}).a", Value::Int(1)),
    ] {
        assert_eq!(run_script(source).unwrap(), expected, "{source}");
    }
}

#[test]
fn receiver_args_build_queries_and_preserve_condition_bodies() {
    let source = r#"
set("orders/a", {paid: true})
set("orders/b", {paid: false})
q = col("orders").where "paid", "==", true
if q.get().len == 1 { result = q.get()[0].paid }
if false { false } else if "abc".contains "b" { result } else { false }
"#;
    assert_eq!(run_script(source).unwrap(), Value::Bool(true));
    assert_eq!(
        run_script(r#"while "abc"&.contains "z" { raise("body") }; 7"#).unwrap(),
        Value::Int(7)
    );
    assert_eq!(
        run_script("if [true].contains ([1].any { |n| n > 0 }) { 7 }").unwrap(),
        Value::Int(7)
    );
}

#[test]
fn receiver_args_keep_fields_subtraction_indexing_and_newline_statements() {
    for source in [
        "m = {n: 3}; m.n -1",
        "m = {arr: [2]}; m.arr [0]",
        "m = {len: 2}; m.len\n2",
        "m = {len: 2}; m.len\n(2)",
        "m = {len: 2}; m.len\ntrue\n2",
        "m = {n: 3}; if m.n -1 == 2 { 2 }",
        "m = {arr: [2]}; if m.arr [0] == 2 { 2 }",
        "m = {len: 2}; m&.len",
        "[1, 2].len",
        "[1, 2].len()",
        "[1, 2].map { |n| n }[1]",
        "[1, 2].dig(1)",
    ] {
        assert_eq!(run_script(source).unwrap(), Value::Int(2), "{source}");
    }
    assert_eq!(run_script("[1].empty?").unwrap(), Value::Bool(false));
}

#[test]
fn receiver_args_nil_safe_calls_skip_side_effects_and_evaluate_receiver_once() {
    let source = r#"
set("effects/a", {calls: 0})
fn mark(value) { update("effects/a", {calls: increment(1)}); value }
a = mark(nil)&.unknown mark(1), key: mark(2) { raise("block") }
b = mark("abc")&.split mark("b")
[a, b, get("effects/a").calls]
"#;
    assert_eq!(
        run_script(source).unwrap(),
        Value::from(vec![
            Value::Nil,
            Value::from(vec![Value::from("a"), Value::from("c")]),
            Value::Int(3),
        ])
    );
}

#[test]
fn receiver_args_preserve_comma_greed_and_block_binding() {
    assert_eq!(
        run_script(r#"{a: 1}.fetch "missing" { |key| key }"#).unwrap(),
        Value::from("missing")
    );
    let prefix = "fn pair(a, b) { [a, b] }; m = {a: 1}; ";
    assert_eq!(
        run_script(&format!("{prefix}pair(m.fetch(\"a\"), 9)")).unwrap(),
        Value::from(vec![Value::Int(1), Value::Int(9)])
    );
    let err = run_script(&format!("{prefix}pair m.fetch \"a\", 9")).unwrap_err();
    assert!(err.to_string().contains("missing argument: b"), "{err}");
    assert_eq!(
        run_script(r#""a,b".split(",").len"#).unwrap(),
        Value::Int(2)
    );
    assert_eq!(
        run_script(r#""a,b".split ",".upcase"#).unwrap(),
        Value::from(vec![Value::from("a"), Value::from("b")])
    );
}

#[test]
fn receiver_args_nested_calls_obey_parser_depth_limits() {
    for operator in [".", "&."] {
        let source = format!("{}1", format!("m{operator}fetch ").repeat(400));
        let err =
            run_script_with_limits(&source, RuntimeLimits::default().with_max_parser_depth(8))
                .unwrap_err();
        let error = err.downcast_ref::<FlareError>().unwrap();
        assert_eq!(error.kind, ErrorKind::Parse);
        assert!(error.span.is_some());
        assert!(
            err.to_string().contains("parser nesting limit exceeded"),
            "{err}"
        );
    }
}
