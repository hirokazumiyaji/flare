//! Smoke tests for the `fl` binary.

mod common;
#[cfg(feature = "emulator")]
#[allow(dead_code, clippy::all)]
#[path = "../src/firestore/emulator/proto/mod.rs"]
mod proto;

// Only the emulator round-trip test uses this helper, and that test is
// compiled with the `emulator` feature.
#[cfg(feature = "emulator")]
use common::test_collection;
use flare::limits::DEFAULT_MAX_SOURCE_BYTES;
use std::process::{Command, Stdio};

const FL_EXE: &str = env!("CARGO_BIN_EXE_fl");

#[test]
fn fl_script_args_preserve_text_in_every_run_mode() {
    let options = [
        "--storage-backend",
        "in-memory",
        "--arg",
        "",
        "--arg",
        " two words ",
        "--arg",
        "007",
        "--arg",
        "日本語",
        "--arg",
        "--help",
        "--arg",
        "--",
    ];
    let expected = "=> [\"\", \" two words \", \"007\", \"日本語\", \"--help\", \"--\"]\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("-args.fl");
    std::fs::write(&path, "IO.args()").unwrap();
    for out in [
        Command::new(FL_EXE)
            .args(options)
            .args(["-e", "IO.args()"])
            .output()
            .unwrap(),
        Command::new(FL_EXE)
            .args(options)
            .arg(&path)
            .output()
            .unwrap(),
        Command::new(FL_EXE)
            .args(options)
            .args(["--", "-args.fl"])
            .current_dir(dir.path())
            .output()
            .unwrap(),
        run_fl_with_piped_stdin(&options, "IO.args()"),
        run_fl_with_piped_stdin(&[options.as_slice(), &["-"]].concat(), "IO.args()"),
    ] {
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }
    let out = run_fl_with_piped_stdin(
        &[options.as_slice(), &["--repl", "--quiet", "--no-history"]].concat(),
        "puts(JSON.generate(IO.args()))\nputs(IO.args().len())\n",
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "[\"\",\" two words \",\"007\",\"日本語\",\"--help\",\"--\"]\n6\n"
    );
    let out = Command::new(FL_EXE)
        .args(["-e", "IO.args()"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"=> []\n");
}

#[test]
fn fl_script_args_keep_source_rules_and_report_missing_values() {
    for (args, error) in [
        (vec!["--arg"], "--arg requires a string argument"),
        (
            vec!["--arg", "x", "a.fl", "b.fl"],
            "expected exactly one script file",
        ),
        (
            vec!["--arg", "x", "-e", "1", "a.fl"],
            "-e cannot be combined",
        ),
        (vec!["--arg", "x", "-", "a.fl"], "cannot read from both"),
        (
            vec!["--arg", "x", "--", "a.fl", "--arg", "y"],
            "expected exactly one script file",
        ),
    ] {
        let out = Command::new(FL_EXE).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(error),
            "{out:?}"
        );
    }
    let out = Command::new(FL_EXE).args(["--help"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("--arg <text>"));
    let out = Command::new(FL_EXE)
        .args(["--check", "--arg", "x", "-e", "IO.args()"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty());
}

#[test]
fn fl_script_args_obey_value_budgets() {
    for (option, max, error) in [
        ("--max-value-nodes", "1", "value node"),
        ("--max-value-depth", "0", "value nesting"),
        ("--max-value-bytes", "2", "value byte"),
        ("--max-string-bytes", "2", "string size"),
    ] {
        let out = Command::new(FL_EXE)
            .args([
                "--quiet",
                option,
                max,
                "--arg",
                "日本",
                "-e",
                "try { IO.args() } rescue { nil }",
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(error),
            "{out:?}"
        );
    }
}

#[test]
fn fl_check_accepts_all_script_sources_without_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("-script.fl");
    std::fs::write(&path, "\u{feff}puts(\"file\")").unwrap();
    let mut file = Command::new(FL_EXE);
    file.args(["--check"]).arg(&path);
    let mut terminated = Command::new(FL_EXE);
    terminated
        .args(["--check", "--", "-script.fl"])
        .current_dir(dir.path());
    for out in [
        file.output().unwrap(),
        terminated.output().unwrap(),
        Command::new(FL_EXE)
            .args(["--check", "-e", "fn f() {", "-e", "puts(1)", "-e", "}"])
            .output()
            .unwrap(),
        run_fl_with_piped_stdin(&["--check"], "puts(\"pipe\")"),
        run_fl_with_piped_stdin(&["--check", "-"], "puts(\"stdin\")"),
        run_fl_with_piped_stdin(&["--check", "--", "-"], ""),
    ] {
        assert!(out.status.success(), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
    }
}

#[test]
fn fl_check_skips_execution_and_backend_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("output");
    let source = format!(
        "puts(\"hello\")\nFile.write({:?}, \"written\")\nset(\"users/1\", {{a: 1}})\nunknown_variable\n1 / 0",
        path.to_str().unwrap()
    );
    let out = Command::new(FL_EXE)
        .args([
            "--check",
            "--backend",
            "emulator",
            "--storage-backend",
            "emulator",
            "--auth-backend",
            "emulator",
            "-e",
            &source,
        ])
        .env_remove("FIRESTORE_EMULATOR_HOST")
        .env_remove("FIREBASE_STORAGE_EMULATOR_HOST")
        .env_remove("FIREBASE_AUTH_EMULATOR_HOST")
        .env("FIREBASE_PROJECT_ID", "one")
        .env("FIRESTORE_PROJECT_ID", "two")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert!(!path.exists());
}

#[test]
fn fl_check_reports_the_same_positioned_errors_and_parser_limits_as_execution() {
    for (options, source) in [
        (vec![], "1\n@"),
        (vec![], "1\n)"),
        (vec!["--max-source-bytes", "1"], "\u{feff}1"),
        (vec!["--max-tokens", "2"], "1 + 2"),
        (vec!["--max-parser-depth", "1"], "[[[1]]]"),
        (vec!["--max-interpolation-depth", "0"], "\"#{1}\""),
        (vec!["--unlimited", "--max-tokens", "2"], "1 + 2"),
    ] {
        let run = |check: bool| {
            let mut command = Command::new(FL_EXE);
            command
                .args(&options)
                .args(["--storage-backend", "in-memory"]);
            if check {
                command.arg("--check");
            }
            command.args(["-e", source]).output().unwrap()
        };
        let normal = run(false);
        let checked = run(true);
        assert_eq!(checked.status.code(), Some(1), "{checked:?}");
        assert!(checked.stdout.is_empty(), "{checked:?}");
        assert_eq!(checked.stderr, normal.stderr, "{source}");
        assert!(
            String::from_utf8_lossy(&checked.stderr).starts_with("error: 1:")
                || String::from_utf8_lossy(&checked.stderr).starts_with("error: 2:")
        );
    }
    let out = Command::new(FL_EXE)
        .args(["--check", "--unlimited", "-e", "1 + 2"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn fl_script_line_endings_terminate_comments_and_statements() {
    for newline in ["\r", "\n", "\r\n"] {
        let source = ["# note", "n = 8 # amount", "puts(n)", "n + 1"].join(newline);
        let result = run_fl_with_piped_stdin(&["--storage-backend", "in-memory", "-"], &source);
        assert!(result.status.success(), "{result:?}");
        assert_eq!(result.stdout, b"8\n=> 9\n");
        let checked = run_fl_with_piped_stdin(&["--check", "-"], &source);
        assert!(checked.status.success(), "{checked:?}");
        assert!(checked.stdout.is_empty());
    }
}

#[test]
fn fl_script_line_endings_preserve_strings_and_error_positions() {
    let source = "puts(\"a\rb\r\nc\")\r# note\r\n1\n  @";
    for args in [
        &["--check", "-"][..],
        &["--storage-backend", "in-memory", "-"],
    ] {
        let result = run_fl_with_piped_stdin(args, source);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).starts_with("error: 6:3:"),
            "{result:?}"
        );
    }
    let result = run_fl_with_piped_stdin(
        &["--storage-backend", "in-memory", "-q", "-"],
        "puts(\"a\rb\r\nc\")\r",
    );
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"a\rb\r\nc\n");
}

#[test]
fn fl_check_rejects_explicit_repl() {
    for option in ["--repl", "-i"] {
        let out = Command::new(FL_EXE)
            .args(["--check", option])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(out.stderr, b"error: --check cannot be combined with REPL\n");
        assert!(out.stdout.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn fl_check_rejects_implicit_terminal_repl() {
    use std::os::unix::io::FromRawFd;
    let (mut master, mut slave) = (0, 0);
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0);
    let _terminal = unsafe { std::fs::File::from_raw_fd(master) };
    let mut command = Command::new(FL_EXE);
    command
        .arg("--check")
        .stdin(unsafe { Stdio::from_raw_fd(slave) });
    let out = output_within_a_minute(&mut command);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(out.stderr, b"error: --check cannot be combined with REPL\n");
    assert!(out.stdout.is_empty());
}

#[test]
fn fl_help_exits_zero() {
    let status = Command::new(FL_EXE)
        .args(["--help"])
        .status()
        .expect("spawn fl");
    assert!(status.success(), "fl --help should exit 0");
}

// The compiled `fl` only accepts `--backend emulator` with the feature
// enabled, so a default or `--no-default-features` build must skip this test
// even when `FIRESTORE_EMULATOR_HOST` happens to be exported.
#[cfg(feature = "emulator")]
#[test]
fn fl_emulator_backend_set_get_round_trip() {
    let Ok(host) = std::env::var("FIRESTORE_EMULATOR_HOST") else {
        eprintln!("skip: FIRESTORE_EMULATOR_HOST is not set");
        return;
    };
    let project_id =
        std::env::var("FIRESTORE_PROJECT_ID").unwrap_or_else(|_| "flare-test".to_string());
    let path = format!("{}/smoke", test_collection("cli_emulator"));
    let source = format!("set(\"{path}\", {{value: \"ok\"}})\nget(\"{path}\")");
    let out = Command::new(FL_EXE)
        .args(["--backend", "emulator", "-e"])
        .arg(source)
        .env("FIRESTORE_EMULATOR_HOST", host)
        .env("FIRESTORE_PROJECT_ID", project_id)
        .output()
        .expect("spawn fl with emulator backend");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "=> {\"value\" => \"ok\"}\n"
    );
}

#[test]
fn fl_unknown_backend_fails() {
    let status = Command::new(FL_EXE)
        .args(["--backend", "not-a-backend", "examples/scripts/01_basic.fl"])
        .status()
        .expect("spawn fl");
    assert!(!status.success(), "invalid --backend should fail");
}

#[test]
fn contradictory_arguments_are_reported_before_the_backends_are_configured() {
    let repl = "--repl cannot be combined with a script file, stdin, or -e";
    let inline = "-e cannot be combined with a script file or stdin";
    for (args, message) in [
        (&["a.fl", "b.fl"][..], "expected exactly one script file"),
        (
            &["a.fl", "-"],
            "cannot read from both a script file and stdin",
        ),
        (&["-e", "1", "a.fl"], inline),
        (&["-e", "1", "-"], inline),
        (&["--repl", "a.fl"], repl),
        (&["--repl", "-"], repl),
        (&["--repl", "-e", "1"], repl),
    ] {
        // fl prints a warning about this host as soon as it looks at it.
        let out = Command::new(FL_EXE)
            .env("FIREBASE_STORAGE_EMULATOR_HOST", "not a valid host")
            .args(args)
            .output()
            .expect("spawn fl");
        assert!(!out.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.starts_with(&format!("error: {message}\nusage: fl ")),
            "{args:?}: {stderr}"
        );
    }
}

/// Create a temp script exclusively. The name is derived from the pid plus a
/// nanosecond stamp so concurrent runs do not collide, and `create_new` means a
/// pre-existing entry (notably a symlink) fails the test loudly instead of
/// being followed and truncated.
fn create_temp_script(name: &str, source: &[u8]) -> std::path::PathBuf {
    use std::io::Write;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "fl-test-{}-{}-{name}.fl",
        std::process::id(),
        stamp
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap_or_else(|e| panic!("create temp script {}: {e}", path.display()));
    file.write_all(source)
        .unwrap_or_else(|e| panic!("write temp script {}: {e}", path.display()));
    drop(file);
    path
}

fn run_fl_script(name: &str, source: &str) -> std::process::Output {
    let path = create_temp_script(name, source.as_bytes());
    let out = Command::new(FL_EXE).arg(&path).output().expect("spawn fl");
    let _ = std::fs::remove_file(&path);
    out
}

// macOS/AFS rejects non-UTF-8 file names outright (`EILSEQ`), so the fixture
// can only be created on a file system that accepts arbitrary bytes. CI runs
// Linux, which is where this contract is actually exercised; on macOS the test
// would fail at setup no matter how `fl` behaves.
#[cfg(target_os = "linux")]
#[test]
fn fl_handles_script_with_non_utf8_path() {
    use std::ffi::OsString;
    use std::io::Write;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    // Same exclusive-creation contract as create_temp_script, but the name
    // carries a raw 0xff byte, so it cannot go through that helper's name
    // formatting.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos();
    let base =
        std::env::temp_dir().join(format!("fl-test-{}-{}-non-utf8", std::process::id(), stamp));
    let mut path_bytes = base.as_os_str().as_bytes().to_vec();
    path_bytes.push(0xff);
    path_bytes.extend_from_slice(b".fl");
    let path = std::path::PathBuf::from(OsString::from_vec(path_bytes));
    // A setup failure must not silently downgrade the test: without the
    // fixture, the non-UTF-8 path contract would go untested.
    let mut script = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .expect("create non-UTF-8 temp script");
    script.write_all(b"1").expect("write non-UTF-8 temp script");
    drop(script);

    let out = Command::new(FL_EXE).arg(&path).output().expect("spawn fl");
    let _ = std::fs::remove_file(&path);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        out.status.success(),
        "fl should execute a non-UTF-8 path; status: {:?}, stderr: {stderr}",
        out.status
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 1\n");
    assert!(!stderr.contains("panicked"), "stderr: {stderr:?}");
}

#[cfg(unix)]
#[test]
fn fl_rejects_non_utf8_option_values_without_panicking() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let value = OsString::from_vec(vec![0xff]);
    for (option, expected_error) in [
        ("--backend", "--backend value must be valid UTF-8"),
        ("-e", "-e value must be valid UTF-8"),
        ("--arg", "--arg value must be valid UTF-8"),
    ] {
        let out = Command::new(FL_EXE)
            .arg(option)
            .arg(&value)
            .output()
            .expect("spawn fl");
        let stderr = String::from_utf8_lossy(&out.stderr);

        assert_eq!(out.status.code(), Some(1), "{option}: {stderr:?}");
        assert!(stderr.contains(expected_error), "{option}: {stderr:?}");
        assert!(!stderr.contains("panicked"), "{option}: {stderr:?}");
    }
}

#[test]
fn fl_final_result_uses_inspect() {
    let out = run_fl_script("inspect", "{b: 2, a: [1, \"x\"]}");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "=> {\"a\" => [1, \"x\"], \"b\" => 2}\n"
    );
    let out = run_fl_script("inspect-str", "\"hi\"");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> \"hi\"\n");
}

