//! Smoke tests for the `fl` binary.

mod common;

// Only the emulator round-trip test uses this helper, and that test is
// compiled with the `emulator` feature.
#[cfg(feature = "emulator")]
use common::test_collection;
use flare::limits::DEFAULT_MAX_SOURCE_BYTES;
use std::process::{Command, Stdio};

const FL_EXE: &str = env!("CARGO_BIN_EXE_fl");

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
    let out = run_fl_with_piped_stdin(&[], "[1, 2].len()");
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

/// Minimal in-process HTTP/2 + gRPC listener that behaves like a Firestore
/// emulator for the small surface `fl` needs. The connection probe
/// (`_flare_connection_probe/probe`) is answered with NOT_FOUND so client
/// construction succeeds; each later request is answered with NOT_FOUND after
/// `response_delay`, or left pending forever when the delay is `None`.
///
/// This lets the CLI tests observe the per-RPC deadline end to end: a stalled
/// `get` must be cancelled at the configured timeout, not at the runtime's
/// default 5,000 ms. A real emulator is not required.
#[cfg(feature = "emulator")]
mod fake_emulator {
    use std::collections::HashMap;
    use std::io::{self, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    /// Part of the connect probe's `GetDocumentRequest.name`; the request body
    /// is plain protobuf, so the marker survives without HPACK decoding.
    const PROBE_MARKER: &[u8] = b"_flare_connection_probe";
    const CLIENT_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

    pub(crate) struct FakeEmulator {
        address: String,
        shutdown: Arc<AtomicBool>,
        accept: Option<thread::JoinHandle<()>>,
        cancelled_rpc: Receiver<Duration>,
    }

    impl FakeEmulator {
        /// Start the listener. `response_delay == None` leaves the first
        /// non-probe request pending so only the client's deadline can end it.
        pub(crate) fn start(response_delay: Option<Duration>) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake emulator");
            let address = listener
                .local_addr()
                .expect("fake emulator address")
                .to_string();
            let shutdown = Arc::new(AtomicBool::new(false));
            let accept_shutdown = Arc::clone(&shutdown);
            let (cancelled_tx, cancelled_rpc) = mpsc::channel();
            let accept = thread::spawn(move || {
                for connection in listener.incoming() {
                    if accept_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(connection) = connection else { break };
                    let cancelled = cancelled_tx.clone();
                    // The CLI can open more than one connection (and a stalled
                    // RPC must not block the next one), so serve each
                    // independently.
                    thread::spawn(move || {
                        let _ = serve_connection(connection, response_delay, cancelled);
                    });
                }
            });
            Self {
                address,
                shutdown,
                accept: Some(accept),
                cancelled_rpc,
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

    /// Trailers-only gRPC response with `grpc-status: 5` (NOT_FOUND).
    fn send_not_found(stream: &mut TcpStream, stream_id: u32) -> io::Result<()> {
        // HPACK literals without Huffman coding or dynamic-table state:
        //   :status: 200                    (static table index 8)
        //   content-type: application/grpc (literal, static name index 31)
        //   grpc-status: 5                 (literal, new name)
        let mut block = vec![0x88];
        block.extend_from_slice(&[0x0f, 0x10, 0x10]);
        block.extend_from_slice(b"application/grpc");
        block.extend_from_slice(&[0x00, 0x0b]);
        block.extend_from_slice(b"grpc-status");
        block.extend_from_slice(&[0x01, b'5']);
        // END_STREAM | END_HEADERS
        write_frame(stream, 0x1, 0x5, stream_id, &block)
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

/// Spawn the interactive `fl` REPL on a fresh pseudo-terminal.
///
/// Piped stdin takes `run_stream` (which never touches the history file), so
/// only an interactive stdin exercises history setup/teardown. Allocating the
/// pty ourselves avoids depending on the host `script` utility, whose stdin and
/// command handling differs across macOS releases and hung in CI.
#[cfg(unix)]
struct PtyRepl {
    child: std::process::Child,
    master: std::fs::File,
    chunks: std::sync::mpsc::Receiver<Vec<u8>>,
    reader: std::thread::JoinHandle<Vec<u8>>,
    seen: Vec<u8>,
}

#[cfg(unix)]
impl PtyRepl {
    fn write(&mut self, input: &str) -> bool {
        use std::io::Write;
        self.master.write_all(input.as_bytes()).is_ok() && self.master.flush().is_ok()
    }

    fn wait_for(&mut self, needle: &str, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if String::from_utf8_lossy(&self.seen).contains(needle) {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = (deadline - now).min(std::time::Duration::from_millis(50));
            match self.chunks.recv_timeout(wait) {
                Ok(chunk) => self.seen.extend_from_slice(&chunk),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        String::from_utf8_lossy(&self.seen).contains(needle)
    }

    /// Wait for the REPL to exit, killing it (and failing) if it wedges.
    fn wait_for_exit(mut self, timeout: std::time::Duration) -> std::process::Output {
        let deadline = std::time::Instant::now() + timeout;
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Ok(None) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!("interactive REPL under a pty did not exit within {timeout:?}");
                }
                Err(err) => panic!("waiting for interactive REPL failed: {err}"),
            }
        };
        let output = self.reader.join().unwrap_or_default();
        std::process::Output {
            status,
            stdout: output,
            stderr: Vec::new(),
        }
    }
}

#[cfg(unix)]
fn spawn_fl_repl_in_pty(args: &[&str]) -> Option<PtyRepl> {
    use std::io::Read;
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::CommandExt;

    // A pty-backed interactive REPL is useful locally but depends on runner
    // terminal behaviour that differs between headless CI images (the same
    // tests that pass here hung on both macOS-26 and ubuntu-24.04 runners).
    // The rejection/warning logic is covered by the non-pty tests in
    // tests/repl.rs; keep the end-to-end pty checks opt-in.
    std::env::var_os("FL_PTY_TESTS")?;

    // SAFETY: every fd is created and checked here, handed to `Stdio` exactly
    // once, and closed on each failure path.
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        if master < 0 {
            return None;
        }
        if libc::grantpt(master) != 0 || libc::unlockpt(master) != 0 {
            libc::close(master);
            return None;
        }
        let name = libc::ptsname(master);
        if name.is_null() {
            libc::close(master);
            return None;
        }
        let mut path = std::ffi::CStr::from_ptr(name).to_bytes().to_vec();
        path.push(0);
        let slave = libc::open(path.as_ptr().cast(), libc::O_RDWR | libc::O_NOCTTY);
        if slave < 0 {
            libc::close(master);
            return None;
        }
        let stdin_fd = libc::dup(slave);
        let stdout_fd = libc::dup(slave);
        let stderr_fd = libc::dup(slave);
        libc::close(slave);
        if stdin_fd < 0 || stdout_fd < 0 || stderr_fd < 0 {
            libc::close(master);
            return None;
        }
        let mut command = std::process::Command::new(FL_EXE);
        command
            .args(args)
            .stdin(std::process::Stdio::from_raw_fd(stdin_fd))
            .stdout(std::process::Stdio::from_raw_fd(stdout_fd))
            .stderr(std::process::Stdio::from_raw_fd(stderr_fd));
        // Give the child its own session and make the pty the controlling
        // terminal, like `script` does. Linux rustyline needs this to drive the
        // terminal; without it the REPL never consumes the queued input.
        // SAFETY: pre_exec runs in the forked child before exec and only calls
        // async-signal-safe libc functions.
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
        let child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                libc::close(master);
                return None;
            }
        };
        let master = std::fs::File::from_raw_fd(master);
        let mut reader_file = match master.try_clone() {
            Ok(reader) => reader,
            Err(_) => return None,
        };
        let (tx, chunks) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                match reader_file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        output.extend_from_slice(&chunk[..n]);
                        let _ = tx.send(chunk[..n].to_vec());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            output
        });
        Some(PtyRepl {
            child,
            master,
            chunks,
            reader,
            seen: Vec::new(),
        })
    }
}

