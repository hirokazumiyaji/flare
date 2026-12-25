//! Firebase Storage emulator adapter.
//!
//! The Firebase Storage REST emulator API is small enough for the MVP to use
//! a synchronous, dependency-free HTTP/1.1 transport. `StorageTransport` is a
//! seam for deterministic fake-transport tests; production/authenticated
//! Storage is intentionally not wired here.

use std::collections::BTreeMap;
use std::error::Error;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// Upper bound for establishing the emulator TCP connection. An unreachable
/// or blackholed host must fail fast instead of stalling startup for the
/// operating system's multi-minute TCP timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

use crate::limits::DEFAULT_MAX_BYTES_SIZE;

/// Default maximum allowed object-body size for storage emulator responses (50 MiB).
pub const DEFAULT_MAX_STORAGE_BODY_BYTES: usize = DEFAULT_MAX_BYTES_SIZE;

/// Maximum allowed JSON metadata response size. Kept separate from the object
/// body budget so a tight `--max-bytes-size` does not reject a normal upload
/// or metadata reply.
pub const DEFAULT_MAX_STORAGE_METADATA_BYTES: usize = 1024 * 1024;

/// Additional byte allowance for HTTP status line and response headers (64 KiB).
pub const STORAGE_HEADER_ALLOWANCE_BYTES: usize = 64 * 1024;

use serde_json::Value as JsonValue;

use super::{validate_content_type, Storage, StorageError, StorageErrorKind, StorageMetadata};
use crate::domain::paths::StorageObjectPath;
use crate::error::BudgetError;

/// A request made by [`StorageEmulator`]. Paths are already URL escaped and
/// do not include the emulator host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The longest response body the sender accepts. `HttpStorageTransport`
    /// stops receiving as soon as it is exceeded.
    pub response_body_limit: Option<usize>,
}

impl StorageRequest {
    pub fn new(method: impl Into<String>, target: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            method: method.into(),
            target: target.into(),
            headers: vec![],
            body,
            response_body_limit: None,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A transport response. The body is kept as bytes because downloads may not
/// be valid UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl StorageResponse {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![],
            body: body.into(),
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Synchronous transport seam. A fake can implement this without opening a
/// socket, while the production constructor uses [`HttpStorageTransport`].
pub trait StorageTransport {
    fn send(&self, request: &StorageRequest) -> Result<StorageResponse, Box<dyn Error>>;
    fn set_timeout(&mut self, _timeout: Option<Duration>) {}
}

/// Minimal HTTP transport for `FIREBASE_STORAGE_EMULATOR_HOST` (which is an
/// HTTP endpoint, normally `127.0.0.1:9199`).
#[derive(Debug)]
pub struct HttpStorageTransport {
    address: String,
    host_header: String,
    timeout: Option<Duration>,
}

impl HttpStorageTransport {
    pub fn new(host: impl AsRef<str>) -> Result<Self, StorageError> {
        let raw = host.as_ref().trim();
        if raw.is_empty() || raw.chars().any(|c| c.is_control()) {
            return Err(StorageError::backend(
                "storage emulator host must not be empty",
            ));
        }
        let without_scheme = if let Some(rest) = raw.strip_prefix("http://") {
            rest
        } else if raw.starts_with("https://") {
            return Err(StorageError::backend(
                "storage emulator host must use http:// (TLS is not supported by the local emulator transport)",
            ));
        } else {
            raw
        };
        let without_path = without_scheme.trim_end_matches('/');
        if without_path.is_empty() || without_path.contains('/') {
            return Err(StorageError::backend(format!(
                "invalid storage emulator host: {raw} (expected host:port)"
            )));
        }
        crate::services::validate_emulator_host(without_path)
            .map_err(|e| StorageError::backend(format!("storage emulator host is invalid: {e}")))?;
        // `TcpStream::connect` accepts the familiar host:port spelling,
        // including bracketed IPv6 addresses.
        Ok(Self {
            address: without_path.to_string(),
            host_header: without_path.to_string(),
            timeout: Some(Duration::from_secs(30)),
        })
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    /// Verify that the configured emulator endpoint accepts TCP connections.
    /// The actual HTTP request is still deferred until a CRUD operation.
    pub fn probe(&self) -> Result<(), StorageError> {
        self.connect().map(|_| ()).map_err(|e| {
            StorageError::backend(format!(
                "storage emulator connection failed for {}: {e}",
                self.address
            ))
        })
    }

    fn connect(&self) -> Result<TcpStream, std::io::Error> {
        self.connect_with_deadline(Some(Instant::now() + CONNECT_TIMEOUT))
    }

    fn connect_with_deadline(
        &self,
        deadline: Option<Instant>,
    ) -> Result<TcpStream, std::io::Error> {
        let mut last_err = std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("storage emulator host did not resolve: {}", self.address),
        );
        for addr in self.address.to_socket_addrs()? {
            let timeout = deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(CONNECT_TIMEOUT);
            if timeout.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "operation deadline elapsed",
                ));
            }
            match TcpStream::connect_timeout(&addr, timeout.min(CONNECT_TIMEOUT)) {
                Ok(stream) => return Ok(stream),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    fn send_http(&self, request: &StorageRequest) -> Result<StorageResponse, StorageError> {
        let deadline = self
            .timeout
            .and_then(|timeout| Instant::now().checked_add(timeout));
        let mut stream = self.connect_with_deadline(deadline).map_err(|e| {
            StorageError::backend(format!(
                "storage emulator connection failed for {}: {e}",
                self.address
            ))
        })?;
        let mut wire = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            request.method, request.target, self.host_header
        );
        for (name, value) in &request.headers {
            if name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case("connection") {
                continue;
            }
            wire.push_str(name);
            wire.push_str(": ");
            wire.push_str(value);
            wire.push_str("\r\n");
        }
        if !request
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        {
            wire.push_str("Content-Length: ");
            wire.push_str(&request.body.len().to_string());
            wire.push_str("\r\n");
        }
        wire.push_str("\r\n");
        write_with_deadline(&mut stream, wire.as_bytes(), deadline)?;
        write_with_deadline(&mut stream, &request.body, deadline)?;

        let max_response_bytes = request
            .response_body_limit
            .map(|max| max.saturating_add(STORAGE_HEADER_ALLOWANCE_BYTES));
        let mut recv = HttpResponseRecv::new(request.response_body_limit);
        let mut buffer = [0_u8; 8192];
        loop {
            set_remaining_timeout(&stream, deadline, true)?;
            let read = stream
                .read(&mut buffer)
                .map_err(|error| socket_error("response read", error))?;
            if read == 0 {
                break;
            }
            // Framed bodies can finish before the peer closes the socket.
            if recv.push(&buffer[..read], max_response_bytes)? {
                break;
            }
        }
        // Framed bodies (Content-Length / chunked) require their end marker.
        // Connection-delimited bodies complete on EOF with complete == false.
        recv.ensure_head()?;
        let framed = match recv.head.as_ref().map(|head| head.framing) {
            Some(BodyFraming::UntilClose) | None => false,
            Some(_) => true,
        };
        let complete = recv.body_is_complete()?;
        if framed && !complete {
            return Err(StorageError::backend(
                "storage emulator response body incomplete",
            ));
        }
        Ok(recv.into_response()?.0)
    }
}

fn set_remaining_timeout(
    stream: &TcpStream,
    deadline: Option<Instant>,
    read: bool,
) -> Result<(), StorageError> {
    let timeout = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
    if timeout.is_some_and(|timeout| timeout.is_zero()) {
        return Err(StorageError::backend(
            "storage emulator operation timed out",
        ));
    }
    let result = if read {
        stream.set_read_timeout(timeout)
    } else {
        stream.set_write_timeout(timeout)
    };
    result.map_err(|error| {
        StorageError::backend(format!("storage emulator timeout setup failed: {error}"))
    })
}

fn socket_error(action: &str, error: std::io::Error) -> StorageError {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    if matches!(error.kind(), TimedOut | WouldBlock) {
        StorageError::backend("storage emulator operation timed out")
    } else {
        StorageError::backend(format!("storage emulator {action} failed: {error}"))
    }
}

fn write_with_deadline(
    stream: &mut TcpStream,
    mut bytes: &[u8],
    deadline: Option<Instant>,
) -> Result<(), StorageError> {
    while !bytes.is_empty() {
        set_remaining_timeout(stream, deadline, false)?;
        let written = stream
            .write(bytes)
            .map_err(|error| socket_error("request", error))?;
        if written == 0 {
            return Err(StorageError::backend(
                "storage emulator request failed: write returned zero",
            ));
        }
        bytes = &bytes[written..];
    }
    Ok(())
}

impl StorageTransport for HttpStorageTransport {
    fn send(&self, request: &StorageRequest) -> Result<StorageResponse, Box<dyn Error>> {
        self.send_http(request).map_err(Into::into)
    }

    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }
}

