use flare::repl::{is_complete_input, run_stream};
use flare::runtime::Runtime;
use flare::{InMemoryFirestore, Value};

#[test]
fn receiver_args_repl_matches_scripts_and_keeps_statement_boundaries() {
    let input = b"m = {n: 3}\nm.n -1\n\"abc\".split \"b\"\nnil&.unknown raise(\"skipped\")\nCSV.parse \"a;b\\n\", delimiter: \";\"\nexit\n";
    assert!(is_complete_input(r#""abc".split "b""#));
    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    run_stream(&mut runtime, &input[..], &mut stdout, &mut stderr, false).unwrap();
    assert!(stderr.is_empty(), "{stderr:?}");
    assert_eq!(
        String::from_utf8(stdout).unwrap(),
        "=> {\"n\" => 3}\n=> 2\n=> [\"a\", \"c\"]\n=> nil\n=> [[\"a\", \"b\"]]\n"
    );
}

#[test]
fn is_complete_input_detects_delimiters_and_strings() {
    // Complete inputs
    assert!(is_complete_input("1 + 1"));
    assert!(is_complete_input("a = 10"));
    assert!(is_complete_input(""));
    assert!(is_complete_input("   \n  \t  "));
    assert!(is_complete_input("# a comment only"));
    assert!(is_complete_input("\"complete string\""));
    assert!(is_complete_input("\"string with #{1 + 2} interp\""));

    // Incomplete inputs
    assert!(!is_complete_input("fn add(a, b) {"));
    assert!(!is_complete_input("[1, 2,"));
    assert!(!is_complete_input("{ a: 1,"));
    assert!(!is_complete_input("puts("));
    assert!(!is_complete_input("puts([\"}\", # ]"));
    assert!(is_complete_input("puts([\"}\", # ]\n1])"));
    assert!(!is_complete_input("\"unterminated string"));
    assert!(!is_complete_input("\"unterminated #{1 + "));

    // Multi-line complete inputs
    assert!(is_complete_input("fn add(a, b) {\n  a + b\n}"));
    assert!(is_complete_input("[\n  1,\n  2\n]"));
    assert!(is_complete_input("{\n  a: 1,\n  b: 2\n}"));
    assert!(is_complete_input("puts(\n  1,\n  2\n)"));
    assert!(is_complete_input("puts(1))")); // an error, and more lines do not help

    // Issue #385 / #427: continuations must match the parser. The REPL
    // treats a trailing `.` or binary operator as incomplete so the next
    // line can continue the expression, and completed forms go through.
    assert!(!is_complete_input("m.")); // trailing dot waits for the method name
    assert!(is_complete_input("m = {a: 1}\nm.\na"));
    assert!(!is_complete_input("m&."));
    assert!(is_complete_input("m = nil\nm&.\nname"));
    assert!(is_complete_input("a & b"));
    assert!(is_complete_input("col(\"a\")\n  .limit(1)"));
    assert!(!is_complete_input("1 +"));
    assert!(!is_complete_input("true &&"));
    assert!(is_complete_input("1 +\n2"));
    // A new line that starts with `(` / `[` / unary `-` remains a new
    // statement, so the earlier buffer is already complete.
    assert!(is_complete_input("x = 5"));
    assert!(is_complete_input("a"));
}

#[test]
fn single_quoted_strings_continue_until_the_closing_quote() {
    for source in [
        "'unfinished",
        "'escaped\\'",
        "'trailing\\",
        "\"#{'unfinished",
    ] {
        assert!(!is_complete_input(source), "{source}");
    }
    for source in ["'#{missing}'", "'line\nend'", "\"#{'}'}\""] {
        assert!(is_complete_input(source), "{source}");
    }

    let mut runtime = Runtime::new(InMemoryFirestore::default());
    let input = b"value = 'line\n:vars\n#{missing}'\nvalue\n2 + 3\nexit\n";
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    run_stream(&mut runtime, &input[..], &mut stdout, &mut stderr, false).unwrap();
    assert!(stderr.is_empty(), "{stderr:?}");
    assert_eq!(
        stdout,
        b"=> \"line\\n:vars\\n\\#{missing}\"\n=> \"line\\n:vars\\n\\#{missing}\"\n=> 5\n"
    );
}

#[test]
fn runtime_repl_mode_allows_top_level_reassignment_and_redefinition() {
    let mut rt = Runtime::new(InMemoryFirestore::default());

    // Without REPL mode, reassignment is rejected
    let err = rt.run("a = 1\na = 2").unwrap_err();
    assert!(err.to_string().contains("reassignment is not allowed: a"));

    // Enable REPL mode
    rt.set_repl_mode(true);

    // Top-level variable reassignment works
    let out = rt.run("a = 2").unwrap();
    assert_eq!(out, Value::Int(2));
    assert_eq!(rt.run("a").unwrap(), Value::Int(2));

    // Top-level function definition and redefinition work
    rt.run("fn foo() { 10 }").unwrap();
    assert_eq!(rt.run("foo()").unwrap(), Value::Int(10));
    rt.run("fn foo() { 20 }").unwrap();
    assert_eq!(rt.run("foo()").unwrap(), Value::Int(20));

    // Builtins still cannot be redefined
    let err = rt.run("fn puts() { 1 }").unwrap_err();
    assert!(err.to_string().contains("cannot redefine builtin: puts"));

    // Inside function bodies, reassignment is still forbidden
    rt.run("fn bar() { x = 1\n x = 2 }").unwrap();
    let err = rt.run("bar()").unwrap_err();
    assert!(err.to_string().contains("reassignment is not allowed: x"));

    // Global variable names inspection
    let vars = rt.global_variable_names();
    assert!(vars.contains(&"a".to_string()));
    assert!(vars.contains(&"foo".to_string()));
}

#[test]
fn runtime_repl_mode_top_level_while_rebinds_counter() {
    let mut rt = Runtime::new(InMemoryFirestore::default());
    rt.set_repl_mode(true);
    assert_eq!(
        rt.run("i = 0\nwhile i < 3 { i = i + 1 }\ni").unwrap(),
        Value::Int(3)
    );

    rt.run("fn count() { j = 0\n while j < 3 { j = j + 1 }\n j }")
        .unwrap();
    let err = rt.run("count()").unwrap_err();
    assert!(err.to_string().contains("reassignment is not allowed: j"));
}

#[test]
fn repl_stream_runs_statements_preserves_state_and_handles_errors() {
    let mut rt = Runtime::new(InMemoryFirestore::default());

    let input = b"a = 10\n  \nb = a * 2\nb + 5\nundefined_var\nfn mul(x, y) {\n  x * y\n}\nmul(3, 4)\nexit\nignored_after_exit = 99\n";
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    run_stream(&mut rt, &input[..], &mut stdout, &mut stderr, false).unwrap();

    let out_str = String::from_utf8(stdout).unwrap();
    let lines: Vec<&str> = out_str.lines().collect();

    assert_eq!(lines[0], "=> 10");
    assert_eq!(lines[1], "=> 20");
    assert_eq!(lines[2], "=> 25");
    assert_eq!(lines[3], "=> nil");
    assert_eq!(lines[4], "=> 12");
    assert_eq!(lines.len(), 5);

    // Errors go to stderr, not stdout, and keep the positioned `error:` format.
    // Each completed REPL input is evaluated on its own, so `undefined_var`
    // reports from column 1 of its own buffer.
    let err_str = String::from_utf8(stderr).unwrap();
    let err_lines: Vec<&str> = err_str.lines().collect();
    assert_eq!(err_lines.len(), 1);
    assert!(
        err_lines[0].starts_with("error: 1:1: "),
        "stderr was: {err_str}"
    );
    assert!(
        err_lines[0].contains("undefined variable: undefined_var"),
        "stderr was: {err_str}"
    );

    // Verify exit stopped execution before reading later lines
    assert_eq!(rt.run("a").unwrap(), Value::Int(10));
    assert!(rt.run("ignored_after_exit").is_err());
}

#[test]
fn a_mismatched_closer_does_not_consume_the_next_input() {
    let mut rt = Runtime::new(InMemoryFirestore::default());
    for input in ["([)", "({]", "[[}", ") +"] {
        let script = format!("{input}\n2 + 3\nexit\n9\n");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_stream(&mut rt, script.as_bytes(), &mut stdout, &mut stderr, false).unwrap();
        assert_eq!(stdout, b"=> 5\n", "{input}");
        let error = String::from_utf8(stderr).unwrap();
        assert!(error.starts_with("error: 1:"), "{error}");
        assert_eq!(error.lines().count(), 1, "{error}");
    }
}

#[test]
fn repl_commands_list_modules_and_bindings_without_evaluating_values() {
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let input = b":vars\n:help\nz = \"private value\"\na = 3\nfn add(n) { n + a }\n  :vars  \n:help Storage\n:help IO.File\n:help IO\n";
    let (mut out, mut err) = (Vec::new(), Vec::new());
    run_stream(&mut rt, &input[..], &mut out, &mut err, true).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(err.is_empty(), "{err:?}");
    assert!(
        out.contains(":help") && out.contains(":vars") && out.contains("Firestore"),
        "{out}"
    );
    assert!(
        !out.contains("private value") && !out.contains("=>"),
        "{out}"
    );
    assert!(out.starts_with("(no bindings)\n"));
    assert!(out.lines().any(|line| line == "a add z"), "{out}");
    assert!(
        out.lines()
            .any(|line| line == "delete download exists metadata upload"),
        "{out}"
    );
    assert!(out.lines().any(|line| line == "read write"), "{out}");
    assert!(
        out.lines()
            .any(|line| line == "File args print read warn write"),
        "{out}"
    );
    assert_eq!(rt.run("add(2)").unwrap(), Value::Int(5));
}

#[test]
fn repl_type_help_lists_sorted_unique_methods_in_stream_and_quiet_modes() {
    let types = [
        ("Array", "map", "where"),
        ("Str", "upcase", "map"),
        ("Map", "keys", "upcase"),
        ("Bytes", "to_array", "keys"),
        ("Int", "times", "len"),
        ("Timestamp", "to_unix", "times"),
        ("CollectionRef", "doc", "map"),
        ("CollectionGroupRef", "where", "doc"),
        ("QueryRef", "where", "doc"),
    ];
    for quiet in [false, true] {
        let mut rt = Runtime::new(InMemoryFirestore::default());
        let mut query_methods = Vec::new();
        for (name, present, absent) in types {
            rt.run(&format!("{name} = 7")).unwrap();
            let input = format!(":help {name}\n");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            run_stream(&mut rt, input.as_bytes(), &mut out, &mut err, quiet).unwrap();
            assert!(err.is_empty(), "{name}: {err:?}");
            let out = String::from_utf8(out).unwrap();
            assert_eq!(out.lines().count(), 1, "{name}: {out}");
            let methods: Vec<_> = out.split_whitespace().collect();
            assert!(methods.windows(2).all(|pair| pair[0] < pair[1]), "{out}");
            for method in ["nil?", "to_s", "inspect", "type_of", present] {
                assert!(methods.contains(&method), "{name}: {method}: {out}");
            }
            assert!(!methods.contains(&absent), "{name}: {out}");
            assert_eq!(rt.run(name).unwrap(), Value::Int(7));
            if name.ends_with("Ref") {
                query_methods.push(
                    methods
                        .into_iter()
                        .filter(|method| *method != "doc")
                        .collect::<Vec<_>>()
                        .join(" "),
                );
            }
        }
        assert!(query_methods.windows(2).all(|pair| pair[0] == pair[1]));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run_stream(&mut rt, &b":help\n"[..], &mut out, &mut err, quiet).unwrap();
        assert!(err.is_empty(), "{err:?}");
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(":help [module|type]"), "{out}");
        let targets: Vec<_> = out
            .lines()
            .find(|line| line.starts_with("Types "))
            .unwrap()
            .split_whitespace()
            .skip(1)
            .collect();
        assert_eq!(targets, types.map(|(name, _, _)| name));
    }
}

#[test]
fn repl_type_help_preserves_bindings_modules_and_command_errors() {
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let input = b"Array = 7\n:help Array\n:help IO.File\n:help File\n:help Missing\n:help Array extra\n:help raise(\"called\")\n";
    let (mut out, mut err) = (Vec::new(), Vec::new());
    run_stream(&mut rt, &input[..], &mut out, &mut err, true).unwrap();
    let out = String::from_utf8(out).unwrap();
    let lines: Vec<_> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert_eq!(&lines[1..], ["read write", "read write"]);
    assert_eq!(rt.run("Array").unwrap(), Value::Int(7));
    assert_eq!(
        String::from_utf8(err).unwrap(),
        "error: unknown module Missing. Try :help\nerror: invalid REPL command. Try :help\nerror: unknown module raise(\"called\"). Try :help\n"
    );
}

#[test]
fn repl_commands_recover_and_do_not_intercept_multiline_strings() {
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let input = b":help Missing\n:vars more\n:unknown\n\"line\n:vars\nend\"\n2 + 3\nexit\n";
    let (mut out, mut err) = (Vec::new(), Vec::new());
    run_stream(&mut rt, &input[..], &mut out, &mut err, false).unwrap();
    let err = String::from_utf8(err).unwrap();
    assert_eq!(err.lines().count(), 3, "{err}");
    assert!(
        err.contains("unknown module") && err.contains(":help"),
        "{err}"
    );
    assert_eq!(out, b"=> \"line\\n:vars\\nend\"\n=> 5\n");
}

#[test]
fn repl_commands_complete_at_the_start_of_input() {
    use flare::repl::FlareHelper;
    use rustyline::{completion::Completer, history::DefaultHistory, Context};
    let helper = FlareHelper::new();
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);
    for (line, command) in [(":h", ":help"), ("  :v", ":vars")] {
        let (start, matches) = helper.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(&line[..start], &line[..line.find(':').unwrap()]);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].replacement, command);
    }
}

