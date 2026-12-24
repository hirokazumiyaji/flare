use flare::repl::{is_complete_input, run_stream};
use flare::runtime::Runtime;
use flare::{InMemoryFirestore, Value};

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
    assert!(!is_complete_input("\"unterminated string"));
    assert!(!is_complete_input("\"unterminated #{1 + "));

    // Multi-line complete inputs
    assert!(is_complete_input("fn add(a, b) {\n  a + b\n}"));
    assert!(is_complete_input("[\n  1,\n  2\n]"));
    assert!(is_complete_input("{\n  a: 1,\n  b: 2\n}"));
    assert!(is_complete_input("puts(\n  1,\n  2\n)"));

    // Issue #385 / #427: continuations must match the parser. The REPL
    // treats a trailing `.` or binary operator as incomplete so the next
    // line can continue the expression, and completed forms go through.
    assert!(!is_complete_input("m.")); // trailing dot waits for the method name
    assert!(is_complete_input("m = {a: 1}\nm.\na"));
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
fn runtime_repl_mode_allows_top_level_reassignment_and_redefinition() {
    let mut rt = Runtime::new(InMemoryFirestore::default());

    // Without REPL mode, reassignment is rejected
    rt.run("a = 1").unwrap();
    let err = rt.run("a = 2").unwrap_err();
    assert!(err.to_string().contains("reassignment is not allowed: a"));

    // Enable REPL mode
    rt.set_repl_mode(true);
    assert!(rt.repl_mode());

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

    let input = b"a = 10\nb = a * 2\nb + 5\nundefined_var\nfn mul(x, y) {\n  x * y\n}\nmul(3, 4)\nexit\nignored_after_exit = 99\n";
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
fn repl_stream_hints_at_stray_continuations_without_waiting() {
    // Each REPL submission is evaluated on its own (spec §10): a line that
    // starts with `.`, `else`, or `rescue` cannot continue the one before it.
    // The hint tells the author the previous line has already run and how
    // to keep the construct on one line, without the REPL buffering the next
    // physical line (piped drivers would hang).
    let input = b"[1, 2, 3]\n.len()\nif false { 1 }\nelse { 2 }\nrescue |e| { 2 }\n";
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    run_stream(&mut rt, &input[..], &mut stdout, &mut stderr, false).unwrap();

    let err_lines: Vec<&str> = std::str::from_utf8(&stderr).unwrap().lines().collect();
    assert_eq!(
        err_lines.len(),
        6,
        "one error line and one hint per stray clause, got {err_lines:?}"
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
        err_lines[5].starts_with("hint: the previous line has already run")
            && err_lines[5].contains("`} rescue |e| {`"),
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

    // Cursor landing inside multibyte character does not panic
    let jp = "あいうえお";
    for pos in 0..=jp.len() {
        let res = helper.complete(jp, pos, &ctx);
        assert!(res.is_ok());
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

#[test]
fn repl_history_file_save_and_load_round_trip() {
    use flare::repl::FlareHelper;
    use rustyline::history::FileHistory;
    use rustyline::Editor;

    let temp_dir = tempfile::tempdir().unwrap();
    let history_path = temp_dir.path().join(".fl_history");

    {
        let mut rl = Editor::<FlareHelper, FileHistory>::new().unwrap();
        rl.add_history_entry("a = 100").unwrap();
        rl.add_history_entry("b = 200").unwrap();
        rl.save_history(&history_path).unwrap();
    }

    {
        let mut rl = Editor::<FlareHelper, FileHistory>::new().unwrap();
        rl.load_history(&history_path).unwrap();
        let entries: Vec<&str> = rl.history().iter().map(String::as_str).collect();
        assert_eq!(entries, vec!["a = 100", "b = 200"]);
    }
}

#[test]
fn sensitive_auth_inputs_are_detected() {
    use flare::repl::is_sensitive_input;

    // Direct builtin calls
    assert!(is_sensitive_input(
        "auth_sign_in(\"a@b.com\", \"password\")"
    ));
    assert!(is_sensitive_input(
        "auth_sign_up(\"a@b.com\", \"password\")"
    ));
    assert!(is_sensitive_input("sign_in(\"a@b.com\", \"password\")"));
    assert!(is_sensitive_input("sign_up(\"a@b.com\", \"password\")"));

    // Module calls
    assert!(is_sensitive_input(
        "Auth.sign_in(\"a@b.com\", \"password\")"
    ));
    assert!(is_sensitive_input(
        "Auth.sign_up(\"a@b.com\", \"password\")"
    ));
    assert!(is_sensitive_input(
        "Auth . sign_in(\"a@b.com\", \"password\")"
    ));
    assert!(is_sensitive_input(
        "Auth.auth_sign_in(\"a@b.com\", \"password\")"
    ));

    // Expressions and variables
    assert!(is_sensitive_input(
        "let res = auth_sign_in(\"a@b.com\", \"secret\")"
    ));
    assert!(is_sensitive_input(
        "res = Auth.sign_in(\"a@b.com\", \"secret\")"
    ));
    assert!(is_sensitive_input(
        "if true {\n  auth_sign_up(\"a@b.com\", \"password\")\n}"
    ));

    // Multi-line
    assert!(is_sensitive_input(
        "auth_sign_in(\n  \"a@b.com\",\n  \"secret\"\n)"
    ));

    // Case insensitivity
    assert!(is_sensitive_input("AUTH_SIGN_IN(\"a@b.com\", \"secret\")"));
    assert!(is_sensitive_input("AUTH.SIGN_IN(\"a@b.com\", \"secret\")"));

    // Non-sensitive inputs
    assert!(!is_sensitive_input("1 + 1"));
    assert!(!is_sensitive_input("puts(\"hello\")"));
    assert!(!is_sensitive_input("auth_current_user()"));
    assert!(!is_sensitive_input("Auth.current_user()"));
    assert!(!is_sensitive_input("auth_sign_out()"));
    assert!(!is_sensitive_input("Auth.sign_out()"));
    assert!(!is_sensitive_input("design_pattern = 1"));
    assert!(!is_sensitive_input("assignment = 2"));
    assert!(!is_sensitive_input("doc(\"users/1\").get()"));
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
fn repl_history_omits_sensitive_entries() {
    use flare::repl::{is_sensitive_input, FlareHelper};
    use rustyline::history::FileHistory;
    use rustyline::Editor;

    let mut rl = Editor::<FlareHelper, FileHistory>::new().unwrap();

    let inputs = [
        "x = 10",
        "auth_sign_in(\"user@example.com\", \"secret\")",
        "puts(x)",
        "Auth.sign_up(\"new@example.com\", \"pass\")",
        "y = 20",
    ];

    for input in inputs {
        if !is_sensitive_input(input) {
            let _ = rl.add_history_entry(input);
        }
    }

    let history: Vec<String> = rl.history().iter().map(|s| s.to_string()).collect();
    assert_eq!(history, vec!["x = 10", "puts(x)", "y = 20"]);
}

#[test]
fn repl_history_omits_multiline_sensitive_entries() {
    use flare::repl::{is_complete_input, is_sensitive_input, FlareHelper};
    use rustyline::history::FileHistory;
    use rustyline::Editor;

    let mut rl = Editor::<FlareHelper, FileHistory>::new().unwrap();

    let lines = [
        "fn add(a, b) {",
        "  a + b",
        "}",
        "auth_sign_in(",
        "  \"user@example.com\",",
        "  \"secret_pass\"",
        ")",
        "Auth.",
        "  sign_up(",
        "    \"other@example.com\",",
        "    \"secret_pass2\"",
        "  )",
        "result = 42",
    ];

    let mut buffer = String::new();
    for line in lines {
        if !buffer.is_empty() {
            buffer.push('\n');
        }
        buffer.push_str(line);

        if is_complete_input(&buffer) {
            let complete = std::mem::take(&mut buffer);
            let trimmed = complete.trim();
            if !is_sensitive_input(trimmed) {
                let _ = rl.add_history_entry(trimmed);
            }
        }
    }

    let history: Vec<String> = rl.history().iter().map(|s| s.to_string()).collect();
    assert_eq!(history, vec!["fn add(a, b) {\n  a + b\n}", "result = 42",]);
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

/// `rustyline`'s `save_history` briefly lowers the process-wide umask while
/// another test in this binary may be creating fixtures, so set the intended
/// mode explicitly after each `mkdir` instead of relying on the inherited
/// umask.
#[cfg(unix)]
fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn create_dir_with_mode(path: &std::path::Path, mode: u32) {
    std::fs::create_dir(path).unwrap();
    set_mode(path, mode);
}

#[cfg(unix)]
#[test]
fn history_file_directory_is_rejected_without_chmodding_it() {
    use flare::repl::{ensure_file_0600, prepare_history_file, ReplOptions};
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    set_mode(temp_dir.path(), 0o700);
    let history_dir = temp_dir.path().join("history-dir");
    create_dir_with_mode(&history_dir, 0o755);
    let nested = history_dir.join("sub");
    create_dir_with_mode(&nested, 0o755);
    std::fs::write(nested.join("secret.txt"), "secret").unwrap();

    // The low-level helper rejects the directory before chmodding it.
    let err = ensure_file_0600(&history_dir).unwrap_err();
    assert!(err.to_string().contains("directory"), "{err}");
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
    set_mode(temp_dir.path(), 0o700);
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
    set_mode(temp_dir.path(), 0o700);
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

/// A wrapper function that hides the literal `Auth.sign_in` method name must
/// still cause its call line to be skipped by `add_history`, because the
/// runtime records that a sensitive auth builtin was invoked during the run.
/// Passwords assigned to a variable on a separate line are still recorded,
/// matching the spec.
#[test]
fn repl_skips_history_for_wrapper_sign_in_and_records_variable_assignments() {
    use flare::repl::run_repl_loop;
    use rustyline::error::ReadlineError;
    use std::cell::RefCell;

    let inputs = [
        "fn login(e, p) { auth_sign_in(e, p) }",
        r#"login("a@b.co", "hunter22")"#,
        r#"pw = "hunter22""#,
    ];
    let mut iter = inputs
        .iter()
        .map(|line| Ok((*line).to_string()))
        .chain(std::iter::once(Err(ReadlineError::Eof)));

    let history: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    run_repl_loop(
        &mut rt,
        |_rt, _prompt| iter.next().unwrap_or(Err(ReadlineError::Eof)),
        |entry| history.borrow_mut().push(entry.to_string()),
        &mut stdout,
        &mut stderr,
        false,
    )
    .unwrap();

    let recorded = history.into_inner();
    assert!(
        !recorded.iter().any(|e| e.contains("login(\"a@b.co\"")),
        "a wrapper call that invoked sign_in must not be recorded: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|e| e == "pw = \"hunter22\""),
        "a password assigned on its own line must still be recorded: {recorded:?}"
    );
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
/// #517: the runtime layer must trip as soon as a credential-bearing auth
/// builtin is selected, not only after email/password validation succeeds.
#[test]
fn repl_skips_history_for_wrapper_auth_calls_rejected_by_validation() {
    use flare::repl::run_repl_loop;
    use rustyline::error::ReadlineError;
    use std::cell::RefCell;

    let inputs = [
        "fn login(e, p) { Auth.sign_in(e, p) }",
        "fn signup(e, p) { auth_sign_up(e, p) }",
        r#"login("victim@example.com", "short")"#,
        r#"login("not-an-email", "correct-horse-battery-staple")"#,
        r#"signup("victim2@example.com", "12345")"#,
        r#"signup("victim3@example.com", 12345)"#,
        r#"pw = "hunter22""#,
    ];
    let mut iter = inputs
        .iter()
        .map(|line| Ok((*line).to_string()))
        .chain(std::iter::once(Err(ReadlineError::Eof)));

    let history: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    run_repl_loop(
        &mut rt,
        |_rt, _prompt| iter.next().unwrap_or(Err(ReadlineError::Eof)),
        |entry| history.borrow_mut().push(entry.to_string()),
        &mut stdout,
        &mut stderr,
        false,
    )
    .unwrap();

    let stderr = String::from_utf8(stderr).unwrap();
    for expected in [
        "auth password must be at least 6 characters",
        "invalid auth email",
        "expected string argument",
    ] {
        assert!(
            stderr.contains(expected),
            "missing {expected:?} in {stderr}"
        );
    }
    let recorded = history.into_inner();
    for call in [
        r#"login("victim@example.com""#,
        r#"login("not-an-email""#,
        r#"signup("victim2@example.com""#,
        r#"signup("victim3@example.com""#,
    ] {
        assert!(
            !recorded.iter().any(|entry| entry.contains(call)),
            "credential-bearing wrapper call {call:?} was persisted: {recorded:?}"
        );
    }
    assert!(
        recorded.iter().any(|e| e == r#"pw = "hunter22""#),
        "an unrelated variable assignment must remain recorded: {recorded:?}"
    );
}

#[test]
fn validation_failures_still_mark_the_runtime_call_sensitive() {
    let mut rt = Runtime::new(InMemoryFirestore::default());
    let cases = [
        r#"auth_sign_in("victim@example.com", "short")"#,
        r#"Auth.sign_in("not-an-email", "correct-horse-battery-staple")"#,
        r#"auth_sign_up("victim@example.com", 12345)"#,
        r#"Auth.sign_up("victim@example.com")"#,
    ];
    for script in cases {
        assert!(rt.run(script).is_err(), "{script} must fail validation");
        assert!(
            rt.took_sensitive_auth_call(),
            "{script} must mark the run sensitive before validation"
        );
        // The next run resets the flag as before.
        rt.run("1 + 1").unwrap();
        assert!(!rt.took_sensitive_auth_call());
    }
}
