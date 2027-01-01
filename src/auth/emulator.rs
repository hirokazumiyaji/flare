use std::env;
use std::time::Duration;

use serde_json::{json, Value as JsonValue};

use super::{
    expires_at, validate_email, validate_password, Auth, AuthError, AuthSession, AuthToken,
    AuthUser, DEFAULT_PROJECT_ID,
};
use crate::http::{self, HttpError};

const DEFAULT_API_KEY: &str = "fake-api-key";
pub const DEFAULT_AUTH_OPERATION_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Upper bound for an Auth emulator response body.
///
/// The Auth emulator is expected to run on loopback, but a local service (or
/// a process that occupies the emulator port) can stream an arbitrarily large
/// body.
const MAX_AUTH_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthEmulatorOptions {
    pub api_key: String,
    pub operation_timeout: Option<Duration>,
}

impl Default for AuthEmulatorOptions {
    fn default() -> Self {
        Self {
            api_key: DEFAULT_API_KEY.to_string(),
            operation_timeout: Some(DEFAULT_AUTH_OPERATION_TIMEOUT),
        }
    }
}

/// Firebase Authentication Emulator adapter.
///
/// The Auth Emulator exposes the Identity Toolkit REST API over plain HTTP.
/// This adapter intentionally uses that small public surface instead of a
/// production Firebase SDK, so it cannot accidentally acquire production
/// credentials or silently switch to the hosted service.
pub struct AuthEmulator {
    address: String,
    base_url: String,
    project_id: String,
    api_key: String,
    session: Option<AuthSession>,
    operation_timeout: Option<Duration>,
}

impl AuthEmulator {
    /// Build a client from the emulator environment.
    ///
    /// An absent `FIREBASE_AUTH_EMULATOR_HOST` means "not configured" and is
    /// represented by `Ok(None)`.  Once the variable is present, malformed
    /// configuration is an error rather than being silently converted to a
    /// skip condition.
    pub fn from_env() -> Result<Option<Self>, AuthError> {
        let host = match env::var_os("FIREBASE_AUTH_EMULATOR_HOST") {
            None => None,
            Some(value) => Some(value.into_string().map_err(|_| {
                AuthError::Configuration("FIREBASE_AUTH_EMULATOR_HOST is not valid UTF-8".into())
            })?),
        };
        // Optional detection must not fail on unrelated project configuration:
        // only look at project variables once a host is actually present.
        let Some(host) = host else {
            return Ok(None);
        };
        let project_id = project_id_from_env()?.unwrap_or_else(|| DEFAULT_PROJECT_ID.to_string());
        Self::new(host, project_id).map(Some)
    }

    /// Construct an Auth Emulator client for an explicit host and project.
    pub fn new(host: impl Into<String>, project_id: impl Into<String>) -> Result<Self, AuthError> {
        let api_key = env::var("FIREBASE_API_KEY").unwrap_or_else(|_| DEFAULT_API_KEY.to_string());
        Self::new_with_options(
            host,
            project_id,
            AuthEmulatorOptions {
                api_key,
                ..AuthEmulatorOptions::default()
            },
        )
    }

