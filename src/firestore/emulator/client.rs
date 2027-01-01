//! The connection to the emulator: its credentials and the deadline of a call.

use std::error::Error;
use std::future::Future;
use std::iter;
use std::time::{Duration, Instant};

use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::service::interceptor::{InterceptedService, Interceptor};
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

use super::proto::google::firestore::v1::firestore_client::FirestoreClient;
use super::proto::google::firestore::v1::GetDocumentRequest;
use super::EmulatorConfig;
use crate::error::FlareError;

/// A host that accepts connections and never answers must not block the caller
/// for a whole operation, or forever if operations have no deadline.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Firestore emulator に対して使う資格情報。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmulatorAuth {
    /// `Bearer owner`。emulator の admin 資格で、security rules を
    /// 完全にバイパスする。通常の開発・テストではこちらを使う。
    Owner,
    /// 権限のない(未認証の)資格情報。emulator が security rules を
    /// 評価するようになるので、rules が deny している場合は
    /// `PERMISSION_DENIED` が返る。rules の検証に使わなければならない。
    EnforceRules,
}

pub(super) struct EmulatorClient {
    /// Calls need it mutable. A clone is cheap and uses the same connection.
    pub(super) rpc: FirestoreClient<InterceptedService<Channel, Authorization>>,
    /// `projects/p/databases/(default)`
    pub(super) database_path: String,
    /// `projects/p/databases/(default)/documents`
    pub(super) documents_path: String,
    pub(super) operation_timeout: Option<Duration>,
    runtime: Runtime,
}

impl EmulatorClient {
    /// A connection also opens to a server that is no emulator, or that never
    /// answers. So this asks for a document before it returns.
    pub(super) fn connect(config: &EmulatorConfig) -> Result<Self, Box<dyn Error>> {
        // Tokio panics if a runtime is dropped inside of another one.
        refuse_active_runtime()?;
        let runtime = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("create tokio runtime for Firestore client");
        let timeout = config.operation_timeout.unwrap_or(CONNECT_TIMEOUT);
        let timeout = Some(timeout.min(CONNECT_TIMEOUT));
        let database_path = format!("projects/{}/databases/(default)", config.project_id);
        let documents_path = format!("{database_path}/documents");
        let rpc = run_operation(&runtime, timeout, "connect", async {
            let endpoint = Endpoint::from_shared(ensure_url_scheme(&config.host))?;
            let channel = endpoint.connect().await.map_err(with_causes)?;
            let rpc = FirestoreClient::with_interceptor(channel, Authorization::new(config.auth));
            // The emulator refuses a reserved name, such as `__probe__`.
            let name = format!("{documents_path}/_flare_connection_probe/probe");
            let request = GetDocumentRequest {
                name,
                ..GetDocumentRequest::default()
            };
            match rpc.clone().get_document(Request::new(request)).await {
                Err(status) if !is_answer_of_firestore(status.code()) => {
                    let message = format!("Firestore emulator connection probe failed: {status}");
                    Err(FlareError::backend(message).into())
                }
                _ => Ok::<_, Box<dyn Error>>(rpc),
            }
        })?;
        Ok(Self {
            rpc,
            database_path,
            documents_path,
            operation_timeout: config.operation_timeout,
            runtime,
        })
    }

