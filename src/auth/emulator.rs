use std::env;
use std::time::Duration;

use serde_json::{json, Value as JsonValue};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime as TokioRuntime};

use super::{
    expires_at, validate_email, validate_password, Auth, AuthError, AuthSession, AuthToken,
    AuthUser, DEFAULT_PROJECT_ID,
};

const DEFAULT_API_KEY: &str = "fake-api-key";
pub const DEFAULT_AUTH_OPERATION_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Upper bound for an Auth emulator response body.
///
/// The Auth emulator is expected to run on loopback, but a local service (or
/// a process that occupies the emulator port) can stream an arbitrarily large
/// body.  The body is therefore read incrementally and the request is aborted
/// as soon as this many bytes have been received, instead of buffering the
/// whole body before validating it.
///
/// In this crate's dependency graph reqwest is built with its `gzip` feature
/// (enabled through `gcloud-sdk`), and automatic decompression happens before
/// the body reaches this reader.  The cap therefore applies to decompressed
/// bytes as well.  If automatic decompression were disabled, the same cap
/// would apply to the received bytes.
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
    base_url: String,
    project_id: String,
    api_key: String,
    client: reqwest::Client,
    runtime: TokioRuntime,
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
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(AuthError::Configuration(
                "Auth emulator construction cannot run inside an active Tokio runtime".into(),
            ));
        }
        let base_url = normalize_base_url(&host.into())?;
        let project_id = validate_project_id(&project_id.into())?;
        let api_key = options.api_key;
        if api_key.trim().is_empty() {
            return Err(AuthError::Configuration(
                "FIREBASE_API_KEY must not be empty when set".into(),
            ));
        }

        let runtime = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                AuthError::Configuration(format!("could not create Auth client runtime: {error}"))
            })?;
        // Pin the transport to the loopback emulator:
        //
        // * `no_proxy()` disables reqwest's system proxy detection, so
        //   `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` (and OS-level proxy
        //   settings) cannot reroute a request, and therefore the email,
        //   password, and API key it carries, to another host.
        // * `Policy::none()` returns a redirect response to the caller
        //   instead of following it, so a hijacked or misconfigured emulator
        //   cannot forward the JSON request body to a third party.
        //
        // TLS certificate verification keeps reqwest's secure default; do not
        // add `danger_accept_invalid_certs` here.
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                AuthError::Configuration(format!("could not create Auth HTTP client: {error}"))
            })?;

        Ok(Self {
            base_url,
            project_id,
            api_key,
            client,
            runtime,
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
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(AuthError::Network(
                "Auth emulator calls cannot run inside an active Tokio runtime".into(),
            ));
        }
        // The public Identity Toolkit endpoints authenticate with the API key
        // query parameter (`?key=`). The `X-Goog-Api-Key` header is also sent for
        // compatibility. No OAuth2 `Authorization` header is sent on purpose:
        // the emulator treats such a request as an Admin SDK call, and the
        // sign-up operation then returns a user record *without* issuing ID or
        // refresh tokens.
        //
        // The project header is still sent so multi-project setups have a
        // useful diagnostic hook for which project this client was built for.
        let url = format!(
            "{}/identitytoolkit.googleapis.com/v1/{operation}?key={}",
            self.base_url, self.api_key
        );
        let (status, body) = self.runtime.block_on(async {
            let request = async {
                let mut response = self
                    .client
                    .post(url)
                    .header("X-Firebase-Project-ID", &self.project_id)
                    .header("X-Goog-Api-Key", &self.api_key)
                    .json(&body)
                    .send()
                    .await
                    .map_err(network_error)?;
                let status = response.status();
                let body = read_response_body(&mut response).await?;
                Ok::<_, AuthError>((status, body))
            };
            match self.operation_timeout {
                Some(timeout) => tokio::time::timeout(timeout, request)
                    .await
                    .map_err(|_| AuthError::Network("Auth operation timed out".into()))?,
                None => request.await,
            }
        })?;
        if !status.is_success() {
            return Err(map_http_error(
                status.as_u16(),
                &String::from_utf8_lossy(&body),
            ));
        }
        serde_json::from_slice(&body).map_err(|error| {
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

    fn supports_backend_timeout(&self) -> bool {
        true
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
    if project_id.chars().any(|ch| ch.is_whitespace() || ch == '/') {
        return Err(AuthError::Configuration(
            "Firebase project ID contains an invalid character".into(),
        ));
    }
    Ok(project_id.to_string())
}

fn normalize_base_url(host: &str) -> Result<String, AuthError> {
    let host = host.trim();
    if host.is_empty() {
        return Err(AuthError::Configuration(
            "FIREBASE_AUTH_EMULATOR_HOST must not be empty".into(),
        ));
    }
    if host.chars().any(char::is_whitespace) {
        return Err(AuthError::Configuration(
            "FIREBASE_AUTH_EMULATOR_HOST contains whitespace".into(),
        ));
    }
    crate::services::validate_emulator_host(host).map_err(|e| {
        AuthError::Configuration(format!("FIREBASE_AUTH_EMULATOR_HOST is invalid: {e}"))
    })?;
    let candidate = if host.contains("://") {
        host.to_string()
    } else {
        format!("http://{host}")
    };
    let parsed = reqwest::Url::parse(&candidate).map_err(|_| {
        AuthError::Configuration("FIREBASE_AUTH_EMULATOR_HOST is not a valid URL".into())
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AuthError::Configuration(
            "FIREBASE_AUTH_EMULATOR_HOST must use http or https".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AuthError::Configuration(
            "FIREBASE_AUTH_EMULATOR_HOST must not contain credentials".into(),
        ));
    }
    if parsed.query().is_some() {
        return Err(AuthError::Configuration(
            "FIREBASE_AUTH_EMULATOR_HOST must not contain query parameters".into(),
        ));
    }
    if parsed.path() != "" && parsed.path() != "/" {
        return Err(AuthError::Configuration(
            "FIREBASE_AUTH_EMULATOR_HOST must not contain path segments".into(),
        ));
    }
    let host_str = parsed.host_str().ok_or_else(|| {
        AuthError::Configuration("FIREBASE_AUTH_EMULATOR_HOST must include a host".into())
    })?;
    crate::services::validate_emulator_host(host_str).map_err(|e| {
        AuthError::Configuration(format!("FIREBASE_AUTH_EMULATOR_HOST is invalid: {e}"))
    })?;
    Ok(candidate.trim_end_matches('/').to_string())
}

fn network_error(error: reqwest::Error) -> AuthError {
    // Do not format the request URL into the public error: a user may have
    // configured a custom API key, and URLs are not useful script diagnostics.
    if error.is_timeout() {
        AuthError::Network("request to the Auth emulator timed out".into())
    } else if error.is_connect() {
        AuthError::Network("could not connect to the Auth emulator".into())
    } else {
        AuthError::Network("Auth emulator request failed".into())
    }
}

/// Typed error for a response body that exceeds [`MAX_AUTH_RESPONSE_BYTES`].
///
/// The message deliberately names only the limit: the body itself must never
/// be echoed into an error that scripts (or logs) can observe.
fn response_body_too_large() -> AuthError {
    AuthError::InvalidResponse(format!(
        "Auth emulator response body exceeds the {MAX_AUTH_RESPONSE_BYTES} byte limit"
    ))
}

/// Read an Auth emulator response body incrementally, enforcing the cap.
///
/// `Response::text()` (or `bytes()`) would buffer the whole body first, which
/// lets a local endpoint exhaust client memory within the operation timeout.
/// Reading chunk by chunk bounds the allocation to roughly the cap plus one
/// transport chunk.  This applies to successful and error responses alike;
/// callers decide what the bounded body means.
async fn read_response_body(response: &mut reqwest::Response) -> Result<Vec<u8>, AuthError> {
    // A declared length over the cap cannot become a valid response, and
    // rejecting it here avoids reading even one body chunk.
    if let Some(length) = response.content_length() {
        if length > MAX_AUTH_RESPONSE_BYTES as u64 {
            return Err(response_body_too_large());
        }
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if body.len().saturating_add(chunk.len()) > MAX_AUTH_RESPONSE_BYTES {
            return Err(response_body_too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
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

    #[test]
    fn nested_tokio_calls_return_errors_without_panicking() {
        let auth = AuthEmulator::new("127.0.0.1:9099", "project").unwrap();
        let outer = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = outer.block_on(async { auth.post("accounts:signUp", json!({})).unwrap_err() });
        assert!(matches!(error, AuthError::Network(_)));
        let construction = outer.block_on(async {
            match AuthEmulator::new_with_options(
                "127.0.0.1:9099",
                "project",
                AuthEmulatorOptions::default(),
            ) {
                Err(error) => error,
                Ok(_) => panic!("construction inside Tokio should fail"),
            }
        });
        assert!(matches!(construction, AuthError::Configuration(_)));
    }

    #[test]
    fn auth_emulator_rejects_remote_host() {
        let err = normalize_base_url("192.168.1.1:9099").unwrap_err();
        assert!(matches!(err, AuthError::Configuration(ref msg) if msg.contains("loopback")));
    }

    #[test]
    fn auth_emulator_rejects_paths_and_credentials() {
        assert!(normalize_base_url("http://localhost:9099/proxy").is_err());
        assert!(normalize_base_url("http://user:pass@localhost:9099").is_err());
        assert!(normalize_base_url("http://localhost:9099?query=1").is_err());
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