    pub fn new_with_options(
        host: impl Into<String>,
        project_id: impl Into<String>,
        options: AuthEmulatorOptions,
    ) -> Result<Self, AuthError> {
        let address = emulator_address(&host.into())?;
        let project_id = validate_project_id(&project_id.into())?;
        let api_key = options.api_key;
        if api_key.trim().is_empty() {
            return Err(AuthError::Configuration(
                "FIREBASE_API_KEY must not be empty when set".into(),
            ));
        }
        if api_key.contains(char::is_control) {
            return Err(AuthError::Configuration(
                "FIREBASE_API_KEY contains an invalid character".into(),
            ));
        }

        Ok(Self {
            base_url: format!("http://{address}"),
            address,
            project_id,
            api_key,
            session: None,
            operation_timeout: options.operation_timeout,
        })
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn session(&self) -> Option<&AuthSession> {
        self.session.as_ref()
    }

    fn post(&self, operation: &str, body: JsonValue) -> Result<JsonValue, AuthError> {
        // The public Identity Toolkit endpoints authenticate with the API key
        // query parameter (`?key=`). The `X-Goog-Api-Key` header is also sent for
        // compatibility. No OAuth2 `Authorization` header is sent on purpose:
        // the emulator treats such a request as an Admin SDK call, and the
        // sign-up operation then returns a user record *without* issuing ID or
        // refresh tokens.
        //
        // The project header is still sent so multi-project setups have a
        // useful diagnostic hook for which project this client was built for.
        let target = format!(
            "/identitytoolkit.googleapis.com/v1/{operation}?key={}",
            http::percent_encode(&self.api_key)
        );
        let headers = [
            ("Content-Type", "application/json"),
            ("X-Firebase-Project-ID", &self.project_id),
            ("X-Goog-Api-Key", &self.api_key),
        ]
        .map(|(name, value): (&str, &str)| (name.to_string(), value.to_string()));
        let body = body.to_string().into_bytes();
        let request = http::Request {
            method: "POST",
            target: &target,
            headers: &headers,
            body: &body,
            body_limit: Some(MAX_AUTH_RESPONSE_BYTES),
        };
        let response =
            http::send(&self.address, self.operation_timeout, &request).map_err(transport_error)?;
        if !(200..300).contains(&response.status) {
            let body = String::from_utf8_lossy(&response.body);
            return Err(map_http_error(response.status, &body));
        }
        serde_json::from_slice(&response.body).map_err(|error| {
            AuthError::InvalidResponse(format!("could not decode JSON response: {error}"))
        })
    }

    fn authenticate(
        &mut self,
        operation: &str,
        email: &str,
        password: &str,
    ) -> Result<AuthSession, AuthError> {
        let email = validate_email(email)?;
        validate_password(password)?;
        let response = self.post(
            operation,
            json!({
                "email": email,
                "password": password,
                "returnSecureToken": true,
            }),
        )?;
        let session = session_from_response(response, &email)?;
        self.session = Some(session.clone());
        Ok(session)
    }
}

impl Auth for AuthEmulator {
    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.operation_timeout = timeout;
    }

    fn sign_up(&mut self, email: &str, password: &str) -> Result<AuthSession, AuthError> {
        self.authenticate("accounts:signUp", email, password)
    }

    fn sign_in(&mut self, email: &str, password: &str) -> Result<AuthSession, AuthError> {
        self.authenticate("accounts:signInWithPassword", email, password)
    }

    fn current_user(&self) -> Result<Option<AuthUser>, AuthError> {
        let Some(session) = &self.session else {
            return Ok(None);
        };
        if session.is_expired_at(super::now_unix()) {
            return Ok(None);
        }
        Ok(Some(session.user.clone()))
    }

    fn sign_out(&mut self) -> Result<(), AuthError> {
        self.session = None;
        Ok(())
    }
}

fn project_id_from_env() -> Result<Option<String>, AuthError> {
    for key in [
        "FIREBASE_AUTH_PROJECT_ID",
        "FIREBASE_PROJECT_ID",
        "FIRESTORE_PROJECT_ID",
    ] {
        let Some(value) = env::var_os(key) else {
            continue;
        };
        let value = value
            .into_string()
            .map_err(|_| AuthError::Configuration(format!("{key} is not valid UTF-8")))?;
        return validate_project_id(&value).map(Some);
    }
    Ok(None)
}

fn validate_project_id(project_id: &str) -> Result<String, AuthError> {
    let project_id = project_id.trim();
    if project_id.is_empty() {
        return Err(AuthError::Configuration(
            "Firebase project ID must not be empty".into(),
        ));
    }
    let invalid = |ch: char| ch.is_whitespace() || ch.is_control() || ch == '/';
    if project_id.contains(invalid) {
        return Err(AuthError::Configuration(
            "Firebase project ID contains an invalid character".into(),
        ));
    }
    Ok(project_id.to_string())
}

fn emulator_address(host: &str) -> Result<String, AuthError> {
    let address = http::emulator_address(host).map_err(|error| {
        AuthError::Configuration(format!("FIREBASE_AUTH_EMULATOR_HOST is invalid: {error}"))
    })?;
    Ok(address.to_string())
}

