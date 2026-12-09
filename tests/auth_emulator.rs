#![cfg(feature = "emulator")]
//! Integration tests against the Firebase Auth emulator
//! (`FIREBASE_AUTH_EMULATOR_HOST`).
//!
//! Locally: start the emulator or skip when unset. CI: see
//! `.github/workflows/ci.yml` (`firebase emulators:exec` sets the host).
//!
//! The assertions deliberately mirror `tests/auth.rs`: both backends must
//! agree on the visible script contract.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use flare::runtime::Runtime;
use flare::{
    run_script_with_auth, Auth, AuthEmulator, AuthEmulatorOptions, AuthError, AuthErrorKind,
    FlareError, InMemoryFirestore,
};

fn emulator() -> Option<AuthEmulator> {
    AuthEmulator::from_env().expect("FIREBASE_AUTH_EMULATOR_HOST must be valid UTF-8 when set")
}

fn unique_email(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}-{n}@example.com")
}

#[test]
fn emulator_sign_up_sign_in_and_sign_out() {
    let Some(auth) = emulator() else {
        eprintln!("skip: FIREBASE_AUTH_EMULATOR_HOST is not set");
        return;
    };
    let email = unique_email("vertical");
    let mut runtime = Runtime::new_with_auth(InMemoryFirestore::default(), auth);

    let session_value = runtime
        .run(&format!("auth_sign_up(\"{email}\", \"password\")"))
        .expect("sign-up should succeed against the Auth emulator");
    let flare::Value::AuthSession(session) = &session_value else {
        panic!("expected AuthSession, got {session_value:?}");
    };
    assert_eq!(session.user.email, email);
    assert!(!session.id_token.expose().is_empty());
    assert!(!session.refresh_token.expose().is_empty());
    assert!(session.expires_at > 0);

    // Tokens from the emulator must be redacted in every display path.
    let inspected = session_value.inspect();
    assert!(inspected.contains("id_token=<redacted>"), "{inspected}");
    assert!(
        !inspected.contains(session.id_token.expose()),
        "id token leaked into inspect: {inspected}"
    );
    assert!(
        !inspected.contains(session.refresh_token.expose()),
        "refresh token leaked into inspect: {inspected}"
    );
    assert!(
        !format!("{session:?}").contains(session.id_token.expose()),
        "id token leaked into Debug"
    );

    // current_user reflects the session, and sign-out clears it.
    assert_eq!(
        runtime.run("auth_current_user()[\"email\"]").unwrap(),
        flare::Value::Str(email.clone())
    );
    runtime.run("auth_sign_out()").unwrap();
    assert_eq!(
        runtime.run("auth_current_user()").unwrap(),
        flare::Value::Nil
    );

    // Sign back in with the account created above.
    runtime
        .run(&format!("auth_sign_in(\"{email}\", \"password\")"))
        .expect("sign-in should succeed after sign-up");
    assert_eq!(
        runtime.run("auth_current_user()[\"email\"]").unwrap(),
        flare::Value::Str(email)
    );
}

#[test]
fn emulator_maps_user_not_found() {
    let Some(auth) = emulator() else {
        eprintln!("skip: FIREBASE_AUTH_EMULATOR_HOST is not set");
        return;
    };
    let email = unique_email("missing");
    let err = run_script_with_auth(&format!("auth_sign_in(\"{email}\", \"password\")"), auth)
        .unwrap_err();
    let ferr = err.downcast_ref::<FlareError>().unwrap();
    assert_eq!(ferr.auth_kind(), Some(AuthErrorKind::UserNotFound), "{err}");
    assert_eq!(ferr.span, Some(flare::Span::new(1, 1)), "{err}");
}

#[test]
fn emulator_maps_invalid_credentials_and_duplicate_sign_up() {
    let Some(auth) = emulator() else {
        eprintln!("skip: FIREBASE_AUTH_EMULATOR_HOST is not set");
        return;
    };
    let email = unique_email("dup");
    let mut runtime = Runtime::new_with_auth(InMemoryFirestore::default(), auth);

    runtime
        .run(&format!("auth_sign_up(\"{email}\", \"password\")"))
        .unwrap();

    let err = runtime
        .run(&format!("auth_sign_in(\"{email}\", \"wrong-password\")"))
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<FlareError>().unwrap().auth_kind(),
        Some(AuthErrorKind::InvalidCredentials),
        "{err}"
    );

    let err = runtime
        .run(&format!("auth_sign_up(\"{email}\", \"password\")"))
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<FlareError>().unwrap().auth_kind(),
        Some(AuthErrorKind::UserAlreadyExists),
        "{err}"
    );
}

#[test]
fn emulator_validation_matches_in_memory_validation() {
    let Some(auth) = emulator() else {
        eprintln!("skip: FIREBASE_AUTH_EMULATOR_HOST is not set");
        return;
    };
    let mut runtime = Runtime::new_with_auth(InMemoryFirestore::default(), auth);

    for (script, kind) in [
        (
            "auth_sign_up(\"not-an-email\", \"password\")",
            AuthErrorKind::InvalidEmail,
        ),
        (
            "auth_sign_up(\"weak@example.com\", \"12345\")",
            AuthErrorKind::WeakPassword,
        ),
    ] {
        let err = runtime.run(script).unwrap_err();
        assert_eq!(
            err.downcast_ref::<FlareError>().unwrap().auth_kind(),
            Some(kind),
            "{script}: {err}"
        );
    }
}

