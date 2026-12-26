//! In-memory Auth backend behavior tests (script-level contract).
//!
//! The same assertions run against the Auth emulator in `auth_emulator.rs`,
//! so both backends must agree on the visible contract.

#[macro_use]
mod common;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use flare::runtime::Runtime;
use flare::{
    run_script, AuthError, AuthErrorKind, AuthToken, BackendCategory, ErrorKind, FlareError,
    InMemoryAuth, Services, Value, DEFAULT_ID_TOKEN_TTL_SECONDS,
};

#[test]
fn a_token_is_shown_only_when_a_host_asks_for_it() {
    let token = AuthToken::new("secret");
    assert_eq!(format!("{token} {token:?}"), "<redacted> <redacted>");
    assert_eq!(token.expose(), "secret");
    assert!(!token.is_empty());
    assert!(AuthToken::new("").is_empty());
}

#[test]
fn sign_up_returns_session_with_redacted_tokens() {
    let out = run_script("auth_sign_up(\"alice@example.com\", \"password\")").unwrap();
    let Value::AuthSession(session) = &out else {
        panic!("expected AuthSession, got {out:?}");
    };
    assert_eq!(session.user.email, "alice@example.com");
    // signUp / signInWithPassword do not surface providerId; the record stays
    // in parity with what the Auth emulator populates from those responses.
    assert!(session.user.provider_id.is_none());
    assert!(session.user.created_at.is_none());
    assert!(!session.id_token.is_empty());
    assert!(!session.refresh_token.is_empty());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let left = session.expires_at - now.as_secs() as i64;
    assert!((3_500..=3_600).contains(&left), "{left}");
}

#[test]
fn session_inspect_never_contains_raw_tokens() {
    let out = run_script("auth_sign_up(\"redact@example.com\", \"password\")").unwrap();
    let inspected = out.inspect();
    assert!(inspected.contains("AuthSession"), "{inspected}");
    assert!(inspected.contains("id_token=<redacted>"), "{inspected}");
    assert!(
        inspected.contains("refresh_token=<redacted>"),
        "{inspected}"
    );

    // The raw token value must not be reachable through any script-visible
    // representation of the session.
    let Value::AuthSession(session) = &out else {
        panic!("expected AuthSession, got {out:?}");
    };
    let id_token = session.id_token.expose().to_string();
    let refresh_token = session.refresh_token.expose().to_string();
    assert!(!inspected.contains(&id_token), "{inspected}");
    assert!(!inspected.contains(&refresh_token), "{inspected}");

    // Rust `Debug` is redacted too, so a `{:?}` in a caller cannot leak it.
    let debugged = format!("{session:?}");
    assert!(!debugged.contains(&id_token), "{debugged}");
    assert!(!debugged.contains(&refresh_token), "{debugged}");
}

#[test]
fn token_fields_project_redacted_values() {
    let out = run_script(
        r#"session = auth_sign_up("tokens@example.com", "password")
[session.id_token, session.refresh_token, session.user.email, session.expires_at > 0]"#,
    )
    .unwrap();
    assert_eq!(
        out,
        Value::from(vec![
            Value::RedactedToken("id_token"),
            Value::RedactedToken("refresh_token"),
            Value::from("tokens@example.com"),
            Value::Bool(true),
        ])
    );
    assert_eq!(
        out.inspect(),
        "[<redacted:id_token>, <redacted:refresh_token>, \"tokens@example.com\", true]"
    );
}

#[test]
fn current_user_tracks_the_session_and_sign_out_clears_it() {
    let mut runtime = Runtime::new(flare::InMemoryFirestore::default());
    runtime
        .run("auth_sign_up(\"bob@example.com\", \"password\")")
        .unwrap();
    assert_eq!(
        runtime.run("auth_current_user()[\"email\"]").unwrap(),
        Value::from("bob@example.com")
    );
    runtime.run("auth_sign_out()").unwrap();
    assert_eq!(runtime.run("auth_current_user()").unwrap(), Value::Nil);
    // sign_out is idempotent.
    runtime.run("auth_sign_out()").unwrap();
    assert_eq!(runtime.run("auth_current_user()").unwrap(), Value::Nil);
}