/// The cause is left out: a response that is not understood can have a token.
fn transport_error(error: HttpError) -> AuthError {
    match error {
        HttpError::TimedOut => AuthError::Network("Auth operation timed out".into()),
        HttpError::Connect { .. } => {
            AuthError::Network("could not connect to the Auth emulator".into())
        }
        HttpError::BodyTooLarge { max, .. } => AuthError::InvalidResponse(format!(
            "Auth emulator response body exceeds the {max} byte limit"
        )),
        HttpError::Interrupted { .. } | HttpError::InvalidResponse(_) => {
            AuthError::Network("Auth emulator request failed".into())
        }
    }
}

fn map_http_error(status: u16, body: &str) -> AuthError {
    let parsed = serde_json::from_str::<JsonValue>(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(|error| error.get("message"))
        .and_then(JsonValue::as_str)
        .unwrap_or("the Auth emulator returned an error");

    // Identity Toolkit codes may carry a human-readable suffix, for example
    // `WEAK_PASSWORD : Password should be at least 6 characters`.  Match on the
    // leading code token so those details do not push a known code into the
    // untyped fallback.
    let code = message
        .split(':')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase();

    match code.as_str() {
        "EMAIL_NOT_FOUND" | "USER_NOT_FOUND" => AuthError::UserNotFound,
        "INVALID_PASSWORD" | "INVALID_LOGIN_CREDENTIALS" => AuthError::InvalidCredentials,
        "EMAIL_EXISTS" | "DUPLICATE_EMAIL" => AuthError::UserAlreadyExists,
        "USER_DISABLED" => AuthError::InvalidCredentials,
        "INVALID_EMAIL" | "MISSING_EMAIL" => AuthError::InvalidEmail,
        "WEAK_PASSWORD" | "MISSING_PASSWORD" | "PASSWORD_LOGIN_DISABLED" => AuthError::WeakPassword,
        _ => AuthError::InvalidResponse(format!("Auth emulator returned HTTP {status}")),
    }
}

fn session_from_response(
    response: JsonValue,
    fallback_email: &str,
) -> Result<AuthSession, AuthError> {
    let user = user_from_response(&response, fallback_email)?;
    let id_token = required_string(&response, "idToken", "ID token")?;
    let refresh_token = required_string(&response, "refreshToken", "refresh token")?;
    let ttl = response
        .get("expiresIn")
        .or_else(|| response.get("expires_in"))
        .and_then(parse_i64)
        .ok_or_else(|| AuthError::InvalidResponse("expiresIn is missing or invalid".into()))?;
    if ttl <= 0 {
        return Err(AuthError::InvalidResponse(
            "expiresIn must be positive".into(),
        ));
    }
    let expires_at = expires_at(ttl)?;
    Ok(AuthSession {
        user,
        id_token: AuthToken::new(id_token),
        refresh_token: AuthToken::new(refresh_token),
        expires_at,
    })
}

fn user_from_response(response: &JsonValue, fallback_email: &str) -> Result<AuthUser, AuthError> {
    let uid = response
        .get("localId")
        .or_else(|| response.get("uid"))
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AuthError::InvalidResponse("localId is missing".into()))?
        .to_string();
    let email = response
        .get("email")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback_email)
        .to_string();
    Ok(AuthUser {
        uid,
        email,
        email_verified: response
            .get("emailVerified")
            .or_else(|| response.get("email_verified"))
            .and_then(json_bool)
            .unwrap_or(false),
        display_name: optional_string(response, "displayName"),
        photo_url: optional_string(response, "photoUrl"),
        disabled: response
            .get("disabled")
            .and_then(json_bool)
            .unwrap_or(false),
        created_at: optional_string(response, "createdAt"),
        last_login_at: optional_string(response, "lastLoginAt"),
        provider_id: optional_string(response, "providerId"),
    })
}

fn required_string(value: &JsonValue, key: &str, label: &str) -> Result<String, AuthError> {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| AuthError::InvalidResponse(format!("{label} is missing")))
}