#[test]
fn emulator_firestore_script_is_unaffected_by_auth() {
    // A Firestore-only script must behave exactly as before when an Auth
    // backend is wired in but never used.
    let Some(auth) = emulator() else {
        eprintln!("skip: FIREBASE_AUTH_EMULATOR_HOST is not set");
        return;
    };
    let out = run_script_with_auth(
        "set(\"users/noauth\", {name: \"alice\"})\nget(\"users/noauth\")[\"name\"]",
        auth,
    )
    .unwrap();
    assert_eq!(out, flare::Value::Str("alice".to_string()));
}

// ---------------------------------------------------------------------------
// Transport hardening regression tests (issue #321).
//
// These tests use only loopback TCP listeners and never need a real Firebase
// emulator. The HTTP proxy check re-executes this test binary with proxy
// environment variables set, so the process-wide environment of the test
// harness (and of tests running in parallel) is never mutated.
// ---------------------------------------------------------------------------

const TRANSPORT_PROBE_TARGET_ENV: &str = "FLARE_AUTH_TRANSPORT_PROBE_TARGET";
const PROBE_EMAIL: &str = "probe@example.com";
const PROBE_PASSWORD: &str = "secret-password";

fn bind_local_listener() -> Option<TcpListener> {
    match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => Some(listener),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("skip: sandbox does not permit local TCP listeners");
            None
        }
        Err(error) => panic!("could not bind local test server: {error}"),
    }
}

/// One-shot loopback HTTP listener used as a fake emulator, a proxy, or a
/// redirect target. It records the first request it receives, if any.
struct ListenerProbe {
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<Option<Vec<u8>>>,
}

impl ListenerProbe {
    fn spawn(listener: TcpListener, response: Vec<u8>) -> Self {
        listener
            .set_nonblocking(true)
            .expect("local listener must support nonblocking mode");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let request = read_http_request(&mut stream);
                    let _ = stream.write_all(&response);
                    let _ = stream.flush();
                    return Some(request);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if stop_flag.load(Ordering::SeqCst) {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        });
        Self { stop, handle }
    }

    /// Stop polling and report the first request, if the listener was ever
    /// contacted.
    fn stop_and_join(self) -> Option<Vec<u8>> {
        self.stop.store(true, Ordering::SeqCst);
        self.handle.join().expect("listener probe thread panicked")
    }
}

fn read_http_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                request.extend_from_slice(&chunk[..read]);
                if http_request_is_complete(&request) {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(_) => break,
        }
    }
    request
}

