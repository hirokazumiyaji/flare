use std::error::Error;
use std::time::Duration;

use super::{StorageRequest, StorageResponse, StorageTransport};
use crate::http::{self, HttpError};
use crate::storage::StorageError;

/// Minimal HTTP transport for `FIREBASE_STORAGE_EMULATOR_HOST` (which is an
/// HTTP endpoint, normally `127.0.0.1:9199`).
#[derive(Debug)]
pub struct HttpStorageTransport {
    address: String,
    timeout: Option<Duration>,
}

impl HttpStorageTransport {
    pub fn new(host: impl AsRef<str>) -> Result<Self, StorageError> {
        let address = http::emulator_address(host.as_ref()).map_err(|error| {
            StorageError::backend(format!("storage emulator host is invalid: {error}"))
        })?;
        Ok(Self {
            address: address.to_string(),
            timeout: Some(Duration::from_secs(30)),
        })
    }

    /// Verify that the configured emulator endpoint accepts TCP connections.
    pub fn probe(&self) -> Result<(), StorageError> {
        Ok(http::probe(&self.address)?)
    }
}

impl StorageTransport for HttpStorageTransport {
    fn send(&self, request: &StorageRequest) -> Result<StorageResponse, Box<dyn Error>> {
        let request = http::Request {
            method: &request.method,
            target: &request.target,
            headers: &request.headers,
            body: &request.body,
            body_limit: request.response_body_limit,
        };
        let response = http::send(&self.address, self.timeout, &request);
        let response = response.map_err(StorageError::from)?;
        Ok(StorageResponse {
            status: response.status,
            headers: response.headers,
            body: response.body,
        })
    }

    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }
}

impl From<HttpError> for StorageError {
    fn from(error: HttpError) -> Self {
        let message = format!("storage emulator {error}");
        match error {
            HttpError::BodyTooLarge { .. } => Self::too_large(message),
            _ => Self::backend(message),
        }
    }
}