#[test]
fn repl_try_rescue_completeness_follows_the_parser() {
    for source in [
        "try { 1 }",
        "answer = try { 1 }\n\n# rescue { 2 }",
        "try { 1 } rescue",
        "try { 1 } rescue |",
        "try { 1 } rescue |\nerror\n",
        "try { 1 } rescue ||",
        "try { 1 } rescue |error|",
        "try { 1 } rescue { 2 } +",
        "try { 1 } rescue {\n",
    ] {
        assert!(!is_complete_input(source), "{source}");
    }
    for source in [
        "1 + 1",
        "if false { 1 }",
        "try { 1 } rescue { 2 }",
        "try { 1 + ; }",
        "try { 1 + ; } +",
        "try { 1 } wrong",
        "try { 1 } wrong +",
        "try { 1 } rescue +",
        "try { 1 } rescue |one, two",
        "try\n",
        "\"try { 1 }\"",
    ] {
        assert!(is_complete_input(source), "{source}");
    }
}

#[test]
fn repl_try_rescue_stream_matches_scripts() {
    for source in [
        "try { 1 / 0 }\nrescue { 42 }",
        "answer = try { 1 / 0 }\n\n# comment\nrescue\n{\n42\n}",
        "try { 1 / 0 }\nrescue |\nerror\n| { 42 }",
        "try { 1 / 0 }\nrescue |error|\n{ 42 }",
        "try { 1 / 0 }\nrescue ||\n{ 42 }",
        "try { 1 / 0 }\nrescue |\n|\n{ 42 }",
        "try { try { 1 / 0 }\nrescue { 1 / 0 } }\nrescue { 42 }",
        "[try { 1 / 0 }\nrescue { 42 }][0]",
        "fn answer() { try { 1 / 0 }\nrescue { 42 } }\nanswer()",
    ] {
        let mut script_rt = Runtime::new(InMemoryFirestore::default());
        assert_eq!(script_rt.run(source).unwrap(), Value::Int(42));
        let mut rt = Runtime::new(InMemoryFirestore::default());
        let input = format!("{source}\n7\n");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run_stream(&mut rt, input.as_bytes(), &mut out, &mut err, false).unwrap();
        assert!(
            err.is_empty(),
            "{source}: {}",
            String::from_utf8_lossy(&err)
        );
        assert!(out.ends_with(b"=> 42\n=> 7\n"), "{source}: {out:?}");
    }
}