#[test]
fn sign_in_after_sign_out_restores_the_session() {
    let mut runtime = Runtime::new(flare::InMemoryFirestore::default());
    runtime
        .run("auth_sign_up(\"carol@example.com\", \"password\")\nauth_sign_out()")
        .unwrap();
    assert_eq!(runtime.run("auth_current_user()").unwrap(), Value::Nil);
    runtime
        .run("auth_sign_in(\"carol@example.com\", \"password\")")
        .unwrap();
    assert_eq!(
        runtime.run("auth_current_user()[\"email\"]").unwrap(),
        Value::from("carol@example.com")
    );
}

#[test]
fn email_is_canonicalized_for_sign_in() {
    let mut runtime = Runtime::new(flare::InMemoryFirestore::default());
    runtime
        .run("auth_sign_up(\"Édith@Example.COM\", \"password\")")
        .unwrap();
    runtime.run("auth_sign_out()").unwrap();
    runtime
        .run("auth_sign_in(\"édith@example.com\", \"password\")")
        .unwrap();
    assert_eq!(
        runtime.run("auth_current_user()[\"email\"]").unwrap(),
        Value::from("édith@example.com")
    );
}

#[test]
fn a_session_ends_when_its_token_expires() {
    let now = Arc::new(AtomicI64::new(0));
    let clock = Arc::clone(&now);
    let auth = InMemoryAuth::with_clock(move || clock.load(Ordering::Relaxed));
    let mut runtime = Runtime::from_services(Services::in_memory().with_auth(auth));
    runtime
        .run(r#"auth_sign_up("ttl@example.com", "password")"#)
        .unwrap();
    for (seconds, email) in [
        (DEFAULT_ID_TOKEN_TTL_SECONDS - 1, "ttl@example.com".into()),
        (DEFAULT_ID_TOKEN_TTL_SECONDS, Value::Nil),
    ] {
        now.store(seconds, Ordering::Relaxed);
        let script = "user = auth_current_user()\nif user { user.email }";
        assert_eq!(runtime.run(script).unwrap(), email, "{seconds}");
    }
}

#[test]
fn user_not_found_is_a_typed_error_with_position() {
    let err = run_script("auth_sign_in(\"nobody@example.com\", \"password\")").unwrap_err();
    let ferr = err
        .downcast_ref::<FlareError>()
        .expect("auth failures should be FlareError");
    assert_eq!(ferr.kind, ErrorKind::Backend);
    assert_eq!(
        ferr.backend,
        Some(BackendCategory::Auth(AuthErrorKind::UserNotFound))
    );
    assert_eq!(ferr.span, Some(flare::Span::new(1, 1)));
    assert_eq!(format!("{err}"), "1:1: auth user not found");
}

#[test]
fn invalid_credentials_are_a_typed_error() {
    let mut runtime = Runtime::new(flare::InMemoryFirestore::default());
    runtime
        .run("auth_sign_up(\"erin@example.com\", \"password\")")
        .unwrap();
    let err = runtime
        .run("\nauth_sign_in(\"erin@example.com\", \"wrong-password\")")
        .unwrap_err();
    let ferr = err.downcast_ref::<FlareError>().unwrap();
    assert_eq!(
        ferr.backend,
        Some(BackendCategory::Auth(AuthErrorKind::InvalidCredentials))
    );
    assert_eq!(ferr.span, Some(flare::Span::new(2, 1)));
    assert!(
        format!("{err}").contains("invalid auth credentials"),
        "{err}"
    );
}

#[test]
fn duplicate_sign_up_is_a_typed_error() {
    let mut runtime = Runtime::new(flare::InMemoryFirestore::default());
    runtime
        .run("auth_sign_up(\"frank@example.com\", \"password\")")
        .unwrap();
    let err = runtime
        .run("auth_sign_up(\"frank@example.com\", \"password\")")
        .unwrap_err();
    let ferr = err.downcast_ref::<FlareError>().unwrap();
    assert_eq!(
        ferr.backend,
        Some(BackendCategory::Auth(AuthErrorKind::UserAlreadyExists))
    );
}

#[test]
fn unusable_emails_and_passwords_are_typed_errors() {
    let domain = "@example.com";
    let longest_email = format!("{}{domain}", "a".repeat(254 - domain.len()));
    let longest_password = "あ".repeat(4096);
    for (email, password, expected) in [
        ("not-an-email", "password", Err(AuthErrorKind::InvalidEmail)),
        ("@example.com", "password", Err(AuthErrorKind::InvalidEmail)),
        ("a@example", "password", Err(AuthErrorKind::InvalidEmail)),
        ("a@b@c.com", "password", Err(AuthErrorKind::InvalidEmail)),
        ("a b@c.com", "password", Err(AuthErrorKind::InvalidEmail)),
        (
            &format!("a{longest_email}"),
            "password",
            Err(AuthErrorKind::InvalidEmail),
        ),
        ("a@example.com", "short", Err(AuthErrorKind::WeakPassword)),
        (
            "a@example.com",
            &format!("{longest_password}a"),
            Err(AuthErrorKind::PasswordTooLong),
        ),
        (&longest_email, &longest_password, Ok(())),
    ] {
        for function in ["auth_sign_up", "auth_sign_in"] {
            let mut runtime = Runtime::new(flare::InMemoryFirestore::default());
            let result = runtime.run(&format!(r#"{function}("{email}", "{password}")"#));
            let kind = result.map(|_| ()).map_err(|error| {
                let error = error.downcast_ref::<FlareError>().unwrap();
                error.backend.unwrap()
            });
            let expected = match expected {
                // The checks come before the user is looked up.
                Ok(()) if function == "auth_sign_in" => Err(AuthErrorKind::UserNotFound),
                expected => expected,
            };
            assert_eq!(
                kind,
                expected.map_err(BackendCategory::Auth),
                "{function} {} {}",
                email.len(),
                password.len()
            );
        }
    }
}

#[test]
fn failed_sign_up_does_not_start_a_session() {
    let err = run_script("auth_sign_up(\"hank@example.com\", \"short\")").unwrap_err();
    assert_eq!(
        err.downcast_ref::<FlareError>().unwrap().backend,
        Some(BackendCategory::Auth(AuthErrorKind::WeakPassword))
    );
    assert_eq!(
        run_script("auth_current_user()").unwrap(),
        Value::Nil,
        "a failed sign-up must not create a session"
    );
}

#[test]
fn auth_builtins_validate_arguments() {
    for (script, expected) in [
        (
            "auth_sign_up(\"a@example.com\")",
            "auth_sign_up is missing positional arguments: expected 2, got 1",
        ),
        ("auth_sign_in(1, \"password\")", "expected string argument"),
        (
            "auth_current_user(1)",
            "auth_current_user does not take arguments",
        ),
        ("auth_sign_out(1)", "auth_sign_out does not take arguments"),
        (
            "auth_sign_in(\"a@example.com\", \"password\", true)",
            "too many positional arguments for auth_sign_in (expected exactly 2, got 3)",
        ),
        (
            "auth_current_user(foo: 1)",
            "unknown keyword arguments: foo",
        ),
    ] {
        let err = run_script(script).unwrap_err();
        assert!(format!("{err}").contains(expected), "{script}: {err}");
    }
}

#[test]
fn auth_builtin_names_cannot_be_redefined() {
    let err = run_script("fn auth_sign_in(email, password) { nil }").unwrap_err();
    assert!(
        format!("{err}").contains("cannot redefine builtin: auth_sign_in"),
        "{err}"
    );
}

#[test]
fn neither_a_document_nor_a_query_takes_a_session_or_its_tokens() {
    for secret in ["s", "s.id_token", "[s]", "{a: [s.refresh_token]}"] {
        for (call, kind) in [
            (format!(r#"set("users/1", {{x: {secret}}})"#), "write"),
            (
                format!(r#"col("users").where("x", "==", {secret})"#),
                "query",
            ),
        ] {
            let script = format!("s = auth_sign_up(\"ivan@example.com\", \"password\")\n{call}");
            let error = run_script(&script).unwrap_err().to_string();
            let refusal = format!("2:1: unsupported value in {kind}: ");
            assert!(error.contains(&refusal), "{call}: {error}");
        }
    }
}

#[test]
fn firestore_scripts_work_without_any_auth_call() {
    // Auth must not regress the Firestore-only surface.
    let out = run_script("set(\"users/1\", {name: \"alice\"})\nget(\"users/1\")").unwrap();
    assert_eq!(out, map! {"name" => Value::from("alice")});
    assert_eq!(run_script("auth_current_user()").unwrap(), Value::Nil);
}

#[test]
fn backend_errors_are_typed_without_script_access() {
    // The trait is the public contract; a fake backend can return any
    // `AuthError` and the runtime maps it to a Backend-kind FlareError.
    struct NetworkAuth;

    impl flare::Auth for NetworkAuth {
        fn sign_up(
            &mut self,
            _email: &str,
            _password: &str,
        ) -> Result<flare::AuthSession, AuthError> {
            Err(AuthError::Network("connection refused".into()))
        }
        fn sign_in(
            &mut self,
            _email: &str,
            _password: &str,
        ) -> Result<flare::AuthSession, AuthError> {
            Err(AuthError::Network("connection refused".into()))
        }
        fn current_user(&self) -> Result<Option<flare::AuthUser>, AuthError> {
            Ok(None)
        }
        fn sign_out(&mut self) -> Result<(), AuthError> {
            Ok(())
        }
    }

    let mut runtime = Runtime::new_with_auth(flare::InMemoryFirestore::default(), NetworkAuth);
    let err = runtime
        .run("auth_sign_in(\"jack@example.com\", \"password\")")
        .unwrap_err();
    let ferr = err.downcast_ref::<FlareError>().unwrap();
    assert_eq!(ferr.kind, ErrorKind::Backend);
    assert_eq!(
        ferr.backend,
        Some(BackendCategory::Auth(AuthErrorKind::Network))
    );
    assert_eq!(ferr.span, Some(flare::Span::new(1, 1)));
    assert_eq!(
        format!("{err}"),
        "1:1: auth network error: connection refused"
    );
}

#[test]
fn user_record_key_set_matches_auth_emulator_contract() {
    // The Firebase Auth emulator's signUp and signInWithPassword responses
    // populate only {uid, email}; AuthUser::to_value additionally inserts the
    // always-present emailVerified and disabled flags. The in-memory backend
    // must agree so scripts see the same keys on both.
    let expected: std::collections::BTreeSet<&str> = ["uid", "email", "emailVerified", "disabled"]
        .into_iter()
        .collect();

    for script in [
        "auth_sign_up(\"contract@example.com\", \"password\").user",
        "auth_sign_up(\"contract2@example.com\", \"password\")
auth_sign_out()
auth_sign_in(\"contract2@example.com\", \"password\").user",
    ] {
        let out = run_script(script).unwrap();
        let Value::Map(map) = &out else {
            panic!("expected Map, got {out:?}");
        };
        let keys: std::collections::BTreeSet<&str> = map.keys().map(String::as_str).collect();
        assert_eq!(keys, expected, "script {script:?} produced {keys:?}");
    }
}

#[test]
fn rescue_map_exposes_typed_auth_codes() {
    // user-not-found via sign-in on a missing email
    let out =
        run_script(r#"try { auth_sign_in("missing@example.com", "password") } rescue |e| { e }"#)
            .unwrap();
    let Value::Map(m) = out else {
        panic!("expected Map");
    };
    assert_eq!(m.get("kind"), Some(&Value::Str("Backend".into())));
    assert_eq!(
        m.get("code"),
        Some(&Value::Str("auth/user-not-found".into()))
    );

    // invalid-email surfaces as Runtime (validation before backend) with typed code
    let out =
        run_script(r#"try { auth_sign_in("not-an-email", "password") } rescue |e| { e }"#).unwrap();
    let Value::Map(m) = out else {
        panic!("expected Map");
    };
    assert_eq!(m.get("kind"), Some(&Value::Str("Runtime".into())));
    assert_eq!(
        m.get("code"),
        Some(&Value::Str("auth/invalid-email".into()))
    );

    // invalid-credentials code when the password does not match
    let out = run_script(
        r#"auth_sign_up("rescue@example.com", "password")
auth_sign_out()
try { auth_sign_in("rescue@example.com", "wrong_password") } rescue |e| { e }"#,
    )
    .unwrap();
    let Value::Map(m) = out else {
        panic!("expected Map");
    };
    assert_eq!(
        m.get("code"),
        Some(&Value::Str("auth/invalid-credentials".into()))
    );
}

#[test]
fn rescue_exposes_nil_code_for_user_raised_errors() {
    let out = run_script(r#"try { raise("boom") } rescue |e| { e }"#).unwrap();
    let Value::Map(m) = out else {
        panic!("expected Map");
    };
    assert_eq!(m.get("kind"), Some(&Value::Str("Runtime".into())));
    assert_eq!(m.get("code"), Some(&Value::Nil));
}