#[test]
fn fl_puts_uses_to_s() {
    let out = run_fl_script("puts", "puts(\"hi\")\nputs([1, \"x\"])\nputs(nil)");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hi\n[1, \"x\"]\nnil\n=> nil\n"
    );
}

#[test]
fn fl_evaluates_call_receiver_before_arguments() {
    let source = r#"
fn receiver() {
  puts "R"
  timestamp(0)
}
fn argument() {
  puts "A"
  1
}
receiver().add_seconds(argument())
"#;
    let out = run_fl_script("call-order", source);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "R\nA\n=> Timestamp(1)\n"
    );
}

#[test]
fn fl_error_goes_to_stderr_with_position() {
    let out = run_fl_script("error", "a = 1\nundefined_var_here");
    assert!(!out.status.success(), "failing script should exit nonzero");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("error: 2:1: "),
        "stderr should start with 'error: 2:1: ', got {stderr:?}"
    );
    assert!(stderr.contains("undefined variable"), "{stderr:?}");
}

#[test]
fn fl_reports_builtin_keyword_contract_errors_with_position() {
    let out = run_fl_script(
        "builtin-contract-keyword",
        "set(\"users/1\", {old: 1})\nset(\"users/1\", {new: 2}, mearge: true)",
    );
    assert!(!out.status.success(), "invalid builtin call should fail");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with("error: 2:1: "), "{stderr:?}");
    assert!(
        stderr.contains("unknown keyword arguments: mearge"),
        "{stderr:?}"
    );
}

#[test]
fn fl_reports_excess_arguments_and_disallowed_blocks() {
    let out = run_fl_script("builtin-contract-args", "now(1)");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("too many positional arguments"));

    let out = run_fl_script("builtin-contract-block", "col(\"users\").get() {}");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("block"));
}

fn run_fl_with_piped_stdin(args: &[&str], stdin_text: &str) -> std::process::Output {
    use std::io::Write;
    let mut child = Command::new(FL_EXE)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fl");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin_text.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait fl")
}

#[test]
fn fl_dash_reads_script_from_stdin() {
    let out = run_fl_with_piped_stdin(&["-"], "puts(\"hi\")\nputs(1 + 1)");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n2\n=> nil\n");
}

#[test]
fn fl_strips_one_leading_bom_for_inline_file_stdin_and_stream_repl() {
    let source = "\u{feff}1 + 2";

    let out = Command::new(FL_EXE)
        .args(["-e", source])
        .output()
        .expect("spawn fl -e");
    assert!(
        out.status.success(),
        "inline stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 3\n");

    let out = run_fl_with_piped_stdin(&["-"], &format!("{source}\n"));
    assert!(
        out.status.success(),
        "stdin stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 3\n");

    let out = run_fl_script("bom-file", source);
    assert!(
        out.status.success(),
        "file stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 3\n");

    let out = run_fl_with_piped_stdin(&["--repl"], &format!("{source}\nexit\n"));
    assert!(
        out.status.success(),
        "stream REPL stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 3\n");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");

    let twice = "\u{feff}\u{feff}1 + 2";
    for out in [
        Command::new(FL_EXE)
            .args(["-e", twice])
            .output()
            .expect("spawn fl -e"),
        run_fl_script("double-bom-file", twice),
    ] {
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("unexpected char"), "{stderr:?}");
    }
}

#[test]
fn fl_bom_counts_toward_source_byte_budget_before_stripping() {
    let source = "\u{feff}1 + 2";
    let raw_limit = source.len() - 1;

    let out = Command::new(FL_EXE)
        .args(["--max-source-bytes", &raw_limit.to_string(), "-e", source])
        .output()
        .expect("spawn fl -e");
    assert!(!out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("error: 1:1: source exceeds maximum size of {raw_limit} bytes\n")
    );

    let path = create_temp_script("bom-budget", source.as_bytes());
    let out = Command::new(FL_EXE)
        .args(["--max-source-bytes", &raw_limit.to_string()])
        .arg(&path)
        .output()
        .expect("spawn fl with BOM file");
    let _ = std::fs::remove_file(&path);
    assert!(!out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("error: 1:1: source exceeds maximum size of {raw_limit} bytes\n")
    );

    let out = Command::new(FL_EXE)
        .args([
            "--max-source-bytes",
            &source.len().to_string(),
            "-e",
            source,
        ])
        .output()
        .expect("spawn fl -e");
    assert!(
        out.status.success(),
        "exact raw budget stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 3\n");
}

#[test]
fn fl_option_terminator_allows_dash_prefixed_script_path() {
    let dir = tempfile::tempdir().expect("create temp dir");
    std::fs::write(dir.path().join("-dash.fl"), "40 + 2").expect("write dash script");

    // Before `--`, a dash-prefixed word is an option and must be rejected ...
    let out = Command::new(FL_EXE)
        .arg("-dash.fl")
        .current_dir(dir.path())
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown option: -dash.fl"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // ... while after `--` the same word is a literal path.
    let out = Command::new(FL_EXE)
        .args(["--", "-dash.fl"])
        .current_dir(dir.path())
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 42\n");
}

#[test]
fn fl_option_terminator_keeps_stdin_operand() {
    let out = run_fl_with_piped_stdin(&["--", "-"], "1 + 1");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 2\n");
}

#[test]
fn fl_option_terminator_runs_ordinary_script_path() {
    let path = create_temp_script("terminator", b"7 * 6");
    let out = Command::new(FL_EXE)
        .args(["--", path.to_str().expect("utf8 path")])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 42\n");
}

#[test]
fn fl_no_args_with_piped_stdin_reads_stdin() {
    // The REPL would show both values.
    let out = run_fl_with_piped_stdin(&[], "[1, 2]\n[1, 2].len()");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 2\n");
}

/// Run `fl` with an oversized piped stdin.  `fl` is expected to stop reading
/// at the source budget and exit, so the remainder of the payload may
/// legitimately hit a broken pipe; that is not a test failure.
fn run_fl_with_oversized_stdin(args: &[&str], stdin_bytes: &[u8]) -> std::process::Output {
    use std::io::Write;

    let mut child = Command::new(FL_EXE)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fl");
    let mut stdin = child.stdin.take().expect("piped stdin");
    match stdin.write_all(stdin_bytes) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
        Err(error) => panic!("write stdin: {error}"),
    }
    drop(stdin);
    child.wait_with_output().expect("wait fl")
}

#[test]
fn fl_rejects_script_file_over_source_budget() {
    // Two default budgets of valid UTF-8.  The file is rejected promptly
    // instead of being buffered in full before the lexer sees it.
    let source = vec![b' '; 2 * DEFAULT_MAX_SOURCE_BYTES];
    let path = create_temp_script("source-budget", &source);
    let started = std::time::Instant::now();
    let out = Command::new(FL_EXE).arg(&path).output().expect("spawn fl");
    let _ = std::fs::remove_file(&path);

    assert!(!out.status.success());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "oversized script file should be rejected without reading it all"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr,
        format!("error: 1:1: source exceeds maximum size of {DEFAULT_MAX_SOURCE_BYTES} bytes\n"),
        "{stderr:?}"
    );
}

#[test]
fn fl_rejects_piped_stdin_over_source_budget() {
    let payload = vec![b' '; 2 * DEFAULT_MAX_SOURCE_BYTES];
    let out = run_fl_with_oversized_stdin(&["-"], &payload);
    assert!(!out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with(&format!(
            "error: 1:1: source exceeds maximum size of {DEFAULT_MAX_SOURCE_BYTES} bytes"
        )),
        "{stderr:?}"
    );

    // The byte count is checked before UTF-8 validation: an oversized stream
    // of invalid UTF-8 must report the size budget, not a decode error.
    let payload = vec![0xff; 2 * DEFAULT_MAX_SOURCE_BYTES];
    let out = run_fl_with_oversized_stdin(&["-"], &payload);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with(&format!(
            "error: 1:1: source exceeds maximum size of {DEFAULT_MAX_SOURCE_BYTES} bytes"
        )),
        "{stderr:?}"
    );
}

#[test]
fn fl_open_ended_stdin_without_eof_stops_at_the_source_budget() {
    use std::io::Write;

    let mut child = Command::new(FL_EXE)
        .args(["-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fl");
    let mut stdin = child.stdin.take().expect("piped stdin");

    // Feed exactly one byte past the budget and keep the pipe open: no EOF
    // ever arrives, so only the byte-count budget can end the read.
    let payload = vec![b' '; DEFAULT_MAX_SOURCE_BYTES + 1];
    match stdin.write_all(&payload) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
        Err(error) => panic!("write stdin: {error}"),
    }

    let started = std::time::Instant::now();
    let deadline = std::time::Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "fl hung on an open-ended stdin stream instead of applying the source budget"
                );
            }
            Err(error) => panic!("wait fl: {error}"),
        }
    }
    // `stdin` deliberately stays open until the child has exited: dropping it
    // earlier would deliver EOF and could hide a read-until-EOF regression.
    drop(stdin);
    let out = child.wait_with_output().expect("collect fl output");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with(&format!(
            "error: 1:1: source exceeds maximum size of {DEFAULT_MAX_SOURCE_BYTES} bytes"
        )),
        "{stderr:?}"
    );
}

#[test]
fn fl_stream_repl_reports_oversized_unterminated_line_without_eof() {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::sync::mpsc;
    use std::time::Duration;

    let mut child = Command::new(FL_EXE)
        .args(["--repl", "--max-source-bytes", "1024"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fl");
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stderr = child.stderr.take().expect("piped stderr");
    let mut stdout = child.stdout.take().expect("piped stdout");

    let (tx, rx) = mpsc::channel();
    let stderr_reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let result = reader.read_line(&mut line);
        let _ = tx.send((result, line));
    });

    // More than the source budget, with no newline and with stdin kept open.
    stdin.write_all(&vec![b'a'; 2048]).expect("write stdin");
    stdin.flush().expect("flush stdin");
    let (read_result, diagnostic) = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => result,
        Err(error) => {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            let _ = stderr_reader.join();
            panic!("stream REPL did not report the budget breach before EOF: {error}");
        }
    };
    read_result.expect("read stderr");
    assert_eq!(
        diagnostic.trim_end(),
        "error: source size limit exceeded (max 1024)"
    );

    // Finish the over-budget physical line and send a valid next line. The
    // remainder is discarded and the REPL evaluates the next line normally.
    stdin
        .write_all(b"\n1 + 1\n")
        .expect("write continuation and next line");
    drop(stdin);
    let status = child.wait().expect("wait fl");
    assert!(status.success(), "stream REPL should exit cleanly");
    let mut output = String::new();
    stdout.read_to_string(&mut output).expect("read stdout");
    assert_eq!(output, "=> 2\n");
    stderr_reader.join().expect("join stderr reader");
}