#[test]
fn repl_try_rescue_eof_and_interrupt_recover() {
    use flare::repl::run_repl_loop;
    use rustyline::error::ReadlineError;

    for source in ["try { 1 }\n", "try { 1 }\nrescue\n", "try { 1 } rescue |\n"] {
        let mut rt = Runtime::new(InMemoryFirestore::default());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let error = run_stream(&mut rt, source.as_bytes(), &mut out, &mut err, false).unwrap_err();
        assert_eq!(error.to_string(), "incomplete input at end of stream");
        assert!(out.is_empty() && err.is_empty());
    }
    for interrupt in [ReadlineError::Eof, ReadlineError::Interrupted] {
        let mut rt = Runtime::new(InMemoryFirestore::default());
        let mut lines = [Ok("try { 1 }".into()), Err(interrupt), Ok("7".into())].into_iter();
        let (mut prompts, mut history, mut out, mut err) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        run_repl_loop(
            &mut rt,
            |_, prompt| {
                prompts.push(prompt.to_string());
                lines.next().unwrap_or(Err(ReadlineError::Eof))
            },
            |entry| history.push(entry.to_string()),
            &mut out,
            &mut err,
            false,
        )
        .unwrap();
        assert_eq!(prompts, ["fl> ", "fl* ", "fl> ", "fl> "]);
        assert_eq!(history, ["7"]);
        assert!(out.ends_with(b"=> 7\n") && err.is_empty());
    }
}

#[test]
fn repl_try_rescue_errors_and_limits_recover() {
    for (source, limits, message) in [
        (
            "try { 1 + ; }",
            flare::RuntimeLimits::default(),
            "unexpected token",
        ),
        (
            "try { 1 }\nwrong",
            flare::RuntimeLimits::default(),
            "expected `rescue`",
        ),
        (
            "try { 1 }\n# a long comment",
            flare::RuntimeLimits::default().with_max_source_bytes(20),
            "source size limit exceeded",
        ),
        (
            "try { 1 }",
            flare::RuntimeLimits::default().with_max_tokens(3),
            "token limit exceeded",
        ),
        (
            "try { if true { 1 } }",
            flare::RuntimeLimits::default().with_max_parser_depth(1),
            "parser nesting limit exceeded",
        ),
    ] {
        let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
        let input = format!("{source}\n7\n");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run_stream(&mut rt, input.as_bytes(), &mut out, &mut err, false).unwrap();
        assert_eq!(out, b"=> 7\n");
        assert!(String::from_utf8(err).unwrap().contains(message));
    }
}

#[test]
fn repl_stream_hints_at_stray_continuations_without_waiting() {
    // Each REPL submission is evaluated on its own (spec §10): a line that
    // starts with `.`, `else`, or `rescue` cannot continue the one before it.
    // The hint tells the author the previous line has already run and how
    // to keep the construct on one line, without the REPL buffering the next
    // physical line (piped drivers would hang).
    let input = b"[1, 2, 3]\n.len()\nif false { 1 }\nelse { 2 }\nrescue |e| { 2 }\nelsewhere\n";
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    run_stream(&mut rt, &input[..], &mut stdout, &mut stderr, false).unwrap();

    let err_lines: Vec<&str> = std::str::from_utf8(&stderr).unwrap().lines().collect();
    assert_eq!(
        err_lines.len(),
        7,
        "one error line and one hint per stray clause, and an error without one, got {err_lines:?}"
    );
    assert!(
        err_lines[0].contains("unexpected token: `.`"),
        "{err_lines:?}"
    );
    assert!(
        err_lines[1].starts_with("hint: the previous line has already run")
            && err_lines[1].contains("end that line with `.`"),
        "{err_lines:?}"
    );
    assert!(
        err_lines[2].contains("unexpected token: `else`"),
        "{err_lines:?}"
    );
    assert!(
        err_lines[3].starts_with("hint: the previous line has already run")
            && err_lines[3].contains("`} else {`"),
        "{err_lines:?}"
    );
    assert!(
        err_lines[4].contains("unexpected token: `rescue`"),
        "{err_lines:?}"
    );
    assert!(
        err_lines[5].starts_with("hint:")
            && err_lines[5].contains("must follow a `try { ... }` body"),
        "{err_lines:?}"
    );
}

