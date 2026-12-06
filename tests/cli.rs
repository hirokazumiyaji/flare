//! Smoke tests for the `fl` binary.

mod common;

// Only the emulator round-trip test uses this helper, and that test is
// compiled with the `emulator` feature.
#[cfg(feature = "emulator")]
use common::test_collection;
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
fn fl_no_args_with_piped_stdin_reads_stdin() {
    let out = run_fl_with_piped_stdin(&[], "[1, 2].len()");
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
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("per-RPC timeout (default: 30000ms)"),
        "{stderr:?}"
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
    // `--auth-backend emulator` without FIREBASE_AUTH_EMULATOR_HOST must exit
    // on the config error without any input being written.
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
                panic!("fl hung on stdin instead of reporting missing FIREBASE_AUTH_EMULATOR_HOST");
            }
            Err(error) => panic!("wait fl: {error}"),
        }
    }
    let out = child.wait_with_output().expect("collect fl output");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("FIREBASE_AUTH_EMULATOR_HOST must be set"),
        "{stderr:?}"
    );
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
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--auth-backend"), "{stderr:?}");
    assert!(stderr.contains("FIREBASE_AUTH_EMULATOR_HOST"), "{stderr:?}");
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
    assert!(String::from_utf8_lossy(&out.stderr).contains("using in-memory"));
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
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--repl, -i"), "{stderr}");
}

#[test]
fn fl_help_contains_max_file_io_bytes() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--max-file-io-bytes"),
        "expected --help to mention --max-file-io-bytes"
    );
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
    assert!(stderr.contains("max file io bytes (5)"));
    let _ = std::fs::remove_file(temp_file);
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

#[test]
fn fl_help_includes_history_options() {
    let out = Command::new(FL_EXE)
        .arg("--help")
        .output()
        .expect("spawn fl");
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--no-history"), "{stderr}");
    assert!(stderr.contains("--history-file"), "{stderr}");
    assert!(stderr.contains("FL_HISTORY_FILE"), "{stderr}");
    assert!(stderr.contains("FL_NO_HISTORY"), "{stderr}");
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