#[test]
fn fl_unlimited_disables_the_source_read_budget() {
    let mut source = vec![b' '; 2 * DEFAULT_MAX_SOURCE_BYTES];
    source.extend_from_slice(b"1 + 1");
    let path = create_temp_script("source-unlimited", &source);
    let out = Command::new(FL_EXE)
        .arg("--unlimited")
        .arg(&path)
        .output()
        .expect("spawn fl");
    let _ = std::fs::remove_file(&path);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 2\n");
}

#[test]
fn fl_rejects_combined_script_sources() {
    let path = create_temp_script("combo", b"1");
    let out = Command::new(FL_EXE)
        .args(["-e", "1", path.to_str().expect("utf8 path")])
        .output()
        .expect("spawn fl");
    let _ = std::fs::remove_file(&path);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("-e cannot be combined"), "{stderr:?}");
}

#[test]
fn fl_inline_script_accepts_help_argument_without_triggering_usage() {
    // -e の値が "-h" の場合、Usage 表示ではなくスクリプトとして実行され、
    // 未定義変数 h の評価エラーになること(exit 1)。
    let out = Command::new(FL_EXE)
        .args(["-e", "-h"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("undefined variable: h"),
        "expected undefined variable error, got {stderr:?}"
    );

    // 有効なスクリプトで -h を含む場合、正常に評価されること
    let out = Command::new(FL_EXE)
        .args(["-e", "h = 5; -h"])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> -5\n");
}

#[cfg(not(feature = "emulator"))]
#[test]
fn fl_emulator_backend_reports_missing_feature() {
    let out = Command::new(FL_EXE)
        .args(["--backend", "emulator", "-e", "1"])
        .env("FIRESTORE_EMULATOR_HOST", "127.0.0.1:9")
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("emulator backend requires the `emulator` Cargo feature"),
        "stderr should explain how to enable the feature, got {stderr:?}"
    );
    assert!(stderr.contains("--features emulator"), "stderr: {stderr:?}");
}

#[cfg(feature = "emulator")]
#[test]
fn fl_emulator_timeout_rejects_zero_and_malformed_values() {
    for value in ["0", "-1", "not-a-number"] {
        let out = Command::new(FL_EXE)
            .args([
                "--backend",
                "emulator",
                "--emulator-timeout-ms",
                value,
                "-e",
                "1",
            ])
            .env("FIRESTORE_EMULATOR_HOST", "127.0.0.1:1")
            .output()
            .expect("spawn fl");
        assert!(!out.status.success(), "timeout {value} should fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("emulator timeout must be")
                || stderr.contains("positive integer")
                || stderr.contains("greater than zero"),
            "timeout {value}: {stderr:?}"
        );
    }
}

#[cfg(feature = "emulator")]
#[test]
fn fl_timeout_environment_override_and_cli_precedence_are_observable() {
    let out = Command::new(FL_EXE)
        .args(["--backend", "emulator", "-e", "1"])
        .env("FIRESTORE_EMULATOR_HOST", "127.0.0.1:1")
        .env("FIRESTORE_EMULATOR_TIMEOUT_MS", "not-a-number")
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("emulator timeout must be") || stderr.contains("positive integer"),
        "malformed environment timeout should be reported: {stderr:?}"
    );

    // A valid CLI value takes precedence over the malformed environment value,
    // so execution proceeds to the emulator connection instead of failing while
    // resolving the timeout.
    let out = Command::new(FL_EXE)
        .args([
            "--backend",
            "emulator",
            "--emulator-timeout-ms",
            "25",
            "-e",
            "1",
        ])
        .env("FIRESTORE_EMULATOR_HOST", "127.0.0.1:1")
        .env("FIRESTORE_EMULATOR_TIMEOUT_MS", "not-a-number")
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("emulator timeout must be"),
        "CLI timeout should override the environment: {stderr:?}"
    );
}

/// The Firebase emulator cannot simulate unsupported RPCs or stalled requests.
#[cfg(feature = "emulator")]
mod fake_emulator {
    use super::proto::google::firestore::v1::{
        value::ValueType, AggregationResult, Document, RunAggregationQueryResponse,
        RunQueryResponse, Value,
    };
    use prost::Message;
    use std::collections::{HashMap, VecDeque};
    use std::io::{self, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};
    use tonic::Code;

    /// Part of the connect probe's `GetDocumentRequest.name`; the request body
    /// is plain protobuf, so the marker survives without HPACK decoding.
    const PROBE_MARKER: &[u8] = b"_flare_connection_probe";
    const CLIENT_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

    pub(crate) enum Response {
        Status(Code),
        Documents(u8),
        Count(i64),
    }

    pub(crate) struct FakeEmulator {
        address: String,
        shutdown: Arc<AtomicBool>,
        accept: Option<thread::JoinHandle<()>>,
        cancelled_rpc: Receiver<Duration>,
        requests: Arc<AtomicUsize>,
    }

    impl FakeEmulator {
        /// Start the listener. `response_delay == None` leaves the first
        /// non-probe request pending so only the client's deadline can end it.
        pub(crate) fn start(response_delay: Option<Duration>) -> Self {
            Self::listen(response_delay, Vec::new())
        }

        pub(crate) fn scripted(responses: Vec<Response>) -> Self {
            Self::listen(None, responses)
        }

        pub(crate) fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        fn listen(response_delay: Option<Duration>, responses: Vec<Response>) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake emulator");
            let address = listener
                .local_addr()
                .expect("fake emulator address")
                .to_string();
            let shutdown = Arc::new(AtomicBool::new(false));
            let accept_shutdown = Arc::clone(&shutdown);
            let (cancelled_tx, cancelled_rpc) = mpsc::channel();
            let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
            let requests = Arc::new(AtomicUsize::new(0));
            let observed_requests = Arc::clone(&requests);
            let accept = thread::spawn(move || {
                for connection in listener.incoming() {
                    if accept_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(connection) = connection else { break };
                    let cancelled = cancelled_tx.clone();
                    let responses = Arc::clone(&responses);
                    let requests = Arc::clone(&observed_requests);
                    // The CLI can open more than one connection (and a stalled
                    // RPC must not block the next one), so serve each
                    // independently.
                    thread::spawn(move || {
                        let _ = serve_connection(
                            connection,
                            response_delay,
                            cancelled,
                            responses,
                            requests,
                        );
                    });
                }
            });
            Self {
                address,
                shutdown,
                accept: Some(accept),
                cancelled_rpc,
                requests,
            }
        }

        pub(crate) fn host(&self) -> &str {
            &self.address
        }