#[test]
fn repl_stream_and_completeness_strip_exactly_one_leading_bom() {
    assert!(is_complete_input("\u{feff}1 + 2"));

    let mut rt = Runtime::new(InMemoryFirestore::default());
    let input = "\u{feff}1 + 2\n\u{feff}\u{feff}3\n";
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    run_stream(&mut rt, input.as_bytes(), &mut stdout, &mut stderr, false).unwrap();

    assert_eq!(String::from_utf8(stdout).unwrap(), "=> 3\n");
    let errors = String::from_utf8(stderr).unwrap();
    assert!(
        errors.contains("error: 1:1: unexpected char"),
        "second BOM should be rejected, stderr was: {errors}"
    );
}

#[test]
fn repl_stream_and_interactive_agree_on_stdout_stderr_separation() {
    use flare::repl::run_repl_loop;
    use rustyline::error::ReadlineError;

    let input = "1 + 1\nundefined_x\n";

    let mut stream_rt = Runtime::new(InMemoryFirestore::default());
    let mut stream_stdout = Vec::new();
    let mut stream_stderr = Vec::new();
    run_stream(
        &mut stream_rt,
        input.as_bytes(),
        &mut stream_stdout,
        &mut stream_stderr,
        false,
    )
    .unwrap();

    let mut interactive_rt = Runtime::new(InMemoryFirestore::default());
    let mut interactive_stdout = Vec::new();
    let mut interactive_stderr = Vec::new();
    let mut lines = input
        .lines()
        .map(|line| Ok(line.to_string()))
        .collect::<Vec<Result<String, ReadlineError>>>()
        .into_iter();
    run_repl_loop(
        &mut interactive_rt,
        |_rt, _prompt| lines.next().unwrap_or(Err(ReadlineError::Eof)),
        |_entry| {},
        &mut interactive_stdout,
        &mut interactive_stderr,
        false,
    )
    .unwrap();

    // Both modes print results to stdout and the positioned error to stderr.
    let stream_stdout = String::from_utf8(stream_stdout).unwrap();
    let interactive_stdout = String::from_utf8(interactive_stdout).unwrap();
    assert_eq!(stream_stdout, "=> 2\n");
    assert_eq!(stream_stdout, interactive_stdout);

    let stream_stderr = String::from_utf8(stream_stderr).unwrap();
    let interactive_stderr = String::from_utf8(interactive_stderr).unwrap();
    assert_eq!(
        stream_stderr,
        "error: 1:1: undefined variable: undefined_x\n"
    );
    assert_eq!(stream_stderr, interactive_stderr);
}

#[test]
fn repl_completion_handles_unicode_and_cursor_boundaries() {
    use flare::repl::FlareHelper;
    use rustyline::completion::Completer;
    use rustyline::history::DefaultHistory;
    use rustyline::Context;

    let helper = FlareHelper::new();
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);

    // Normal prefix
    let (start, matches) = helper.complete("pu", 2, &ctx).unwrap();
    assert_eq!(start, 0);
    assert!(matches.iter().any(|m| m.display == "puts"));

    // Unicode in line before completion
    let line = "x = \"こんにちは\" + pu";
    let (start, matches) = helper.complete(line, line.len(), &ctx).unwrap();
    assert_eq!(&line[start..], "pu");
    assert!(matches.iter().any(|m| m.display == "puts"));

    // Only the name before the cursor counts
    let (start, matches) = helper.complete("pu + x", 2, &ctx).unwrap();
    assert_eq!(start, 0);
    assert!(matches.iter().any(|m| m.display == "puts"));

    // Cursor landing inside multibyte character does not panic
    let jp = "あいうえお";
    for pos in 0..=jp.len() {
        let res = helper.complete(jp, pos, &ctx);
        assert!(res.is_ok());
    }
}

#[test]
fn repl_module_completion_matches_registry() {
    use flare::repl::FlareHelper;
    use rustyline::{completion::Completer, history::DefaultHistory, Context};

    let helper = FlareHelper::new();
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);
    let registry = flare::builtin_module_methods();
    for (module, _) in &registry {
        let mut expected: Vec<_> = registry
            .iter()
            .filter(|(m, _)| m == module)
            .map(|(_, name)| *name)
            .collect();
        expected.sort();
        expected.dedup();
        let mut receivers = vec![module.name()];
        if module.name() == "File" {
            receivers.push("IO.File");
        }
        for receiver in receivers {
            let line = format!("{receiver}.");
            let (start, matches) = helper.complete(&line, line.len(), &ctx).unwrap();
            assert_eq!(start, line.len());
            let actual: Vec<_> = matches.iter().map(|m| m.replacement.as_str()).collect();
            assert_eq!(actual, expected, "{line}");
            assert!(matches.iter().all(|m| m.display == m.replacement));
        }
    }
}

#[test]
fn repl_module_completion_filters_and_replaces_only_cursor_suffix() {
    use flare::repl::FlareHelper;
    use rustyline::{completion::Completer, history::DefaultHistory, Context};

    let helper = FlareHelper::new();
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);
    for (line, suffix, expected) in [
        ("Storage.up", "up", "upload"),
        ("JSON.g", "g", "generate"),
        ("JSON&.g", "g", "generate"),
        ("IO.File&.re", "re", "read"),
        ("IO.File.re", "re", "read"),
        ("IO.pr", "pr", "print"),
        ("puts(Storage.up)", "up", "upload"),
        ("x = [JSON.g]", "g", "generate"),
        ("x = \"こんにちは\" + Storage.up", "up", "upload"),
    ] {
        let pos = line.rfind(suffix).unwrap() + suffix.len();
        let (start, matches) = helper.complete(line, pos, &ctx).unwrap();
        assert_eq!(&line[start..pos], suffix);
        let names: Vec<_> = matches.iter().map(|m| m.replacement.as_str()).collect();
        assert_eq!(names, [expected], "{line}");
        let replaced = format!("{}{}{}", &line[..start], names[0], &line[pos..]);
        assert_eq!(replaced, line.replacen(suffix, expected, 1));
    }
    for pos in [1, "あStorage.up".len() + 1] {
        assert!(helper
            .complete("あStorage.up", pos, &ctx)
            .unwrap()
            .1
            .is_empty());
    }
    assert!(helper
        .complete("JSON.unknown", 12, &ctx)
        .unwrap()
        .1
        .is_empty());
}