#[cfg(unix)]
fn run_fl_repl_in_pty(args: &[&str], input: &str) -> Option<std::process::Output> {
    let mut pty = spawn_fl_repl_in_pty(args)?;
    if !pty.write(input) {
        let _ = pty.child.kill();
        let _ = pty.child.wait();
        return None;
    }
    Some(pty.wait_for_exit(std::time::Duration::from_secs(30)))
}

#[cfg(unix)]
#[test]
fn fl_repl_rejects_directory_history_file_in_pty_without_chmodding_it() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let history_dir = temp_dir.path().join("history-dir");
    let nested = history_dir.join("sub");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("secret.txt"), "secret").unwrap();
    std::fs::set_permissions(&history_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let Some(out) = run_fl_repl_in_pty(
        &["--repl", "--history-file", history_dir.to_str().unwrap()],
        "1 + 1\nexit\n",
    ) else {
        eprintln!("skip: pty test disabled (set FL_PTY_TESTS=1 to run)");
        return;
    };

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("Flare interactive console"),
        "REPL did not start: {combined}"
    );
    assert!(combined.contains("warning:"), "missing warning: {combined}");
    assert!(combined.contains("directory"), "missing reason: {combined}");
    assert!(
        combined.contains("=> 2"),
        "REPL must keep working without history: {combined}"
    );

    let mode = std::fs::metadata(&history_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o755,
        "directory passed as --history-file must not be chmodded"
    );
    assert_eq!(
        std::fs::read_to_string(nested.join("secret.txt")).unwrap(),
        "secret",
        "directory contents must remain readable"
    );
}