        /// Time from the stalled request's END_STREAM to the client closing
        /// the connection after its deadline fired.
        pub(crate) fn cancelled_rpc_elapsed(&self) -> Duration {
            self.cancelled_rpc
                .recv_timeout(Duration::from_secs(3))
                .expect("the fake emulator should observe the cancelled RPC")
        }
    }

    impl Drop for FakeEmulator {
        fn drop(&mut self) {
            // Wake the blocking `accept` so the listener thread can exit. The
            // wake-up connection is discarded by the shutdown check.
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(&self.address);
            if let Some(accept) = self.accept.take() {
                let _ = accept.join();
            }
        }
    }

    fn serve_connection(
        mut stream: TcpStream,
        response_delay: Option<Duration>,
        cancelled: mpsc::Sender<Duration>,
        responses: Arc<Mutex<VecDeque<Response>>>,
        requests: Arc<AtomicUsize>,
    ) -> io::Result<()> {
        let mut preface = [0_u8; 24];
        stream.read_exact(&mut preface)?;
        if preface.as_slice() != CLIENT_PREFACE {
            return Ok(());
        }
        // An empty server SETTINGS frame; the trailers-only responses used
        // here never need a flow-control window.
        write_frame(&mut stream, 0x4, 0, 0, &[])?;

        let mut bodies: HashMap<u32, Vec<u8>> = HashMap::new();
        let mut stalled_at: Option<Instant> = None;
        loop {
            let Ok((length, kind, flags, stream_id)) = read_frame_header(&mut stream) else {
                // The CLI exited after its deadline fired, closing the socket.
                if let Some(started) = stalled_at {
                    let _ = cancelled.send(started.elapsed());
                }
                return Ok(());
            };
            let mut payload = vec![0_u8; length];
            stream.read_exact(&mut payload)?;
            match kind {
                // SETTINGS: acknowledge the client's settings.
                0x4 if flags & 0x1 == 0 => write_frame(&mut stream, 0x4, 0x1, 0, &[])?,
                // PING: echo the opaque payload.
                0x6 => write_frame(&mut stream, 0x6, 0x1, 0, &payload)?,
                // DATA: carries the gRPC request message.
                0x0 => {
                    let body = bodies.entry(stream_id).or_default();
                    body.extend_from_slice(&payload);
                    if flags & 0x1 == 0 {
                        continue;
                    }
                    let body = bodies.remove(&stream_id).unwrap_or_default();
                    if body
                        .windows(PROBE_MARKER.len())
                        .any(|window| window == PROBE_MARKER)
                    {
                        send_not_found(&mut stream, stream_id)?;
                    } else if !body.is_empty() {
                        requests.fetch_add(1, Ordering::SeqCst);
                        let response = responses.lock().unwrap().pop_front();
                        if let Some(response) = response {
                            send_response(&mut stream, stream_id, response)?;
                            continue;
                        }
                        match response_delay {
                            Some(delay) => {
                                thread::sleep(delay);
                                send_not_found(&mut stream, stream_id)?;
                            }
                            // Leave the RPC pending: the client's own deadline
                            // decides how long the call waits.
                            None => stalled_at = Some(Instant::now()),
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn read_frame_header(stream: &mut TcpStream) -> io::Result<(usize, u8, u8, u32)> {
        let mut header = [0_u8; 9];
        stream.read_exact(&mut header)?;
        let length = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
        let kind = header[3];
        let flags = header[4];
        let stream_id =
            u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
        Ok((length, kind, flags, stream_id))
    }

    fn write_frame(
        stream: &mut TcpStream,
        kind: u8,
        flags: u8,
        stream_id: u32,
        payload: &[u8],
    ) -> io::Result<()> {
        let length = (payload.len() as u32).to_be_bytes();
        let mut header = [0_u8; 9];
        header[..3].copy_from_slice(&length[1..]);
        header[3] = kind;
        header[4] = flags;
        header[5..].copy_from_slice(&stream_id.to_be_bytes());
        stream.write_all(&header)?;
        stream.write_all(payload)
    }

    fn send_not_found(stream: &mut TcpStream, stream_id: u32) -> io::Result<()> {
        send_response(stream, stream_id, Response::Status(Code::NotFound))
    }

    fn send_response(stream: &mut TcpStream, stream_id: u32, response: Response) -> io::Result<()> {
        let mut block = vec![0x88, 0x0f, 0x10, 0x10];
        block.extend_from_slice(b"application/grpc");
        let (status, messages) = match response {
            Response::Status(code) => (code, vec![]),
            Response::Documents(count) => {
                let rows = (0..count).map(|id| {
                    let name =
                        format!("projects/flare-test/databases/(default)/documents/users/{id}");
                    RunQueryResponse {
                        document: Some(Document {
                            name,
                            ..Document::default()
                        }),
                        ..RunQueryResponse::default()
                    }
                    .encode_to_vec()
                });
                (Code::Ok, rows.collect())
            }
            Response::Count(count) => {
                let value = Value {
                    value_type: Some(ValueType::IntegerValue(count)),
                };
                let result = AggregationResult {
                    aggregate_fields: [("n".to_string(), value)].into(),
                };
                let row = RunAggregationQueryResponse {
                    result: Some(result),
                    ..RunAggregationQueryResponse::default()
                };
                (Code::Ok, vec![row.encode_to_vec()])
            }
        };
        if status == Code::Ok {
            write_frame(stream, 0x1, 0x4, stream_id, &block)?;
            block.clear();
            for message in messages {
                let mut data = vec![0];
                data.extend_from_slice(&(message.len() as u32).to_be_bytes());
                data.extend_from_slice(&message);
                write_frame(stream, 0x0, 0, stream_id, &data)?;
            }
        }
        block.extend_from_slice(&[0x00, 0x0b]);
        block.extend_from_slice(b"grpc-status");
        let status = (status as i32).to_string();
        block.push(status.len() as u8);
        block.extend_from_slice(status.as_bytes());
        write_frame(stream, 0x1, 0x5, stream_id, &block)
    }
}

#[cfg(feature = "emulator")]
fn emulator_count(emulator: &fake_emulator::FakeEmulator, max: &str) -> std::process::Output {
    Command::new(FL_EXE)
        .args([
            "--backend",
            "emulator",
            "--emulator-timeout-ms",
            "750",
            "--storage-backend",
            "in-memory",
            "--max-query-results",
            max,
            "-e",
            "col(\"users\").offset(10).limit(0).count()",
        ])
        .env("FIRESTORE_EMULATOR_HOST", emulator.host())
        .env("FIRESTORE_PROJECT_ID", "flare-test")
        .env_remove("FIREBASE_PROJECT_ID")
        .env_remove("GCLOUD_PROJECT")
        .env_remove("FIRESTORE_EMULATOR_TIMEOUT_MS")
        .output()
        .expect("spawn fl")
}

#[cfg(feature = "emulator")]
#[test]
fn fl_count_falls_back_only_for_unimplemented_aggregation() {
    use fake_emulator::{FakeEmulator, Response};
    use tonic::Code;

    for (count, max, expected) in [(0, "0", "=> 0\n"), (2, "2", "=> 2\n")] {
        let emulator = FakeEmulator::scripted(vec![
            Response::Status(Code::Unimplemented),
            Response::Documents(count),
        ]);
        let out = emulator_count(&emulator, max);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        assert_eq!(emulator.requests(), 2);
    }
}

#[cfg(feature = "emulator")]
#[test]
fn fl_count_unimplemented_fallback_enforces_budget() {
    use fake_emulator::{FakeEmulator, Response};
    use tonic::Code;

    let emulator = FakeEmulator::scripted(vec![
        Response::Status(Code::Unimplemented),
        Response::Documents(2),
    ]);
    let out = emulator_count(&emulator, "1");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("query result limit exceeded (max 1)"));
    assert_eq!(emulator.requests(), 2);
}

#[cfg(feature = "emulator")]
#[test]
fn fl_count_aggregation_success_does_not_query_documents() {
    use fake_emulator::{FakeEmulator, Response};

    for (max, succeeds) in [("2", true), ("1", false)] {
        let emulator = FakeEmulator::scripted(vec![Response::Count(2)]);
        let out = emulator_count(&emulator, max);
        assert_eq!(
            out.status.success(),
            succeeds,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        if succeeds {
            assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 2\n");
        } else {
            assert!(String::from_utf8_lossy(&out.stderr)
                .contains("query result limit exceeded (max 1)"));
        }
        assert_eq!(emulator.requests(), 1);
    }
}

#[cfg(feature = "emulator")]
#[test]
fn fl_count_propagates_aggregation_and_fallback_errors() {
    use fake_emulator::{FakeEmulator, Response};
    use tonic::Code;

    for (responses, requests, code) in [
        (
            vec![Response::Status(Code::PermissionDenied)],
            1,
            Some(Code::PermissionDenied),
        ),
        (
            vec![Response::Status(Code::DeadlineExceeded)],
            1,
            Some(Code::DeadlineExceeded),
        ),
        (
            vec![Response::Status(Code::Unavailable)],
            1,
            Some(Code::Unavailable),
        ),
        (
            vec![
                Response::Status(Code::Unimplemented),
                Response::Status(Code::PermissionDenied),
            ],
            2,
            Some(Code::PermissionDenied),
        ),
        (vec![], 1, None),
        (vec![Response::Status(Code::Unimplemented)], 2, None),
    ] {
        let emulator = FakeEmulator::scripted(responses);
        let out = emulator_count(&emulator, "2");
        assert!(!out.status.success());
        assert_eq!(
            emulator.requests(),
            requests,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let expected = code.map_or_else(|| "timed out".to_string(), |code| code.to_string());
        assert!(String::from_utf8_lossy(&out.stderr).contains(&expected));
    }
}

#[cfg(feature = "emulator")]
#[test]
fn fl_emulator_timeout_flag_observably_sets_the_rpc_deadline() {
    use std::time::Duration;

    let emulator = fake_emulator::FakeEmulator::start(None);
    let out = Command::new(FL_EXE)
        .args([
            "--backend",
            "emulator",
            "--emulator-timeout-ms",
            "750",
            "-e",
            "get(\"users/1\")",
        ])
        .env("FIRESTORE_EMULATOR_HOST", emulator.host())
        .env_remove("FIRESTORE_EMULATOR_TIMEOUT_MS")
        .output()
        .expect("spawn fl");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "the stalled get should fail; stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("timed out"),
        "the get should hit a per-RPC timeout: {stderr:?}"
    );
    assert!(
        stderr.contains("timeout 750ms"),
        "the CLI deadline should reach the RPC instead of the 5s default: {stderr:?}"
    );
    let rpc_elapsed = emulator.cancelled_rpc_elapsed();
    assert!(
        rpc_elapsed < Duration::from_secs(3),
        "the stalled RPC should be cancelled at the requested deadline, took {rpc_elapsed:?}"
    );
}

#[cfg(feature = "emulator")]
#[test]
fn fl_emulator_timeout_environment_observably_sets_the_rpc_deadline() {
    use std::time::Duration;

    let emulator = fake_emulator::FakeEmulator::start(None);
    let out = Command::new(FL_EXE)
        .args(["--backend", "emulator", "-e", "get(\"users/1\")"])
        .env("FIRESTORE_EMULATOR_HOST", emulator.host())
        .env("FIRESTORE_EMULATOR_TIMEOUT_MS", "750")
        .output()
        .expect("spawn fl");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "the stalled get should fail; stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("timed out"),
        "the get should hit a per-RPC timeout: {stderr:?}"
    );
    assert!(
        stderr.contains("timeout 750ms"),
        "the environment deadline should reach the RPC instead of the 5s default: {stderr:?}"
    );
    let rpc_elapsed = emulator.cancelled_rpc_elapsed();
    assert!(
        rpc_elapsed < Duration::from_secs(3),
        "the stalled RPC should be cancelled at the requested deadline, took {rpc_elapsed:?}"
    );
}

#[cfg(feature = "emulator")]
#[test]
fn fl_unlimited_clears_the_env_timeout_default() {
    use std::time::{Duration, Instant};

    // Without any explicit flag, `--unlimited` must also discard the env
    // fallback: the request has to wait out the 1,500 ms slow response even
    // though FIRESTORE_EMULATOR_TIMEOUT_MS would have cancelled it at 750 ms.
    let emulator = fake_emulator::FakeEmulator::start(Some(Duration::from_millis(1_500)));
    let started = Instant::now();
    let out = Command::new(FL_EXE)
        .args([
            "--backend",
            "emulator",
            "--unlimited",
            "-e",
            "get(\"users/1\")",
        ])
        .env("FIRESTORE_EMULATOR_HOST", emulator.host())
        .env("FIRESTORE_EMULATOR_TIMEOUT_MS", "750")
        .output()
        .expect("spawn fl");
    let elapsed = started.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "--unlimited must clear the env timeout; stderr: {stderr:?}"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> nil\n");
    assert!(
        elapsed >= Duration::from_millis(1_500),
        "the request should have waited for the delayed response, took {elapsed:?}"
    );
}

#[cfg(feature = "emulator")]
#[test]
fn fl_explicit_emulator_timeout_wins_over_unlimited() {
    use std::time::{Duration, Instant};

    for args in [
        ["--unlimited", "--emulator-timeout-ms", "250"],
        ["--emulator-timeout-ms", "250", "--unlimited"],
    ] {
        let emulator = fake_emulator::FakeEmulator::start(Some(Duration::from_millis(1_500)));
        let started = Instant::now();
        let out = Command::new(FL_EXE)
            .args([
                "--backend",
                "emulator",
                args[0],
                args[1],
                args[2],
                "-e",
                "get(\"users/1\")",
            ])
            .env("FIRESTORE_EMULATOR_HOST", emulator.host())
            .env_remove("FIRESTORE_EMULATOR_TIMEOUT_MS")
            .output()
            .expect("spawn fl");
        let elapsed = started.elapsed();
        assert!(
            !out.status.success(),
            "explicit --emulator-timeout-ms must still cancel under --unlimited (args {args:?})"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.to_lowercase().contains("timeout")
                || stderr.contains("deadline")
                || stderr.contains("cancelled"),
            "expected a timeout error, got: {stderr:?} (args {args:?})"
        );
        assert!(
            elapsed < Duration::from_millis(1_500),
            "the explicit deadline must fire before the slow response, took {elapsed:?} (args {args:?})"
        );
    }
}

#[cfg(feature = "emulator")]
#[test]
fn fl_timeout_needs_the_emulator_backend() {
    for option in ["--timeout-ms", "--emulator-timeout-ms"] {
        let out = Command::new(FL_EXE)
            .args([option, "5", "-e", "1"])
            .output()
            .expect("spawn fl");
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        let expected = format!("error: {option} requires --backend emulator\n");
        assert_eq!(stderr, expected);
    }
}

#[cfg(feature = "emulator")]
#[test]
fn fl_timeout_alias_reports_the_alias_and_help_uses_the_default_constant() {
    let out = Command::new(FL_EXE)
        .args(["--backend", "emulator", "--timeout-ms"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--timeout-ms requires a value"),
        "{stderr:?}"
    );

    let out = Command::new(FL_EXE)
        .args(["--help"])
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("per-RPC timeout (default: 30000ms)"),
        "{stdout:?}"
    );
}

#[test]
fn fl_rejects_non_numeric_budget_values() {
    let out = Command::new(FL_EXE)
        .args(["--max-steps", "abc", "-e", "1"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--max-steps requires a non-negative integer"),
        "{stderr:?}"
    );
}

#[test]
fn fl_rejects_budget_option_without_a_value() {
    // No value at all: reported before any script-source validation.
    let out = Command::new(FL_EXE)
        .args(["--max-call-depth"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--max-call-depth requires a number"),
        "{stderr:?}"
    );

    // A following option is reported as a bad value rather than silently
    // consumed as the budget.
    let out = Command::new(FL_EXE)
        .args(["--max-call-depth", "-e", "1"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--max-call-depth requires a non-negative integer"),
        "{stderr:?}"
    );
}

#[test]
fn fl_default_budgets_stop_infinite_recursion() {
    // A runaway script must exit promptly with a positioned error instead of
    // blowing the stack (issue #82).
    let started = std::time::Instant::now();
    let out = Command::new(FL_EXE)
        .args(["-e", "fn f() { f() }\nf()"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "fl should not hang on runaway recursion"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("call depth limit exceeded"), "{stderr:?}");
    // The position of the failing call inside f(), and stack trace contains top-level call.
    assert!(stderr.starts_with("error: 1:10: "), "{stderr:?}");
    assert!(stderr.contains("in f at 2:1"), "{stderr:?}");
}

#[test]
fn fl_default_budgets_bound_expression_nesting() {
    // Issue #317: four nested array literals around a recursive call used to
    // overflow the native stack on the main thread. `fl` must exit through
    // its normal positioned-error path, not a signal/abort.
    let out = Command::new(FL_EXE)
        .args([
            "-e",
            "fn f(n) { if n <= 0 { 0 } else { [[[[f(n - 1)]]]] } }\nf(40)",
        ])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    assert!(
        out.status.code().is_some(),
        "fl must not terminate from a signal: {out:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with("error: 1:"), "{stderr:?}");
    assert!(
        stderr.contains("evaluation nesting limit exceeded"),
        "{stderr:?}"
    );
}

#[test]
fn fl_max_eval_depth_override_is_enforced() {
    let out = Command::new(FL_EXE)
        .args(["--max-eval-depth", "3", "-e", "!!!!!1"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("evaluation nesting limit exceeded (max 3)"),
        "{stderr:?}"
    );

    // Raising the limit above the expression's nesting lets it evaluate.
    let out = Command::new(FL_EXE)
        .args(["--max-eval-depth", "32", "-e", "!!!!!1"])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> false\n");
}

#[test]
fn fl_default_budgets_stop_infinite_loops() {
    let started = std::time::Instant::now();
    let out = Command::new(FL_EXE)
        .args(["-e", "while true { }"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "fl should not hang on an infinite loop"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("loop iteration limit exceeded"),
        "{stderr:?}"
    );
}

#[test]
fn fl_default_budgets_stop_deep_parser_nesting() {
    // Issue #316: `if`/`while` conditions and paren-less call arguments used to
    // bypass the parser-depth guard, so these tiny sources aborted the process
    // with a stack overflow (exit 134).  The default budget must turn them into
    // a positioned parse error and exit 1 instead.
    let sources = [
        format!("{}true {}", "if ".repeat(350), "{1} ".repeat(350)),
        format!("{}true {}", "while ".repeat(350), "{1} ".repeat(350)),
        format!("{}1", "f ".repeat(400)),
    ];
    for src in sources {
        let out = Command::new(FL_EXE)
            .args(["-e", &src])
            .output()
            .expect("spawn fl");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr:?}");
        assert!(
            stderr.starts_with("error: 1:"),
            "expected a positioned parse error, got {stderr:?}"
        );
        let expected = format!(
            "parser nesting limit exceeded (max {})",
            flare::DEFAULT_MAX_PARSER_DEPTH
        );
        assert!(stderr.contains(&expected), "{stderr:?}");
        assert!(!stderr.contains("overflowed its stack"), "{stderr:?}");
        assert!(!stderr.contains("panicked"), "{stderr:?}");
    }
}

#[test]
fn fl_budget_options_override_defaults() {
    // A tiny budget that the default would never hit.
    let out = Command::new(FL_EXE)
        .args(["--max-steps", "1", "-e", "a = 1\nb = 2"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("step limit exceeded"), "{stderr:?}");

    // Raising a limit above the default still works for legitimate scripts.
    let out = Command::new(FL_EXE)
        .args([
            "--max-call-depth",
            "64",
            "-e",
            "fn f(n) { if n <= 0 { 0 } else { f(n - 1) } }\nf(20)",
        ])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 0\n");
}

#[test]
fn fl_unlimited_is_an_explicit_opt_in() {
    // `--unlimited` on its own removes the guards; a later per-budget option
    // re-enables just that one budget.
    let out = Command::new(FL_EXE)
        .args([
            "--unlimited",
            "-e",
            "fn f(n) { if n <= 0 { 0 } else { f(n - 1) } }\nf(32)",
        ])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 0\n");

    let out = Command::new(FL_EXE)
        .args([
            "--unlimited",
            "--max-call-depth",
            "16",
            "-e",
            "fn f(n) { if n <= 0 { 0 } else { f(n - 1) } }\nf(32)",
        ])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("call depth limit exceeded"), "{stderr:?}");
}

#[test]
fn fl_validates_backend_before_reading_stdin() {
    // 未知のバックエンド指定で stdin を要求した場合、stdin を読み取ることなく即時失敗すること
    let out = Command::new(FL_EXE)
        .args(["--backend", "unknown-backend", "-"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown backend: unknown-backend"),
        "{stderr:?}"
    );
}

// The emulator validation messages only exist in the `emulator` build: without
// the feature every `--backend emulator` invocation fails first with the
// feature error, so this assertion can only run there.
#[cfg(feature = "emulator")]
#[test]
fn fl_validates_emulator_backend_before_reading_stdin() {
    // FIRESTORE_EMULATOR_HOST 未設定で emulator バックエンド + stdin の場合も即時失敗すること
    let out = Command::new(FL_EXE)
        .args(["--backend", "emulator", "-"])
        .env_remove("FIRESTORE_EMULATOR_HOST")
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("FIRESTORE_EMULATOR_HOST must be set"),
        "{stderr:?}"
    );
}

#[test]
fn fl_storage_backend_requires_storage_emulator_host() {
    let out = Command::new(FL_EXE)
        .args(["--storage-backend", "emulator", "-e", "1"])
        .env_remove("FIREBASE_STORAGE_EMULATOR_HOST")
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("FIREBASE_STORAGE_EMULATOR_HOST must be set"),
        "{stderr:?}"
    );
}

/// Run `fl --storage-backend emulator -` with stdin held open and require it to
/// exit on a configuration error without reading any input.
///
/// Keeping the child's stdin pipe open without writing is the point: a
/// regression where Storage validation happens after the read hangs here and
/// fails the test instead of passing silently on EOF.
fn reject_storage_config_before_stdin(
    env: &[(&str, &str)],
    expected: &str,
) -> std::process::Output {
    let mut command = Command::new(FL_EXE);
    command.args(["--storage-backend", "emulator", "-"]);
    // `env_remove` first so an inherited variable cannot decide which
    // misconfiguration is reported.
    for key in [
        "FIREBASE_STORAGE_EMULATOR_HOST",
        "FIREBASE_STORAGE_BUCKET",
        "FIREBASE_STORAGE_AUTH_TOKEN",
        "FIREBASE_PROJECT_ID",
        "GCLOUD_PROJECT",
        "FIRESTORE_PROJECT_ID",
    ] {
        command.env_remove(key);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fl");
    let _stdin = child.stdin.take().expect("piped stdin");
    let started = std::time::Instant::now();
    let deadline = std::time::Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fl hung on stdin instead of reporting {expected:?}");
            }
            Err(error) => panic!("wait fl: {error}"),
        }
    }
    let out = child.wait_with_output().expect("collect fl output");
    assert!(!out.status.success(), "expected a failure: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(expected),
        "{expected:?} not found in {stderr:?}"
    );
    out
}

#[test]
fn fl_validates_storage_bucket_before_reading_stdin() {
    let out = reject_storage_config_before_stdin(
        &[
            ("FIREBASE_STORAGE_EMULATOR_HOST", "127.0.0.1:1"),
            ("FIREBASE_STORAGE_BUCKET", "bad/bucket"),
        ],
        "invalid storage bucket: \"bad/bucket\"",
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn fl_validates_storage_auth_token_before_reading_stdin() {
    reject_storage_config_before_stdin(
        &[
            ("FIREBASE_STORAGE_EMULATOR_HOST", "127.0.0.1:1"),
            ("FIREBASE_STORAGE_AUTH_TOKEN", " token"),
        ],
        "storage emulator auth token must be a non-empty header-safe string",
    );
}

#[test]
fn fl_validates_storage_project_id_before_reading_stdin() {
    reject_storage_config_before_stdin(
        &[
            ("FIREBASE_STORAGE_EMULATOR_HOST", "127.0.0.1:1"),
            ("FIREBASE_PROJECT_ID", "bad/project"),
        ],
        "invalid storage project id: \"bad/project\"",
    );
}

#[test]
fn fl_reports_unreachable_storage_emulator_after_reading_stdin() {
    // A syntactically valid but unreachable emulator passes pre-input
    // validation and only fails when the connection is probed after the script
    // has been read. Sleeping before writing proves the process is waiting on
    // stdin rather than on a connect that precedes the read.
    let mut child = Command::new(FL_EXE)
        .args(["--storage-backend", "emulator", "-"])
        .env("FIREBASE_STORAGE_EMULATOR_HOST", "127.0.0.1:1")
        .env_remove("FIREBASE_STORAGE_BUCKET")
        .env_remove("FIREBASE_STORAGE_AUTH_TOKEN")
        .env_remove("FIREBASE_PROJECT_ID")
        .env_remove("GCLOUD_PROJECT")
        .env_remove("FIRESTORE_PROJECT_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fl");
    let mut stdin = child.stdin.take().expect("piped stdin");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        child.try_wait().expect("wait fl").is_none(),
        "fl reported the storage connection failure before reading stdin"
    );
    use std::io::Write;
    stdin.write_all(b"1").expect("write script to stdin");
    drop(stdin);
    let out = child.wait_with_output().expect("collect fl output");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("storage emulator connection failed for 127.0.0.1:1"),
        "{stderr:?}"
    );
}

#[test]
fn fl_validates_auth_backend_before_reading_stdin() {
    // Unknown auth backend must fail fast, before stdin is drained.
    let out = Command::new(FL_EXE)
        .args(["--auth-backend", "not-a-backend", "-"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown auth backend: not-a-backend"),
        "{stderr:?}"
    );

    // Leave the child stdin pipe open so EOF cannot mask a hang on read.
    // `--auth-backend emulator` must exit on the config error without any
    // input being written. On the default build (no emulator feature) the
    // missing feature is reported before the host env var is inspected; on an
    // emulator build the missing env var is reported instead.
    let mut child = Command::new(FL_EXE)
        .args(["--auth-backend", "emulator", "-"])
        .env_remove("FIREBASE_AUTH_EMULATOR_HOST")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fl");
    let _stdin = child.stdin.take().expect("piped stdin");
    let started = std::time::Instant::now();
    let deadline = std::time::Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fl hung on stdin instead of reporting a config error");
            }
            Err(error) => panic!("wait fl: {error}"),
        }
    }
    let out = child.wait_with_output().expect("collect fl output");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    if cfg!(feature = "emulator") {
        assert!(
            stderr.contains("FIREBASE_AUTH_EMULATOR_HOST must be set"),
            "{stderr:?}"
        );
    } else {
        assert!(
            stderr.contains("emulator")
                && stderr.contains("requires")
                && stderr.contains("Cargo feature"),
            "{stderr:?}"
        );
        assert!(
            !stderr.contains("FIREBASE_AUTH_EMULATOR_HOST must be set"),
            "feature-less build should not demand the host before reporting the feature gap: {stderr:?}"
        );
    }
}

#[test]
fn fl_auth_emulator_reports_feature_gap_regardless_of_host_env() {
    // The default (feature-less) build must report the feature gap even when
    // FIREBASE_AUTH_EMULATOR_HOST is set, mirroring the Firestore path.
    // The emulator build continues to accept the host value here.
    let out = Command::new(FL_EXE)
        .args(["--auth-backend", "emulator", "-e", "1"])
        .env("FIREBASE_AUTH_EMULATOR_HOST", "127.0.0.1:9099")
        .output()
        .expect("spawn fl");
    let stderr = String::from_utf8_lossy(&out.stderr);
    if cfg!(feature = "emulator") {
        // With the feature on the CLI either succeeds or fails on a real
        // emulator problem, not on the feature gap. Only assert the latter
        // does not fire.
        assert!(
            !stderr.contains("requires the `emulator` Cargo feature"),
            "{stderr:?}"
        );
    } else {
        assert!(!out.status.success(), "{stderr:?}");
        assert!(
            stderr.contains("emulator")
                && stderr.contains("requires")
                && stderr.contains("Cargo feature"),
            "{stderr:?}"
        );
    }
}

#[test]
fn fl_help_marks_auth_emulator_availability_matching_build() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let auth_section_start = stdout
        .find("Auth backend:")
        .expect("Auth backend: section in --help");
    let auth_section = &stdout[auth_section_start..];
    let auth_emulator_line = auth_section
        .lines()
        .find(|line| line.trim().starts_with("emulator"))
        .expect("Auth emulator line in --help");
    if cfg!(feature = "emulator") {
        assert!(
            !auth_emulator_line.contains("requires the `emulator` Cargo feature"),
            "Auth help wrongly marks emulator unavailable on an emulator build: {auth_emulator_line:?}"
        );
    } else {
        assert!(
            auth_emulator_line.contains("requires the `emulator` Cargo feature"),
            "Auth help does not mention the missing feature on the default build: {auth_emulator_line:?}"
        );
    }
}

#[test]
fn fl_auth_in_memory_smoke_keeps_tokens_out_of_output() {
    // Default backend is the in-memory Auth stub, so the whole vertical slice
    // is reachable without any emulator running.
    let out = run_fl_script(
        "auth-vertical",
        "session = auth_sign_up(\"cli@example.com\", \"password\")\n\
         puts(session)\n\
         puts(auth_current_user()[\"email\"])\n\
         auth_sign_out()\n\
         auth_current_user()",
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("AuthSession"), "{stdout}");
    assert!(stdout.contains("id_token=<redacted>"), "{stdout}");
    assert!(stdout.contains("refresh_token=<redacted>"), "{stdout}");
    assert!(stdout.contains("cli@example.com"), "{stdout}");
    // After sign-out there is no current user, so the final result is nil.
    assert!(stdout.trim_end().ends_with("=> nil"), "{stdout}");

    // The fake token must never appear in stdout.
    assert!(!stdout.contains("fake-id-token"), "{stdout}");
    assert!(!stdout.contains("fake-refresh-token"), "{stdout}");
}

#[test]
fn fl_auth_error_is_reported_with_position() {
    let out = run_fl_script(
        "auth-error",
        "x = 1\nauth_sign_in(\"nobody@example.com\", \"password\")",
    );
    assert!(
        !out.status.success(),
        "failing auth script should exit nonzero"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("error: 2:1: "),
        "stderr should start with 'error: 2:1: ', got {stderr:?}"
    );
    assert!(stderr.contains("auth user not found"), "{stderr:?}");
}

#[test]
fn fl_auth_help_mentions_auth_backend() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--auth-backend"), "{stdout:?}");
    assert!(stdout.contains("FIREBASE_AUTH_EMULATOR_HOST"), "{stdout:?}");
}

#[test]
fn fl_auto_storage_falls_back_when_emulator_is_unavailable() {
    let out = Command::new(FL_EXE)
        .args(["-e", "1"])
        .env("FIREBASE_STORAGE_EMULATOR_HOST", "127.0.0.1:1")
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 1\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("warning: storage emulator unavailable ("),
        "{stderr:?}"
    );
    assert!(
        stderr.trim_end().ends_with("; using in-memory"),
        "{stderr:?}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
}

#[test]
fn fl_auto_storage_warns_when_emulator_host_is_invalid() {
    // A host that is set but invalid must not be silently ignored. Falling
    // back to in-memory without a warning lets a typo pass unnoticed while
    // the script keeps running against the wrong Storage backend.
    for host in ["not a host", "ftp://127.0.0.1:9199"] {
        let out = Command::new(FL_EXE)
            .args(["--storage-backend", "auto", "-e", "1"])
            .env("FIREBASE_STORAGE_EMULATOR_HOST", host)
            // A stale allow-remote opt-in would turn the validation error
            // into a DNS lookup failure, so pin validation to its default.
            .env_remove("FLARE_ALLOW_REMOTE_EMULATOR")
            .output()
            .expect("spawn fl");
        assert!(
            out.status.success(),
            "{host}: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 1\n", "{host}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.starts_with("warning: storage emulator host is invalid ("),
            "{host}: {stderr:?}"
        );
        assert!(
            stderr.trim_end().ends_with("; using in-memory"),
            "{host}: {stderr:?}"
        );
        assert_eq!(stderr.lines().count(), 1, "{host}: {stderr:?}");
    }
}

#[test]
fn a_remote_emulator_needs_an_explicit_yes() {
    let refused = "warning: storage emulator host is invalid (emulator host must be a loopback";
    let tried = "warning: storage emulator unavailable (";
    for (answer, expected) in [
        (None, refused),
        (Some(""), refused),
        (Some("0"), refused),
        (Some("no"), refused),
        (Some("1"), tried),
        (Some("TRUE"), tried),
        (Some("yes"), tried),
        (Some("on"), tried),
    ] {
        let mut fl = Command::new(FL_EXE);
        fl.args(["-e", "1"])
            .env("FIREBASE_STORAGE_EMULATOR_HOST", "0.0.0.0:1")
            .env_remove("FLARE_ALLOW_REMOTE_EMULATOR");
        if let Some(answer) = answer {
            fl.env("FLARE_ALLOW_REMOTE_EMULATOR", answer);
        }
        let out = fl.output().expect("spawn fl");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.starts_with(expected), "{answer:?}: {stderr}");
    }
}

#[cfg(unix)]
#[test]
fn fl_auto_storage_warns_when_emulator_host_is_not_utf8() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    // A set-but-undecodable host is the same silent-ignore class of bug: the
    // CLI must still run, but it must say that it fell back.
    let out = Command::new(FL_EXE)
        .args(["--storage-backend", "auto", "-e", "1"])
        .env(
            "FIREBASE_STORAGE_EMULATOR_HOST",
            OsString::from_vec(vec![0xff]),
        )
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 1\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("warning: storage emulator host is invalid ("),
        "{stderr:?}"
    );
    assert!(stderr.contains("is not valid UTF-8"), "{stderr:?}");
    assert!(
        stderr.trim_end().ends_with("; using in-memory"),
        "{stderr:?}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
}

#[test]
fn fl_in_memory_storage_crud_is_available_by_default() {
    let out = Command::new(FL_EXE)
        .args([
            "-e",
            "storage_upload(\"cli/a\", bytes([0, 255]))\nstorage_download(\"cli/a\")",
        ])
        .env_remove("FIREBASE_STORAGE_EMULATOR_HOST")
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "=> Bytes(00ff)\n",
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn fl_repl_flag_runs_interactive_stream_and_prints_inspect() {
    let out = run_fl_with_piped_stdin(&["--repl"], "a = 42\na + 8\n");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 42\n=> 50\n");

    let out_short = run_fl_with_piped_stdin(&["-i"], "x = \"hello\"\nlen(x)\n");
    assert!(
        out_short.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_short.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_short.stdout),
        "=> \"hello\"\n=> 5\n"
    );
}

#[test]
fn fl_repl_stream_errors_go_to_stderr() {
    // Piped stdin uses the stream REPL. Like the interactive REPL, results
    // stay on stdout and diagnostics go to stderr.
    let out = run_fl_with_piped_stdin(&["--repl"], "1 + 1\nundefined_x\n2 + 2\n");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 2\n=> 4\n");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: 1:1: undefined variable: undefined_x\n"
    );
}

#[test]
fn fl_repl_stream_budget_errors_go_to_stderr() {
    let out = run_fl_with_piped_stdin(&["--repl", "--max-string-bytes", "3"], "\"abcd\"\n1 + 1\n");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 2\n");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: 1:1: string size limit exceeded (max 3)\n"
    );
}