/// Storage emulator backend. `T` is replaceable to make the REST contract
/// testable without requiring Firebase CLI in every unit-test environment.
pub struct StorageEmulator<T = HttpStorageTransport> {
    transport: T,
    project_id: String,
    bucket: String,
    auth_token: Option<String>,
    max_bytes_size: Option<usize>,
}

impl StorageEmulator<HttpStorageTransport> {
    /// Build a client for the local Storage emulator. The TCP endpoint is
    /// checked immediately, while the HTTP CRUD request remains lazy.
    pub fn new(host: impl AsRef<str>, project_id: impl Into<String>) -> Result<Self, StorageError> {
        let client = Self::new_unconnected(host, project_id)?;
        client.probe()?;
        Ok(client)
    }

    /// Build a client without checking that the emulator accepts TCP
    /// connections.
    ///
    /// Every setting is validated here: the host shape, the project ID, and,
    /// via [`Self::with_bucket`] / [`Self::with_auth_token`], the bucket and
    /// auth token. Validation is pure and instant, so a CLI can reject a
    /// misconfiguration before it blocks on script input. The only step that
    /// can wait on the network is [`Self::probe`], which is deliberately
    /// separate so callers can defer it until after reading their input.
    pub fn new_unconnected(
        host: impl AsRef<str>,
        project_id: impl Into<String>,
    ) -> Result<Self, StorageError> {
        let transport = HttpStorageTransport::new(host)?;
        Self::with_transport(project_id, transport)
    }

    /// Verify that the configured emulator endpoint accepts TCP connections.
    ///
    /// [`Self::new`] calls this immediately. [`Self::new_unconnected`] defers
    /// it, and a caller that defers it should call this before the first
    /// request so a missing emulator is reported as a connection failure
    /// rather than a confusing per-request error.
    pub fn probe(&self) -> Result<(), StorageError> {
        self.transport.probe()
    }

    /// Read `FIREBASE_STORAGE_EMULATOR_HOST` and a project ID. The project
    /// ID lookup intentionally supports the Firebase CLI's common variable
    /// names, with the same local-test default as Firestore.
    pub fn from_env() -> Option<Self> {
        Self::try_from_env().ok().flatten()
    }

    pub fn try_from_env() -> Result<Option<Self>, Box<dyn Error>> {
        let Some(host) = std::env::var("FIREBASE_STORAGE_EMULATOR_HOST").ok() else {
            return Ok(None);
        };
        let project_id = std::env::var("FIREBASE_PROJECT_ID")
            .or_else(|_| std::env::var("GCLOUD_PROJECT"))
            .or_else(|_| std::env::var("FIRESTORE_PROJECT_ID"))
            .unwrap_or_else(|_| "flare-test".to_string());
        let mut client = Self::new(host, project_id)?;
        if let Ok(bucket) = std::env::var("FIREBASE_STORAGE_BUCKET") {
            client = client.with_bucket(bucket)?;
        }
        if let Ok(token) = std::env::var("FIREBASE_STORAGE_AUTH_TOKEN") {
            client = client.with_auth_token(token)?;
        }
        Ok(Some(client))
    }
}

impl<T: StorageTransport> StorageEmulator<T> {
    pub fn with_transport(
        project_id: impl Into<String>,
        transport: T,
    ) -> Result<Self, StorageError> {
        let project_id = project_id.into();
        if project_id.trim().is_empty()
            || project_id.contains('/')
            || project_id
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(StorageError::backend(format!(
                "invalid storage project id: {project_id:?}"
            )));
        }
        let bucket = format!("{project_id}.appspot.com");
        Ok(Self {
            transport,
            project_id,
            bucket,
            auth_token: None,
            max_bytes_size: Some(DEFAULT_MAX_STORAGE_BODY_BYTES),
        })
    }

    pub fn new_with_transport(
        project_id: impl Into<String>,
        transport: T,
    ) -> Result<Self, StorageError> {
        Self::with_transport(project_id, transport)
    }

    pub fn from_transport(
        project_id: impl Into<String>,
        transport: T,
    ) -> Result<Self, StorageError> {
        Self::with_transport(project_id, transport)
    }

    pub fn with_max_bytes_size(mut self, max: impl Into<Option<usize>>) -> Self {
        self.set_max_bytes_size(max);
        self
    }

    pub fn set_max_bytes_size(&mut self, max: impl Into<Option<usize>>) {
        self.max_bytes_size = max.into();
    }

    pub fn max_bytes_size(&self) -> Option<usize> {
        self.max_bytes_size
    }

    /// Override the emulator bucket. Normally it is `{project_id}.appspot.com`.
    pub fn with_bucket(mut self, bucket: impl Into<String>) -> Result<Self, StorageError> {
        let bucket = bucket.into();
        if bucket.trim().is_empty()
            || bucket.contains('/')
            || bucket.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(StorageError::backend(format!(
                "invalid storage bucket: {bucket:?}"
            )));
        }
        self.bucket = bucket;
        Ok(self)
    }

    /// Supply an emulator bearer token when a rules test needs an auth
    /// identity. With no token, the request is deliberately unauthenticated
    /// and the local rules decide the result. This is not a production auth
    /// client and does not discover Firebase ID tokens.
    pub fn with_auth_token(mut self, token: impl Into<String>) -> Result<Self, StorageError> {
        let token = token.into();
        if !token.is_ascii()
            || token.trim().is_empty()
            || token != token.trim()
            || token.chars().any(|c| c.is_control())
        {
            return Err(StorageError::backend(
                "storage emulator auth token must be a non-empty header-safe string",
            ));
        }
        self.auth_token = Some(token);
        Ok(self)
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    fn object_target(&self, path: &str, media: bool) -> String {
        let mut target = format!(
            "/v0/b/{}/o/{}",
            percent_encode(&self.bucket),
            percent_encode(path)
        );
        if media {
            target.push_str("?alt=media");
        }
        target
    }

    fn upload_target(&self, path: &str) -> String {
        format!(
            "/v0/b/{}/o?uploadType=media&name={}",
            percent_encode(&self.bucket),
            percent_encode(path)
        )
    }

    fn request_headers(&self, content_type: Option<&str>) -> Vec<(String, String)> {
        let mut headers = vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("X-Goog-Upload-Protocol".to_string(), "raw".to_string()),
        ];
        if let Some(content_type) = content_type {
            headers.push(("Content-Type".to_string(), content_type.to_string()));
        }
        if let Some(token) = &self.auth_token {
            let value = if token.starts_with("Bearer ") {
                token.clone()
            } else {
                format!("Bearer {token}")
            };
            headers.push(("Authorization".to_string(), value));
        }
        headers
    }

    fn send_checked(
        &self,
        request: &StorageRequest,
        path: &str,
        op: StorageOp,
    ) -> Result<StorageResponse, Box<dyn Error>> {
        let response = self.transport.send(request)?;
        check_body_size(&response.body, request.response_body_limit)?;
        if (200..300).contains(&response.status) {
            return Ok(response);
        }
        let detail = emulator_error_detail(&response.body);
        if response.status == 404 {
            return match op {
                StorageOp::Upload => Err(StorageError::backend(format!(
                    "storage emulator upload failed with HTTP 404 (bucket {} or endpoint not found){}",
                    self.bucket,
                    append_detail(&detail),
                ))
                .into()),
                _ => Err(StorageError::not_found(path).into()),
            };
        }
        if response.status == 401 || response.status == 403 {
            return Err(StorageError::permission_denied(format!(
                "storage emulator request rejected with HTTP {}{}",
                response.status,
                append_detail(&detail),
            ))
            .into());
        }
        if response.status == 413 {
            return Err(StorageError::invalid_data(
                "storage object exceeds the emulator size limit",
            )
            .into());
        }
        if response.status == 415 {
            return Err(
                StorageError::invalid_content_type("emulator rejected content type").into(),
            );
        }
        Err(StorageError::backend(format!(
            "storage emulator request failed with HTTP {}{}",
            response.status,
            append_detail(&detail),
        ))
        .into())
    }
}

/// Transports other than `HttpStorageTransport` may ignore the limit of a
/// request.
fn check_body_size(body: &[u8], limit: Option<usize>) -> Result<(), StorageError> {
    match limit {
        Some(max) if body.len() > max => Err(StorageError::too_large(format!(
            "storage emulator response body size exceeds limit: {} (max {max})",
            body.len()
        ))),
        _ => Ok(()),
    }
}