fn optional_string(value: &JsonValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn json_bool(value: &JsonValue) -> Option<bool> {
    value
        .as_bool()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

fn parse_i64(value: &JsonValue) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bind a loopback listener for a fake Auth emulator.
    ///
    /// Returns `None` when the sandbox blocks TCP listeners, matching the
    /// existing listener tests' skip behavior.
    fn bind_local_listener() -> Option<std::net::TcpListener> {
        match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => Some(listener),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skip: sandbox does not permit local TCP listeners");
                None
            }
            Err(error) => panic!("could not bind local test server: {error}"),
        }
    }

    /// Serve a fake Auth response whose JSON body is far larger than the cap,
    /// then perform a sign-up request and return the typed error and elapsed
    /// time.
    ///
    /// The response deliberately omits `Content-Length` and closes the
    /// connection to frame the body, so the client cannot trust a declared
    /// size: it must enforce the cap while streaming.  The server tolerates a
    /// closed connection because the client is expected to hang up at the cap.
    fn oversized_response_error(status_line: &str) -> Option<(AuthError, Duration)> {
        let listener = bind_local_listener()?;
        let address = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = std::io::Read::read(&mut stream, &mut request);
            let head = format!(
                "{status_line}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
            );
            if std::io::Write::write_all(&mut stream, head.as_bytes()).is_err() {
                return;
            }

            const BODY_BYTES: usize = 2 * 1024 * 1024;
            let prefix = b"{\"displayName\":\"";
            let suffix = b"\"}";
            let filler = vec![b'A'; 64 * 1024];
            let mut remaining = BODY_BYTES.saturating_sub(prefix.len() + suffix.len());
            if std::io::Write::write_all(&mut stream, prefix).is_err() {
                return;
            }
            while remaining > 0 {
                let len = remaining.min(filler.len());
                if std::io::Write::write_all(&mut stream, &filler[..len]).is_err() {
                    // The client stopped reading at the cap; expected.
                    return;
                }
                remaining -= len;
            }
            let _ = std::io::Write::write_all(&mut stream, suffix);
        });

        let auth = AuthEmulator::new_with_options(
            address.to_string(),
            "project",
            AuthEmulatorOptions {
                operation_timeout: Some(Duration::from_secs(5)),
                ..AuthEmulatorOptions::default()
            },
        )
        .unwrap();
        let started = std::time::Instant::now();
        let error = auth.post("accounts:signUp", json!({})).unwrap_err();
        let elapsed = started.elapsed();
        eprintln!("oversized Auth response rejected after {elapsed:?}");
        // The connection stays open as long as the client exists, and the server
        // may still be waiting for someone to read.
        drop(auth);
        server.join().unwrap();
        Some((error, elapsed))
    }

    #[test]
    fn normalizes_host_and_default_project() {
        let auth = AuthEmulator::new("127.0.0.1:9099", DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(auth.base_url(), "http://127.0.0.1:9099");
        assert_eq!(auth.project_id(), DEFAULT_PROJECT_ID);
    }

    #[test]
    fn explicit_options_have_emulator_defaults() {
        let options = AuthEmulatorOptions::default();
        assert_eq!(options.api_key, "fake-api-key");
        assert_eq!(
            options.operation_timeout,
            Some(Duration::from_millis(5_000))
        );
    }

    #[test]
    fn rejects_empty_configuration() {
        assert!(matches!(
            AuthEmulator::new("", DEFAULT_PROJECT_ID),
            Err(AuthError::Configuration(_))
        ));
        assert!(matches!(
            AuthEmulator::new("127.0.0.1:9099", " "),
            Err(AuthError::Configuration(_))
        ));
    }

    #[test]
    fn maps_identity_toolkit_errors() {
        assert!(matches!(
            map_http_error(400, r#"{"error":{"message":"EMAIL_NOT_FOUND"}}"#),
            AuthError::UserNotFound
        ));
        assert!(matches!(
            map_http_error(400, r#"{"error":{"message":"INVALID_PASSWORD"}}"#),
            AuthError::InvalidCredentials
        ));
        assert!(matches!(
            map_http_error(400, r#"{"error":{"message":"EMAIL_EXISTS"}}"#),
            AuthError::UserAlreadyExists
        ));
        assert!(matches!(
            map_http_error(400, r#"{"error":{"message":"INVALID_EMAIL"}}"#),
            AuthError::InvalidEmail
        ));
        assert!(matches!(
            map_http_error(503, r#"{"error":{"message":"unavailable"}}"#),
            AuthError::InvalidResponse(_)
        ));
    }

    #[test]
    fn maps_codes_that_carry_a_detail_suffix() {
        // The live emulator formats this as
        // `WEAK_PASSWORD : Password should be at least 6 characters`.
        assert!(matches!(
            map_http_error(
                400,
                r#"{"error":{"message":"WEAK_PASSWORD : Password should be at least 6 characters"}}"#
            ),
            AuthError::WeakPassword
        ));
    }

    #[test]
    fn error_details_never_echo_a_secret_or_a_url() {
        // `map_http_error` is the only place that forwards a server message
        // into an AuthError; it must stay free of request URLs (which can
        // carry the API key).
        let err = map_http_error(400, r#"{"error":{"message":"SOMETHING_UNEXPECTED"}}"#);
        let text = err.to_string();
        assert!(!text.contains("://"), "{text}");
        assert!(!text.contains("key="), "{text}");
        let err = map_http_error(
            503,
            r#"{"error":{"message":"secret-token-should-not-escape"}}"#,
        );
        assert!(!err.to_string().contains("secret-token-should-not-escape"));
    }

    #[test]
    fn operation_timeout_covers_incremental_response_body() {
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skip: sandbox does not permit local TCP listeners");
                return;
            }
            Err(error) => panic!("could not bind local test server: {error}"),
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = std::io::Read::read(&mut stream, &mut request);
            std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\na",
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(20));
            let _ = std::io::Write::write_all(&mut stream, b"b");
            std::thread::sleep(Duration::from_millis(20));
            let _ = std::io::Write::write_all(&mut stream, b"b");
        });
        let auth = AuthEmulator::new_with_options(
            address.to_string(),
            "project",
            AuthEmulatorOptions {
                operation_timeout: Some(Duration::from_millis(30)),
                ..AuthEmulatorOptions::default()
            },
        )
        .unwrap();
        let error = auth.post("accounts:signUp", json!({})).unwrap_err();
        assert!(matches!(error, AuthError::Network(ref message) if message.contains("timed out")));
        server.join().unwrap();
    }

    #[test]
    fn oversized_success_response_body_is_rejected_while_streaming() {
        let Some((error, elapsed)) = oversized_response_error("HTTP/1.1 200 OK") else {
            return;
        };
        assert!(
            matches!(error, AuthError::InvalidResponse(ref message) if message.contains("limit")),
            "expected a typed invalid-response error, got {error:?}"
        );
        assert!(
            !error.to_string().contains("AAAA"),
            "response body leaked into the error: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "oversized body must fail fast, took {elapsed:?}"
        );
    }

    #[test]
    fn oversized_error_response_body_is_rejected_while_streaming() {
        let Some((error, elapsed)) = oversized_response_error("HTTP/1.1 500 Internal Server Error")
        else {
            return;
        };
        // An oversized error body must not be buffered either, and it must
        // surface as a typed invalid-response error rather than a network
        // failure or a success.
        assert!(
            matches!(error, AuthError::InvalidResponse(ref message) if message.contains("limit")),
            "expected a typed invalid-response error, got {error:?}"
        );
        assert!(
            !error.to_string().contains("AAAA"),
            "response body leaked into the error: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "oversized body must fail fast, took {elapsed:?}"
        );
    }

    #[test]
    fn declared_oversized_content_length_is_rejected_without_waiting_for_the_body() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = std::io::Read::read(&mut stream, &mut request);
            // Announce an over-cap body but never send it.  A client that
            // trusts streaming only would wait for the operation timeout; the
            // declared length must be rejected immediately.
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Length: 2097152\r\nConnection: keep-alive\r\n\r\n",
            );
            std::thread::sleep(Duration::from_millis(100));
        });

        let auth = AuthEmulator::new_with_options(
            address.to_string(),
            "project",
            AuthEmulatorOptions {
                operation_timeout: Some(Duration::from_secs(5)),
                ..AuthEmulatorOptions::default()
            },
        )
        .unwrap();
        let started = std::time::Instant::now();
        let error = auth.post("accounts:signUp", json!({})).unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(error, AuthError::InvalidResponse(ref message) if message.contains("limit")),
            "expected a typed invalid-response error, got {error:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "declared oversized body must be rejected immediately, took {elapsed:?}"
        );
        server.join().unwrap();
    }

    /// Answers one request with an empty object and returns the request.
    fn answered_request(api_key: &str, call: impl FnOnce(&AuthEmulator)) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let read = std::io::Read::read(&mut stream, &mut request).unwrap();
            let response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
            std::io::Write::write_all(&mut stream, response).unwrap();
            String::from_utf8(request[..read].to_vec()).unwrap()
        });
        let options = AuthEmulatorOptions {
            api_key: api_key.into(),
            ..AuthEmulatorOptions::default()
        };
        call(&AuthEmulator::new_with_options(address, "project", options).unwrap());
        server.join().unwrap()
    }

    #[test]
    fn an_api_key_is_escaped_in_the_url() {
        let request = answered_request("a b&c=d#e", |auth| {
            assert_eq!(auth.post("accounts:lookup", json!({})), Ok(json!({})));
        });
        let line = request.lines().next().unwrap();
        let target = "/identitytoolkit.googleapis.com/v1/accounts:lookup?key=a%20b%26c%3Dd%23e";
        assert_eq!(line, format!("POST {target} HTTP/1.1"));
    }

    #[test]
    fn a_setting_that_would_end_a_header_is_refused() {
        for (project_id, api_key) in [("project", "key\r\nX: y"), ("project\0", "key")] {
            let options = AuthEmulatorOptions {
                api_key: api_key.into(),
                ..AuthEmulatorOptions::default()
            };
            let auth = AuthEmulator::new_with_options("127.0.0.1:9099", project_id, options);
            assert!(matches!(auth.err(), Some(AuthError::Configuration(_))));
        }
    }

    #[test]
    fn a_host_without_a_port_is_refused() {
        for host in ["127.0.0.1", "http://localhost/", "::1"] {
            let error = AuthEmulator::new(host, "project").err().expect(host);
            assert!(error.to_string().contains("expected host:port"), "{error}");
        }
    }

    #[test]
    fn a_call_inside_of_a_tokio_runtime_works() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        answered_request("key", |auth| {
            let response = runtime.block_on(async { auth.post("accounts:lookup", json!({})) });
            assert_eq!(response, Ok(json!({})));
        });
    }

    #[test]
    fn auth_emulator_rejects_remote_host() {
        let err = emulator_address("192.168.1.1:9099").unwrap_err();
        assert!(matches!(err, AuthError::Configuration(ref msg) if msg.contains("loopback")));
    }

    #[test]
    fn auth_emulator_rejects_paths_and_credentials() {
        assert!(emulator_address("http://localhost:9099/proxy").is_err());
        assert!(emulator_address("http://user:pass@localhost:9099").is_err());
        assert!(emulator_address("http://localhost:9099?query=1").is_err());
    }

    #[test]
    fn auth_emulator_sends_api_key() {
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skip: sandbox does not permit local TCP listeners");
                return;
            }
            Err(error) => panic!("could not bind local test server: {error}"),
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let read = std::io::Read::read(&mut stream, &mut request).unwrap();
            let req_str = std::str::from_utf8(&request[..read]).unwrap();
            let path = req_str.lines().next().unwrap();
            assert!(
                path.contains("key=my-secret-api-key"),
                "path must contain api key: {path}"
            );
            assert!(
                req_str
                    .to_lowercase()
                    .contains("x-goog-api-key: my-secret-api-key"),
                "request must contain x-goog-api-key header: {req_str}"
            );
            std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .unwrap();
        });
        let auth = AuthEmulator::new_with_options(
            address.to_string(),
            "project",
            AuthEmulatorOptions {
                api_key: "my-secret-api-key".into(),
                ..AuthEmulatorOptions::default()
            },
        )
        .unwrap();
        let resp = auth.post("accounts:lookup", json!({})).unwrap();
        assert_eq!(resp, json!({}));
        server.join().unwrap();
    }
}