#[test]
fn fl_repl_rejects_combined_script_sources() {
    let out = Command::new(FL_EXE)
        .args(["--repl", "-e", "1"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--repl cannot be combined with a script file, stdin, or -e"),
        "{stderr}"
    );
}

#[test]
fn fl_help_includes_repl_option() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--repl, -i"), "{stdout}");
}

#[test]
fn fl_help_contains_max_file_io_bytes() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--max-file-io-bytes"),
        "expected --help to mention --max-file-io-bytes"
    );
}

#[test]
fn fl_help_writes_to_stdout_and_has_one_auth_section() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let auth_sections = stdout
        .lines()
        .filter(|line| line.trim_start().starts_with("Auth backend"))
        .count();
    assert_eq!(auth_sections, 1, "duplicated auth help:\n{stdout}");
    assert!(stdout.contains("--auth-backend"), "{stdout}");
}

#[test]
fn fl_help_usage_gates_emulator_timeout_by_feature() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let usage = stdout
        .lines()
        .find(|line| line.starts_with("usage: fl"))
        .expect("usage line");
    #[cfg(feature = "emulator")]
    assert!(
        usage.contains("--emulator-timeout-ms <ms>"),
        "emulator build should advertise the timeout flag: {usage}"
    );
    #[cfg(not(feature = "emulator"))]
    assert!(
        !usage.contains("--emulator-timeout-ms"),
        "default build must not advertise an unusable flag: {usage}"
    );
}