fn is_too_large(error: &(dyn Error + 'static)) -> bool {
    error
        .downcast_ref::<StorageError>()
        .is_some_and(|error| error.kind == StorageErrorKind::TooLarge)
}

#[derive(Clone, Copy)]
enum StorageOp {
    Upload,
    Download,
    Metadata,
    Delete,
}

const EMULATOR_ERROR_DETAIL_MAX: usize = 200;

fn emulator_error_detail(body: &[u8]) -> Option<String> {
    let parsed: JsonValue = serde_json::from_slice(body).ok()?;
    let message = parsed
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(JsonValue::as_str)?;
    let mut cleaned: String = message
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.len() > EMULATOR_ERROR_DETAIL_MAX {
        let mut end = EMULATOR_ERROR_DETAIL_MAX;
        while !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned.truncate(end);
        cleaned.push('…');
    }
    Some(cleaned)
}

fn append_detail(detail: &Option<String>) -> String {
    detail
        .as_deref()
        .map(|d| format!(": {d}"))
        .unwrap_or_default()
}

impl<T: StorageTransport> Storage for StorageEmulator<T> {
    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.transport.set_timeout(timeout);
    }

    fn set_max_bytes_size(&mut self, max_bytes_size: Option<usize>) {
        self.set_max_bytes_size(max_bytes_size);
    }

    fn supports_backend_timeout(&self) -> bool {
        false
    }

    fn upload(
        &mut self,
        path: &StorageObjectPath,
        data: &[u8],
        content_type: &str,
    ) -> Result<StorageMetadata, Box<dyn Error>> {
        validate_content_type(content_type)?;
        let request = StorageRequest {
            method: "POST".to_string(),
            target: self.upload_target(path),
            headers: self.request_headers(Some(content_type)),
            body: data.to_vec(),
            response_body_limit: Some(DEFAULT_MAX_STORAGE_METADATA_BYTES),
        };
        let response = self.send_checked(&request, path, StorageOp::Upload)?;
        parse_metadata(
            &response.body,
            path,
            &self.bucket,
            Some(data.len() as u64),
            Some(content_type),
        )
    }

    fn download(&self, path: &StorageObjectPath) -> Result<Vec<u8>, Box<dyn Error>> {
        let request = StorageRequest {
            method: "GET".to_string(),
            target: self.object_target(path, true),
            headers: self.request_headers(None),
            body: vec![],
            // Leaves room for an error message longer than the largest object.
            response_body_limit: self
                .max_bytes_size
                .map(|max| max.max(DEFAULT_MAX_STORAGE_METADATA_BYTES)),
        };
        self.send_checked(&request, path, StorageOp::Download)
            .and_then(|response| {
                check_body_size(&response.body, self.max_bytes_size)?;
                Ok(response.body)
            })
            .map_err(|error| match self.max_bytes_size {
                Some(max) if is_too_large(&*error) => {
                    BudgetError::exceeded("bytes size", max).into()
                }
                _ => error,
            })
    }

    fn metadata(&self, path: &StorageObjectPath) -> Result<StorageMetadata, Box<dyn Error>> {
        let request = StorageRequest {
            method: "GET".to_string(),
            target: self.object_target(path, false),
            headers: self.request_headers(None),
            body: vec![],
            response_body_limit: Some(DEFAULT_MAX_STORAGE_METADATA_BYTES),
        };
        let response = self.send_checked(&request, path, StorageOp::Metadata)?;
        parse_metadata(&response.body, path, &self.bucket, None, None)
    }

    fn delete(&mut self, path: &StorageObjectPath) -> Result<(), Box<dyn Error>> {
        let request = StorageRequest {
            method: "DELETE".to_string(),
            target: self.object_target(path, false),
            headers: self.request_headers(None),
            body: vec![],
            response_body_limit: Some(DEFAULT_MAX_STORAGE_METADATA_BYTES),
        };
        self.send_checked(&request, path, StorageOp::Delete)?;
        Ok(())
    }
}

fn parse_metadata(
    body: &[u8],
    path: &str,
    bucket: &str,
    expected_size: Option<u64>,
    expected_content_type: Option<&str>,
) -> Result<StorageMetadata, Box<dyn Error>> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(StorageError::invalid_metadata(
            "invalid storage metadata: response body is empty",
        )
        .into());
    }
    let json: JsonValue = serde_json::from_slice(body).map_err(|e| {
        StorageError::invalid_metadata(format!("invalid storage metadata JSON: {e}"))
    })?;
    let Some(object) = json.as_object() else {
        return Err(StorageError::invalid_metadata(
            "invalid storage metadata: expected a JSON object",
        )
        .into());
    };
    for required in ["name", "contentType", "size"] {
        if object.get(required).is_none() || object.get(required) == Some(&JsonValue::Null) {
            return Err(StorageError::invalid_metadata(format!(
                "invalid storage metadata: missing field {required}"
            ))
            .into());
        }
    }

    let name =
        optional_json_string(object.get("name"), "name")?.unwrap_or_else(|| path.to_string());
    if name != path {
        return Err(StorageError::invalid_metadata(format!(
            "storage metadata name mismatch: requested {path}, got {name}"
        ))
        .into());
    }
    let content_type = optional_json_string(object.get("contentType"), "contentType")?
        .or_else(|| expected_content_type.map(str::to_string))
        .unwrap_or_else(|| "application/octet-stream".to_string());
    if let Some(expected) = expected_content_type {
        if content_type != expected {
            return Err(StorageError::invalid_metadata(format!(
                "storage content type mismatch for {path}: expected {expected}, got {content_type}"
            ))
            .into());
        }
    }
    let size = match object.get("size") {
        Some(value) => parse_size(value, "size")?,
        None => expected_size.unwrap_or(0),
    };
    if size > i64::MAX as u64 {
        return Err(StorageError::invalid_metadata(format!(
            "storage metadata size for {path} exceeds the script Int range"
        ))
        .into());
    }
    if let Some(expected) = expected_size {
        if size != expected {
            return Err(StorageError::invalid_metadata(format!(
                "storage metadata size mismatch for {path}: expected {expected}, got {size}"
            ))
            .into());
        }
    }
    let generation = optional_json_string(object.get("generation"), "generation")?
        .unwrap_or_else(|| "0".to_string());
    let metageneration = optional_json_string(object.get("metageneration"), "metageneration")?
        .unwrap_or_else(|| "1".to_string());
    let custom_metadata = match object.get("metadata") {
        None | Some(JsonValue::Null) => BTreeMap::new(),
        Some(JsonValue::Object(values)) => {
            let mut out = BTreeMap::new();
            for (key, value) in values {
                let value =
                    optional_json_string(Some(value), "metadata value")?.ok_or_else(|| {
                        StorageError::invalid_metadata(format!(
                            "invalid storage metadata value for {key:?}"
                        ))
                    })?;
                out.insert(key.clone(), value);
            }
            out
        }
        Some(_) => {
            return Err(StorageError::invalid_metadata(
                "invalid storage metadata: metadata must be an object",
            )
            .into())
        }
    };
    Ok(StorageMetadata {
        name,
        bucket: optional_json_string(object.get("bucket"), "bucket")?
            .unwrap_or_else(|| bucket.to_string()),
        content_type,
        size,
        generation,
        metageneration,
        time_created: optional_json_string(object.get("timeCreated"), "timeCreated")?,
        updated: optional_json_string(object.get("updated"), "updated")?,
        md5_hash: optional_json_string(object.get("md5Hash"), "md5Hash")?,
        crc32c: optional_json_string(object.get("crc32c"), "crc32c")?,
        etag: optional_json_string(object.get("etag"), "etag")?,
        cache_control: optional_json_string(object.get("cacheControl"), "cacheControl")?,
        content_disposition: optional_json_string(
            object.get("contentDisposition"),
            "contentDisposition",
        )?,
        metadata: custom_metadata,
    })
}

fn parse_size(value: &JsonValue, field: &str) -> Result<u64, Box<dyn Error>> {
    match value {
        JsonValue::Number(number) => number.as_u64().ok_or_else(|| {
            StorageError::invalid_metadata(format!(
                "invalid storage metadata {field}: expected a non-negative integer"
            ))
            .into()
        }),
        JsonValue::String(text) => text.parse::<u64>().map_err(|e| {
            StorageError::invalid_metadata(format!("invalid storage metadata {field}: {e}")).into()
        }),
        _ => Err(StorageError::invalid_metadata(format!(
            "invalid storage metadata {field}: expected a number"
        ))
        .into()),
    }
}

fn optional_json_string(
    value: Option<&JsonValue>,
    field: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(value)) => Ok(Some(value.clone())),
        Some(JsonValue::Number(value)) => Ok(Some(value.to_string())),
        Some(_) => Err(StorageError::invalid_metadata(format!(
            "invalid storage metadata {field}: expected string"
        ))
        .into()),
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFraming {
    ContentLength(usize),
    Chunked,
    UntilClose,
}

#[derive(Debug, Clone)]
struct ParsedResponseHead {
    status: u16,
    headers: Vec<(String, String)>,
    body_start: usize,
    framing: BodyFraming,
}