    pub(super) fn run<T, E: Into<Box<dyn Error>>>(
        &self,
        operation: &str,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, Box<dyn Error>> {
        run_operation(&self.runtime, self.operation_timeout, operation, future)
    }
}

fn refuse_active_runtime() -> Result<(), Box<dyn Error>> {
    match tokio::runtime::Handle::try_current() {
        Ok(_) => Err("the Firestore emulator cannot be used inside an active Tokio runtime".into()),
        Err(_) => Ok(()),
    }
}

/// Run one synchronous operation on the adapter's current-thread runtime.
///
/// `tokio::time::timeout` owns the RPC future while it is pending.  On expiry,
/// the future is dropped, which cancels the request/stream before the runtime
/// is returned to the caller.  The runtime is intentionally kept on the
/// client and reused for the next operation.
fn run_operation<T, E: Into<Box<dyn Error>>>(
    runtime: &Runtime,
    timeout: Option<Duration>,
    operation: &str,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, Box<dyn Error>> {
    refuse_active_runtime()?;
    // A disabled deadline runs the operation to completion: nothing is dropped
    // on expiry, so a caller that opts out of the budget accepts that an
    // unresponsive backend blocks instead of being cancelled.
    let Some(timeout) = timeout else {
        return runtime.block_on(future).map_err(Into::into);
    };

    let started = Instant::now();
    match runtime.block_on(async move { tokio::time::timeout(timeout, future).await }) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(timeout_error(operation, started.elapsed(), timeout)),
    }
}

/// Whether only Firestore answers like this when it does not have the document,
/// or when its rules deny every read. Something else may be listening on the
/// port, also something that asks for other credentials (`UNAUTHENTICATED`).
fn is_answer_of_firestore(code: Code) -> bool {
    matches!(code, Code::NotFound | Code::PermissionDenied)
}

fn timeout_error(operation: &str, elapsed: Duration, timeout: Duration) -> Box<dyn Error> {
    // `as_millis()` は切り捨てなので、500µs のような sub-millisecond の予算が
    // "timeout 0ms" と誤表示され、運用者が設定値を判断できなくなる。
    // `Duration` の `Debug` は設定単位に合わせて出るため、`WallClock` と
    // 同じ表記に揃える。
    FlareError::backend(format!(
        "Firestore emulator operation '{operation}' timed out: \
         elapsed {elapsed:?} exceeded timeout {timeout:?}"
    ))
    .into()
}

/// The error itself only says that there was a transport error.
fn with_causes(error: tonic::transport::Error) -> String {
    iter::successors(error.source(), |&cause| cause.source())
        .fold(error.to_string(), |text, cause| format!("{text}: {cause}"))
}

fn ensure_url_scheme(host: &str) -> String {
    if host.contains("://") {
        host.to_string()
    } else {
        format!("http://{host}")
    }
}

/// `alg: none` の未署名 JWT。header `{"alg":"none"}` / payload
/// `{"sub":"unauthenticated"}` を base64url で並べたもの。
///
/// emulator 側で「有効な JWT 形式だが admin ではない」資格として扱われ、
/// security rules を評価させる。`owner` は admin で rules をバイパスし、
/// `unauthenticated` のような素の文字列は `invalid jwt` で 400 になる。
const NON_ADMIN_AUTH_HEADER: &str = "Bearer eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1bmF1dGhvcmljYXRlZCJ9.";

#[derive(Clone)]
pub(super) struct Authorization(MetadataValue<Ascii>);

impl Authorization {
    fn new(auth: EmulatorAuth) -> Self {
        Self(MetadataValue::from_static(match auth {
            EmulatorAuth::Owner => "Bearer owner",
            EmulatorAuth::EnforceRules => NON_ADMIN_AUTH_HEADER,
        }))
    }
}

impl Interceptor for Authorization {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        let metadata = request.metadata_mut();
        metadata.insert("authorization", self.0.clone());
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use std::future;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::error::ErrorKind;

    struct DropSignal(Arc<AtomicBool>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_host_is_an_http_url_unless_it_has_a_scheme() {
        for (host, url) in [
            ("emulator.test", "http://emulator.test"),
            (
                "http://emulator.test/firestore",
                "http://emulator.test/firestore",
            ),
        ] {
            assert_eq!(ensure_url_scheme(host), url);
        }
    }

    #[test]
    fn a_refused_connection_names_its_cause() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let host = listener.local_addr().expect("listener address").to_string();
        drop(listener);
        let error = EmulatorClient::connect(&EmulatorConfig::new(host, "p")).err();
        let error = error.expect("nothing listens there").to_string();
        assert!(error.contains("Connection refused"), "{error}");
    }

    #[test]
    fn nested_tokio_construction_returns_error_without_panicking() {
        let outer = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = outer.block_on(async {
            match EmulatorClient::connect(&EmulatorConfig::new("127.0.0.1:1", "project")) {
                Err(error) => error.to_string(),
                Ok(_) => panic!("construction inside Tokio should fail"),
            }
        });
        assert!(error.contains("active Tokio runtime"), "{error}");
    }

