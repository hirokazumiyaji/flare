//! README.md and docs/spec.md quote default timeouts that live in the code.

fn assert_docs_quote(milliseconds: u128) {
    let quoted = format!("{},{:03} ms", milliseconds / 1_000, milliseconds % 1_000);
    for (name, text) in [
        ("README.md", include_str!("../README.md")),
        ("docs/spec.md", include_str!("../docs/spec.md")),
    ] {
        assert!(text.contains(&quoted), "{name} does not mention {quoted}");
    }
}

#[test]
fn docs_quote_the_default_backend_timeout() {
    assert_docs_quote(flare::DEFAULT_BACKEND_TIMEOUT_MS.into());
}

#[cfg(feature = "emulator")]
#[test]
fn docs_quote_the_default_firestore_emulator_timeout() {
    assert_docs_quote(flare::DEFAULT_OPERATION_TIMEOUT.as_millis());
}