/// Cursor of [`ChunkedBodyScan`]. Offsets are relative to the response body.
#[derive(Debug, Clone, Copy)]
enum ChunkScanState {
    /// Looking for the CRLF that terminates the next chunk-size line.
    SizeLine { start: usize, search_from: usize },
    /// Size line parsed; waiting for `size` data bytes and the CRLF after them.
    Data { position: usize, size: usize },
    /// The zero-size terminal chunk was scanned.
    Complete,
}

/// Incremental chunked-body scanner. The cursor lives in the receive state so a
/// read only examines bytes appended since the previous call, which keeps
/// completeness checks linear in the response size.
#[derive(Debug)]
struct ChunkedBodyScan {
    state: ChunkScanState,
    /// Decoded bytes from chunks whose terminator has been validated.
    decoded_len: usize,
    max_body_bytes: Option<usize>,
    /// Populated only when the caller also wants the decoded body.
    output: Option<Vec<u8>>,
}

impl ChunkedBodyScan {
    fn new(max_body_bytes: Option<usize>) -> Self {
        Self {
            state: ChunkScanState::SizeLine {
                start: 0,
                search_from: 0,
            },
            decoded_len: 0,
            max_body_bytes,
            output: None,
        }
    }

    fn decoding(max_body_bytes: Option<usize>) -> Self {
        Self {
            output: Some(Vec::new()),
            ..Self::new(max_body_bytes)
        }
    }

    fn into_body(self) -> Vec<u8> {
        self.output.unwrap_or_default()
    }

    /// Advance the scan over `body` and report whether the terminal chunk has
    /// been reached. A read that ends inside framing is not an error: the
    /// cursor is kept so the next call resumes where this one stopped.
    fn scan(&mut self, body: &[u8]) -> Result<bool, StorageError> {
        loop {
            match self.state {
                ChunkScanState::Complete => return Ok(true),
                ChunkScanState::SizeLine { start, search_from } => {
                    // Re-check a trailing `\r` once the following byte arrives.
                    let from = search_from.max(start).min(body.len());
                    let Some(offset) = find_bytes(&body[from..], b"\r\n") else {
                        self.state = ChunkScanState::SizeLine {
                            start,
                            search_from: body.len().saturating_sub(1).max(start),
                        };
                        return Ok(false);
                    };
                    let line_end = from + offset;
                    let line = std::str::from_utf8(&body[start..line_end]).map_err(|e| {
                        StorageError::backend(format!("invalid storage emulator chunk header: {e}"))
                    })?;
                    let size_text = line.split(';').next().unwrap_or("").trim();
                    let size = usize::from_str_radix(size_text, 16).map_err(|e| {
                        StorageError::backend(format!("invalid storage emulator chunk size: {e}"))
                    })?;
                    if let Some(max) = self.max_body_bytes {
                        if self.decoded_len.saturating_add(size) > max {
                            return Err(StorageError::too_large(format!(
                                "storage emulator chunked response size exceeds limit (max {max} bytes)"
                            )));
                        }
                    }
                    if size == 0 {
                        self.state = ChunkScanState::Complete;
                        return Ok(true);
                    }
                    self.state = ChunkScanState::Data {
                        position: line_end + 2,
                        size,
                    };
                }
                ChunkScanState::Data { position, size } => {
                    if body.len().saturating_sub(position) < size {
                        return Ok(false);
                    }
                    let data_end = position + size;
                    let terminator = &body[data_end..];
                    if terminator.len() >= 2 {
                        if &terminator[..2] != b"\r\n" {
                            return Err(StorageError::backend(
                                "invalid storage emulator chunk terminator",
                            ));
                        }
                    } else if terminator.first().is_some_and(|byte| *byte != b'\r') {
                        return Err(StorageError::backend(
                            "invalid storage emulator chunk terminator",
                        ));
                    } else {
                        return Ok(false);
                    }
                    if let Some(output) = &mut self.output {
                        output.extend_from_slice(&body[position..data_end]);
                    }
                    self.decoded_len = self.decoded_len.saturating_add(size);
                    let next = data_end + 2;
                    self.state = ChunkScanState::SizeLine {
                        start: next,
                        search_from: next,
                    };
                }
            }
        }
    }
}

/// Incremental HTTP response receiver. Parses headers once and tracks framing
/// progress so each read does not copy the cumulative body.
#[derive(Debug)]
struct HttpResponseRecv {
    raw: Vec<u8>,
    head: Option<ParsedResponseHead>,
    max_body_bytes: Option<usize>,
    /// Cursor for chunked framing so completeness checks resume, not rescan.
    chunked: Option<ChunkedBodyScan>,
}

impl HttpResponseRecv {
    fn new(max_body_bytes: Option<usize>) -> Self {
        Self {
            raw: Vec::new(),
            head: None,
            max_body_bytes,
            chunked: None,
        }
    }

    /// Append a read chunk. Returns `true` when a framed body is complete.
    fn push(
        &mut self,
        chunk: &[u8],
        max_response_bytes: Option<usize>,
    ) -> Result<bool, StorageError> {
        if let Some(max_response_bytes) = max_response_bytes {
            if self.raw.len().saturating_add(chunk.len()) > max_response_bytes {
                return Err(StorageError::too_large(format!(
                    "storage emulator response size limit exceeded (max {max_response_bytes} bytes)",
                )));
            }
        }
        self.raw.extend_from_slice(chunk);
        self.ensure_head()?;
        self.body_is_complete()
    }

    fn ensure_head(&mut self) -> Result<(), StorageError> {
        if self.head.is_some() {
            return Ok(());
        }
        match parse_response_head(&self.raw, self.max_body_bytes) {
            Ok(head) => {
                self.head = Some(head);
                Ok(())
            }
            Err(error) => {
                if find_bytes(&self.raw, b"\r\n\r\n").is_none() {
                    if self.raw.len() > STORAGE_HEADER_ALLOWANCE_BYTES {
                        return Err(StorageError::backend(
                            "storage emulator response headers exceeded size limit",
                        ));
                    }
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    fn body_is_complete(&mut self) -> Result<bool, StorageError> {
        let Some(head) = self.head.as_ref() else {
            return Ok(false);
        };
        let body_start = head.body_start;
        let framing = head.framing;
        match framing {
            BodyFraming::ContentLength(length) => {
                Ok(self.raw.len().saturating_sub(body_start) >= length)
            }
            BodyFraming::Chunked => {
                let max_body_bytes = self.max_body_bytes;
                let scan = self
                    .chunked
                    .get_or_insert_with(|| ChunkedBodyScan::new(max_body_bytes));
                scan.scan(&self.raw[body_start..])
            }
            BodyFraming::UntilClose => {
                let body = &self.raw[body_start..];
                if let Some(max) = self.max_body_bytes {
                    if body.len() > max {
                        return Err(StorageError::too_large(format!(
                            "storage emulator response body size exceeds limit: {} (max {max})",
                            body.len()
                        )));
                    }
                }
                Ok(false)
            }
        }
    }

    fn into_response(mut self) -> Result<(StorageResponse, usize), StorageError> {
        self.ensure_head()?;
        let head = self.head.take().ok_or_else(|| {
            StorageError::backend(
                "invalid storage emulator response: missing HTTP header terminator",
            )
        })?;
        let body = &self.raw[head.body_start..];
        let (materialized, _complete) = materialize_body(body, head.framing, self.max_body_bytes)?;
        let body_bytes_copied = materialized.len();
        Ok((
            StorageResponse {
                status: head.status,
                headers: head.headers,
                body: materialized,
            },
            body_bytes_copied,
        ))
    }
}

fn parse_response_head(
    raw: &[u8],
    max_body_bytes: Option<usize>,
) -> Result<ParsedResponseHead, StorageError> {
    let Some(header_end) = find_bytes(raw, b"\r\n\r\n") else {
        return Err(StorageError::backend(
            "invalid storage emulator response: missing HTTP header terminator",
        ));
    };
    if header_end > STORAGE_HEADER_ALLOWANCE_BYTES {
        return Err(StorageError::backend(
            "storage emulator response headers exceeded size limit",
        ));
    }
    let header_text = std::str::from_utf8(&raw[..header_end]).map_err(|e| {
        StorageError::backend(format!("invalid storage emulator response headers: {e}"))
    })?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut status_parts = status_line.splitn(3, ' ');
    let version = status_parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(StorageError::backend(format!(
            "invalid storage emulator response status line: {status_line:?}"
        )));
    }
    let status = status_parts
        .next()
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| {
            StorageError::backend(format!(
                "invalid storage emulator response status line: {status_line:?}"
            ))
        })?;
    let mut headers = vec![];
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(StorageError::backend(format!(
                "invalid storage emulator response header: {line:?}"
            )));
        };
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    let framing = body_framing_from_headers(&headers, max_body_bytes)?;
    Ok(ParsedResponseHead {
        status,
        headers,
        body_start: header_end + 4,
        framing,
    })
}

fn body_framing_from_headers(
    headers: &[(String, String)],
    max_body_bytes: Option<usize>,
) -> Result<BodyFraming, StorageError> {
    // Transfer-coding names are case-insensitive RFC 9110 tokens. Only a
    // single `chunked` coding is supported by this dependency-free client;
    // other or stacked codings must fail explicitly rather than letting
    // framing bytes leak into the downloaded body.
    let mut codings = Vec::new();
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        for coding in value.split(',') {
            let coding = coding.trim();
            if coding.is_empty() {
                return Err(StorageError::backend(
                    "invalid storage emulator Transfer-Encoding header: empty coding",
                ));
            }
            codings.push(coding);
        }
    }
    if !codings.is_empty() {
        if codings.len() == 1 && codings[0].eq_ignore_ascii_case("chunked") {
            return Ok(BodyFraming::Chunked);
        }
        return Err(StorageError::backend(format!(
            "unsupported storage emulator Transfer-Encoding: {}",
            codings.join(", ")
        )));
    }
    let mut lengths = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    let Some((_, length)) = lengths.next() else {
        return Ok(BodyFraming::UntilClose);
    };
    if lengths.next().is_some() {
        return Err(StorageError::backend(
            "storage emulator response has more than one Content-Length header",
        ));
    }
    let length = length.parse::<usize>().map_err(|e| {
        StorageError::backend(format!(
            "invalid storage emulator Content-Length header: {e}"
        ))
    })?;
    if let Some(max) = max_body_bytes {
        if length > max {
            return Err(StorageError::too_large(format!(
                "storage emulator response Content-Length exceeds limit: {length} (max {max})"
            )));
        }
    }
    Ok(BodyFraming::ContentLength(length))
}

