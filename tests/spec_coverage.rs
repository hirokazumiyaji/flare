//! Coverage for spec'd behaviours that lacked tests (#434).

#[macro_use]
mod common;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use flare::lexer::lex_spanned;
use flare::parser::Parser;
use flare::{
    run_script, run_script_with_services, AuthErrorKind, ErrorKind, FlareError, InMemoryAuth,
    ProjectConfig, Runtime, Services, Value, DEFAULT_ID_TOKEN_TTL_SECONDS,
};

/// Spec §11 says sessions expire after the TTL. The in-memory
/// `InMemoryAuth::with_clock(..)` entry point now mirrors
/// `InMemoryFirestore::with_clock`, so a test can jump past the TTL
/// without `sleep`.
#[test]
fn in_memory_auth_session_expires_after_ttl() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let clock = {
        let now = Arc::clone(&now);
        move || now.load(Ordering::Relaxed)
    };
    let auth = InMemoryAuth::with_clock(clock);
    let services = Services::empty(ProjectConfig::default()).with_auth(auth);
    let mut rt = Runtime::from_services(services);

    let session = rt
        .run(r#"auth_sign_up("ttl@example.com", "password")"#)
        .unwrap();
    assert!(matches!(session, Value::AuthSession(_)));
    assert_eq!(
        rt.run("auth_current_user()").unwrap(),
        session_user_map(&session),
        "a live session should surface a user"
    );

    // Jump past the TTL; the same session must now read as expired.
    now.fetch_add(DEFAULT_ID_TOKEN_TTL_SECONDS + 1, Ordering::Relaxed);
    assert_eq!(
        rt.run("auth_current_user()").unwrap(),
        Value::Nil,
        "a session past its TTL must read as expired"
    );
}

/// Spec requires `Runtime::eval_program_with_spans` to accept the parser's
/// per-statement spans and surface them on errors. Failures on a later
/// statement must carry that statement's span, not the first one's.
#[test]
fn eval_program_with_spans_reports_the_failing_statement() {
    // Raise on a later line; its span must come from the parser's
    // per-statement list, not the first statement's span.
    let src = "a = 1\nraise(\"second-stmt\")";
    let tokens = lex_spanned(src).unwrap();
    let (program, spans) = Parser::from_spanned(tokens)
        .parse_program_with_spans()
        .unwrap();
    assert_eq!(spans.len(), program.len());
    let failing_span = spans
        .get(1)
        .copied()
        .expect("second statement has a parsed span");
    assert_ne!(
        failing_span, spans[0],
        "sanity: second statement has its own span"
    );

    let mut rt = Runtime::from_services(Services::in_memory());
    let err = rt.eval_program_with_spans(&program, &spans).unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("eval_program_with_spans normalises errors to FlareError");
    assert_eq!(ferr.kind, ErrorKind::Runtime);
    let reported = ferr.span.expect("a span attaches to eval errors");
    assert_eq!(
        reported.line, failing_span.line,
        "failure reports the failing statement's line, not the first one's: {ferr}"
    );
    assert_ne!(
        reported.line, spans[0].line,
        "a later statement must not inherit the first statement's line"
    );
}

/// Spec §3 does not bound how many variables a scope may hold.
/// #410 added the fast variable-read path; this test pins the behavioural
/// contract (reads of a 100-element array round-trip losslessly).
#[test]
fn large_collection_variable_reads_round_trip() {
    let src = "xs = [\n".to_string()
        + &(0..100)
            .map(|i| format!("  {i},\n"))
            .collect::<Vec<_>>()
            .concat()
        + "]\nxs[73]";
    let out = run_script(&src).unwrap();
    assert_eq!(out, Value::Int(73));

    // Reading the same variable many times must not deep-copy the backing
    // array into a user-observable shape: the length and a far-right index
    // stay stable.
    let src2 = "xs = [\n".to_string()
        + &(0..100)
            .map(|i| format!("  {i},\n"))
            .collect::<Vec<_>>()
            .concat()
        + "]\n[len(xs), xs[0], xs[50], xs[99]]";
    let out = run_script(&src2).unwrap();
    assert_eq!(
        out,
        Value::Array(vec![
            Value::Int(100),
            Value::Int(0),
            Value::Int(50),
            Value::Int(99),
        ])
    );
}

/// Script-visible branching on the Auth sub-category stays stable on the
/// in-memory backend. (The emulator path is already covered elsewhere.)
#[test]
fn rescue_values_cover_auth_and_capability_errors() {
    // UserNotFound surfaces the typed Auth code.
    let out =
        run_script(r#"try { auth_sign_in("no-user@example.com", "password") } rescue |e| { e }"#)
            .unwrap();
    let Value::Map(m) = out else {
        panic!("expected a Map");
    };
    assert_eq!(
        m.get("code"),
        Some(&Value::Str("auth/user-not-found".into()))
    );

    // Capability failure when the service is disabled.
    let out = run_script_with_services(
        r#"try { auth_current_user() } rescue |e| { e }"#,
        Services::empty(ProjectConfig::default()),
    )
    .unwrap();
    let Value::Map(m) = out else {
        panic!("expected a Map");
    };
    assert_eq!(
        m.get("code"),
        Some(&Value::Str("capability/auth-unavailable".into()))
    );
}

/// Helper: expected shape of `auth_current_user()` for a known session.
fn session_user_map(session: &Value) -> Value {
    let Value::AuthSession(s) = session else {
        panic!("expected AuthSession");
    };
    s.user_value()
}

// unused helpers survive here only if the compiler says so; silence the lint.
#[allow(dead_code)]
fn _touch_unused(_: AuthErrorKind) {}