#[test]
fn fl_limit_options_are_enforced() {
    for (flag, value, script, needle) in [
        (
            "--max-source-bytes",
            "2",
            "1+1",
            "source exceeds maximum size of 2 bytes",
        ),
        ("--max-tokens", "2", "1 + 1", "token limit exceeded (max 2)"),
        (
            "--max-value-nodes",
            "2",
            "[1, 2, 3]",
            "value node limit exceeded (max 2)",
        ),
        (
            "--max-interpolation-depth",
            "1",
            r##""#{"#{"x"}"}""##,
            "interpolation nesting limit exceeded (max 1)",
        ),
    ] {
        let out = Command::new(FL_EXE)
            .args([flag, value, "-e", script])
            .output()
            .expect("spawn fl");
        assert!(!out.status.success(), "{flag} should reject: {script}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(needle),
            "{flag}: expected {needle:?} in {stderr:?}"
        );
    }
}

#[test]
fn fl_max_file_io_bytes_limits_execution() {
    let temp_file = std::env::temp_dir().join(format!("fl_cli_test_{}.txt", std::process::id()));
    let out = Command::new(FL_EXE)
        .args([
            "--max-file-io-bytes",
            "5",
            "-e",
            &format!("File.write(\"{}\", \"123456\")", temp_file.display()),
        ])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("file size limit exceeded (max 5)"));
    let _ = std::fs::remove_file(temp_file);
}

#[test]
fn fl_codec_generate_ignores_file_io_budget() {
    // Codecs run purely in memory, so --max-file-io-bytes must not limit
    // JSON.generate (issue #335).
    let out = Command::new(FL_EXE)
        .args(["--max-file-io-bytes", "2", "-e", "JSON.generate([1, 2, 3])"])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> \"[1,2,3]\"\n");
}