fn materialize_body(
    body: &[u8],
    framing: BodyFraming,
    max_body_bytes: Option<usize>,
) -> Result<(Vec<u8>, bool), StorageError> {
    match framing {
        BodyFraming::ContentLength(length) => {
            if body.len() < length {
                return Ok((Vec::new(), false));
            }
            Ok((body[..length].to_vec(), true))
        }
        BodyFraming::Chunked => decode_chunked_body(body, max_body_bytes),
        BodyFraming::UntilClose => {
            if let Some(max) = max_body_bytes {
                if body.len() > max {
                    return Err(StorageError::too_large(format!(
                        "storage emulator response body size exceeds limit: {} (max {max})",
                        body.len()
                    )));
                }
            }
            Ok((body.to_vec(), false))
        }
    }
}

pub fn parse_http_response(raw: &[u8]) -> Result<(StorageResponse, bool), StorageError> {
    parse_http_response_with_limit(raw, Some(DEFAULT_MAX_STORAGE_BODY_BYTES))
}

pub fn parse_http_response_with_limit(
    raw: &[u8],
    max_body_bytes: impl Into<Option<usize>>,
) -> Result<(StorageResponse, bool), StorageError> {
    let max_body_bytes = max_body_bytes.into();
    let head = parse_response_head(raw, max_body_bytes)?;
    let body = &raw[head.body_start..];
    let (materialized, complete) = materialize_body(body, head.framing, max_body_bytes)?;
    Ok((
        StorageResponse {
            status: head.status,
            headers: head.headers,
            body: materialized,
        },
        complete,
    ))
}

