use flare::runtime::Runtime;
use flare::{
    run_script, run_script_with_limits, ErrorKind, FlareError, InMemoryFirestore, RuntimeLimits,
    Value,
};

#[test]
fn modifier_if_accepts_statements_and_ruby_truthiness() {
    for (source, expected) in [
        ("7 if true", Value::Int(7)),
        ("7 if false", Value::Nil),
        ("7 if nil", Value::Nil),
        ("7 if 0", Value::Int(7)),
        ("x = 7 if true; x", Value::Int(7)),
        ("x = missing if false; x = 7; x", Value::Int(7)),
        ("fn f(x) { return 7 if x; 9 }; f(true)", Value::Int(7)),
        ("fn f(x) { return 7 if x; 9 }; f(false)", Value::Int(9)),
        ("fn f() { return nil if true; 9 }; f()", Value::Nil),
        ("7 if [1].any { |n| n > 0 }", Value::Int(7)),
        ("7 if [1].contains 1", Value::Int(7)),
        ("7 if false || true && true", Value::Int(7)),
        ("7 if true || raise(\"condition skipped\")", Value::Int(7)),
        ("if true { 7 if true }", Value::Int(7)),
    ] {
        assert_eq!(run_script(source).unwrap(), expected, "{source}");
    }
}

#[test]
fn modifier_if_evaluates_condition_first_once_and_skips_false_body() {
    let source = r#"
set("effects/a", {calls: 0})
fn mark(value) { update("effects/a", {calls: increment(1)}); value }
result = if true { mark(get("effects/a").calls) if mark(true) }
mark(9) if mark(false)
missing(raise("skipped")) if false
x = 1
x = raise("skipped") if false
raise("skipped") if false && raise("condition skipped")
[result, get("effects/a").calls, x]
"#;
    assert_eq!(
        run_script(source).unwrap(),
        Value::from(vec![Value::Int(1), Value::Int(3), Value::Int(1)])
    );
}

#[test]
fn modifier_if_preserves_block_returns_and_binding_scope() {
    for source in [
        "fn f() { [1, 2].each { |n| return n if n == 2 }; 9 }; f()",
        "fn f() { [1, 2].map { |n| return n if n == 2 }; 9 }; f()",
        "fn f() { while true { return 2 if true }; 9 }; f()",
        "fn f() { raise(\"skipped\") if [1].any { |n| return 2 }; 9 }; f()",
        "fn f() { x = 2 if true; x }; f()",
    ] {
        assert_eq!(run_script(source).unwrap(), Value::Int(2), "{source}");
    }
    let err = run_script("[1].each { |n| x = n if true }; x").unwrap_err();
    assert!(err.to_string().contains("undefined variable: x"), "{err}");
    let err = run_script("x = 1; x = raise(\"rhs\") if true").unwrap_err();
    assert!(err.to_string().contains("reassignment is not allowed: x"));
}

#[test]
fn modifier_if_preserves_prefix_if_and_statement_boundaries() {
    for source in [
        "return if true { 7 } else { 0 }",
        "fn f() { return if true { 7 } else { 0 } }; f()",
        "1\nif true { 7 }",
        "1; if true { 7 }",
        "7 if true; if false { 0 } else { 7 }",
        "7 if true\nif false { 0 } else { 7 }",
        "if true { 7 }\nelse { 0 }",
    ] {
        assert_eq!(run_script(source).unwrap(), Value::Int(7), "{source}");
    }
    for source in [
        "7 if true if true",
        "fn f() { 7 } if true",
        "[7 if true]",
        "len(7 if true)",
        "7 if\ntrue",
        "7; if true",
    ] {
        let err = run_script(source).unwrap_err();
        assert_eq!(
            err.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Parse
        );
    }
    assert_eq!(
        run_script("fn f() { return\nif true { 7 } }; f()").unwrap(),
        Value::Nil
    );
}

#[test]
fn modifier_if_reports_original_condition_and_body_positions() {
    for (source, kind, col) in [
        ("7 if missing", ErrorKind::Runtime, 6),
        ("7 if )", ErrorKind::Parse, 6),
        ("missing if true", ErrorKind::Runtime, 1),
    ] {
        let err = run_script(source).unwrap_err();
        let error = err.downcast_ref::<FlareError>().unwrap();
        assert_eq!(error.kind, kind);
        assert_eq!(error.span.unwrap(), flare::Span::new(1, col));
    }
}

#[test]
fn modifier_if_uses_existing_parser_and_evaluation_budgets() {
    let mut modifier = Runtime::new(InMemoryFirestore::default());
    let mut prefix = Runtime::new(InMemoryFirestore::default());
    assert_eq!(
        modifier.run("7 if true").unwrap(),
        prefix.run("if true { 7 }").unwrap()
    );
    assert_eq!(modifier.usage().steps, prefix.usage().steps);
    assert_eq!(
        modifier.usage().max_eval_depth,
        prefix.usage().max_eval_depth
    );
    for (limits, kind, message) in [
        (
            RuntimeLimits::default().with_max_parser_depth(0),
            ErrorKind::Parse,
            "parser nesting limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_eval_depth(1),
            ErrorKind::Budget,
            "evaluation nesting limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_steps(1),
            ErrorKind::Budget,
            "step limit exceeded",
        ),
    ] {
        let err = run_script_with_limits("7 if true", limits).unwrap_err();
        let error = err.downcast_ref::<FlareError>().unwrap();
        assert_eq!(error.kind, kind);
        assert!(error.span.is_some());
        assert!(error.message.contains(message), "{error}");
    }
    let source = format!("{}7{}", "7 if if true { ".repeat(400), " }".repeat(400));
    let err = run_script_with_limits(&source, RuntimeLimits::default().with_max_parser_depth(8))
        .unwrap_err();
    assert!(
        err.to_string().contains("parser nesting limit exceeded"),
        "{err}"
    );
}

#[cfg(feature = "cli")]
#[test]
fn modifier_if_repl_keeps_bindings_and_continuations() {
    use flare::repl::{is_complete_input, run_stream};

    assert!(is_complete_input("7 if true"));
    assert!(!is_complete_input("7 if true &&"));
    let input = b"x = 1 if true\nx = 2 if false\nx\nx = 3 if true\nx\n7 if true &&\ntrue\nexit\n";
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    run_stream(&mut rt, &input[..], &mut stdout, &mut stderr, false).unwrap();
    assert!(stderr.is_empty(), "{stderr:?}");
    assert_eq!(stdout, b"=> 1\n=> nil\n=> 1\n=> 3\n=> 3\n=> 7\n");
}