#[test]
fn fl_max_string_bytes_limits_codec_generate() {
    let out = Command::new(FL_EXE)
        .args(["--max-string-bytes", "5", "-e", "JSON.generate([1, 2, 3])"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("string size limit exceeded (max 5)"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn fl_json_and_file_io_execution() {
    let temp_file = std::env::temp_dir().join(format!("fl_cli_json_{}.json", std::process::id()));
    let script = format!(
        "File.write(\"{}\", JSON.generate({{val: 42}}))\nJSON.parse(File.read(\"{}\"))[\"val\"]",
        temp_file.display(),
        temp_file.display()
    );
    let out = Command::new(FL_EXE)
        .args(["-e", &script])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 42\n");
    let _ = std::fs::remove_file(temp_file);
}

#[cfg(unix)]
#[test]
fn fl_file_write_failure_preserves_existing_file() {
    let temp_dir = tempfile::tempdir().unwrap();
    let destination = temp_dir.path().join("atomic.txt");
    std::fs::write(&destination, "OLD CONTENT THAT MUST SURVIVE\n").unwrap();
    let script = temp_dir.path().join("write.fl");
    std::fs::write(
        &script,
        format!(
            "puts(\"reached-write\")\nFile.write(\"{}\", \"x\")\nputs(\"after-write\")\n",
            destination.display()
        ),
    )
    .unwrap();

    // RLIMIT_FSIZE=0 makes the temp-file write fail deterministically. The
    // destination must keep its previous content and the process must fail.
    let out = Command::new("sh")
        .args([
            "-c",
            "ulimit -f 0 || exit 99; exec \"$0\" \"$1\"",
            FL_EXE,
            script.to_str().unwrap(),
        ])
        .output()
        .expect("spawn fl under ulimit");
    assert!(
        !out.status.success(),
        "write under RLIMIT_FSIZE=0 must fail: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(
        out.status.code(),
        Some(99),
        "ulimit could not be applied: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("reached-write"),
        "script did not reach File.write: {stdout}"
    );
    assert!(
        !stdout.contains("after-write"),
        "File.write unexpectedly succeeded: {stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "OLD CONTENT THAT MUST SURVIVE\n"
    );
}

#[test]
fn fl_help_includes_history_options() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--no-history"), "{stdout}");
    assert!(stdout.contains("--history-file"), "{stdout}");
    assert!(stdout.contains("FL_HISTORY_FILE"), "{stdout}");
    assert!(stdout.contains("FL_NO_HISTORY"), "{stdout}");
}

#[test]
fn fl_no_history_flag_is_accepted_with_repl() {
    let mut child = Command::new(FL_EXE)
        .args(["--repl", "--no-history"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fl with --no-history");

    use std::io::Write;
    let mut stdin = child.stdin.take().expect("open stdin");
    stdin.write_all(b"1 + 2\nexit\n").expect("write stdin");
    drop(stdin);

    let out = child.wait_with_output().expect("wait fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("=> 3"));
}

#[test]
fn fl_history_file_flag_is_accepted() {
    let temp_dir = tempfile::tempdir().unwrap();
    let temp_file = temp_dir.path().join("fl_custom_history");

    let mut child = Command::new(FL_EXE)
        .args(["--repl", "--history-file", temp_file.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fl with --history-file");

    use std::io::Write;
    let mut stdin = child.stdin.take().expect("open stdin");
    stdin.write_all(b"10 * 20\nexit\n").expect("write stdin");
    drop(stdin);

    let out = child.wait_with_output().expect("wait fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("=> 200"));
}

/// `fl` in a terminal of its own. With a pipe as its input, it has neither a
/// prompt nor a history.
#[cfg(unix)]
struct InteractiveRepl {
    fl: std::process::Child,
    terminal: std::fs::File,
    chunks: std::sync::mpsc::Receiver<Vec<u8>>,
    output: Vec<u8>,
    /// The end of the text that a test has waited for.
    position: usize,
}

#[cfg(unix)]
impl InteractiveRepl {
    fn start(history: &std::path::Path, options: &[&str]) -> Self {
        use std::fs::File;
        use std::io::Read as _;
        use std::os::unix::io::FromRawFd;
        use std::ptr::null_mut;

        let (mut master, mut slave) = (0, 0);
        let opened =
            unsafe { libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()) };
        assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
        // Unlike the original, a clone is not passed on to other processes. One
        // that holds the terminal would keep it open.
        let [terminal, stdin] = [master, slave].map(|descriptor| {
            unsafe { File::from_raw_fd(descriptor) }
                .try_clone()
                .unwrap()
        });
        let fl = Command::new(FL_EXE)
            .args(options)
            .arg("--history-file")
            .arg(history)
            .env("TERM", "xterm")
            .stdout(stdin.try_clone().unwrap())
            .stderr(stdin.try_clone().unwrap())
            .stdin(stdin)
            .spawn()
            .expect("spawn fl");
        let mut reader = terminal.try_clone().unwrap();
        let (sender, chunks) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut chunk = [0; 4096];
            // Linux reports the end as an error.
            while let Ok(count @ 1..) = reader.read(&mut chunk) {
                if sender.send(chunk[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            fl,
            terminal,
            chunks,
            output: Vec::new(),
            position: 0,
        }
    }

    /// Read what `fl` shows next. Returns `false` when it has ended.
    fn read_more(&mut self) -> bool {
        use std::sync::mpsc::RecvTimeoutError::{Disconnected, Timeout};

        match self.chunks.recv_timeout(std::time::Duration::from_secs(60)) {
            Ok(chunk) => self.output.extend(chunk),
            Err(Disconnected) => return false,
            Err(Timeout) => panic!("fl is stuck: {}", self.shown()),
        }
        true
    }

    fn shown(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }

    fn wait_for(&mut self, text: &str) {
        loop {
            let mut windows = self.output[self.position..].windows(text.len());
            if let Some(index) = windows.position(|window| window == text.as_bytes()) {
                self.position += index + text.len();
                return;
            }
            assert!(self.read_more(), "no {text:?} in {}", self.shown());
        }
    }

    /// Type a line as soon as `fl` reads the next one. What comes before that is
    /// lost.
    fn type_line(&mut self, line: &str) {
        use std::io::Write as _;

        // rustyline asks the terminal to mark what is pasted.
        self.wait_for("\x1b[?2004h");
        self.terminal
            .write_all(format!("{line}\r").as_bytes())
            .unwrap();
    }

    /// Leave the REPL. Returns everything that it has shown.
    fn leave(mut self) -> String {
        self.type_line("exit");
        while self.read_more() {}
        assert!(self.fl.wait().unwrap().success(), "{}", self.shown());
        self.shown()
    }
}

#[cfg(unix)]
#[test]
fn the_interactive_repl_saves_its_history_in_a_private_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let history = dir.path().join("history");
    let mut repl = InteractiveRepl::start(&history, &[]);
    repl.type_line("price = 10 * 20");
    repl.wait_for("=> 200");
    // The tab completes the name of the variable.
    repl.type_line("pri\t + 1");
    repl.wait_for("=> 201");
    let output = repl.leave();
    let welcome = "Flare interactive console (type exit or quit to leave)";
    assert!(output.starts_with(welcome), "{output}");
    assert!(!output.contains("warning:"), "{output}");

    let saved = std::fs::read_to_string(&history).unwrap();
    assert!(saved.ends_with("\nprice = 10 * 20\nprice + 1\n"), "{saved}");
    let mode = std::fs::metadata(&history).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[cfg(unix)]
#[test]
fn the_interactive_repl_works_without_a_history_and_leaves_the_file_alone() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let paths = ["directory", "target", "link", "not-utf-8"].map(|name| dir.path().join(name));
    let [directory, target, link, not_utf_8] = &paths;
    std::fs::create_dir(directory).unwrap();
    std::fs::write(target, "not a history\n").unwrap();
    std::fs::write(not_utf_8, [0xff, 0xfe, 0x00, 0x01]).unwrap();
    for (path, mode) in [(directory, 0o755), (target, 0o644), (not_utf_8, 0o600)] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    std::os::unix::fs::symlink(target, link).unwrap();
    let state = || {
        paths.each_ref().map(|path| {
            let metadata = std::fs::symlink_metadata(path).unwrap();
            (
                metadata.file_type(),
                metadata.permissions(),
                std::fs::read(path).ok(),
            )
        })
    };

    let before = state();
    for (history, reason) in [
        (directory, "is a directory"),
        (link, "is a symbolic link"),
        (not_utf_8, "cannot load command history"),
    ] {
        let mut repl = InteractiveRepl::start(history, &[]);
        repl.wait_for("warning: ");
        repl.wait_for(reason);
        repl.type_line("1 + 1");
        repl.wait_for("=> 2");
        repl.leave();
    }
    assert_eq!(state(), before);
}

/// `fl` looks at the file again before it saves the history.
#[cfg(unix)]
#[test]
fn the_interactive_repl_does_not_save_its_history_in_what_replaced_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let history = dir.path().join("history");
    let mut repl = InteractiveRepl::start(&history, &["--quiet"]);
    repl.type_line("puts(6 * 7)");
    repl.wait_for("42");
    std::fs::remove_file(&history).unwrap();
    std::fs::create_dir(&history).unwrap();
    let output = repl.leave();
    assert!(output.contains("command history not saved"), "{output}");
    assert!(!output.contains("=> "), "{output}");
    assert!(history.is_dir());
}

#[test]
fn fl_help_contains_max_value_bytes() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--max-value-bytes"),
        "expected --help to mention --max-value-bytes"
    );
}

#[test]
fn fl_max_value_bytes_limits_execution() {
    // A single 6-byte string exceeds the aggregate budget before it can be
    // returned as the script result.
    let out = Command::new(FL_EXE)
        .args(["--max-value-bytes", "5", "-e", "\"abcdef\""])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("value byte limit exceeded (max 5)"),
        "{stderr:?}"
    );
    // The error is positioned like every other budget error.
    assert!(stderr.contains("error: 1:1:"), "{stderr:?}");

    // A normal tree well under the limit still runs.
    let out = Command::new(FL_EXE)
        .args([
            "--max-value-bytes",
            "1000",
            "-e",
            "len(array(\"a\", \"b\"))",
        ])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 2\n");
}

#[test]
fn fl_missing_script_path_included_in_error() {
    let out = Command::new(FL_EXE)
        .args(["does-not-exist-9876.fl"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot read script does-not-exist-9876.fl"),
        "{stderr:?}"
    );
}

#[test]
fn fl_version_prints_cargo_pkg_version() {
    for arg in ["--version", "-V"] {
        let out = Command::new(FL_EXE).arg(arg).output().expect("spawn fl");
        assert!(out.status.success(), "{arg}: {:?}", out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let version = env!("CARGO_PKG_VERSION");
        #[cfg(feature = "emulator")]
        let expected = format!("fl {version} (emulator)\n");
        #[cfg(not(feature = "emulator"))]
        let expected = format!("fl {version}\n");
        assert_eq!(stdout, expected, "{arg}");
    }
}

#[test]
fn fl_unlimited_and_max_steps_are_order_independent() {
    for order in [
        &["--max-steps", "1", "--unlimited", "-e", "a=1\nb=2\nc=3"][..],
        &["--unlimited", "--max-steps", "1", "-e", "a=1\nb=2\nc=3"][..],
    ] {
        let out = Command::new(FL_EXE).args(order).output().expect("spawn fl");
        assert!(!out.status.success(), "{order:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("step limit exceeded (max 1)"),
            "{order:?}: {stderr:?}"
        );
    }
}

#[test]
fn fl_stats_reports_runtime_counters_only_on_stderr() {
    let script = r#"set("x/a", {n: 2})
set("x/b", {n: 3})
rows = col("x").get()
puts(rows.map { |r| r.n }.join(","))
rows.len()"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.fl");
    std::fs::write(&path, script).unwrap();
    let run = |args: &[&str]| {
        Command::new(FL_EXE)
            .args(["--storage-backend", "in-memory", "--stats"])
            .args(args)
            .output()
            .unwrap()
    };
    for result in [
        run(&["-e", script]),
        run(&[path.to_str().unwrap()]),
        run_fl_with_piped_stdin(&["--storage-backend", "in-memory", "--stats", "-"], script),
    ] {
        assert!(result.status.success(), "{result:?}");
        assert_eq!(result.stdout, b"2,3\n=> 2\n");
        let stats = String::from_utf8(result.stderr).unwrap();
        assert_eq!(stats.lines().count(), 1);
        assert!(stats.starts_with("stats "), "{stats}");
        let counters: std::collections::BTreeMap<_, _> = stats
            .split_whitespace()
            .skip(1)
            .map(|field| {
                let (key, value) = field.split_once('=').unwrap();
                (key, value.parse::<u64>().unwrap())
            })
            .collect();
        assert_eq!(counters["query_results"], 2);
        assert_eq!(counters["max_query_results"], 2);
        assert_eq!(counters["loop_iterations"], 2);
        for key in ["steps", "max_eval_depth", "max_value_depth"] {
            assert!(counters[key] > 0, "{key} in {stats}");
        }
        assert!(counters.contains_key("max_call_depth"));
        assert!(counters.contains_key("elapsed_us"));
    }
    let quiet = run(&["-q", "-e", script]);
    assert!(quiet.status.success());
    assert_eq!(quiet.stdout, b"2,3\n");
    assert!(quiet.stderr.starts_with(b"stats "));
}

#[test]
fn fl_stats_keeps_failures_and_rejects_modes_without_one_run() {
    let result = Command::new(FL_EXE)
        .args([
            "--storage-backend",
            "in-memory",
            "--stats",
            "--max-steps",
            "1",
            "-e",
            "1; 2",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let err = String::from_utf8(result.stderr).unwrap();
    assert!(err.contains("stats steps=1 "), "{err}");
    assert!(
        err.contains("error: ") && err.contains("step limit exceeded"),
        "{err}"
    );
    for flag in ["--repl", "--check"] {
        let result = run_fl_with_piped_stdin(&["--stats", flag], "");
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("--stats cannot be combined"),
            "{result:?}"
        );
    }
}

#[test]
fn fl_sales_report_example_exports_only_csv() {
    let example = "examples/scripts/13_sales_report.fl";
    let sample = Command::new(FL_EXE)
        .args(["--quiet", example])
        .output()
        .unwrap();
    assert!(sample.status.success(), "{sample:?}");
    assert_eq!(sample.stdout, "team,total\n東,2000\n西,700\n".as_bytes());
    assert!(sample.stderr.is_empty(), "{sample:?}");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("売上 12.csv");
    let run = |rows: &str| {
        std::fs::write(&path, format!("team,amount,status\n{rows}")).unwrap();
        Command::new(FL_EXE)
            .args(["--quiet", "--arg"])
            .arg(&path)
            .arg(example)
            .output()
            .unwrap()
    };
    for (input, expected) in [
        ("", "team,total\n"),
        ("東,25,pending\n", "team,total\n"),
        (
            " 西 ,3,paid\n\"東京,南\",42,paid\n西,4,paid\n西,5,refunded\n",
            "team,total\n\"東京,南\",42\n西,7\n",
        ),
    ] {
        let out = run(input);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, expected.as_bytes());
        assert!(out.stderr.is_empty(), "{out:?}");
    }

    let invalid = run("東,100,paid\n西,unknown,paid\n");
    assert!(!invalid.status.success(), "{invalid:?}");
    assert!(invalid.stdout.is_empty(), "{invalid:?}");
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("invalid integer"),
        "{invalid:?}"
    );
}

#[test]
fn fl_quiet_suppresses_only_the_result_line() {
    for arg in ["--quiet", "-q"] {
        let out = Command::new(FL_EXE)
            .args([arg, "-e", "puts(\"hello\")"])
            .output()
            .expect("spawn fl");
        assert!(out.status.success(), "{arg}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n", "{arg}");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{arg}");
    }
}

#[test]
fn fl_quiet_suppresses_result_lines_in_repl() {
    for args in [
        vec!["--repl", "--quiet"],
        vec!["--quiet", "--repl"],
        vec!["-q", "-i"],
        vec!["-i", "-q"],
    ] {
        let out = run_fl_with_piped_stdin(&args, "1 + 1\nputs(\"x\")\n");
        assert!(
            out.status.success(),
            "args {args:?}: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "x\n",
            "args {args:?}: should keep puts, drop => lines"
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "",
            "args {args:?}: no errors expected"
        );
    }
}

#[test]
fn fl_quiet_help_lists_quiet_in_usage_line() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let usage_line = stdout
        .lines()
        .find(|line| line.starts_with("usage: fl "))
        .expect("usage line in --help");
    assert!(
        usage_line.contains("--quiet"),
        "usage line is missing --quiet: {usage_line}"
    );
}

#[test]
fn fl_quiet_leaves_errors_and_exit_codes_alone() {
    let out = Command::new(FL_EXE)
        .args(["--quiet", "-e", "nope()"])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("error:"),
        "quiet should still report errors: {stderr:?}"
    );
}

#[test]
fn receiver_args_io_print_runs_without_parentheses() {
    let out = Command::new(FL_EXE)
        .args(["--quiet", "-e", r#"IO.print "text", 1; IO&.print "!""#])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"text1!");
    assert!(out.stderr.is_empty(), "{out:?}");
}

#[test]
fn fl_io_warn_preserves_bytes_and_separates_streams() {
    for (script, expected) in [
        ("IO.warn()", &b""[..]),
        (r#"IO.warn("")"#, &b"\n"[..]),
        (
            r#"IO.warn("日本語", "\r\n", "x\n\n")"#,
            "日本語\n\r\n\nx\n\n\n".as_bytes(),
        ),
        (
            r#"IO.warn("x", 1, nil, true, [1, "a"], bytes([0, 255]))"#,
            &b"x\n1\nnil\ntrue\n[1, \"a\"]\nBytes(00ff)\n"[..],
        ),
        (
            r#"IO.warn "ready", 2; IO&.warn "done""#,
            &b"ready\n2\ndone\n"[..],
        ),
    ] {
        let out = Command::new(FL_EXE)
            .args(["--quiet", "-e", script])
            .output()
            .unwrap();
        assert!(out.status.success(), "{script}: {out:?}");
        assert!(out.stdout.is_empty(), "{script}: {out:?}");
        assert_eq!(out.stderr, expected, "{script}");
    }
    for quiet in [false, true] {
        let mut command = Command::new(FL_EXE);
        if quiet {
            command.arg("--quiet");
        }
        let out = command
            .args([
                "-e",
                r#"IO.print(CSV.generate([["a", "b"]])); puts("kept"); IO.warn("done")"#,
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            out.stdout,
            if quiet {
                &b"a,b\nkept\n"[..]
            } else {
                &b"a,b\nkept\n=> nil\n"[..]
            }
        );
        assert_eq!(out.stderr, b"done\n");
    }
}

#[test]
fn fl_io_warn_limits_each_value_without_partial_output() {
    let expanding = format!("[\"{}\"]", "\u{0001}".repeat(8));
    let combined = format!("{0}\n{0}\n", "a".repeat(67));
    for (script, stderr, refused) in [
        (
            r#"IO.warn("hello", [1, nil])"#.to_owned(),
            "hello\n[1, nil]\n".to_owned(),
            false,
        ),
        ("IO.warn(range(30))".to_owned(), String::new(), true),
        (
            format!("IO.warn(1, {expanding}, 2)"),
            "1\n".to_owned(),
            true,
        ),
        (
            format!(r#"IO.warn("{0}", "{0}")"#, "a".repeat(67)),
            combined,
            false,
        ),
    ] {
        let out = Command::new(FL_EXE)
            .args(["--quiet", "--max-string-bytes", "67", "-e", &script])
            .output()
            .unwrap();
        assert!(out.stdout.is_empty(), "{out:?}");
        assert_eq!(out.status.success(), !refused, "{out:?}");
        let error = if refused {
            "error: 1:1: string size limit exceeded (max 67)\n"
        } else {
            ""
        };
        assert_eq!(
            out.stderr,
            format!("{stderr}{error}").as_bytes(),
            "{script}"
        );
    }
}

#[test]
fn fl_io_print_preserves_output_bytes_and_puts_behavior() {
    for (script, expected) in [
        ("IO.print()", &b""[..]),
        (r#"IO.print("")"#, &b""[..]),
        (
            r#"IO.print("日本語", "\r\n", "x\n\n")"#,
            "日本語\r\nx\n\n".as_bytes(),
        ),
        (
            r#"IO.print("x", 1, nil, true, [1, "a"], bytes([0, 255]))"#,
            &b"x1niltrue[1, \"a\"]Bytes(00ff)"[..],
        ),
        (
            r#"IO.print(CSV.generate([["a", "b"], ["c", "d"]]))"#,
            &b"a,b\nc,d\n"[..],
        ),
        (r#"puts(CSV.generate([["a", "b"]]))"#, &b"a,b\n\n"[..]),
        (
            r#"puts(); puts(""); puts("x\n"); puts(1, nil)"#,
            &b"\nx\n\n1\nnil\n"[..],
        ),
        (r#"IO.print("a"); puts("b"); IO.print("c")"#, &b"ab\nc"[..]),
    ] {
        let out = Command::new(FL_EXE)
            .args(["--quiet", "-e", script])
            .output()
            .expect("spawn fl");
        assert!(out.status.success(), "{script}: {out:?}");
        assert_eq!(out.stdout, expected, "{script}");
        assert!(out.stderr.is_empty(), "{script}: {out:?}");
    }
    let out = Command::new(FL_EXE)
        .args(["-e", r#"IO.print("x")"#])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"x=> nil\n");
    assert!(out.stderr.is_empty(), "{out:?}");
}

#[test]
fn fl_io_print_limits_each_display_without_partial_values() {
    let expanding = format!("[\"{}\"]", "\u{0001}".repeat(8));
    let combined = "a".repeat(134);
    for (script, stdout, refused) in [
        (
            r#"IO.print("hello", [1, nil])"#.to_owned(),
            &b"hello[1, nil]"[..],
            false,
        ),
        ("IO.print(range(30))".to_owned(), &b""[..], true),
        (format!("IO.print(1, {expanding}, 2)"), &b"1"[..], true),
        (
            format!(r#"IO.print("{0}", "{0}")"#, "a".repeat(67)),
            combined.as_bytes(),
            false,
        ),
    ] {
        let out = Command::new(FL_EXE)
            .args(["--quiet", "--max-string-bytes", "67", "-e", &script])
            .output()
            .unwrap();
        assert_eq!(out.stdout, stdout, "{script}");
        assert_eq!(out.status.success(), !refused, "{out:?}");
        let stderr = if refused {
            "error: 1:1: string size limit exceeded (max 67)\n"
        } else {
            ""
        };
        assert_eq!(out.stderr, stderr.as_bytes(), "{script}");
    }
}

#[test]
fn fl_io_print_write_errors_can_be_rescued() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(FL_EXE)
        .args([
            "--quiet",
            "-e",
            r#"try { IO.print("x") } rescue |error| { raise("rescued: #{error.message}") }"#,
        ])
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("rescued: "),
        "{out:?}"
    );
}

#[test]
fn fl_puts_limits_each_value_like_to_s() {
    // `inspect` spells U+0001 with 8 bytes, so the array needs 68.
    let expanding = format!("[\"{}\"]", "\u{0001}".repeat(8));
    for (script, stdout, refused_at) in [
        (r#"puts("hello", [1, nil])"#, "hello\n[1, nil]\n", None),
        ("puts(range(30))", "", Some("1:1")),
        ("x = to_s(range(30))", "", Some("1:5")),
        (&format!("puts(1, {expanding}, 2)"), "1\n", Some("1:1")),
    ] {
        let out = Command::new(FL_EXE)
            .args(["--quiet", "--max-string-bytes", "67", "-e", script])
            .output()
            .expect("spawn fl");
        let stderr = refused_at.map_or(String::new(), |position| {
            format!("error: {position}: string size limit exceeded (max 67)\n")
        });
        assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{script}");
        assert_eq!(String::from_utf8_lossy(&out.stderr), stderr, "{script}");
        assert_eq!(out.status.success(), refused_at.is_none(), "{script}");
    }
}

#[test]
fn fl_final_result_respects_max_string_bytes_and_quiet_skips_formatting() {
    // Eight U+0001 bytes are 8 bytes as a Str but expand to 64 bytes when
    // inspected. An array of two such strings exceeds a 32-byte output limit
    // even though the runtime value itself is well within the value budgets.
    let control = "\u{0001}".repeat(8);
    let script = format!("s = \"{control}\"\nv = [s, s]\nv");
    let escaped = "\\u{0001}".repeat(8);
    let expected = format!("=> [\"{escaped}\", \"{escaped}\"]\n");

    let out = Command::new(FL_EXE)
        .args(["--max-string-bytes", "32", "-e", &script])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: 1:1: string size limit exceeded (max 32)\n"
    );

    // --quiet never formats or prints the final result, so the same script
    // succeeds without a budget error.
    let out = Command::new(FL_EXE)
        .args(["--quiet", "--max-string-bytes", "32", "-e", &script])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");

    // Values whose rendered representation fits keep the normal inspect form.
    let out = Command::new(FL_EXE)
        .args(["--max-string-bytes", "256", "-e", &script])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);

    // --unlimited disables the formatting limit along with the runtime bounds.
    let out = Command::new(FL_EXE)
        .args(["--unlimited", "-e", &script])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

/// Like the first command in `fl ... | head -1`.
#[test]
fn fl_ends_quietly_when_nobody_reads_its_output() {
    use std::io::Write as _;

    for (args, input) in [
        (&["--help"][..], ""),
        (&["--version"], ""),
        (&["-e", "1"], ""),
        (&["-e", "puts(1)"], ""),
        (&["-e", r#"IO.print("1")"#], ""),
        (&["-e", r#"File.write("/dev/stdout", "1")"#], ""),
        (&["--repl"], "1"),
        (&["--repl"], "puts(1)\nputs(2)"),
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut fl = Command::new(FL_EXE)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn fl");
        fl.stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = fl.wait_with_output().expect("wait fl");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "",
            "{args:?} {input:?}"
        );
        assert!(out.status.success(), "{args:?} {input:?}: {}", out.status);
    }
}

#[test]
fn fl_max_file_io_bytes_usize_max_reads_the_whole_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.txt");
    std::fs::write(&path, "abc").unwrap();
    let script = format!(r#"File.read("{}")"#, path.display());
    let out = Command::new(FL_EXE)
        .args([
            "--max-file-io-bytes",
            &usize::MAX.to_string(),
            "-e",
            &script,
        ])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> \"abc\"\n");
}

#[test]
fn fl_max_live_binding_nodes_flag_is_documented_and_enforced() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--max-live-binding-nodes"),
        "expected --help to mention --max-live-binding-nodes"
    );
    assert!(stdout.contains("(default 1000000)"), "{stdout}");

    let out = Command::new(FL_EXE)
        .args([
            "--max-live-binding-nodes",
            "150000",
            "-e",
            "a = range(0, 99999)\nb = range(0, 99999)\n1",
        ])
        .output()
        .expect("spawn fl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("live binding node limit exceeded (max 150000)"),
        "{stderr:?}"
    );

    let out = Command::new(FL_EXE)
        .args([
            "--max-live-binding-nodes",
            "150000",
            "-e",
            "batch { xs = range(0, 99999) }\nb = range(0, 99999)\nlen(b)",
        ])
        .output()
        .expect("spawn fl");
    assert!(
        out.status.success(),
        "staged scope must release its node charge: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "=> 99999\n");
}

/// The output of a command that must not wait for ever. On a busy machine it
/// can take many seconds before the command even starts.
#[cfg(unix)]
fn output_within_a_minute(command: &mut std::process::Command) -> std::process::Output {
    use std::time::{Duration, Instant};

    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            panic!("still running: {:?}", child.wait_with_output());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[cfg(unix)]
#[test]
fn file_read_does_not_wait_for_the_terminal() {
    use std::os::unix::{io::FromRawFd, process::CommandExt};
    use std::process::Stdio;
    use std::ptr::null_mut;

    let (mut master, mut slave) = (0, 0);
    let opened =
        unsafe { libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()) };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    let _master = unsafe { std::fs::File::from_raw_fd(master) };
    let mut command = std::process::Command::new(FL_EXE);
    command
        .args(["-e", r#"File.read("/dev/tty")"#])
        .stdin(unsafe { Stdio::from_raw_fd(slave) });
    // SAFETY: both functions are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = output_within_a_minute(&mut command);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("/dev/tty: refusing to operate on a device"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn file_read_accepts_a_file_redirected_to_standard_input() {
    let mut file = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut file, b"redirected").unwrap();
    std::io::Seek::rewind(&mut file).unwrap();
    let out = std::process::Command::new(FL_EXE)
        .args(["-e", r#"File.read("/dev/stdin")"#])
        .stdin(file)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("redirected"), "{out:?}");
}

#[test]
fn file_write_reaches_the_standard_streams_wherever_they_go() {
    let script = r#"puts("a")
File.write("/dev/stdout", "b\n")
puts("c")
File.write("/dev/stderr", "d\n")"#;
    let mut command = Command::new(FL_EXE);
    command.args(["--quiet", "-e", script]);
    let piped = command.output().unwrap();
    assert_eq!(String::from_utf8_lossy(&piped.stdout), "a\nb\nc\n");
    assert_eq!(String::from_utf8_lossy(&piped.stderr), "d\n");

    let dir = tempfile::tempdir().unwrap();
    let [out, err] = ["out", "err"].map(|name| dir.path().join(name));
    let create = |path| std::fs::File::create(path).unwrap();
    command.stdout(create(&out)).stderr(create(&err));
    assert!(command.status().unwrap().success());
    assert_eq!(std::fs::read_to_string(out).unwrap(), "a\nb\nc\n");
    assert_eq!(std::fs::read_to_string(err).unwrap(), "d\n");
}

/// The path names a file or a FIFO, and changes while it is being opened.
#[cfg(unix)]
#[test]
fn file_read_checks_the_file_it_has_opened() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    std::fs::write(path("file"), "content").unwrap();
    let pipe = std::ffi::CString::new(path("pipe").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o644) }, 0);
    symlink("file", path("link")).unwrap();

    let script = format!(
        r#"attempts = "{}".split(",")
read = attempts.map {{ |_| try {{ {{text: File.read({:?})}} }} rescue |e| {{ {{error: e.message}} }} }}
puts(JSON.generate([read.map {{ |r| r.text }}.uniq(), read.map {{ |r| r.error }}.uniq()]))"#,
        ",".repeat(3_000),
        path("link"),
    );
    let reader = std::thread::spawn(move || {
        output_within_a_minute(std::process::Command::new(FL_EXE).args(["--quiet", "-e", &script]))
    });
    for target in ["pipe", "file"].into_iter().cycle() {
        if reader.is_finished() {
            break;
        }
        symlink(target, path("next")).unwrap();
        std::fs::rename(path("next"), path("link")).unwrap();
    }
    let out = reader.join().unwrap();
    let [texts, errors]: [Vec<Option<String>>; 2] = serde_json::from_slice(&out.stdout).unwrap();
    let texts: Vec<String> = texts.into_iter().flatten().collect();
    assert_eq!(texts, ["content"], "{out:?}");
    // Other errors are up to the kernel. While the link is being replaced, macOS
    // 26 may fail to follow it, and Linux may find the directory that it is in.
    let refusal = format!("{}: refusing to operate on a FIFO", path("link").display());
    assert!(errors.contains(&Some(refusal)), "{out:?}");
}