#[test]
fn repl_value_completion_uses_registry_and_preserves_globals() {
    use flare::repl::FlareHelper;
    use rustyline::{completion::Completer, history::DefaultHistory, Context};

    let helper = FlareHelper::new();
    helper.set_candidates(vec!["garden".into(), "project".into()]);
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);
    let methods = flare::value_method_names();
    for line in [
        "unknown.g",
        "obj.JSON.g",
        "obj.IO.File.g",
        "myJSON.g",
        "日本JSON.g",
    ] {
        let (_, matches) = helper.complete(line, line.len(), &ctx).unwrap();
        let names: Vec<_> = matches.iter().map(|m| m.replacement.as_str()).collect();
        let expected: Vec<_> = methods
            .iter()
            .copied()
            .filter(|name| name.starts_with('g'))
            .collect();
        assert_eq!(names, expected, "{line}");
    }
    for line in [
        "unknown.",
        "q.",
        "[1, 2].",
        "obj.JSON.",
        "obj.IO.File.",
        "JSON.parse().",
        "値&.",
    ] {
        let (start, matches) = helper.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(start, line.len());
        let names: Vec<_> = matches.iter().map(|m| m.replacement.as_str()).collect();
        assert_eq!(names, methods, "{line}");
        assert!(matches.iter().all(|m| m.display == m.replacement));
    }
    assert!(helper.complete("", 0, &ctx).unwrap().1.is_empty());
    let (_, matches) = helper.complete("g", 1, &ctx).unwrap();
    assert_eq!(matches[0].replacement, "garden");
    let (_, matches) = helper.complete("pr", 2, &ctx).unwrap();
    assert_eq!(matches[0].replacement, "project");
}

#[test]
fn repl_value_completion_filters_suffixes_and_cursor_boundaries() {
    use flare::repl::FlareHelper;
    use rustyline::{completion::Completer, history::DefaultHistory, Context};

    let helper = FlareHelper::new();
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);
    for (line, suffix, expected) in [
        ("q.wh", "wh", "where"),
        ("q.co", "co", "count"),
        ("col(\"users\").or", "or", "order_by"),
        ("[1, 2].ma", "ma", "map"),
        ("puts(値.wh)", "wh", "where"),
        ("x = \"こんにちは\" + 値&.wh", "wh", "where"),
        ("puts(\"must not run\").co", "co", "count"),
        ("値.nil? + 1", "nil?", "nil?"),
        ("[1].empty?", "empty?", "empty?"),
        ("[1].include?", "include?", "include?"),
    ] {
        let pos = line.rfind(suffix).unwrap() + suffix.len();
        let (start, matches) = helper.complete(line, pos, &ctx).unwrap();
        assert_eq!(&line[start..pos], suffix);
        let names: Vec<_> = matches.iter().map(|m| m.replacement.as_str()).collect();
        assert!(names.contains(&expected), "{line}: {names:?}");
        assert!(names.iter().all(|name| name.starts_with(suffix)));
        assert!(!names
            .iter()
            .any(|name| ["while", "col", "col_group"].contains(name)));
        let replaced = format!("{}{}{}", &line[..start], expected, &line[pos..]);
        assert_eq!(replaced, line.replacen(suffix, expected, 1));
    }
    for line in ["q.unknown", "q.日本", "q.where日本", "q.nil??"] {
        assert!(helper
            .complete(line, line.len(), &ctx)
            .unwrap()
            .1
            .is_empty());
    }
    let line = "値.wh";
    for pos in [1, 2, line.len() + 1] {
        assert!(helper.complete(line, pos, &ctx).unwrap().1.is_empty());
    }
}

#[test]
fn repl_stream_enforces_source_size_budget_on_pending_buffer() {
    let limits = flare::RuntimeLimits::default().with_max_source_bytes(20);
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);

    let input = b"\"very long unterminated string that exceeds twenty bytes\n1 + 1\n";
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    run_stream(&mut rt, &input[..], &mut stdout, &mut stderr, false).unwrap();

    assert_eq!(String::from_utf8(stdout).unwrap(), "=> 2\n");
    let err_str = String::from_utf8(stderr).unwrap();
    assert!(
        err_str.contains("error: source size limit exceeded"),
        "stderr was: {err_str}"
    );
}

#[test]
fn repl_stream_diagnoses_incomplete_input_at_eof() {
    let mut rt = Runtime::new(InMemoryFirestore::default());

    let mut output = Vec::new();
    let mut err_output = Vec::new();
    run_stream(
        &mut rt,
        &b"1 + 1\n"[..],
        &mut output,
        &mut err_output,
        false,
    )
    .unwrap();
    assert_eq!(String::from_utf8(output).unwrap(), "=> 2\n");
    assert!(err_output.is_empty());

    let mut output = Vec::new();
    let mut err_output = Vec::new();
    let err = run_stream(
        &mut rt,
        &b"1 + 1\nfn unfinished() {\n"[..],
        &mut output,
        &mut err_output,
        false,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("incomplete input at end of stream"),
        "block EOF error was: {err}"
    );
    assert_eq!(String::from_utf8(output).unwrap(), "=> 2\n");
    assert!(err_output.is_empty());

    let mut output = Vec::new();
    let mut err_output = Vec::new();
    let err = run_stream(
        &mut rt,
        &b"[1, 2,\n"[..],
        &mut output,
        &mut err_output,
        false,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("incomplete input at end of stream"),
        "array EOF error was: {err}"
    );
    assert!(output.is_empty());
    assert!(err_output.is_empty());

    let mut output = Vec::new();
    let mut err_output = Vec::new();
    let err = run_stream(
        &mut rt,
        &b"\"unterminated\n"[..],
        &mut output,
        &mut err_output,
        false,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("incomplete input at end of stream"),
        "string EOF error was: {err}"
    );
    assert!(output.is_empty());
    assert!(err_output.is_empty());

    let mut output = Vec::new();
    let mut err_output = Vec::new();
    run_stream(&mut rt, &b""[..], &mut output, &mut err_output, false).unwrap();
    assert!(output.is_empty());
    assert!(err_output.is_empty());
}

#[test]
fn repl_loop_handles_continuation_prompt_and_syntax_error_recovery() {
    use flare::repl::run_repl_loop;
    use rustyline::error::ReadlineError;

    let mut rt = Runtime::new(InMemoryFirestore::default());

    let mut prompts = Vec::new();
    let mut history = Vec::new();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    let lines = vec![
        Ok("fn broken() {".to_string()),
        Ok("  let invalid = 1 + ;".to_string()),
        Ok("}".to_string()),
        Ok("1 + 1".to_string()),
        Ok("exit".to_string()),
    ];
    let mut line_iter = lines.into_iter();

    run_repl_loop(
        &mut rt,
        |_rt, prompt| {
            prompts.push(prompt.to_string());
            line_iter.next().unwrap_or(Err(ReadlineError::Eof))
        },
        |entry| history.push(entry.to_string()),
        &mut stdout,
        &mut stderr,
        false,
    )
    .unwrap();

    assert_eq!(prompts, vec!["fl> ", "fl* ", "fl* ", "fl> ", "fl> "]);
    assert_eq!(
        history,
        vec!["fn broken() {\n  let invalid = 1 + ;\n}", "1 + 1"]
    );

    let err_str = String::from_utf8(stderr).unwrap();
    assert!(err_str.contains("error:"));

    let out_str = String::from_utf8(stdout).unwrap();
    assert!(out_str.contains("=> 2"));
}

