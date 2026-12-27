use flare::{
    run_script, run_script_with_limits, run_script_with_services, ErrorKind, FlareError,
    InMemoryFirestore, InMemoryIo, Runtime, RuntimeLimits, Services, Value,
};

#[test]
fn each_line_preserves_lines_order_and_receiver() {
    for (input, lines) in [
        ("", vec![]),
        ("one", vec!["one"]),
        ("a\nb", vec!["a\n", "b"]),
        ("a\n", vec!["a\n"]),
        ("\n\n", vec!["\n", "\n"]),
        ("a\r\n\nb\r", vec!["a\r\n", "\n", "b\r"]),
        ("日🙂\n本\r語", vec!["日🙂\n", "本\r語"]),
    ] {
        let text = serde_json::to_string(input).unwrap();
        let expected = serde_json::to_string(&lines).unwrap();
        for parentheses in ["", "()"] {
            let source = format!(
                r#"text = {text}
expected = {expected}
set("state/visit", {{n: 0}})
result = text.each_line{parentheses} {{ |line|
  index = get("state/visit").n
  if line != expected[index] {{ raise("unexpected line") }}
  update("state/visit", {{n: increment(1)}})
}}
[result, text, get("state/visit").n, text.lines]"#
            );
            assert_eq!(
                run_script(&source).unwrap(),
                Value::from(vec![
                    Value::from(input),
                    Value::from(input),
                    Value::Int(lines.len() as i64),
                    Value::from(lines.iter().copied().map(Value::from).collect::<Vec<_>>()),
                ]),
                "{source}"
            );
        }
    }
}

#[test]
fn each_line_requires_one_block_parameter_and_no_arguments_even_when_empty() {
    for (suffix, expected) in [
        ("", "requires { ... } block"),
        ("()", "requires { ... } block"),
        (" { raise(\"evaluated\") }", "block expects"),
        (" { || raise(\"evaluated\") }", "block expects"),
        (" { |a, b| a }", "block expects"),
        (
            "(raise(\"evaluated\")) { |line| line }",
            "too many positional arguments",
        ),
        (
            "(chomp: raise(\"evaluated\")) { |line| line }",
            "unknown keyword arguments: chomp",
        ),
    ] {
        let source = format!(r#""".each_line{suffix}"#);
        let error = run_script(&source).unwrap_err();
        assert!(error.to_string().contains(expected), "{source}: {error}");
    }
}

#[test]
fn each_line_stops_immediately_on_return_or_error() {
    for body in ["return line", r#"raise("stopped")"#] {
        let source = format!(
            r#"set("trace/line", {{seen: ""}})
fn visit() {{
  "a\nb\nc".each_line {{ |line|
    update("trace/line", {{seen: get("trace/line").seen + line}})
    {body}
  }}
  raise("not reached")
}}
visit()"#
        );
        let mut rt = Runtime::with_limits(
            InMemoryFirestore::default(),
            RuntimeLimits::default().with_max_loop_iterations(1),
        );
        let result = rt.run(&source);
        if body.starts_with("return") {
            assert_eq!(result.unwrap(), Value::from("a\n"));
        } else {
            assert!(result.unwrap_err().to_string().contains("stopped"));
        }
        assert_eq!(rt.usage().loop_iterations, 1);
        assert_eq!(
            rt.run(r#"get("trace/line").seen"#).unwrap(),
            Value::from("a\n")
        );
    }
}

#[test]
fn each_line_charges_only_visited_lines_and_releases_block_bindings() {
    let source = r#""a\nb\nc".each_line { |line| copy = line; nil }"#;
    let limits = RuntimeLimits::default()
        .with_max_value_nodes(1)
        .with_max_live_binding_nodes(2)
        .with_max_live_binding_bytes(4)
        .with_max_loop_iterations(3);
    assert_eq!(
        run_script_with_limits(source, limits).unwrap(),
        Value::from("a\nb\nc")
    );
    for (limits, expected) in [
        (
            RuntimeLimits::default().with_max_loop_iterations(2),
            "loop iteration limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_live_binding_nodes(1),
            "live binding node limit exceeded",
        ),
        (
            RuntimeLimits::default().with_max_live_binding_bytes(3),
            "live binding byte limit exceeded",
        ),
    ] {
        let error = run_script_with_limits(source, limits).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(
            error.downcast_ref::<FlareError>().unwrap().kind,
            ErrorKind::Budget
        );
    }
    assert_eq!(
        run_script_with_limits(
            r#""".each_line { |line| raise("not called") }"#,
            RuntimeLimits::default().with_max_loop_iterations(0),
        )
        .unwrap(),
        Value::from("")
    );
}

#[test]
fn each_line_keeps_block_limits_scope_and_immutability() {
    for (source, limits, expected) in [
        (
            r#""a".each_line { |line| [line, line] }"#,
            RuntimeLimits::default().with_max_value_nodes(2),
            "value node limit exceeded",
        ),
        (
            r#"text = "a"; text.each_line { |line| text = line }"#,
            RuntimeLimits::default(),
            "reassignment is not allowed",
        ),
        (
            r#""a".each_line { |line| copy = line }; copy"#,
            RuntimeLimits::default(),
            "undefined variable",
        ),
    ] {
        let error = run_script_with_limits(source, limits).unwrap_err();
        assert!(error.to_string().contains(expected), "{source}: {error}");
    }
}

#[test]
fn each_line_and_lines_work_on_the_same_file_read() {
    let io = InMemoryIo::new();
    io.insert("text", "a\r\n\nb");
    let source = r#"text = File.read("text")
set("trace/file", {seen: ""})
text.each_line { |line| update("trace/file", {seen: get("trace/file").seen + line}) }
[get("trace/file").seen, text.lines]"#;
    assert_eq!(
        run_script_with_services(source, Services::in_memory().with_io(io)).unwrap(),
        Value::from(vec![
            Value::from("a\r\n\nb"),
            Value::from(vec![
                Value::from("a\r\n"),
                Value::from("\n"),
                Value::from("b")
            ]),
        ])
    );
}