    #[test]
    fn connection_to_a_blackhole_listener_times_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let host = listener.local_addr().expect("listener address").to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _listener = listener;
            let config = EmulatorConfig::new(host, "p");
            assert!(config.operation_timeout.unwrap() > CONNECT_TIMEOUT);
            tx.send(EmulatorClient::connect(&config).is_err())
                .expect("send result");
        });
        assert!(rx
            .recv_timeout(CONNECT_TIMEOUT + Duration::from_secs(2))
            .expect("connection should return after the deadline"));
    }

    #[test]
    fn only_some_refusals_prove_that_firestore_answers() {
        for code in (0..=16).map(Code::from) {
            let expected = [Code::NotFound, Code::PermissionDenied].contains(&code);
            assert_eq!(is_answer_of_firestore(code), expected, "{code:?}");
        }
    }

    #[test]
    fn operation_timeout_cancels_future_and_runtime_can_be_reused() {
        let runtime = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let dropped = Arc::new(AtomicBool::new(false));
        let error = run_operation(&runtime, Some(Duration::from_millis(5)), "query", async {
            let _guard = DropSignal(Arc::clone(&dropped));
            future::pending::<Result<(), Status>>().await
        })
        .expect_err("pending operation should time out");
        let flare_error = error
            .downcast_ref::<FlareError>()
            .expect("timeout should be a typed backend error");
        assert_eq!(flare_error.kind, ErrorKind::Backend);
        let message = flare_error.to_string();
        assert!(message.contains("query"), "{message}");
        assert!(message.contains("timed out"), "{message}");
        assert!(message.contains("elapsed"), "{message}");
        assert!(message.contains("5ms"), "{message}");
        // A sub-millisecond budget must not render as "0ms".
        let error = run_operation(
            &runtime,
            Some(Duration::from_micros(500)),
            "query",
            future::pending::<Result<(), Status>>(),
        )
        .expect_err("pending operation should time out");
        assert!(error.to_string().contains("500µs"), "{error}");
        assert!(dropped.load(Ordering::SeqCst), "future was not cancelled");

        // A timeout must not poison the runtime.  This is deliberately a
        // second block_on call, matching the adapter's operation model.
        let value = runtime.block_on(async {
            tokio::task::yield_now().await;
            7
        });
        assert_eq!(value, 7);
    }

    #[test]
    fn operation_timeout_none_keeps_ready_operations_working() {
        let runtime = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let value = run_operation(&runtime, None, "get", async { Ok::<_, Status>(7) })
            .expect("ready operation");
        assert_eq!(value, 7);
    }

    #[test]
    fn count_timeout_covers_stream_after_rpc() {
        // count() wraps RunAggregationQuery / RunQuery plus the response
        // stream in one run_operation. A stall after the RPC phase must
        // still hit the same deadline.
        let runtime = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let dropped = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let error = run_operation(&runtime, Some(Duration::from_millis(20)), "count", async {
            let _guard = DropSignal(Arc::clone(&dropped));
            tokio::task::yield_now().await;
            future::pending::<Result<i64, Status>>().await
        })
        .expect_err("stalled count stream should time out");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "count timeout should fail fast, elapsed {elapsed:?}"
        );
        let flare_error = error
            .downcast_ref::<FlareError>()
            .expect("timeout should be a typed backend error");
        assert_eq!(flare_error.kind, ErrorKind::Backend);
        let message = flare_error.to_string();
        assert!(message.contains("count"), "{message}");
        assert!(message.contains("timed out"), "{message}");
        assert!(
            dropped.load(Ordering::SeqCst),
            "stream future was not cancelled"
        );
    }

    #[test]
    fn count_succeeds_within_operation_timeout() {
        let runtime = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let value = run_operation(&runtime, Some(Duration::from_millis(50)), "count", async {
            tokio::task::yield_now().await;
            Ok::<_, Status>(3_i64)
        })
        .expect("ready count");
        assert_eq!(value, 3);
    }
}