fn decode_chunked_body(
    body: &[u8],
    max_body_bytes: Option<usize>,
) -> Result<(Vec<u8>, bool), StorageError> {
    let mut scan = ChunkedBodyScan::decoding(max_body_bytes);
    let complete = scan.scan(body)?;
    Ok((scan.into_body(), complete))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    fn at(path: &str) -> StorageObjectPath {
        path.parse().unwrap()
    }

    struct FakeTransport {
        requests: RefCell<Vec<StorageRequest>>,
        responses: RefCell<Vec<StorageResponse>>,
    }

    impl FakeTransport {
        fn new(responses: Vec<StorageResponse>) -> Self {
            Self {
                requests: RefCell::new(vec![]),
                responses: RefCell::new(responses),
            }
        }
    }

    impl StorageTransport for FakeTransport {
        fn send(&self, request: &StorageRequest) -> Result<StorageResponse, Box<dyn Error>> {
            self.requests.borrow_mut().push(request.clone());
            let mut responses = self.responses.borrow_mut();
            if responses.is_empty() {
                return Err("fake transport ran out of responses".into());
            }
            Ok(responses.remove(0))
        }
    }

    fn metadata_body() -> Vec<u8> {
        br#"{"name":"avatars/a.png","bucket":"p.appspot.com","contentType":"image/png","size":3,"generation":"7","metageneration":"1"}"#.to_vec()
    }

    #[test]
    fn new_fails_fast_without_emulator() {
        let result = StorageEmulator::new("127.0.0.1:9", "p");
        assert!(result.is_err());
    }

    #[test]
    fn unconnected_construction_validates_without_probing() {
        // `new_unconnected` is the deferred-probe half of `new`: it must
        // accept a syntactically valid endpoint even when nothing is
        // listening, so a CLI can reject configuration errors before it blocks
        // on input.
        let storage = StorageEmulator::new_unconnected("127.0.0.1:9", "p").unwrap();
        assert!(storage.probe().is_err());
        assert!(StorageEmulator::new_unconnected("127.0.0.1:9", "bad/project").is_err());
        assert!(storage.with_bucket("bad/bucket").is_err());
    }

    #[test]
    fn fake_transport_preserves_binary_and_builds_crud_requests() {
        let transport = FakeTransport::new(vec![
            StorageResponse::new(200, metadata_body()),
            StorageResponse::new(200, vec![0x00, 0xff, 0x80]),
            StorageResponse::new(200, metadata_body()),
            StorageResponse::new(204, vec![]),
        ]);
        let mut emulator = StorageEmulator::with_transport("p", transport).unwrap();
        let data = [0x00, 0xff, 0x80];
        let metadata = emulator
            .upload(&at("avatars/a.png"), &data, "image/png")
            .unwrap();
        assert_eq!(metadata.size, 3);
        assert_eq!(emulator.download(&at("avatars/a.png")).unwrap(), data);
        assert_eq!(
            emulator.metadata(&at("avatars/a.png")).unwrap().generation,
            "7"
        );
        emulator.delete(&at("avatars/a.png")).unwrap();
        let requests = emulator.transport().requests.borrow();
        assert_eq!(requests[0].method, "POST");
        assert!(requests[0].target.contains("uploadType=media"));
        assert!(requests[0].target.contains("name=avatars%2Fa.png"));
        assert_eq!(requests[0].body, data);
        assert_eq!(requests[0].header("Content-Type"), Some("image/png"));
        assert_eq!(requests[1].method, "GET");
        assert!(requests[1].target.ends_with("?alt=media"));
        assert_eq!(requests[2].method, "GET");
        assert!(!requests[2].target.contains("alt=media"));
        assert_eq!(requests[3].method, "DELETE");
    }

    #[test]
    fn auth_header_is_only_sent_when_explicitly_configured() {
        let transport = FakeTransport::new(vec![StorageResponse::new(200, metadata_body())]);
        let mut emulator = StorageEmulator::with_transport("p", transport)
            .unwrap()
            .with_auth_token("owner")
            .unwrap();
        emulator
            .upload(&at("avatars/a.png"), &[0, 1, 2], "image/png")
            .unwrap();
        assert_eq!(
            emulator.transport().requests.borrow()[0].header("Authorization"),
            Some("Bearer owner")
        );
    }

    #[test]
    fn http_404_is_a_storage_not_found_error() {
        let transport = FakeTransport::new(vec![StorageResponse::new(404, b"missing")]);
        let emulator = StorageEmulator::with_transport("p", transport).unwrap();
        let err = emulator.download(&at("missing")).unwrap_err();
        assert!(
            format!("{err}").contains("storage object not found"),
            "{err}"
        );
    }

    #[test]
    fn http_error_bodies_are_not_exposed() {
        let transport = FakeTransport::new(vec![StorageResponse::new(500, "private-token")]);
        let emulator = StorageEmulator::with_transport("p", transport).unwrap();
        let err = emulator.download(&at("object")).unwrap_err().to_string();
        assert!(err.contains("HTTP 500"), "{err}");
        assert!(!err.contains("private-token"), "{err}");
    }

    #[test]
    fn upload_404_reports_bucket_or_endpoint_not_object_missing() {
        let transport = FakeTransport::new(vec![StorageResponse::new(404, b"")]);
        let mut emulator = StorageEmulator::with_transport("missing-project", transport).unwrap();
        let err = emulator
            .upload(&at("x/y"), &[1], "application/octet-stream")
            .unwrap_err();
        let storage = err.downcast_ref::<StorageError>().expect("storage error");
        assert_eq!(storage.kind, StorageErrorKind::Backend);
        let text = err.to_string();
        assert!(text.contains("HTTP 404"), "{text}");
        assert!(text.contains("bucket"), "{text}");
        assert!(text.contains("missing-project.appspot.com"), "{text}");
        assert!(!text.contains("storage object not found"), "{text}");
    }

    #[test]
    fn upload_401_and_403_become_permission_denied_with_server_message() {
        for status in [401_u16, 403] {
            let body =
                br#"{"error":{"code":403,"message":"Permission denied. No WRITE permission."}}"#
                    .to_vec();
            let transport = FakeTransport::new(vec![StorageResponse::new(status, body)]);
            let mut emulator = StorageEmulator::with_transport("p", transport).unwrap();
            let err = emulator
                .upload(&at("x/y"), &[1], "application/octet-stream")
                .unwrap_err();
            let storage = err.downcast_ref::<StorageError>().expect("storage error");
            assert_eq!(storage.kind, StorageErrorKind::PermissionDenied);
            let text = err.to_string();
            assert!(text.contains(&format!("HTTP {status}")), "{text}");
            assert!(text.contains("Permission denied"), "{text}");
        }
    }

    #[test]
    fn server_error_message_strips_control_characters_and_truncates() {
        let long_message = "x".repeat(400);
        let body =
            format!(r#"{{"error":{{"code":400,"message":"line1\nline2\t{long_message}"}}}}"#,);
        let transport =
            FakeTransport::new(vec![StorageResponse::new(400, body.as_bytes().to_vec())]);
        let emulator = StorageEmulator::with_transport("p", transport).unwrap();
        let text = emulator.download(&at("file")).unwrap_err().to_string();
        assert!(text.contains("HTTP 400"), "{text}");
        assert!(!text.contains('\n'), "{text}");
        assert!(!text.contains('\t'), "{text}");
        assert!(text.ends_with('…'), "{text}");
    }

    #[test]
    fn authorization_token_never_leaks_into_any_error() {
        let secret = "hunter2-token-abcdefghij";
        for status in [401_u16, 403, 404, 500] {
            let body = br#"{"error":{"code":403,"message":"policy denied"}}"#.to_vec();
            let transport = FakeTransport::new(vec![StorageResponse::new(status, body)]);
            let mut emulator = StorageEmulator::with_transport("p", transport)
                .unwrap()
                .with_auth_token(secret)
                .unwrap();
            let err = emulator
                .upload(&at("x/y"), &[1], "application/octet-stream")
                .unwrap_err()
                .to_string();
            assert!(!err.contains(secret), "status {status}: {err}");
            assert!(!err.contains("Bearer"), "status {status}: {err}");
        }
    }

    #[test]
    fn incremental_response_uses_one_operation_deadline() {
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
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\na")
                .unwrap();
            std::thread::sleep(Duration::from_millis(20));
            let _ = stream.write_all(b"b");
            std::thread::sleep(Duration::from_millis(20));
            let _ = stream.write_all(b"b");
        });
        let mut transport = HttpStorageTransport::new(address.to_string()).unwrap();
        transport.set_timeout(Some(Duration::from_millis(30)));
        let error = transport
            .send(&StorageRequest::new("GET", "/object", vec![]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("timed out"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn metadata_size_and_name_mismatches_are_rejected() {
        let transport = FakeTransport::new(vec![StorageResponse::new(
            200,
            br#"{"name":"wrong","size":99,"contentType":"image/png"}"#,
        )]);
        let mut emulator = StorageEmulator::with_transport("p", transport).unwrap();
        let err = emulator
            .upload(&at("avatars/a.png"), &[0, 1, 2], "image/png")
            .unwrap_err();
        assert!(format!("{err}").contains("metadata name mismatch"), "{err}");
    }

    #[test]
    fn metadata_size_mismatch_is_rejected() {
        let transport = FakeTransport::new(vec![StorageResponse::new(
            200,
            br#"{"name":"avatars/a.png","contentType":"image/png","size":99}"#,
        )]);
        let mut emulator = StorageEmulator::with_transport("p", transport).unwrap();
        let err = emulator
            .upload(&at("avatars/a.png"), &[0, 1, 2], "image/png")
            .unwrap_err();
        assert!(format!("{err}").contains("size mismatch"), "{err}");
    }

    #[test]
    fn percent_encoding_preserves_unicode_and_slash_separation() {
        assert_eq!(percent_encode("a/b c"), "a%2Fb%20c");
        assert_eq!(percent_encode("é"), "%C3%A9");
    }

    #[test]
    fn parse_http_response_rejects_massive_content_length() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\n";
        let err = parse_http_response_with_limit(raw, 1024)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Content-Length exceeds limit"), "{err}");
    }

    #[test]
    fn parse_http_response_rejects_chunked_size_exceeding_limit() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n100\r\n";
        let err = parse_http_response_with_limit(raw, 50)
            .unwrap_err()
            .to_string();
        assert!(err.contains("chunked response size exceeds limit"), "{err}");
    }

    #[test]
    fn parse_http_response_rejects_unbounded_body_without_content_length() {
        let raw = b"HTTP/1.1 200 OK\r\n\r\n12345678901234567890";
        let err = parse_http_response_with_limit(raw, 10)
            .unwrap_err()
            .to_string();
        assert!(err.contains("response body size exceeds limit"), "{err}");
    }

    #[test]
    fn parse_http_response_handles_chunked_transfer_coding_case_insensitively() {
        for value in ["chunked", "Chunked", "CHUNKED", " chunked "] {
            let raw = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: {value}\r\nConnection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\n"
            );
            let (response, complete) =
                parse_http_response_with_limit(raw.as_bytes(), 1024).unwrap();
            assert!(complete, "Transfer-Encoding: {value} must be complete");
            assert_eq!(
                response.body,
                b"abc".to_vec(),
                "Transfer-Encoding: {value} must decode chunk framing"
            );
        }

        for value in ["gzip", "notchunked", "gzip, chunked", "chunked, gzip", ""] {
            let raw = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: {value}\r\nConnection: close\r\n\r\nabc"
            );
            let err = parse_http_response_with_limit(raw.as_bytes(), 1024)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("Transfer-Encoding"),
                "unsupported/invalid coding {value:?} must not return raw framing as body: {err}"
            );
        }
    }

    #[test]
    fn http_transport_decodes_mixed_case_chunked_transfer_encoding() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
                )
                .unwrap();
        });
        let transport = HttpStorageTransport::new(address.to_string()).unwrap();
        let response = transport
            .send(&StorageRequest::new("GET", "/object", vec![]))
            .unwrap();
        assert_eq!(response.body, b"abc");
        server.join().unwrap();
    }

    #[test]
    fn parse_http_response_treats_chunk_framing_boundaries_as_incomplete() {
        // A read that ends right after chunk data, before its CRLF, is a valid
        // partial read rather than a protocol error (issue #322).
        let partial = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc";
        let (response, complete) = parse_http_response_with_limit(partial, 1024).unwrap();
        assert!(!complete);
        assert_eq!(response.status, 200);

        // Every framing boundary: size line, chunk data, and each CRLF.
        for tail in [
            &b"3"[..],
            &b"3\r"[..],
            &b"3\r\nab"[..],
            &b"3\r\nabc"[..],
            &b"3\r\nabc\r"[..],
            &b"3\r\nabc\r\n3"[..],
            &b"3\r\nabc\r\n3\r"[..],
            &b"3\r\nabc\r\n3\r\nde"[..],
        ] {
            let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            raw.extend_from_slice(tail);
            let (_, complete) = parse_http_response_with_limit(&raw, 1024)
                .unwrap_or_else(|error| panic!("tail {tail:?} must be incomplete: {error}"));
            assert!(!complete, "tail {tail:?} must be incomplete");
        }
    }

    #[test]
    fn parse_http_response_never_errors_on_chunked_prefixes() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n";
        let body_start = find_bytes(raw, b"\r\n\r\n").unwrap() + 4;
        let terminal_end = body_start + b"3\r\nabc\r\n3\r\ndef\r\n0\r\n".len();
        for end in body_start..=raw.len() {
            let (_, complete) = parse_http_response_with_limit(&raw[..end], 1024)
                .unwrap_or_else(|error| panic!("prefix ending at {end} failed: {error}"));
            assert_eq!(complete, end >= terminal_end, "prefix ending at {end}");
        }
        let (response, complete) = parse_http_response_with_limit(raw, 1024).unwrap();
        assert!(complete);
        assert_eq!(response.body, b"abcdef");
    }

    #[test]
    fn malformed_chunk_framing_still_reports_protocol_errors() {
        let bad_size = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nnot-hex\r\n";
        let error = parse_http_response_with_limit(bad_size, 1024)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("invalid storage emulator chunk size"),
            "{error}"
        );

        // With both terminator bytes present, a non-CRLF terminator stays a
        // protocol error instead of being retried forever.
        let bad_terminator = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXX";
        let error = parse_http_response_with_limit(bad_terminator, 1024)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("invalid storage emulator chunk terminator"),
            "{error}"
        );

        // The incremental receive path reports the same error.
        let mut recv = HttpResponseRecv::new(Some(1024));
        let error = recv.push(bad_terminator, None).unwrap_err().to_string();
        assert!(
            error.contains("invalid storage emulator chunk terminator"),
            "{error}"
        );
    }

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

    #[test]
    fn http_transport_rejects_truncated_content_length_body() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhi")
                .unwrap();
        });
        let transport = HttpStorageTransport::new(address.to_string()).unwrap();
        let err = transport
            .send(&StorageRequest::new("GET", "/object", vec![]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("response body incomplete"), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn http_transport_rejects_truncated_chunked_body() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n",
                )
                .unwrap();
        });
        let transport = HttpStorageTransport::new(address.to_string()).unwrap();
        let err = transport
            .send(&StorageRequest::new("GET", "/object", vec![]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("response body incomplete"), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn http_transport_accepts_connection_delimited_body_across_split_reads() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nab")
                .unwrap();
            std::thread::sleep(Duration::from_millis(5));
            stream.write_all(b"cdef").unwrap();
        });
        let transport = HttpStorageTransport::new(address.to_string()).unwrap();
        let response = transport
            .send(&StorageRequest::new("GET", "/object", vec![]))
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"abcdef");
        server.join().unwrap();
    }

    #[test]
    fn http_transport_reassembles_split_content_length_reads() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nab")
                .unwrap();
            std::thread::sleep(Duration::from_millis(5));
            stream.write_all(b"cd").unwrap();
            std::thread::sleep(Duration::from_millis(5));
            stream.write_all(b"ef").unwrap();
        });
        let transport = HttpStorageTransport::new(address.to_string()).unwrap();
        let response = transport
            .send(&StorageRequest::new("GET", "/object", vec![]))
            .unwrap();
        assert_eq!(response.body, b"abcdef");
        server.join().unwrap();
    }

    #[test]
    fn http_transport_reassembles_split_chunked_reads() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n",
                )
                .unwrap();
            std::thread::sleep(Duration::from_millis(5));
            stream.write_all(b"3\r\ndef\r\n0\r\n\r\n").unwrap();
        });
        let transport = HttpStorageTransport::new(address.to_string()).unwrap();
        let response = transport
            .send(&StorageRequest::new("GET", "/object", vec![]))
            .unwrap();
        assert_eq!(response.body, b"abcdef");
        server.join().unwrap();
    }

    #[test]
    fn http_transport_accepts_chunk_data_split_before_terminator() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            // Stop right after chunk data, before its CRLF terminator.
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc",
                )
                .unwrap();
            std::thread::sleep(Duration::from_millis(5));
            stream.write_all(b"\r\n3\r\ndef\r\n0\r\n\r\n").unwrap();
        });
        let transport = HttpStorageTransport::new(address.to_string()).unwrap();
        let response = transport
            .send(&StorageRequest::new("GET", "/object", vec![]))
            .unwrap();
        assert_eq!(response.body, b"abcdef");
        server.join().unwrap();
    }

    #[test]
    fn http_transport_aborts_immediately_on_content_length_exceeding_limit() {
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
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            // Keep connection open without writing more bytes; client must fail immediately
            std::thread::sleep(Duration::from_millis(50));
        });

        let mut transport = HttpStorageTransport::new(address.to_string()).unwrap();
        transport.set_timeout(Some(Duration::from_secs(5)));
        let mut request = StorageRequest::new("GET", "/test", vec![]);
        request.response_body_limit = Some(1024);
        let err = transport.send(&request).unwrap_err().to_string();
        assert!(err.contains("Content-Length exceeds limit"), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn http_transport_aborts_when_a_body_without_a_length_exceeds_the_limit() {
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
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .unwrap();
            let _ = stream.write_all(&[b'x'; 200]);
        });

        let transport = HttpStorageTransport::new(address.to_string()).unwrap();
        let mut request = StorageRequest::new("GET", "/test", vec![]);
        request.response_body_limit = Some(50);
        let err = transport.send(&request).unwrap_err().to_string();
        assert!(err.contains("response body size exceeds limit"), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn upload_within_object_budget_allows_normal_metadata_response() {
        let meta = br#"{"name":"tiny.bin","bucket":"p.appspot.com","contentType":"application/octet-stream","size":1,"generation":"1","metageneration":"1"}"#;
        assert!(meta.len() > 1, "fixture must exceed a 1-byte object budget");
        let transport = FakeTransport::new(vec![StorageResponse::new(200, meta.to_vec())]);
        let mut emulator = StorageEmulator::with_transport("p", transport)
            .unwrap()
            .with_max_bytes_size(1);
        let metadata = emulator
            .upload(&at("tiny.bin"), b"x", "application/octet-stream")
            .unwrap();
        assert_eq!(metadata.size, 1);
        assert_eq!(metadata.name, "tiny.bin");
    }

    #[test]
    fn upload_rejects_oversized_metadata_response_under_separate_cap() {
        let prefix = concat!(
            r#"{"name":"tiny.bin","bucket":"p.appspot.com","contentType":"application/octet-stream","#,
            r#""size":1,"generation":"1","metageneration":"1","metadata":{"pad":""#
        );
        let mut huge = prefix.as_bytes().to_vec();
        huge.extend(std::iter::repeat_n(
            b'a',
            DEFAULT_MAX_STORAGE_METADATA_BYTES,
        ));
        huge.extend_from_slice(b"\"}}");
        let transport = FakeTransport::new(vec![StorageResponse::new(200, huge)]);
        let mut emulator = StorageEmulator::with_transport("p", transport)
            .unwrap()
            .with_max_bytes_size(1);
        let err = emulator
            .upload(&at("tiny.bin"), b"x", "application/octet-stream")
            .unwrap_err()
            .to_string();
        assert!(err.contains("response body size exceeds limit"), "{err}");
        assert!(
            err.contains(&format!("max {DEFAULT_MAX_STORAGE_METADATA_BYTES}")),
            "{err}"
        );
    }

    #[test]
    fn http_storage_transport_rejects_remote_host() {
        let err = HttpStorageTransport::new("192.168.1.1:9199").unwrap_err();
        assert!(
            err.to_string()
                .contains("emulator host must be a loopback address"),
            "{err}"
        );
    }

    fn content_length_response(body: &[u8]) -> Vec<u8> {
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        raw.extend_from_slice(body);
        raw
    }

    fn feed_recv(
        chunks: &[&[u8]],
        max_body_bytes: Option<usize>,
        max_response_bytes: Option<usize>,
    ) -> Result<(StorageResponse, usize), StorageError> {
        let mut recv = HttpResponseRecv::new(max_body_bytes);
        for chunk in chunks {
            if recv.push(chunk, max_response_bytes)? {
                break;
            }
        }
        recv.into_response()
    }

    fn split_at_offsets<'a>(raw: &'a [u8], offsets: &[usize]) -> Vec<&'a [u8]> {
        let mut chunks = Vec::new();
        let mut start = 0;
        for &offset in offsets {
            assert!(offset > start && offset < raw.len());
            chunks.push(&raw[start..offset]);
            start = offset;
        }
        chunks.push(&raw[start..]);
        chunks
    }

    #[test]
    fn incomplete_content_length_parse_does_not_copy_partial_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nabcd";
        let (response, complete) = parse_http_response_with_limit(raw, 1024).unwrap();
        assert!(!complete);
        assert!(response.body.is_empty());
        assert_eq!(response.status, 200);
    }

    #[test]
    fn recv_preserves_result_across_split_positions() {
        let body = b"abcdefghij";
        let raw = content_length_response(body);
        let expected = parse_http_response_with_limit(&raw, 1024).unwrap().0;
        let splits = [
            vec![10],
            vec![raw.len() / 2],
            vec![raw.len() - 3],
            vec![5, 12, 20],
            (1..raw.len()).collect::<Vec<_>>(),
        ];
        for offsets in splits {
            let chunks = split_at_offsets(&raw, &offsets);
            let (response, copied) = feed_recv(&chunks, Some(1024), None).unwrap();
            assert_eq!(response, expected);
            assert_eq!(copied, body.len());
        }
    }

    #[test]
    fn recv_preserves_size_limits_across_split_reads() {
        let raw = content_length_response(&[b'x'; 40]);
        let chunks = split_at_offsets(&raw, &[8, 16, 24, 32]);
        // Allow the full wire so the Content-Length check, not the raw cap, fails.
        let err = feed_recv(&chunks, Some(16), Some(raw.len()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Content-Length exceeds limit"), "{err}");

        let oversized = {
            let mut wire = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
            wire.extend_from_slice(&[b'y'; 80]);
            wire
        };
        let chunks = split_at_offsets(&oversized, &[10, 30, 50]);
        let err = feed_recv(&chunks, Some(20), Some(40))
            .unwrap_err()
            .to_string();
        assert!(err.contains("size limit exceeded"), "{err}");
    }

    #[test]
    fn recv_body_copy_stays_linear_across_response_sizes() {
        // Old receive loop copied the cumulative body on every incomplete
        // parse. For N one-byte body reads that is N*(N+1)/2 body bytes
        // copied. The assembler materializes once, so copies equal body len.
        let sizes = [16_usize, 64, 256, 1024];
        let mut previous_copied = 0;
        for &size in &sizes {
            let body = vec![b'z'; size];
            let raw = content_length_response(&body);
            let chunks: Vec<&[u8]> = raw.chunks(1).collect();
            let (response, copied) = feed_recv(&chunks, Some(size * 2), None).unwrap();
            assert_eq!(response.body, body);
            assert_eq!(copied, size);
            assert!(
                copied > previous_copied,
                "larger responses must copy more body bytes once: {copied} vs {previous_copied}"
            );
            // Reject the old triangular growth for this size.
            let triangular = size * (size + 1) / 2;
            assert!(
                copied < triangular,
                "copy volume {copied} must stay below triangular {triangular} for size {size}"
            );
            previous_copied = copied;
        }
    }

    #[test]
    fn recv_reassembles_split_chunked_body_without_early_materialize() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n";
        let chunks = split_at_offsets(raw, &[20, 40, 50]);
        let (response, copied) = feed_recv(&chunks, Some(1024), None).unwrap();
        assert_eq!(response.body, b"abcdef");
        assert_eq!(copied, 6);
    }

    #[test]
    fn recv_reassembles_chunked_body_split_at_every_byte() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n";
        let expected = parse_http_response_with_limit(raw, 1024).unwrap().0;
        // One-byte reads cross the size line, chunk data, and each CRLF,
        // including the data terminator boundary from issue #322.
        let chunks: Vec<&[u8]> = raw.chunks(1).collect();
        let (response, copied) = feed_recv(&chunks, Some(1024), None).unwrap();
        assert_eq!(response, expected);
        assert_eq!(copied, 6);
    }

    #[test]
    fn recv_processes_two_mib_in_tiny_chunks_in_linear_time() {
        const BODY_LEN: usize = 2 * 1024 * 1024;
        const CHUNK_LEN: usize = 11;

        let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        let mut expected = Vec::with_capacity(BODY_LEN);
        let mut offset = 0;
        while offset < BODY_LEN {
            let size = (BODY_LEN - offset).min(CHUNK_LEN);
            raw.extend_from_slice(format!("{size:x}\r\n").as_bytes());
            for index in offset..offset + size {
                let byte = (index % 251) as u8;
                raw.push(byte);
                expected.push(byte);
            }
            raw.extend_from_slice(b"\r\n");
            offset += size;
        }
        raw.extend_from_slice(b"0\r\n\r\n");

        let chunks: Vec<&[u8]> = raw.chunks(CHUNK_LEN).collect();
        let started = Instant::now();
        let (response, copied) = feed_recv(&chunks, Some(BODY_LEN), None).unwrap();
        let elapsed = started.elapsed();

        assert_eq!(response.body.len(), BODY_LEN);
        assert_eq!(response.body, expected);
        assert_eq!(copied, BODY_LEN);
        // The previous implementation rescanned the cumulative buffer on every
        // read, taking seconds for this input. Linear scanning needs well under
        // a second; keep a generous bound so slow CI does not flake.
        assert!(
            elapsed < Duration::from_secs(3),
            "{BODY_LEN} bytes in {CHUNK_LEN}-byte reads took {elapsed:?}"
        );
    }

    #[test]
    fn a_reply_over_the_metadata_limit_is_cut_off_while_it_is_received() {
        const REPLY: usize = 64 * 1024 * 1024;
        for framing in ["Content-Length: 67108864", "Transfer-Encoding: chunked"] {
            let Some(listener) = bind_local_listener() else {
                return;
            };
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0; 1024]);
                let _ =
                    stream.write_all(format!("HTTP/1.1 200 OK\r\n{framing}\r\n\r\n").as_bytes());
                let chunk = [b"2000\r\n".as_slice(), &[b'x'; 0x2000], b"\r\n"].concat();
                let mut sent = 0;
                while sent < REPLY && stream.write_all(&chunk).is_ok() {
                    sent += chunk.len();
                }
                sent
            });
            let mut emulator = StorageEmulator::new_unconnected(address.to_string(), "p").unwrap();
            emulator.set_max_bytes_size(None);
            let error = emulator.metadata(&at("a.bin")).unwrap_err().to_string();
            assert!(error.contains("limit"), "{framing}: {error}");
            assert!(server.join().unwrap() < REPLY, "{framing}");
        }
    }

    #[test]
    fn only_downloads_follow_the_object_limit() {
        let small = Some(DEFAULT_MAX_STORAGE_METADATA_BYTES);
        for (object_limit, download_limit) in [
            (None, None),
            (Some(50 << 20), Some(50 << 20)),
            (Some(4), small),
        ] {
            let transport = FakeTransport::new(vec![
                StorageResponse::new(200, metadata_body()),
                StorageResponse::new(200, metadata_body()),
                StorageResponse::new(200, vec![1, 2, 3]),
                StorageResponse::new(204, vec![]),
            ]);
            let mut emulator = StorageEmulator::with_transport("p", transport).unwrap();
            emulator.set_max_bytes_size(object_limit);
            let path = &at("avatars/a.png");
            emulator.upload(path, &[1, 2, 3], "image/png").unwrap();
            emulator.metadata(path).unwrap();
            emulator.download(path).unwrap();
            emulator.delete(path).unwrap();
            let requests = emulator.transport().requests.borrow();
            let limits: Vec<_> = requests.iter().map(|r| r.response_body_limit).collect();
            assert_eq!(limits, [small, small, download_limit, small]);
        }
    }

    #[test]
    fn a_missing_object_is_reported_even_if_the_message_exceeds_the_object_limit() {
        let body = br#"{"error":{"code":404,"message":"Not Found."}}"#;
        let transport = FakeTransport::new(vec![StorageResponse::new(404, body.to_vec())]);
        let emulator = StorageEmulator::with_transport("p", transport)
            .unwrap()
            .with_max_bytes_size(4);
        let error = emulator.download(&at("a.bin")).unwrap_err();
        let error = error.downcast_ref::<StorageError>().unwrap();
        assert_eq!(error.kind, StorageErrorKind::NotFound);
    }

    #[test]
    fn an_object_over_the_limit_is_a_budget_error() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1024]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3000000\r\n\r\n");
        });
        let refused_by_the_transport = StorageEmulator::new_unconnected(address.to_string(), "p")
            .unwrap()
            .with_max_bytes_size(2_000_000)
            .download(&at("a.bin"))
            .unwrap_err();
        server.join().unwrap();
        let transport = FakeTransport::new(vec![StorageResponse::new(200, vec![0; 5])]);
        let refused_afterwards = StorageEmulator::with_transport("p", transport)
            .unwrap()
            .with_max_bytes_size(4)
            .download(&at("a.bin"))
            .unwrap_err();
        for (error, message) in [
            (
                refused_by_the_transport,
                "bytes size limit exceeded (max 2000000)",
            ),
            (refused_afterwards, "bytes size limit exceeded (max 4)"),
        ] {
            assert!(error.is::<BudgetError>(), "{error}");
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn parse_http_response_rejects_a_second_content_length() {
        for second in ["2", "3"] {
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\ncontent-length: {second}\r\n\r\nabc"
            );
            let error = parse_http_response(raw.as_bytes()).unwrap_err().to_string();
            assert!(
                error.contains("more than one Content-Length header"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_request_that_the_server_does_not_read_times_out() {
        let Some(listener) = bind_local_listener() else {
            return;
        };
        let mut emulator =
            StorageEmulator::new_unconnected(listener.local_addr().unwrap().to_string(), "p")
                .unwrap();
        emulator.set_timeout(Some(Duration::from_millis(100)));
        // More than the socket buffers of both sides hold.
        let error = emulator
            .upload(&at("a.bin"), &vec![0; 64 << 20], "application/octet-stream")
            .unwrap_err()
            .to_string();
        assert_eq!(error, "storage emulator operation timed out");
    }
}