#[test]
fn repl_loop_handles_ctrl_c_interrupted_branches() {
    use flare::repl::run_repl_loop;
    use rustyline::error::ReadlineError;

    let mut rt = Runtime::new(InMemoryFirestore::default());

    let mut prompts = Vec::new();
    let mut history = Vec::new();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    let lines = vec![
        Err(ReadlineError::Interrupted),
        Ok("fn pending() {".to_string()),
        Err(ReadlineError::Interrupted),
        Ok("10 + 20".to_string()),
        Ok("exit".to_string()),
    ];
    let mut line_iter = lines.into_iter();

    run_repl_loop(
        &mut rt,
        |_rt, prompt| {
            prompts.push(prompt.to_string());
            line_iter.next().unwrap_or(Err(ReadlineError::Eof))
        },
        |entry| history.push(entry.to_string()),
        &mut stdout,
        &mut stderr,
        false,
    )
    .unwrap();

    assert_eq!(prompts, vec!["fl> ", "fl> ", "fl* ", "fl> ", "fl> "]);
    assert_eq!(history, vec!["10 + 20"]);

    let out_str = String::from_utf8(stdout).unwrap();
    assert!(out_str.contains("^C\n^C\n=> 30"));
}

#[test]
fn repl_loop_handles_ctrl_d_eof_branches() {
    use flare::repl::run_repl_loop;
    use rustyline::error::ReadlineError;

    let mut rt = Runtime::new(InMemoryFirestore::default());

    let mut prompts = Vec::new();
    let mut history = Vec::new();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    let lines = vec![
        Ok("fn pending() {".to_string()),
        Err(ReadlineError::Eof),
        Ok("42".to_string()),
        Err(ReadlineError::Eof),
    ];
    let mut line_iter = lines.into_iter();

    run_repl_loop(
        &mut rt,
        |_rt, prompt| {
            prompts.push(prompt.to_string());
            line_iter.next().unwrap_or(Err(ReadlineError::Eof))
        },
        |entry| history.push(entry.to_string()),
        &mut stdout,
        &mut stderr,
        false,
    )
    .unwrap();

    assert_eq!(prompts, vec!["fl> ", "fl* ", "fl> ", "fl> "]);
    assert_eq!(history, vec!["42"]);

    let out_str = String::from_utf8(stdout).unwrap();
    assert!(out_str.contains("=> 42"));
}

/// What the REPL saves in its history when somebody types these lines.
fn history_of<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut lines = lines.into_iter().map(str::to_string);
    let mut history = Vec::new();
    flare::repl::run_repl_loop(
        &mut Runtime::new(InMemoryFirestore::default()),
        |_, _| lines.next().ok_or(rustyline::error::ReadlineError::Eof),
        |entry| history.push(entry.to_string()),
        std::io::sink(),
        std::io::sink(),
        false,
    )
    .unwrap();
    history
}

#[test]
fn an_input_with_a_password_is_not_saved_in_the_history() {
    let functions = [
        "fn login(email, password) { Auth.sign_in(email, password) }",
        "fn misspelled(email, password) { Auht.sign_up(email, password) }",
        "fn repeated(password) { auth_sign_in(email: password, email: password) }",
    ];
    for input in [
        r#"auth_sign_up("a@example.com", "password")"#,
        r#"user = Auth . sign_in("a@example.com", "password")"#,
        "Auth.\n  sign_in(\n    \"a@example.com\",\n    \"password\"\n  )",
        r#"AUTH.SIGN_IN("a@example.com", "password")"#,
        r#"auth_sign_inn("a@example.com", "password")"#,
        r#"aut_sign_in("a@example.com", "password")"#,
        r#"Auth.sign _in("a@example.com", "password")"#,
        r#"1auth_sign_in("a@example.com", "password")"#,
        r#"auth_sign_in("a@example.com", "password") & 1"#,
        r#"login("a@example.com", "password")"#,
        r#"login("not an email", "password")"#,
        r#"misspelled("a@example.com", "password")"#,
        r#"repeated("password")"#,
    ] {
        let lines = functions.into_iter().chain(input.lines()).chain(["1 + 1"]);
        assert_eq!(history_of(lines), ["1 + 1"], "{input}");
    }
}

#[test]
fn every_other_input_is_saved_in_the_history() {
    let inputs = [
        "auth_current_user()",
        "Auth.sign_out()",
        "design = 1",
        r#"password = "secret""#,
    ];
    assert_eq!(history_of(inputs), inputs);
    assert_eq!(history_of(["[1,", "2]"]), ["[1,\n2]"]);
}

#[test]
fn repl_options_resolution_respects_env_and_flags() {
    use flare::repl::ReplOptions;
    use std::path::PathBuf;

    // Default with HOME
    let opts = ReplOptions::resolve_from(|k| match k {
        "HOME" => Some("/tmp/test_home".into()),
        _ => None,
    });
    assert!(!opts.no_history);
    assert_eq!(
        opts.history_file,
        Some(PathBuf::from("/tmp/test_home/.fl_history"))
    );

    // FL_NO_HISTORY=1
    let opts = ReplOptions::resolve_from(|k| match k {
        "HOME" => Some("/tmp/test_home".into()),
        "FL_NO_HISTORY" => Some("1".into()),
        _ => None,
    });
    assert!(opts.no_history);
    assert_eq!(opts.history_file, None);

    // FL_NO_HISTORY=true
    let opts = ReplOptions::resolve_from(|k| match k {
        "FL_NO_HISTORY" => Some("true".into()),
        _ => None,
    });
    assert!(opts.no_history);
    assert_eq!(opts.history_file, None);

    // FL_HISTORY_FILE
    let opts = ReplOptions::resolve_from(|k| match k {
        "HOME" => Some("/tmp/test_home".into()),
        "FL_HISTORY_FILE" => Some("/custom/history".into()),
        _ => None,
    });
    assert!(!opts.no_history);
    assert_eq!(opts.history_file, Some(PathBuf::from("/custom/history")));

    // FL_NO_HISTORY takes precedence over FL_HISTORY_FILE
    let opts = ReplOptions::resolve_from(|k| match k {
        "FL_HISTORY_FILE" => Some("/custom/history".into()),
        "FL_NO_HISTORY" => Some("1".into()),
        _ => None,
    });
    assert!(opts.no_history);
    assert_eq!(opts.history_file, None);

    // with_no_history builder
    let opts = ReplOptions::resolve_from(|k| match k {
        "FL_HISTORY_FILE" => Some("/custom/history".into()),
        _ => None,
    })
    .with_no_history(true);
    assert!(opts.no_history);
    assert_eq!(opts.history_file, None);

    // with_history_file does not override no_history
    let opts = ReplOptions::resolve_from(|k| match k {
        "FL_NO_HISTORY" => Some("1".into()),
        _ => None,
    })
    .with_history_file(Some(PathBuf::from("/custom/history")));
    assert!(opts.no_history);
    assert_eq!(opts.history_file, None);
}

