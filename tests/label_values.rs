use flare::ast::{CallArg, ExprKind, Stmt};
use flare::lexer::lex_spanned;
use flare::parser::Parser;
use flare::{
    run_script, run_script_with_limits, ErrorKind, FlareError, InMemoryFirestore, Runtime,
    RuntimeLimits, Span, Value,
};

#[test]
fn shorthand_maps_resolve_globals_parameters_and_block_variables() {
    for source in [
        r#"team = "red"; total = 2; {team:, total:,}.team == team"#,
        "team = 3; {\nteam\n:\n, nested: {team:\n}\n}.nested.team == 3",
        "team = 1; fn build(team) { {team:} }; build(2).team == 2",
        "team = 3; fn build() { {team:} }; build().team == 3",
        "[3].map { |team| {team:} }[0].team == 3",
        "team = 3; (fn(team) { {team:} })(4).team == 4",
        "fn team() { raise(\"called\") }; {team:}.team == team",
        "team = nil; total = false; m = {team:, total:}; m.team == nil && m.total == false",
    ] {
        assert_eq!(run_script(source).unwrap(), Value::Bool(true), "{source}");
    }
}

#[test]
fn shorthand_keywords_work_for_functions_modules_and_bare_calls() {
    for call in [
        "pair(team:, total:)",
        "pair(\nteam\n:\n, total:\n,\n)",
        "pair team:, total:",
        "pair team:, total:;",
        "pair team:, total:\n",
        "(pair team:, total:)",
        "[pair team:, total:][0]",
        "fn invoke(team, total) { pair team:, total: }; invoke(team:, total:)",
    ] {
        let source = format!(
            "fn pair(team = 7, total = 9) {{ [team, total] }}; team = nil; total = false; {call}"
        );
        assert_eq!(
            run_script(&source).unwrap(),
            Value::from(vec![Value::Nil, Value::Bool(false)]),
            "{call}"
        );
    }
    for call in [
        "CSV.parse(source, headers:)",
        "CSV.parse source, headers:",
        "CSV&.parse(source, headers:)",
        "csv_parse(source, headers:)",
    ] {
        let source = format!(r#"source = "a\n1\n"; headers = true; ({call})[0].a"#);
        assert_eq!(run_script(&source).unwrap(), Value::from("1"), "{call}");
    }
}

#[test]
fn explicit_values_and_newlines_keep_their_meaning() {
    for source in [
        "x = 9; {x:\n1 +\n2}.x == 3",
        "x = 9; {x:\n-2}.x == -2",
        "x = 9; {x:\n{x: 2}}.x.x == 2",
        "x = 9; {x: if true { 2 } else { 3 }}.x == 2",
        "x = 9; {\"x\":\n2}.x == 2",
        "fn f(x) { x }; x = 9; f(x:\n2) == 2",
        "fn f(x) { x }; x = 9; f x: 2\ntrue",
        "fn f(x) { x }; x = 9; f x:\ntrue",
        "fn f(x) { x }; x = 9; [f x:\n2][0] == 2",
        "fn f(x) { x }; x = 9; f x: {x: 2}.x == 2",
        "fn f(x) { x }; x = 9; f(x: if true { 2 } else { 3 }) == 2",
        "fn f(x) { x == 2 }; x = 9; f x: if true { 2 } else { 3 }",
    ] {
        assert_eq!(run_script(source).unwrap(), Value::Bool(true), "{source}");
    }
}

#[test]
fn shorthand_is_an_existing_variable_node_at_the_label_span() {
    for (source, col) in [("{team:}", 2), ("f(team:)", 3), ("f team:", 3)] {
        let program = Parser::from_spanned(lex_spanned(source).unwrap())
            .parse_program()
            .unwrap();
        let Stmt::Expr(expr) = &program[0] else {
            panic!("{program:?}")
        };
        let value = match &expr.kind {
            ExprKind::Map(entries) => &entries[0].1,
            ExprKind::Call { args, .. } => match &args[0] {
                CallArg::Keyword { value, .. } => value,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        };
        assert_eq!(value.kind, ExprKind::Var("team".into()));
        assert_eq!(value.span, Span::new(1, col));
    }
}

#[test]
fn missing_names_use_normal_scope_and_label_positions() {
    for (source, span) in [
        ("{missing:}", Span::new(1, 2)),
        ("fn f(missing) { missing }\nf(missing:)", Span::new(2, 3)),
        (
            "fn build() { {team:} }\nfn caller(team) { build() }\ncaller(1)",
            Span::new(1, 15),
        ),
    ] {
        let err = run_script(source).unwrap_err();
        let err = err.downcast_ref::<FlareError>().unwrap();
        assert_eq!(err.kind, ErrorKind::Runtime, "{source}: {err}");
        assert!(err.message.contains("undefined variable:"), "{err}");
        assert_eq!(err.span, Some(span), "{source}: {err}");
    }
}

#[test]
fn quoted_keys_require_values_and_duplicates_keep_their_validation_order() {
    for (source, message) in [
        (r#"{"team":}"#, "unexpected token"),
        (r#"{"team":, other: 1}"#, "unexpected token"),
        ("{team:, team:}", "duplicate map key: team"),
        (r#"{team:, "team": 2}"#, "duplicate map key: team"),
    ] {
        let err = run_script(source).unwrap_err();
        let err = err.downcast_ref::<FlareError>().unwrap();
        assert_eq!(err.kind, ErrorKind::Parse, "{source}: {err}");
        assert!(err.message.contains(message), "{err}");
    }
    for source in [
        "fn f(x) { x }; f(x:, x:)",
        r#"fn receiver() { set("effects/receiver", {}); CSV }; receiver().parse(headers:, headers:)"#,
    ] {
        let mut runtime = Runtime::new(InMemoryFirestore::default());
        let err = runtime.run(source).unwrap_err();
        assert!(
            err.to_string().contains("duplicate keyword argument:"),
            "{err}"
        );
        assert_eq!(
            runtime.run(r#"get("effects/receiver")"#).unwrap(),
            Value::Nil
        );
    }
}

#[test]
fn shorthand_does_not_change_side_effect_order_or_safe_call_skipping() {
    let source = r#"
fn mark(n) {
  old = get("effects/order")
  set("effects/order", {n: old.n * 10 + n})
  n
}
fn pair(b, x, a) { [b, x, a] }
set("effects/order", {n: 0})
x = 8
m = {a: mark(1), x:, b: mark(2)}
p = pair(a: mark(3), x:, mark(4))
[m.x, p, get("effects/order").n, nil&.parse(missing:)]
"#;
    assert_eq!(
        run_script(source).unwrap(),
        Value::from(vec![
            Value::Int(8),
            Value::from(vec![Value::Int(4), Value::Int(8), Value::Int(3)]),
            Value::Int(1234),
            Value::Nil,
        ])
    );
}

#[test]
fn shorthand_preserves_parser_and_evaluation_budgets() {
    let limits = RuntimeLimits::default();
    let source = "x = 1; {x:}";
    for (source, limits, kind, message) in [
        (
            "x = 1; [[{x:}]]",
            limits.with_max_parser_depth(2),
            ErrorKind::Parse,
            "parser nesting limit",
        ),
        (
            source,
            limits.with_max_tokens(2),
            ErrorKind::Lex,
            "token limit",
        ),
        (
            source,
            limits.with_max_eval_depth(1),
            ErrorKind::Budget,
            "evaluation nesting limit",
        ),
        (
            source,
            limits.with_max_value_nodes(1),
            ErrorKind::Budget,
            "value node limit",
        ),
        (
            r#"x = "aa"; {x:}"#,
            limits.with_max_value_bytes(2),
            ErrorKind::Budget,
            "value byte limit",
        ),
    ] {
        let err = run_script_with_limits(source, limits).unwrap_err();
        let err = err.downcast_ref::<FlareError>().unwrap();
        assert_eq!(err.kind, kind, "{source}: {err}");
        assert!(err.message.contains(message), "{err}");
        assert!(err.span.is_some(), "{err}");
    }
    let mut usages = Vec::new();
    for source in ["x = 1; {x:}", "x = 1; {x: x}"] {
        let mut runtime = Runtime::new(InMemoryFirestore::default());
        runtime.run(source).unwrap();
        let usage = runtime.usage();
        usages.push((usage.steps, usage.max_eval_depth));
    }
    assert_eq!(usages[0], usages[1]);
}
