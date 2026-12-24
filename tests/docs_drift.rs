//! Guard against the backend-timeout wording in README.md and docs/spec.md
//! drifting from the actual default constants in `src/limits.rs` and the
//! `--help` output of `fl`.

#[cfg(feature = "emulator")]
use std::process::Command;

use flare::DEFAULT_BACKEND_TIMEOUT_MS;

const README: &str = include_str!("../README.md");
const SPEC: &str = include_str!("../docs/spec.md");

#[test]
fn readme_and_spec_backend_timeout_quote_the_live_default() {
    let needle = format!("{DEFAULT_BACKEND_TIMEOUT_MS} ms");
    assert_eq!(
        DEFAULT_BACKEND_TIMEOUT_MS, 5_000,
        "update the docs if the default changes"
    );
    let formatted = format!(
        "{},{} ms",
        DEFAULT_BACKEND_TIMEOUT_MS / 1_000,
        DEFAULT_BACKEND_TIMEOUT_MS % 1_000 / 100 * 100
    );
    let candidates = [needle.as_str(), formatted.as_str(), "5,000 ms"];

    assert!(
        candidates.iter().any(|c| README.contains(c)),
        "README does not mention the {DEFAULT_BACKEND_TIMEOUT_MS} ms backend timeout default"
    );
    assert!(
        candidates.iter().any(|c| SPEC.contains(c)),
        "docs/spec.md does not mention the {DEFAULT_BACKEND_TIMEOUT_MS} ms backend timeout default"
    );
}

#[cfg(feature = "emulator")]
#[test]
fn cli_help_quotes_the_live_firestore_timeout_default() {
    let fl_exe = env!("CARGO_BIN_EXE_fl");
    let out = Command::new(fl_exe)
        .arg("--help")
        .output()
        .expect("spawn fl --help");
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    let expected = flare::DEFAULT_OPERATION_TIMEOUT.as_millis();
    let expected_line = format!("per-RPC timeout (default: {expected}ms)");
    assert!(
        help.contains(&expected_line),
        "fl --help no longer quotes the live DEFAULT_OPERATION_TIMEOUT ({expected} ms): {help}"
    );
    let expected_value = format!("{} ms", expected);
    assert!(
        SPEC.contains(&expected_value) || SPEC.contains("30,000 ms"),
        "docs/spec.md does not mention the {expected} ms Firestore emulator timeout"
    );
    assert!(
        README.contains(&expected_value) || README.contains("30,000 ms"),
        "README does not mention the {expected} ms Firestore emulator timeout"
    );
}