#[cfg(unix)]
#[test]
fn fl_repl_rejects_symlink_history_file_in_pty_without_touching_target() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let target = temp_dir.path().join("target.txt");
    std::fs::write(&target, "ORIGINAL FILE CONTENT\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let link = temp_dir.path().join("history-link");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let Some(out) = run_fl_repl_in_pty(
        &["--repl", "--history-file", link.to_str().unwrap()],
        "1 + 2\nexit\n",
    ) else {
        eprintln!("skip: pty test disabled (set FL_PTY_TESTS=1 to run)");
        return;
    };

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("Flare interactive console"),
        "REPL did not start: {combined}"
    );
    assert!(combined.contains("warning:"), "missing warning: {combined}");
    assert!(
        combined.contains("symbolic link"),
        "missing reason: {combined}"
    );
    assert!(
        combined.contains("=> 3"),
        "REPL must keep working without history: {combined}"
    );

    let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o644,
        "symlink target permissions must not be changed"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "ORIGINAL FILE CONTENT\n",
        "history must not be appended through the symlink"
    );
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[cfg(unix)]
#[test]
fn fl_repl_regular_history_file_is_saved_in_pty_with_0600() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let history = temp_dir.path().join("history-file");

    let Some(out) = run_fl_repl_in_pty(
        &["--repl", "--history-file", history.to_str().unwrap()],
        "10 * 20\nexit\n",
    ) else {
        eprintln!("skip: pty test disabled (set FL_PTY_TESTS=1 to run)");
        return;
    };

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("Flare interactive console"),
        "REPL did not start: {combined}"
    );
    assert!(!combined.contains("warning:"), "{combined}");
    assert!(combined.contains("=> 200"), "{combined}");

    let contents = std::fs::read_to_string(&history).unwrap();
    assert!(contents.contains("10 * 20"), "history was: {contents}");
    let mode = std::fs::metadata(&history).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "history file mode must be 0600");
}

#[cfg(unix)]
#[test]
fn fl_repl_warns_when_history_file_cannot_be_loaded() {
    let temp_dir = tempfile::tempdir().unwrap();
    let history = temp_dir.path().join("history-file");
    // Invalid UTF-8 makes rustyline's loader fail without changing the file.
    let original = [0xff_u8, 0xfe, 0x00, 0x01];
    std::fs::write(&history, original).unwrap();

    let Some(out) = run_fl_repl_in_pty(
        &["--repl", "--history-file", history.to_str().unwrap()],
        "1 + 1\nexit\n",
    ) else {
        eprintln!("skip: pty test disabled (set FL_PTY_TESTS=1 to run)");
        return;
    };

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("Flare interactive console"),
        "REPL did not start: {combined}"
    );
    assert!(
        combined.contains("cannot load command history"),
        "missing load warning: {combined}"
    );
    assert_eq!(
        std::fs::read(&history).unwrap(),
        original,
        "an unreadable history file must not be overwritten after load fails"
    );
}

/// A save-time failure must warn instead of being swallowed. The history file
/// is replaced by a directory after the REPL has started, so the re-validation
/// performed right before saving rejects it.
#[cfg(unix)]
#[test]
fn fl_repl_warns_when_history_file_is_replaced_by_directory() {
    use std::time::Duration;

    let temp_dir = tempfile::tempdir().unwrap();
    let history = temp_dir.path().join("history-file");
    let Some(mut pty) =
        spawn_fl_repl_in_pty(&["--repl", "--history-file", history.to_str().unwrap()])
    else {
        eprintln!("skip: pty test disabled (set FL_PTY_TESTS=1 to run)");
        return;
    };
    assert!(
        pty.wait_for("Flare interactive console", Duration::from_secs(10)),
        "REPL did not start under the pty"
    );

    // Setup succeeded and created the regular history file. Replace it with a
    // directory so the re-validation before saving has to reject it.
    assert!(
        history.is_file(),
        "history file should exist after setup: {}",
        history.display()
    );
    std::fs::remove_file(&history).unwrap();
    std::fs::create_dir(&history).unwrap();

    assert!(pty.write("1 + 1\nexit\n"), "writing to the pty failed");
    let out = pty.wait_for_exit(Duration::from_secs(30));
    let combined = String::from_utf8_lossy(&out.stdout).into_owned();

    assert!(
        out.status.success(),
        "REPL exit status: {}; output: {combined}",
        out.status
    );
    assert!(
        combined.contains("=> 2"),
        "REPL must keep running: {combined}"
    );
    assert!(
        combined.contains("command history not saved"),
        "missing save-time warning: {combined}"
    );
    assert!(
        history.is_dir(),
        "the replaced directory must be left untouched"
    );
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