#[cfg(unix)]
#[test]
fn history_file_permissions_are_0600() {
    use flare::repl::{ensure_file_0600, set_file_mode_0600};
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir_in("/tmp").unwrap();
    let history_path = temp_dir.path().join("sub").join(".fl_history");

    // ensure_file_0600 creates parent dir and file with 0600
    ensure_file_0600(&history_path).unwrap();
    let meta = std::fs::metadata(&history_path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);

    // Change permissions to 0644 then set_file_mode_0600 tightens back to 0600
    std::fs::set_permissions(&history_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let meta = std::fs::metadata(&history_path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o644);

    set_file_mode_0600(&history_path).unwrap();
    let meta = std::fs::metadata(&history_path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
}

#[test]
fn repl_completions_include_all_builtins_and_no_methods() {
    use flare::repl::{default_candidates, FlareHelper};
    use rustyline::completion::Completer;
    use rustyline::history::DefaultHistory;
    use rustyline::Context;

    let helper = FlareHelper::new();
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);
    let candidates = default_candidates();

    for name in flare::builtin_names() {
        assert!(
            candidates.contains(&name.to_string()),
            "missing builtin completion candidate: {name}"
        );
    }

    let (_, matches) = helper.complete("no", 2, &ctx).unwrap();
    assert!(matches.iter().any(|m| m.display == "now"));

    let (_, matches) = helper.complete("le", 2, &ctx).unwrap();
    assert!(matches.iter().any(|m| m.display == "len"));

    for not_builtin in &["where", "order_by", "limit", "offset", "count", "map"] {
        assert!(
            !flare::builtin_names().contains(not_builtin),
            "builtin_names contains non-builtin method: {not_builtin}"
        );
        assert!(
            !candidates.contains(&not_builtin.to_string()),
            "candidates contains non-builtin method: {not_builtin}"
        );
    }
}

#[test]
fn repl_helper_default_matches_new() {
    use flare::repl::FlareHelper;
    use rustyline::completion::Completer;
    use rustyline::history::DefaultHistory;
    use rustyline::Context;

    let default_helper = FlareHelper::default();
    let new_helper = FlareHelper::new();
    let history = DefaultHistory::new();
    let ctx = Context::new(&history);

    let (_, default_matches) = default_helper.complete("pu", 2, &ctx).unwrap();
    let (_, new_matches) = new_helper.complete("pu", 2, &ctx).unwrap();

    let default_displays: Vec<String> = default_matches.iter().map(|m| m.display.clone()).collect();
    let new_displays: Vec<String> = new_matches.iter().map(|m| m.display.clone()).collect();

    assert_eq!(default_displays, new_displays);
    assert!(
        default_displays.iter().any(|d| d == "puts"),
        "FlareHelper::default() missing 'puts' completion: {default_displays:?}"
    );

    for prefix in &["no", "le", "Fi"] {
        let (_, d_matches) = default_helper.complete(prefix, prefix.len(), &ctx).unwrap();
        let (_, n_matches) = new_helper.complete(prefix, prefix.len(), &ctx).unwrap();
        let d: Vec<String> = d_matches.iter().map(|m| m.display.clone()).collect();
        let n: Vec<String> = n_matches.iter().map(|m| m.display.clone()).collect();
        assert_eq!(d, n, "default/new differ for prefix {prefix:?}");
    }
}

#[cfg(unix)]
#[test]
fn history_file_directory_is_rejected_without_chmodding_it() {
    use flare::repl::{ensure_file_0600, prepare_history_file, ReplOptions};
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let history_dir = temp_dir.path().join("history-dir");
    let nested = history_dir.join("sub");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::set_permissions(&history_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(nested.join("secret.txt"), "secret").unwrap();

    // The low-level helper rejects the directory before chmodding it.
    let err = ensure_file_0600(&history_dir).unwrap_err();
    assert!(err.to_string().contains("directory"), "{err}");
    let err = ensure_file_0600(&nested.join("secret.txt/history")).unwrap_err();
    assert!(err.to_string().contains("cannot inspect"), "{err}");
    let mode = std::fs::metadata(&history_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o755, "directory permissions must be untouched");
    assert_eq!(
        std::fs::read_to_string(nested.join("secret.txt")).unwrap(),
        "secret"
    );

    // The enable/disable decision reports a warning and disables history.
    let options = ReplOptions {
        history_file: Some(history_dir.clone()),
        no_history: false,
        quiet: false,
    };
    let mut warn = Vec::new();
    assert!(prepare_history_file(&options, &mut warn).is_none());
    let warning = String::from_utf8(warn).unwrap();
    assert!(warning.starts_with("warning: "), "warning was: {warning}");
    assert!(warning.contains("directory"), "warning was: {warning}");
    assert_eq!(
        std::fs::metadata(&history_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
}

#[cfg(unix)]
#[test]
fn history_file_symlink_is_rejected_without_touching_target() {
    use flare::repl::{ensure_file_0600, prepare_history_file, ReplOptions};
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let target = temp_dir.path().join("target.txt");
    std::fs::write(&target, "ORIGINAL FILE CONTENT\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let link = temp_dir.path().join("history-link");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let err = ensure_file_0600(&link).unwrap_err();
    assert!(err.to_string().contains("symbolic link"), "{err}");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o644,
        "symlink target permissions must be untouched"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "ORIGINAL FILE CONTENT\n",
        "symlink target contents must be untouched"
    );
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());

    // The decision path also refuses the symlink and warns.
    let options = ReplOptions {
        history_file: Some(link.clone()),
        no_history: false,
        quiet: false,
    };
    let mut warn = Vec::new();
    assert!(prepare_history_file(&options, &mut warn).is_none());
    let warning = String::from_utf8(warn).unwrap();
    assert!(warning.contains("symbolic link"), "warning was: {warning}");

    // A dangling symlink is rejected too instead of creating its target.
    let missing_target = temp_dir.path().join("missing-target");
    let dangling = temp_dir.path().join("dangling-history");
    std::os::unix::fs::symlink(&missing_target, &dangling).unwrap();
    assert!(ensure_file_0600(&dangling).is_err());
    assert!(!missing_target.exists());
    assert!(std::fs::symlink_metadata(&dangling)
        .unwrap()
        .file_type()
        .is_symlink());

    // A regular-file path is still accepted and tightened to 0600.
    let regular = temp_dir.path().join("regular-history");
    std::fs::write(&regular, "").unwrap();
    std::fs::set_permissions(&regular, std::fs::Permissions::from_mode(0o644)).unwrap();
    let options = ReplOptions {
        history_file: Some(regular.clone()),
        no_history: false,
        quiet: false,
    };
    let mut warn = Vec::new();
    assert_eq!(
        prepare_history_file(&options, &mut warn),
        Some(regular.clone())
    );
    assert!(
        warn.is_empty(),
        "unexpected warnings: {}",
        String::from_utf8_lossy(&warn)
    );
    assert_eq!(
        std::fs::metadata(&regular).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[cfg(unix)]
#[test]
fn history_file_special_file_is_rejected() {
    use flare::repl::ensure_file_0600;
    use std::os::unix::fs::FileTypeExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let socket = temp_dir.path().join("history.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

    let err = ensure_file_0600(&socket).unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "{err}");
    assert!(std::fs::symlink_metadata(&socket)
        .unwrap()
        .file_type()
        .is_socket());
}

#[test]
fn prepare_history_file_respects_disabled_history() {
    use flare::repl::{prepare_history_file, ReplOptions};

    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("history");
    let options = ReplOptions {
        history_file: Some(path.clone()),
        no_history: true,
        quiet: false,
    };
    let mut warn = Vec::new();

    assert!(prepare_history_file(&options, &mut warn).is_none());
    assert!(
        warn.is_empty(),
        "warnings: {}",
        String::from_utf8_lossy(&warn)
    );
    assert!(!path.exists(), "--no-history must not create the file");
}

/// A logical multi-megabyte physical line produced without allocating it in
/// the test, followed by a complete script line. This exercises the bounded
/// stream reader's discard path and proves the REPL continues afterward.
struct HugeLineThenTail {
    remaining: usize,
    tail: std::io::Cursor<&'static [u8]>,
}

impl std::io::Read for HugeLineThenTail {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining > 0 {
            let count = self.remaining.min(buf.len());
            buf[..count].fill(b'a');
            self.remaining -= count;
            return Ok(count);
        }
        std::io::Read::read(&mut self.tail, buf)
    }
}

#[test]
fn repl_stream_oversized_physical_line_is_bounded_and_recovers() {
    let limits = flare::RuntimeLimits::default().with_max_source_bytes(1024);
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let input = std::io::BufReader::new(HugeLineThenTail {
        remaining: 8 * 1024 * 1024,
        tail: std::io::Cursor::new(b"\n1 + 1\n"),
    });
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    run_stream(&mut rt, input, &mut stdout, &mut stderr, false).unwrap();

    assert_eq!(String::from_utf8(stdout).unwrap(), "=> 2\n");
    assert_eq!(
        String::from_utf8(stderr).unwrap(),
        "error: source size limit exceeded (max 1024)\n"
    );
}

#[test]
fn repl_stream_source_budget_preserves_exact_limit_multiline_and_unlimited() {
    // A line exactly at the budget succeeds even without a trailing newline.
    let mut rt = Runtime::with_limits(
        InMemoryFirestore::default(),
        flare::RuntimeLimits::default().with_max_source_bytes(5),
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    run_stream(&mut rt, &b"1 + 1"[..], &mut stdout, &mut stderr, false).unwrap();
    assert_eq!(String::from_utf8(stdout).unwrap(), "=> 2\n");
    assert!(stderr.is_empty());

    // CRLF input, multiline continuation, and a later line all fit the same
    // per-line and cumulative budget.
    let mut rt = Runtime::with_limits(
        InMemoryFirestore::default(),
        flare::RuntimeLimits::default().with_max_source_bytes(64),
    );
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let input = b"fn add(a, b) {\r\n  a + b\r\n}\r\nadd(20, 22)\r\n";
    run_stream(&mut rt, &input[..], &mut stdout, &mut stderr, false).unwrap();
    assert_eq!(String::from_utf8(stdout).unwrap(), "=> nil\n=> 42\n");
    assert!(stderr.is_empty());

    // With max_source_bytes disabled, a line longer than the default CLI
    // source budget is still read and evaluated as before.
    let mut limits = flare::RuntimeLimits::default();
    limits.max_source_bytes = None;
    let mut rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let input = format!(
        "#{}\r\n1 + 1\n",
        "a".repeat(flare::DEFAULT_MAX_SOURCE_BYTES + 32)
    );
    run_stream(&mut rt, input.as_bytes(), &mut stdout, &mut stderr, false).unwrap();
    assert_eq!(String::from_utf8(stdout).unwrap(), "=> nil\n=> 2\n");
    assert!(stderr.is_empty());
}
#[test]
fn repl_result_display_respects_max_string_bytes_in_stream_and_interactive() {
    use flare::repl::run_repl_loop;
    use rustyline::error::ReadlineError;

    let limits = flare::RuntimeLimits::default().with_max_string_bytes(32);
    let control = "\u{0001}".repeat(8);
    let script = format!("s = \"{control}\"; v = [s, s]; v");
    let input = format!("{script}\n\"hi\"\n1 + 1\n");
    let expected_stdout = "=> \"hi\"\n=> 2\n";
    let expected_stderr = "error: 1:1: string size limit exceeded (max 32)\n";

    let mut stream_rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let mut stream_stdout = Vec::new();
    let mut stream_stderr = Vec::new();
    run_stream(
        &mut stream_rt,
        input.as_bytes(),
        &mut stream_stdout,
        &mut stream_stderr,
        false,
    )
    .unwrap();
    assert_eq!(String::from_utf8(stream_stdout).unwrap(), expected_stdout);
    assert_eq!(String::from_utf8(stream_stderr).unwrap(), expected_stderr);

    let mut interactive_rt = Runtime::with_limits(InMemoryFirestore::default(), limits);
    let mut lines = [script.as_str(), "\"hi\"", "1 + 1", "exit"]
        .into_iter()
        .map(|line| Ok(line.to_string()))
        .chain(std::iter::once(Err(ReadlineError::Eof)));
    let mut interactive_stdout = Vec::new();
    let mut interactive_stderr = Vec::new();
    run_repl_loop(
        &mut interactive_rt,
        |_rt, _prompt| lines.next().unwrap_or(Err(ReadlineError::Eof)),
        |_entry| {},
        &mut interactive_stdout,
        &mut interactive_stderr,
        false,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(interactive_stdout).unwrap(),
        expected_stdout
    );
    assert_eq!(
        String::from_utf8(interactive_stderr).unwrap(),
        expected_stderr
    );
}