fn http_request_is_complete(request: &[u8]) -> bool {
    let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let headers = String::from_utf8_lossy(&request[..header_end]);
    let mut content_length = 0_usize;
    for line in headers.split("\r\n") {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    request.len() >= header_end + 4 + content_length
}

fn http_response(status: u16, reason: &str, location: Option<&str>, body: &str) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(location) = location {
        response.push_str(&format!("Location: {location}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(body);
    response.into_bytes()
}

fn auth_success_response() -> Vec<u8> {
    let body = format!(
        r#"{{"idToken":"probe-id-token","refreshToken":"probe-refresh-token","expiresIn":"3600","localId":"probe-uid","email":"{PROBE_EMAIL}"}}"#
    );
    http_response(200, "OK", None, &body)
}

fn redirect_response(status: u16, location: &str) -> Vec<u8> {
    http_response(status, "Redirect", Some(location), "")
}

fn probe_auth_emulator(target: &str) -> AuthEmulator {
    AuthEmulator::new_with_options(
        target,
        "probe-project",
        AuthEmulatorOptions {
            api_key: "probe-api-key".into(),
            operation_timeout: Some(Duration::from_secs(5)),
        },
    )
    .expect("probe Auth emulator client should build")
}

/// Worker half of [`auth_emulator_ignores_proxy_environment`]. It only runs
/// when the parent test re-executed this test binary with a target address and
/// proxy environment variables set.
#[test]
fn proxy_environment_probe_worker() {
    let Ok(target) = std::env::var(TRANSPORT_PROBE_TARGET_ENV) else {
        return;
    };
    let mut auth = probe_auth_emulator(&target);
    let session = auth
        .sign_up(PROBE_EMAIL, PROBE_PASSWORD)
        .expect("probe sign-up should reach the loopback emulator listener");
    assert_eq!(session.user.email, PROBE_EMAIL);
}

#[test]
fn auth_emulator_ignores_proxy_environment() {
    let Some(emulator_listener) = bind_local_listener() else {
        return;
    };
    let Some(proxy_listener) = bind_local_listener() else {
        return;
    };
    let emulator_address = emulator_listener.local_addr().unwrap();
    let proxy_address = proxy_listener.local_addr().unwrap();

    let emulator_probe = ListenerProbe::spawn(emulator_listener, auth_success_response());
    let bad_gateway = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let proxy_probe = ListenerProbe::spawn(proxy_listener, bad_gateway.to_vec());
    let proxy_url = format!("http://{proxy_address}");

    // Build the client in a freshly spawned copy of this test binary so the
    // proxy environment is in place before reqwest reads it, without mutating
    // this process's environment (which parallel tests also observe).
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "proxy_environment_probe_worker",
            "--test-threads=1",
        ])
        .env(TRANSPORT_PROBE_TARGET_ENV, emulator_address.to_string())
        .env("HTTP_PROXY", &proxy_url)
        .env("http_proxy", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("all_proxy", &proxy_url)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        // hyper-util ignores the HTTP proxy variables in CGI mode.
        .env_remove("REQUEST_METHOD")
        .output()
        .expect("could not spawn the Auth transport probe process");

    let emulator_request = emulator_probe.stop_and_join();
    let proxy_request = proxy_probe.stop_and_join();

    assert!(
        output.status.success(),
        "probe process failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let worker_stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        worker_stdout.contains("1 passed"),
        "the probe worker did not run: {worker_stdout}"
    );

    let emulator_request = emulator_request.expect("the emulator listener was never contacted");
    let emulator_request = String::from_utf8_lossy(&emulator_request);
    assert!(
        emulator_request.contains(PROBE_EMAIL) && emulator_request.contains("key=probe-api-key"),
        "the request did not reach the emulator with its credentials: {emulator_request}"
    );
    assert!(
        proxy_request.is_none(),
        "Auth emulator client routed a request through HTTP_PROXY: {}",
        String::from_utf8_lossy(proxy_request.as_deref().unwrap_or_default())
    );
}

#[test]
fn auth_emulator_does_not_follow_redirects() {
    for status in [307_u16, 308_u16] {
        let Some(emulator_listener) = bind_local_listener() else {
            return;
        };
        let Some(steal_listener) = bind_local_listener() else {
            return;
        };
        let emulator_address = emulator_listener.local_addr().unwrap();
        let steal_address = steal_listener.local_addr().unwrap();
        let location = format!("http://{steal_address}/steal");

        let emulator_probe =
            ListenerProbe::spawn(emulator_listener, redirect_response(status, &location));
        let steal_probe = ListenerProbe::spawn(steal_listener, auth_success_response());

        let mut auth = probe_auth_emulator(&emulator_address.to_string());
        let error = match auth.sign_up(PROBE_EMAIL, PROBE_PASSWORD) {
            Ok(_) => panic!("the Auth client followed an HTTP {status} redirect"),
            Err(error) => error,
        };
        let emulator_request = emulator_probe.stop_and_join();
        let steal_request = steal_probe.stop_and_join();

        let expected = format!("HTTP {status}");
        assert!(
            matches!(&error, AuthError::InvalidResponse(message) if message.contains(expected.as_str())),
            "HTTP {status}: expected a typed redirect error, got {error:?}"
        );
        assert!(
            emulator_request.is_some(),
            "HTTP {status}: the emulator listener was never contacted"
        );
        assert!(
            steal_request.is_none(),
            "HTTP {status}: credentials were forwarded to the redirect target"
        );
    }
}

#[test]
fn emulator_user_record_key_set_matches_in_memory_contract() {
    // Mirrors `tests/auth.rs::user_record_key_set_matches_auth_emulator_contract`:
    // both backends must emit exactly the key set the emulator's
    // signUp / signInWithPassword responses can populate, so a script sees
    // the same shape whichever backend is active.
    let Some(auth) = emulator() else {
        eprintln!("skip: FIREBASE_AUTH_EMULATOR_HOST is not set");
        return;
    };
    let email = unique_email("contract");
    let mut runtime = Runtime::new_with_auth(InMemoryFirestore::default(), auth);

    let expected: std::collections::BTreeSet<&str> = ["uid", "email", "emailVerified", "disabled"]
        .into_iter()
        .collect();

    let sign_up_user = runtime
        .run(&format!("auth_sign_up(\"{email}\", \"password\").user"))
        .unwrap();
    let flare::Value::Map(up) = sign_up_user else {
        panic!("expected Map, got {sign_up_user:?}");
    };
    let up_keys: std::collections::BTreeSet<&str> = up.keys().map(String::as_str).collect();
    assert_eq!(up_keys, expected, "sign_up: {up_keys:?}");

    runtime.run("auth_sign_out()").unwrap();
    let sign_in_user = runtime
        .run(&format!("auth_sign_in(\"{email}\", \"password\").user"))
        .unwrap();
    let flare::Value::Map(ins) = sign_in_user else {
        panic!("expected Map, got {sign_in_user:?}");
    };
    let in_keys: std::collections::BTreeSet<&str> = ins.keys().map(String::as_str).collect();
    assert_eq!(in_keys, expected, "sign_in: {in_keys:?}");
}
