//! Firestore SDK adapter for the local emulator (`FIRESTORE_EMULATOR_HOST`).

mod client;
mod codec;
mod path;
mod writes;

use std::env::{self, VarError};
use std::error::Error;
use std::time::Duration;

use gcloud_sdk::google::firestore::v1::{
    batch_get_documents_request, batch_get_documents_response, run_aggregation_query_request,
    run_query_request, structured_aggregation_query, structured_query, value as firestore_value,
    BatchGetDocumentsRequest, BeginTransactionRequest, Document, GetDocumentRequest,
    RollbackRequest, RunAggregationQueryRequest, RunQueryRequest, StructuredAggregationQuery,
    StructuredQuery,
};
use gcloud_sdk::tonic::{Code, Request};

use super::{apply_query_shape, parse_query_field_path, Firestore, QueryCandidates, WriteOp};
use crate::value::{DocRef, QueryFilter, QueryOp, QueryRef, QuerySource, Value};

const COUNT_ALIAS: &str = "all";

pub use client::EmulatorAuth;
pub use codec::{decode_field_value_bounded, encode_field_value_bounded};

/// Default application-level deadline for one emulator RPC.
///
/// The deadline is deliberately owned by the flare adapter rather than the
/// SDK transport.  A timed-out future is dropped, while the current-thread
/// runtime and SDK client remain available for the next operation.
pub const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Environment variable used by [`FirestoreEmulator::from_env`] and the CLI
/// for an application-level per-operation timeout, in milliseconds.
pub const OPERATION_TIMEOUT_ENV: &str = "FIRESTORE_EMULATOR_TIMEOUT_MS";

/// Optional constructor settings for [`FirestoreEmulator`].
#[derive(Debug, Clone, Copy)]
pub struct FirestoreEmulatorOptions {
    pub operation_timeout: Option<Duration>,
}

impl Default for FirestoreEmulatorOptions {
    fn default() -> Self {
        Self {
            operation_timeout: Some(DEFAULT_OPERATION_TIMEOUT),
        }
    }
}

impl FirestoreEmulatorOptions {
    pub fn with_operation_timeout(mut self, operation_timeout: Duration) -> Self {
        self.operation_timeout = Some(operation_timeout);
        self
    }

    /// Explicitly disable the adapter deadline.
    pub fn without_operation_timeout(mut self) -> Self {
        self.operation_timeout = None;
        self
    }
}

pub struct FirestoreEmulator {
    client: client::EmulatorClient,
    // `Some` means the server-side transaction is still eligible for
    // rollback. It is cleared only after commit or rollback succeeds.
    //
    // State transitions:
    //   None --begin--> Some --commit/abort success--> None
    //   Some --preparation/commit/abort failure--> Some
    //   None --abort--> None
    transaction_id: Option<Vec<u8>>,
    /// Maximum `Value` nesting the recursive codec may traverse.  Bounding the
    /// codec is what actually prevents a deeply nested stored document from
    /// overflowing the stack; validating after the fact would be too late.
    max_value_depth: usize,
}

/// A validated emulator configuration. Holding this costs nothing and opens no
/// socket, so it can be obtained before the CLI blocks on script input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmulatorConfig {
    pub host: String,
    pub project_id: String,
    pub operation_timeout: Duration,
}

impl Default for EmulatorConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            project_id: String::new(),
            operation_timeout: DEFAULT_OPERATION_TIMEOUT,
        }
    }
}

/// Public so a library consumer can `downcast_ref` a connection failure out of
/// the `Box<dyn Error>` returned by [`FirestoreEmulator::new`] instead of
/// string-matching the message.
#[derive(Debug)]
pub struct EmulatorConnectionError {
    pub host: String,
    source: Box<dyn Error>,
}

impl std::fmt::Display for EmulatorConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "failed to connect to Firestore emulator at {}: {}",
            self.host, self.source
        )
    }
}

impl Error for EmulatorConnectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

impl FirestoreEmulator {
    /// Reads the emulator configuration from the environment.
    ///
    /// This compatibility constructor preserves the historical `Option` API.
    /// Call [`Self::try_from_env`] when configuration and connection errors
    /// must be surfaced to the caller.
    pub fn from_env() -> Option<Self> {
        Self::try_from_env().ok().flatten()
    }

    /// `FIRESTORE_EMULATOR_HOST` から作る。`auth` で資格情報を選ぶ。
    /// rules 検証用に EnforceRules で接続したいテスト向け。
    pub fn from_env_with_auth(auth: client::EmulatorAuth) -> Option<Self> {
        let config = Self::config_from_env().ok()??;
        Self::new_with_auth_and_timeout(
            config.host,
            config.project_id,
            auth,
            Some(config.operation_timeout),
        )
        .ok()
    }

    /// Fallible environment constructor. `Ok(None)` means that
    /// `FIRESTORE_EMULATOR_HOST` is not set; a configured but invalid or
    /// unreachable emulator is returned as an error.
    pub fn try_from_env() -> Result<Option<Self>, Box<dyn Error>> {
        match Self::config_from_env()? {
            None => Ok(None),
            Some(config) => Ok(Some(Self::new_with_timeout(
                config.host,
                config.project_id,
                Some(config.operation_timeout),
            )?)),
        }
    }

    /// Parse and validate the emulator configuration from the environment
    /// without opening a connection.
    ///
    /// This is deliberately separate from [`FirestoreEmulator::try_from_env`]:
    /// validation is pure and instant, so a CLI can reject a misconfiguration
    /// before it blocks on reading a script from stdin, while the actual
    /// network connect is deferred until the client is first needed.
    /// A malformed `FIRESTORE_EMULATOR_TIMEOUT_MS` is reported instead of
    /// silently treated as an unavailable emulator.
    pub fn config_from_env() -> Result<Option<EmulatorConfig>, Box<dyn Error>> {
        let host = match env::var("FIRESTORE_EMULATOR_HOST") {
            Ok(host) => host,
            Err(VarError::NotPresent) => return Ok(None),
            Err(VarError::NotUnicode(_)) => {
                return Err("FIRESTORE_EMULATOR_HOST must be valid UTF-8".into());
            }
        };
        // Validate both variables here, not in `new`: this is the pure,
        // instant half of the setup, and the CLI relies on it to reject every
        // misconfiguration before it blocks on script input. `new` re-validates
        // so it stays safe for direct callers.
        validate_config("FIRESTORE_EMULATOR_HOST", &host)?;

        let project_id = match env::var("FIRESTORE_PROJECT_ID") {
            Ok(project_id) => project_id,
            Err(VarError::NotPresent) => "flare-test".to_string(),
            Err(VarError::NotUnicode(_)) => {
                return Err("FIRESTORE_PROJECT_ID must be valid UTF-8".into());
            }
        };
        validate_config("FIRESTORE_PROJECT_ID", &project_id)?;

        Ok(Some(EmulatorConfig {
            host,
            project_id,
            operation_timeout: operation_timeout_from_env()?,
        }))
    }

    /// Construct using the configured application default.
    pub fn new(host: String, project_id: String) -> Result<Self, Box<dyn Error>> {
        Self::new_with_timeout(host, project_id, Some(DEFAULT_OPERATION_TIMEOUT))
    }

    /// 接続を確立して作る。`auth = EnforceRules` なら admin 資格を使わず
    /// security rules を評価させる(deploy rules の検証用)。
    pub fn new_with_auth(
        host: String,
        project_id: String,
        auth: client::EmulatorAuth,
    ) -> Result<Self, Box<dyn Error>> {
        Self::new_with_auth_and_timeout(host, project_id, auth, Some(DEFAULT_OPERATION_TIMEOUT))
    }

    /// auth と timeout の両方を指定する完全版。
    pub fn new_with_auth_and_timeout(
        host: String,
        project_id: String,
        auth: client::EmulatorAuth,
        operation_timeout: Option<Duration>,
    ) -> Result<Self, Box<dyn Error>> {
        validate_config("FIRESTORE_EMULATOR_HOST", &host)?;
        validate_config("FIRESTORE_PROJECT_ID", &project_id)?;

        let client = match client::connect(&host, &project_id, auth, operation_timeout) {
            Ok(client) => client,
            Err(source) => {
                return Err(Box::new(EmulatorConnectionError { host, source }));
            }
        };
        Ok(Self {
            client,
            transaction_id: None,
            max_value_depth: crate::limits::DEFAULT_MAX_VALUE_DEPTH,
        })
    }

    /// Construct with an embedding-level per-operation timeout override.
    /// Construct with an embedding-level per-operation timeout override.
    ///
    /// `None` explicitly disables the adapter deadline, which is what
    /// `RuntimeLimits::unlimited()` means for this backend.
    pub fn new_with_timeout(
        host: String,
        project_id: String,
        operation_timeout: Option<Duration>,
    ) -> Result<Self, Box<dyn Error>> {
        Self::new_with_options(
            host,
            project_id,
            FirestoreEmulatorOptions { operation_timeout },
        )
    }

    pub fn new_with_options(
        host: String,
        project_id: String,
        options: FirestoreEmulatorOptions,
    ) -> Result<Self, Box<dyn Error>> {
        Self::new_with_auth_and_timeout(
            host,
            project_id,
            client::EmulatorAuth::Owner,
            options.operation_timeout,
        )
    }

    /// Override the timeout after construction without replacing the SDK client
    /// or its reusable runtime. `None` disables the adapter deadline.
    pub fn with_operation_timeout(mut self, operation_timeout: Option<Duration>) -> Self {
        self.client.operation_timeout = operation_timeout;
        self
    }

    /// Short alias for [`Self::with_operation_timeout`].
    pub fn with_timeout(self, operation_timeout: Option<Duration>) -> Self {
        self.with_operation_timeout(operation_timeout)
    }

    /// Set the per-operation deadline used by all subsequent emulator RPCs.
    /// This is also the hook `Runtime` calls when it propagates
    /// `RuntimeLimits::backend_timeout`.
    pub fn set_operation_timeout(&mut self, operation_timeout: Option<Duration>) {
        self.client.operation_timeout = operation_timeout;
    }

    /// Return the maximum `Value` nesting depth the codec will traverse.
    pub fn max_value_depth(&self) -> usize {
        self.max_value_depth
    }

    /// Return the currently configured per-operation deadline.
    pub fn operation_timeout(&self) -> Option<Duration> {
        self.client.operation_timeout
    }

    /// Validate nested `update` / merge `set` field paths before a write.
    ///
    /// The Firestore emulator replaces a non-Map intermediate value with a Map,
    /// while the in-memory backend rejects it (spec §6). The adapter therefore
    /// reads each affected document first: an ordinary read outside a
    /// transaction, and the transaction snapshot inside one. Documents that no
    /// write needs to inspect are never read.
    fn validate_write_paths(&self, writes: &[WriteOp]) -> Result<(), Box<dyn Error>> {
        writes::validate_write_operations(writes, |path| {
            let document = if self.transaction_id.is_some() {
                self.transaction_get(path)?
            } else {
                self.get(path)?
            };
            match document {
                Some(Value::Map(fields)) => Ok(Some(fields)),
                Some(other) => Err(format!(
                    "document {path} decoded to a non-map value: {}",
                    other.inspect()
                )
                .into()),
                None => Ok(None),
            }
        })
    }
}

fn operation_timeout_from_env() -> Result<Duration, Box<dyn Error>> {
    match std::env::var(OPERATION_TIMEOUT_ENV) {
        Ok(value) => parse_timeout_ms(&value),
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT_OPERATION_TIMEOUT),
        Err(error) => Err(error.into()),
    }
}

pub fn parse_timeout_ms(value: &str) -> Result<Duration, Box<dyn Error>> {
    let millis = value.trim().parse::<u64>().map_err(|_| {
        format!("{OPERATION_TIMEOUT_ENV} must be a positive integer number of milliseconds")
    })?;
    if millis == 0 {
        return Err(format!("{OPERATION_TIMEOUT_ENV} must be greater than zero").into());
    }
    Ok(Duration::from_millis(millis))
}

fn validate_config(name: &str, value: &str) -> Result<(), Box<dyn Error>> {
    if value.trim().is_empty() {
        return Err(format!("{name} must not be empty").into());
    }
    if name == "FIRESTORE_EMULATOR_HOST" {
        crate::services::validate_emulator_host(value)
            .map_err(|e| format!("{name} is invalid: {e}"))?;
    }
    Ok(())
}

impl Firestore for FirestoreEmulator {
    fn get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>> {
        let db = &self.client.db;
        let name = path::document_name(&self.client.project_id, path);
        let result = client::run_operation(
            &self.client.runtime,
            self.client.operation_timeout,
            "get",
            async move {
                db.client()
                    .get()
                    .get_document(Request::new(GetDocumentRequest {
                        name,
                        mask: None,
                        consistency_selector: None,
                        request_options: None,
                    }))
                    .await
            },
        );
        match result {
            Ok(resp) => codec::decode_document_bounded(
                &resp.into_inner(),
                self.client.db.get_documents_path(),
                self.max_value_depth,
            )
            .map(Some),
            Err(error) if is_not_found(error.as_ref()) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        let writes = writes::expand_merge_set_writes(writes)?;
        let sdk_writes = writes::write_ops_to_sdk_writes(
            &self.client.project_id,
            &writes,
            self.max_value_depth,
        )?;
        self.validate_write_paths(&writes)?;
        writes::commit_writes(
            &self.client.db,
            &self.client.runtime,
            self.client.operation_timeout,
            sdk_writes,
            vec![],
        )
    }

    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        super::validate_query_filters(&query.filters)?;
        // Parse every filter and `order_by` path before constructing/sending
        // the RPC.  This keeps malformed paths from reaching Firestore and
        // gives both backends the same validation error (#559).
        super::prepare_query_filters(&query.filters)?;
        super::parse_order_by(query)?;
        // Firestore の server filter は候補を減らすためだけに使ってよい。
        // 最終的な一致判定は必ず共通の local matcher で行う(特に異型の
        // 大小比較を Firestore の型順序に委ねない)。
        let server_filters = server_prefilters(&query.filters);
        match &query.source {
            QuerySource::Collection(path) => {
                let (parent, collection_id) = path::split_collection_path(path)?;
                let sq = structured_query(
                    &self.client.project_id,
                    collection_id,
                    false,
                    &server_filters,
                )?;
                run_query_candidates(self, parent.as_deref(), sq, &query.filters)
            }
            QuerySource::CollectionGroup(id) => {
                let sq = structured_query(&self.client.project_id, id, true, &server_filters)?;
                run_query_candidates(self, None, sq, &query.filters)
            }
        }
    }

    fn run_query_page(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        super::validate_query_filters(&query.filters)?;
        // 早期 return(limit 0)や server-safe でない filter でも、field path と
        // order_by path の parse と制限は in-memory と同じタイミングで検査する
        // (#559)。
        super::prepare_query_filters(&query.filters)?;
        super::parse_order_by(query)?;
        // `limit(0)` is an empty page on both backends: it returns before any
        // candidate is scanned and is therefore exempt from the query-result
        // budget (spec §7 / §13).
        if query.limit == Some(0) {
            return Ok(vec![]);
        }
        let server_filters = server_prefilters(&query.filters);
        let (parent, mut sq) = match &query.source {
            QuerySource::Collection(path) => {
                let (parent, collection_id) = path::split_collection_path(path)?;
                (
                    parent,
                    structured_query(
                        &self.client.project_id,
                        collection_id,
                        false,
                        &server_filters,
                    )?,
                )
            }
            QuerySource::CollectionGroup(id) => (
                None,
                structured_query(&self.client.project_id, id, true, &server_filters)?,
            ),
        };
        let parent = parent.as_deref();

        if can_push_path_page(query) {
            push_path_page(query, &mut sq)?;
            run_query_candidates(self, parent, sq, &query.filters)
        } else {
            let rows = run_query_candidates(self, parent, sq, &query.filters)?;
            let order_by = super::parse_order_by(query)?;
            Ok(apply_query_shape(rows, query, &order_by))
        }
    }

    /// Run a query while refusing to walk more than `max_results` candidates.
    ///
    /// The stream is consumed with a bounded collector, so the extra row that
    /// proves the budget was exceeded is never decoded or retained.  The
    /// query's own `order_by` / `offset` / `limit` shape is applied to the
    /// collected candidates afterwards, exactly as in `run_query_page`: the
    /// budget bounds the server-side work, the query shape bounds the page.
    fn run_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<QueryCandidates, Box<dyn Error>> {
        super::validate_query_filters(&query.filters)?;
        super::prepare_query_filters(&query.filters)?;
        super::parse_order_by(query)?;
        // Same short-circuit as `run_query_page` (and the in-memory backend):
        // a zero limit is an empty page, not a scan that happens to return
        // nothing, and it cannot exceed the query-result budget.
        if query.limit == Some(0) {
            return Ok(vec![]);
        }
        let server_filters = server_prefilters(&query.filters);
        let (parent, sq) = match &query.source {
            QuerySource::Collection(path) => {
                let (parent, collection_id) = path::split_collection_path(path)?;
                (
                    parent,
                    structured_query(
                        &self.client.project_id,
                        collection_id,
                        false,
                        &server_filters,
                    )?,
                )
            }
            QuerySource::CollectionGroup(id) => (
                None,
                structured_query(&self.client.project_id, id, true, &server_filters)?,
            ),
        };
        let rows =
            run_query_candidates_bounded(self, parent.as_deref(), sq, &query.filters, max_results)?;
        let order_by = super::parse_order_by(query)?;
        Ok(apply_query_shape(rows, query, &order_by))
    }

    /// Apply `RuntimeLimits::backend_timeout` to every subsequent RPC.
    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.set_operation_timeout(timeout);
    }

    /// Apply `RuntimeLimits::max_value_depth` to the recursive codec.
    fn set_max_value_depth(&mut self, max_depth: usize) {
        self.max_value_depth = max_depth;
    }

    fn supports_backend_timeout(&self) -> bool {
        true
    }

    fn count_query(&self, query: &QueryRef) -> Result<i64, Box<dyn Error>> {
        super::validate_query_filters(&query.filters)?;
        // Match `run_query`: parse filter and order_by paths before any RPC
        // so both backends reject the same malformed inputs (#559).
        super::prepare_query_filters(&query.filters)?;
        super::parse_order_by(query)?;
        let server_filters = server_prefilters(&query.filters);
        // Aggregation only sees the server-safe subset (at most one filter).
        // When any filter still needs local evaluation, skip aggregation and
        // count candidates with the shared matcher so `count()` matches
        // unpaged `get().len()`.
        if let Some(count) = run_count_aggregation_for_query(self, query, &server_filters)? {
            return Ok(count);
        }
        // Aggregation unavailable, or filters remain for local evaluation:
        // fetch candidates and apply the full predicate locally.
        run_count_fallback(self, query)
    }

    /// Count with the query-result budget applied to the candidate scan.
    ///
    /// The aggregation path counts without returning payloads, so only the
    /// local fallback needs to stop early: it drops the query stream as soon
    /// as `max_results + 1` candidates match and reports the normal budget
    /// error instead of materializing the remaining documents.
    fn count_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        super::validate_query_filters(&query.filters)?;
        super::prepare_query_filters(&query.filters)?;
        super::parse_order_by(query)?;
        let server_filters = server_prefilters(&query.filters);
        if let Some(count) = run_count_aggregation_for_query(self, query, &server_filters)? {
            return super::bounded_count_result(count, max_results);
        }
        run_count_fallback_bounded(self, query, max_results)
    }

    fn begin_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        if self.transaction_id.is_some() {
            return Err("already in transaction".into());
        }
        let db = &self.client.db;
        let database = db.get_database_path().clone();
        let transaction_id = client::run_operation(
            &self.client.runtime,
            self.client.operation_timeout,
            "transaction",
            async move {
                let resp = db
                    .client()
                    .get()
                    .begin_transaction(Request::new(BeginTransactionRequest {
                        database,
                        options: None,
                        request_options: None,
                    }))
                    .await?;
                Ok::<_, gcloud_sdk::tonic::Status>(resp.into_inner().transaction)
            },
        )?;
        self.transaction_id = Some(transaction_id);
        Ok(())
    }

    fn transaction_get(&self, path: &str) -> Result<Option<Value>, Box<dyn Error>> {
        let tid = self.transaction_id.clone().ok_or("not in transaction")?;
        let db = &self.client.db;
        let database = db.get_database_path().clone();
        let document = path::document_name(&self.client.project_id, path);
        let result = client::run_operation(
            &self.client.runtime,
            self.client.operation_timeout,
            "transaction_get",
            async move {
                let response = db
                    .client()
                    .get()
                    .batch_get_documents(Request::new(BatchGetDocumentsRequest {
                        database,
                        documents: vec![document],
                        mask: None,
                        consistency_selector: Some(
                            batch_get_documents_request::ConsistencySelector::Transaction(tid),
                        ),
                        request_options: None,
                    }))
                    .await?;
                let mut stream = response.into_inner();
                while let Some(row) = stream.message().await? {
                    match row.result {
                        Some(batch_get_documents_response::Result::Found(doc)) => {
                            return Ok(Some(doc));
                        }
                        Some(batch_get_documents_response::Result::Missing(_)) => return Ok(None),
                        None => {}
                    }
                }
                Ok::<_, gcloud_sdk::tonic::Status>(None)
            },
        )?;
        result
            .as_ref()
            .map(|doc| {
                codec::decode_document_bounded(
                    doc,
                    self.client.db.get_documents_path(),
                    self.max_value_depth,
                )
            })
            .transpose()
    }

    fn commit_transaction(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        // Keep the transaction id until the whole commit succeeds.  In
        // particular, write preparation can fail before the Commit RPC is
        // sent, and the runtime will call abort_transaction for that error.
        // Taking the id here would make that rollback a no-op and leave the
        // server-side transaction open. A timeout also keeps the id: the
        // commit may have applied server-side, so the outcome stays
        // indeterminate and the runtime retries the rollback (via its
        // pending-rollback path) instead of dropping the id and risking a
        // non-idempotent retry.
        let tid = self.transaction_id.clone().ok_or("not in transaction")?;
        let writes = writes::expand_merge_set_writes(writes)?;
        let sdk_writes = writes::write_ops_to_sdk_writes(
            &self.client.project_id,
            &writes,
            self.max_value_depth,
        )?;
        // transaction 内では snapshot read で検証する。commit 前の read は
        // server transaction の開始時点の状態を返すので、事前の transaction
        // 外 read のように古い値を見てしまうことはない。
        self.validate_write_paths(&writes)?;
        let result = writes::commit_writes(
            &self.client.db,
            &self.client.runtime,
            self.client.operation_timeout,
            sdk_writes,
            tid,
        );
        if result.is_ok() {
            self.transaction_id = None;
        }
        result
    }

    fn abort_transaction(&mut self) -> Result<(), Box<dyn Error>> {
        // Do not discard the id before Rollback returns.  A transient rollback
        // failure must leave enough state for a later retry; a successful
        // rollback (or an already-idle backend) clears the local state.
        let Some(tid) = self.transaction_id.clone() else {
            return Ok(());
        };
        let db = &self.client.db;
        let database = db.get_database_path().clone();
        let result = client::run_operation(
            &self.client.runtime,
            self.client.operation_timeout,
            "transaction_rollback",
            async move {
                db.client()
                    .get()
                    .rollback(Request::new(RollbackRequest {
                        database,
                        transaction: tid,
                        request_options: None,
                    }))
                    .await?;
                Ok::<_, gcloud_sdk::tonic::Status>(())
            },
        );
        match result {
            Ok(()) => {}
            // NOT_FOUND means the server no longer holds this transaction:
            // it was already committed (a commit whose response was lost), or
            // already rolled back, or never existed.  That is terminal, not
            // retryable, so the local state must be dropped.  Propagating it
            // would wedge `Runtime::pending_rollback` and make every later
            // `transaction` block fail with "already in transaction" forever.
            // This mirrors how `get` above normalises the same status.
            Err(error) => {
                let not_found = error
                    .as_ref()
                    .downcast_ref::<gcloud_sdk::tonic::Status>()
                    .is_some_and(|status| status.code() == Code::NotFound);
                if !not_found {
                    return Err(error);
                }
            }
        }
        self.transaction_id = None;
        Ok(())
    }
}

/// サーバ側へ `__name__` の順序と offset/limit を渡せる条件。
/// 範囲比較を含む filter は Firestore が同フィールドの先頭 order_by を
/// 要求するため、既存の結果順 path へ push しない。値の範囲も proto の
/// i32 に収まる場合だけ page 全体だけを push する。
///
/// `server_prefilters` が全 filter を載せていないときは push しない。
/// サーバ側の limit / offset は候補生成に効くので、ローカル matcher が
/// 落とす行があると最終一致集合より前にページが切れてしまう。
/// `server_prefilters` は候補を絞るために最大 1 個しか送らないため、複数
/// フィルタのクエリは各フィルタが server-complete でも push しない。
/// Timestamp の等値は `build_where` が範囲条件へ展開するので、下で付ける
/// `__name__` の ORDER BY と両立しない。
fn can_push_path_page(query: &QueryRef) -> bool {
    let has_page = query.offset.is_some() || query.limit.is_some();
    let has_order_requiring_filter = query.filters.iter().any(|filter| {
        matches!(
            filter.op,
            QueryOp::Gt | QueryOp::Ge | QueryOp::Lt | QueryOp::Le | QueryOp::Ne | QueryOp::NotIn
        ) || filter_expands_to_range(filter)
    });
    has_page
        && matches!(query.source, QuerySource::Collection(_))
        && query.order_by.is_empty()
        && !has_order_requiring_filter
        && query.offset.unwrap_or(0) <= i32::MAX as usize
        && query.limit.is_none_or(|limit| limit <= i32::MAX as usize)
        && query.filters.len() <= 1
        && query.filters.iter().all(is_server_complete_filter)
}

/// `build_where` rewrites a Timestamp equality into `>=`/`<=` bounds for the
/// whole Flare second, so the wire query has an inequality filter even though
/// the original operator is `==`.
fn filter_expands_to_range(filter: &QueryFilter) -> bool {
    filter.op == QueryOp::Eq && matches!(filter.value, Value::Timestamp(_))
}

fn push_path_page(
    query: &QueryRef,
    structured_query: &mut StructuredQuery,
) -> Result<(), Box<dyn Error>> {
    structured_query.order_by = vec![structured_query::Order {
        field: Some(structured_query::FieldReference {
            field_path: "__name__".to_string(),
        }),
        direction: structured_query::Direction::Ascending as i32,
    }];
    structured_query.offset = i32::try_from(query.offset.unwrap_or(0))?;
    structured_query.limit = query.limit.map(i32::try_from).transpose()?;
    Ok(())
}

fn count_aggregation_query(
    query: StructuredQuery,
) -> Result<StructuredAggregationQuery, Box<dyn Error>> {
    Ok(StructuredAggregationQuery {
        aggregations: vec![structured_aggregation_query::Aggregation {
            alias: COUNT_ALIAS.to_string(),
            operator: Some(structured_aggregation_query::aggregation::Operator::Count(
                structured_aggregation_query::aggregation::Count { up_to: None },
            )),
        }],
        query_type: Some(structured_aggregation_query::QueryType::StructuredQuery(
            query,
        )),
    })
}

/// `None` は aggregation RPC 非対応、または aggregation row を返さない場合。
/// 呼び出し側はこの印字を全件クエリへのフォールバックに使う。
fn run_count_aggregation(
    fs: &FirestoreEmulator,
    parent: Option<&str>,
    query: StructuredAggregationQuery,
) -> Result<Option<i64>, Box<dyn Error>> {
    let db = &fs.client.db;
    let parent = path::parent_path(&fs.client.project_id, parent);
    let values = client::run_operation(
        &fs.client.runtime,
        fs.client.operation_timeout,
        "count",
        async move {
            let response = match db
                .client()
                .get()
                .run_aggregation_query(Request::new(RunAggregationQueryRequest {
                    parent,
                    explain_options: None,
                    query_type: Some(
                        run_aggregation_query_request::QueryType::StructuredAggregationQuery(query),
                    ),
                    consistency_selector: None,
                    request_options: None,
                }))
                .await
            {
                Ok(response) => response,
                Err(status) if status.code() == Code::Unimplemented => return Ok(vec![]),
                Err(status) => return Err(status),
            };
            let mut stream = response.into_inner();
            let mut values = vec![];
            loop {
                match stream.message().await {
                    Ok(Some(row)) => {
                        if let Some(result) = row.result {
                            values.extend(result.aggregate_fields.into_values());
                        }
                    }
                    Ok(None) => break,
                    Err(status) if status.code() == Code::Unimplemented => return Ok(vec![]),
                    Err(status) => return Err(status),
                }
            }
            Ok::<_, gcloud_sdk::tonic::Status>(values)
        },
    )?;

    match values.as_slice() {
        [] => Ok(None),
        [value] => match &value.value_type {
            Some(firestore_value::ValueType::IntegerValue(count)) => Ok(Some(*count)),
            _ => Err("count aggregation must return an integer".into()),
        },
        _ => Err("count aggregation returned multiple results".into()),
    }
}

/// Run the `COUNT(*)` aggregation when every filter is server-covered.
/// `None` means the aggregation RPC is unavailable and the caller must fall
/// back to counting locally.
fn run_count_aggregation_for_query(
    fs: &FirestoreEmulator,
    query: &QueryRef,
    server_filters: &[QueryFilter],
) -> Result<Option<i64>, Box<dyn Error>> {
    // `order_by` は暗黙の存在フィルタで、集計 RPC には渡せない。
    // ローカルの候補スキャンにフォールバックして `get().len()` と揃える。
    if !query.order_by.is_empty() {
        return Ok(None);
    }
    if !aggregation_covers_filters(&query.filters) {
        return Ok(None);
    }
    let (parent, aggregation) = match &query.source {
        QuerySource::Collection(path) => {
            let (parent, collection_id) = path::split_collection_path(path)?;
            let sq = structured_query(&fs.client.project_id, collection_id, false, server_filters)?;
            (parent, count_aggregation_query(sq)?)
        }
        QuerySource::CollectionGroup(id) => {
            let sq = structured_query(&fs.client.project_id, id, true, server_filters)?;
            (None, count_aggregation_query(sq)?)
        }
    };
    run_count_aggregation(fs, parent.as_deref(), aggregation)
}

fn run_query_candidates(
    fs: &FirestoreEmulator,
    parent: Option<&str>,
    query: StructuredQuery,
    filters: &[QueryFilter],
) -> Result<QueryCandidates, Box<dyn Error>> {
    let docs = run_query_candidate_documents(fs, parent, query)?;
    decode_query_documents(fs, docs, filters)
}

/// Consume a server-streaming query, decoding and matching rows as they
/// arrive and stopping as soon as more than `max_results` candidates match.
///
/// The matcher runs inside the stream loop on purpose: the server's own
/// filtering can be looser than the shared contract (missing fields,
/// cross-type comparisons), so counting the stream rows would let the emulator
/// reject queries the in-memory backend accepts.  Counting the same quantity
/// on both backends keeps the budget's meaning identical everywhere.  The
/// document that proves the budget was exceeded is not retained, and dropping
/// the stream cancels the remaining RPC.
fn run_query_candidates_bounded(
    fs: &FirestoreEmulator,
    parent: Option<&str>,
    query: StructuredQuery,
    filters: &[QueryFilter],
    max_results: usize,
) -> Result<QueryCandidates, Box<dyn Error>> {
    let db = &fs.client.db;
    let parent = path::parent_path(&fs.client.project_id, parent);
    // The shared matcher needs the parsed field paths (quoted names, the
    // `__name__` pseudo-field) and the normalized document-name filter values.
    // Both are derived once per query, not per document.
    let (field_paths, normalized_values) = super::prepare_query_filters(filters)?;
    let project_id = fs.client.project_id.clone();
    let resource_root = db.get_documents_path();
    let max_value_depth = fs.max_value_depth;
    let filters = filters.to_vec();
    let (rows, exceeded) = client::run_operation(
        &fs.client.runtime,
        fs.client.operation_timeout,
        "query",
        async move {
            let response = db
                .client()
                .get()
                .run_query(Request::new(RunQueryRequest {
                    parent,
                    explain_options: None,
                    query_type: Some(run_query_request::QueryType::StructuredQuery(query)),
                    consistency_selector: None,
                    request_options: None,
                }))
                .await?;
            let mut stream = response.into_inner();
            let mut rows: QueryCandidates = Vec::new();
            let mut exceeded = false;
            while let Some(row) = stream.message().await? {
                let Some(doc) = row.document else {
                    continue;
                };
                let rel = path::relative_document_name_for(
                    &doc.name,
                    &project_id,
                    path::DEFAULT_DATABASE_ID,
                )?;
                let Value::Map(fields) =
                    codec::decode_document_bounded(&doc, resource_root, max_value_depth)?
                else {
                    return Err(QueryStreamError::Local("query result must be a map".into()));
                };
                if !super::matches_filters(
                    &rel,
                    &fields,
                    &filters,
                    &field_paths,
                    &normalized_values,
                ) {
                    continue;
                }
                if rows.len() >= max_results {
                    exceeded = true;
                    break;
                }
                rows.push((rel, fields));
            }
            Ok::<_, QueryStreamError>((rows, exceeded))
        },
    )?;
    if exceeded {
        return Err(super::query_result_limit_error(max_results));
    }
    Ok(rows)
}

/// Either a transport error or a decode/match error raised while consuming a
/// query stream.  Decoding inside the stream loop needs both, and gRPC's
/// `Status` cannot carry a flare-side message faithfully.
#[derive(Debug)]
enum QueryStreamError {
    Rpc(gcloud_sdk::tonic::Status),
    Local(Box<dyn Error>),
}

impl std::fmt::Display for QueryStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc(status) => write!(f, "{status}"),
            Self::Local(error) => write!(f, "{error}"),
        }
    }
}

impl Error for QueryStreamError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Rpc(_) => None,
            Self::Local(error) => Some(error.as_ref()),
        }
    }
}

impl From<gcloud_sdk::tonic::Status> for QueryStreamError {
    fn from(status: gcloud_sdk::tonic::Status) -> Self {
        Self::Rpc(status)
    }
}

impl From<Box<dyn Error>> for QueryStreamError {
    fn from(error: Box<dyn Error>) -> Self {
        Self::Local(error)
    }
}

fn run_query_candidate_documents(
    fs: &FirestoreEmulator,
    parent: Option<&str>,
    query: StructuredQuery,
) -> Result<Vec<Document>, Box<dyn Error>> {
    let db = &fs.client.db;
    let parent = path::parent_path(&fs.client.project_id, parent);
    client::run_operation(
        &fs.client.runtime,
        fs.client.operation_timeout,
        "query",
        async move {
            let response = db
                .client()
                .get()
                .run_query(Request::new(RunQueryRequest {
                    parent,
                    explain_options: None,
                    query_type: Some(run_query_request::QueryType::StructuredQuery(query)),
                    consistency_selector: None,
                    request_options: None,
                }))
                .await?;
            let mut stream = response.into_inner();
            let mut docs = vec![];
            while let Some(row) = stream.message().await? {
                if let Some(doc) = row.document {
                    docs.push(doc);
                }
            }
            Ok::<_, gcloud_sdk::tonic::Status>(docs)
        },
    )
}

/// Decode collected documents and apply the complete predicate with the same
/// matcher the in-memory backend uses, so server-specific null and
/// structural-value behavior cannot leak through.  The server query is only a
/// candidate-generation optimization.
fn decode_query_documents(
    fs: &FirestoreEmulator,
    docs: Vec<Document>,
    filters: &[QueryFilter],
) -> Result<QueryCandidates, Box<dyn Error>> {
    let (field_paths, normalized_values) = super::prepare_query_filters(filters)?;
    let mut out = Vec::with_capacity(docs.len());
    let resource_root = fs.client.db.get_documents_path();
    for doc in docs {
        let rel = path::relative_document_name_for(
            &doc.name,
            &fs.client.project_id,
            path::DEFAULT_DATABASE_ID,
        )?;
        let Value::Map(fields) =
            codec::decode_document_bounded(&doc, resource_root, fs.max_value_depth)?
        else {
            return Err("query result must be a map".into());
        };
        if super::matches_filters(&rel, &fields, filters, &field_paths, &normalized_values) {
            out.push((rel, fields));
        }
    }
    Ok(out)
}

fn is_not_found(error: &(dyn Error + 'static)) -> bool {
    error
        .downcast_ref::<gcloud_sdk::tonic::Status>()
        .is_some_and(|status| status.code() == Code::NotFound)
}

fn server_prefilters(filters: &[QueryFilter]) -> Vec<QueryFilter> {
    filters
        .iter()
        .find(|filter| is_server_prefilter_safe(filter))
        .cloned()
        .into_iter()
        .collect()
}

/// True only when the single candidate prefilter returned by
/// `server_prefilters` is the entire query and the server's match set for it
/// is identical to the shared matcher's. `server_prefilters` deliberately
/// keeps at most one filter for candidate narrowing, so two or more filters
/// (even when each is individually server-complete) must use the local
/// fallback; a server `COUNT(*)` over only the first one would over-count.
fn aggregation_covers_filters(filters: &[QueryFilter]) -> bool {
    filters.len() <= 1 && filters.iter().all(is_server_complete_filter)
}

fn is_server_prefilter_safe(filter: &QueryFilter) -> bool {
    // `__name__` の equality には Firestore の完全リソース名が必要で、
    // relative path を scalar string として送ると server が候補を除外する。
    if filter.field == "__name__" {
        return false;
    }
    match filter.op {
        // equality は構造比較そのものなので、encode 可能な scalar だけ使う。
        QueryOp::Eq => matches!(
            &filter.value,
            Value::Int(_) | Value::Str(_) | Value::Bool(_) | Value::Timestamp(_)
        ),
        // primitive の range だけ同じ型の一致を server 側から除外しない。
        QueryOp::Gt | QueryOp::Ge | QueryOp::Lt | QueryOp::Le => matches!(
            &filter.value,
            Value::Int(_) | Value::Str(_) | Value::Bool(_) | Value::Timestamp(_)
        ),
        // Nil / Array / Map の順序比較、membership、!= 系は server 依存に
        // しないため、候補をすべて取得して local matcher に渡す。
        QueryOp::Ne
        | QueryOp::In
        | QueryOp::NotIn
        | QueryOp::ArrayContains
        | QueryOp::ArrayContainsAny => false,
    }
}

/// True when the server's match set for this filter is guaranteed to equal
/// the shared matcher's. Firestore compares `Int` and `Double` as numbers
/// (spec §3, §7), but the local matcher treats `Double` as `Opaque`, so an
/// `Int` filter narrows candidates but may admit rows the local matcher
/// then drops. Only `Str` / `Bool` / `Timestamp` are strictly equivalent.
fn is_server_complete_filter(filter: &QueryFilter) -> bool {
    if !is_server_prefilter_safe(filter) {
        return false;
    }
    !matches!(filter.value, Value::Int(_))
}

fn run_count_fallback(fs: &FirestoreEmulator, query: &QueryRef) -> Result<i64, Box<dyn Error>> {
    let server_filters = server_prefilters(&query.filters);
    let (parent, sq) = count_candidates_query(fs, query, &server_filters)?;
    // Same candidate path as `get()`: server prefilters narrow, then the
    // shared matcher decides. Needed so locally-evaluated operators
    // (`array_contains`, multi-AND leftovers, …) affect the count.
    let rows = run_query_candidates(fs, parent.as_deref(), sq, &query.filters)?;
    let order_by = super::parse_order_by(query)?;
    let matched = rows
        .iter()
        .filter(|(_, doc)| super::candidate_has_order_fields(doc, &order_by))
        .count();
    i64::try_from(matched).map_err(|_| "query count overflow".into())
}

/// Count fallback with the budget applied while streaming candidates.
///
/// Unlike [`run_count_fallback`], this never retains a decoded document: each
/// streamed row is matched and discarded, and the stream is dropped as soon as
/// the budget is exceeded. The transport therefore only delivers at most
/// `max_results + 1` matching payloads (plus the non-matching candidates the
/// server prefilter did not remove).
fn run_count_fallback_bounded(
    fs: &FirestoreEmulator,
    query: &QueryRef,
    max_results: usize,
) -> Result<i64, Box<dyn Error>> {
    let server_filters = server_prefilters(&query.filters);
    let (parent, sq) = count_candidates_query(fs, query, &server_filters)?;
    let order_by = super::parse_order_by(query)?;
    run_count_candidates_bounded(
        fs,
        parent.as_deref(),
        sq,
        &query.filters,
        &order_by,
        max_results,
    )
}

/// Build the server query used to generate count-fallback candidates.
fn count_candidates_query(
    fs: &FirestoreEmulator,
    query: &QueryRef,
    server_filters: &[QueryFilter],
) -> Result<(Option<String>, StructuredQuery), Box<dyn Error>> {
    match &query.source {
        QuerySource::Collection(path) => {
            let (parent, collection_id) = path::split_collection_path(path)?;
            Ok((
                parent,
                structured_query(&fs.client.project_id, collection_id, false, server_filters)?,
            ))
        }
        QuerySource::CollectionGroup(id) => Ok((
            None,
            structured_query(&fs.client.project_id, id, true, server_filters)?,
        )),
    }
}

/// Stream candidates and count matches without materializing the collection.
///
/// The loop shares the in-memory matcher decisions and stops at the first
/// matching candidate beyond `max_results`; dropping the response stream
/// cancels the remaining RPC, so later document payloads are never delivered
/// or decoded. Only the current document's decoded fields are alive at a time.
fn run_count_candidates_bounded(
    fs: &FirestoreEmulator,
    parent: Option<&str>,
    query: StructuredQuery,
    filters: &[QueryFilter],
    order_by: &[(super::QueryFieldPath, super::Direction)],
    max_results: usize,
) -> Result<i64, Box<dyn Error>> {
    let db = &fs.client.db;
    let parent = path::parent_path(&fs.client.project_id, parent);
    let (field_paths, normalized_values) = super::prepare_query_filters(filters)?;
    let project_id = fs.client.project_id.clone();
    let resource_root = db.get_documents_path();
    let max_value_depth = fs.max_value_depth;
    let filters = filters.to_vec();
    let order_by = order_by.to_vec();
    let (counted, exceeded) = client::run_operation(
        &fs.client.runtime,
        fs.client.operation_timeout,
        "count",
        async move {
            let response = db
                .client()
                .get()
                .run_query(Request::new(RunQueryRequest {
                    parent,
                    explain_options: None,
                    query_type: Some(run_query_request::QueryType::StructuredQuery(query)),
                    consistency_selector: None,
                    request_options: None,
                }))
                .await?;
            let mut stream = response.into_inner();
            let mut scanned: usize = 0;
            let mut counted: usize = 0;
            let mut exceeded = false;
            while let Some(row) = stream.message().await? {
                let Some(doc) = row.document else {
                    continue;
                };
                let rel = path::relative_document_name_for(
                    &doc.name,
                    &project_id,
                    path::DEFAULT_DATABASE_ID,
                )?;
                let Value::Map(fields) =
                    codec::decode_document_bounded(&doc, resource_root, max_value_depth)?
                else {
                    return Err(QueryStreamError::Local("query result must be a map".into()));
                };
                if !super::matches_filters(
                    &rel,
                    &fields,
                    &filters,
                    &field_paths,
                    &normalized_values,
                ) {
                    continue;
                }
                // Option A (#560): every filter-matching candidate consumes
                // the budget, before the `order_by` existence filter.  The
                // returned count only includes documents that also carry
                // every `order_by` field, so unpaged `get().len() == count()`
                // holds whenever both finish within budget.
                scanned += 1;
                if scanned > max_results {
                    exceeded = true;
                    break;
                }
                if super::candidate_has_order_fields(&fields, &order_by) {
                    counted += 1;
                }
            }
            Ok::<_, QueryStreamError>((counted, exceeded))
        },
    )?;
    if exceeded {
        return Err(super::query_result_limit_error(max_results));
    }
    i64::try_from(counted).map_err(|_| "query count overflow".into())
}

fn structured_query(
    project_id: &str,
    collection_id: &str,
    all_descendants: bool,
    filters: &[QueryFilter],
) -> Result<StructuredQuery, Box<dyn Error>> {
    Ok(StructuredQuery {
        select: None,
        from: vec![structured_query::CollectionSelector {
            collection_id: collection_id.to_string(),
            all_descendants,
        }],
        r#where: build_where(project_id, filters)?,
        order_by: vec![],
        start_at: None,
        end_at: None,
        offset: 0,
        limit: None,
        find_nearest: None,
    })
}

// Firestore timestamps keep nanoseconds. Flare's `Timestamp` is second-only,
// so a wire `==` with `nanos = 0` drops same-second rows that still carry
// nanos (for example `serverTimestamp()`). Expand comparisons to cover the
// whole Flare second before they leave as server prefilters.
const MAX_TIMESTAMP_NANOS: i32 = 999_999_999;

// `filters` is the deliberately small, server-safe subset selected by
// `server_prefilters`; all original filters are checked again locally.
fn build_where(
    project_id: &str,
    filters: &[QueryFilter],
) -> Result<Option<structured_query::Filter>, Box<dyn Error>> {
    let mut parts = vec![];
    for f in filters {
        let field_path = parse_query_field_path(&f.field)?;
        if !field_path.is_document_id() {
            if let Value::Timestamp(ts) = &f.value {
                push_timestamp_second_filters(&mut parts, field_path.wire(), f.op, ts.seconds)?;
                continue;
            }
        }
        let op = match f.op {
            QueryOp::Eq => structured_query::field_filter::Operator::Equal,
            QueryOp::Ne => structured_query::field_filter::Operator::NotEqual,
            QueryOp::Gt => structured_query::field_filter::Operator::GreaterThan,
            QueryOp::Ge => structured_query::field_filter::Operator::GreaterThanOrEqual,
            QueryOp::Lt => structured_query::field_filter::Operator::LessThan,
            QueryOp::Le => structured_query::field_filter::Operator::LessThanOrEqual,
            QueryOp::In => structured_query::field_filter::Operator::In,
            QueryOp::NotIn => structured_query::field_filter::Operator::NotIn,
            QueryOp::ArrayContains => structured_query::field_filter::Operator::ArrayContains,
            QueryOp::ArrayContainsAny => structured_query::field_filter::Operator::ArrayContainsAny,
        };
        let value = if field_path.is_document_id() {
            encode_document_id_query_value(project_id, &f.value)?
        } else {
            codec::encode_query_value(project_id, &f.value)?
        };
        parts.push(field_filter(field_path.wire(), op, value));
    }
    Ok(match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(structured_query::Filter {
            filter_type: Some(structured_query::filter::FilterType::CompositeFilter(
                structured_query::CompositeFilter {
                    op: structured_query::composite_filter::Operator::And.into(),
                    filters: parts,
                },
            )),
        }),
    })
}

fn wire_timestamp(seconds: i64, nanos: i32) -> gcloud_sdk::google::firestore::v1::Value {
    gcloud_sdk::google::firestore::v1::Value {
        value_type: Some(firestore_value::ValueType::TimestampValue(
            prost_types::Timestamp { seconds, nanos },
        )),
    }
}

fn field_filter(
    field_path: &str,
    op: structured_query::field_filter::Operator,
    value: gcloud_sdk::google::firestore::v1::Value,
) -> structured_query::Filter {
    structured_query::Filter {
        filter_type: Some(structured_query::filter::FilterType::FieldFilter(
            structured_query::FieldFilter {
                field: Some(structured_query::FieldReference {
                    field_path: field_path.to_string(),
                }),
                op: op.into(),
                value: Some(value),
            },
        )),
    }
}

fn push_timestamp_second_filters(
    parts: &mut Vec<structured_query::Filter>,
    field_path: &str,
    op: QueryOp,
    seconds: i64,
) -> Result<(), Box<dyn Error>> {
    let start = wire_timestamp(seconds, 0);
    let end_inclusive = wire_timestamp(seconds, MAX_TIMESTAMP_NANOS);
    match op {
        QueryOp::Eq => {
            parts.push(field_filter(
                field_path,
                structured_query::field_filter::Operator::GreaterThanOrEqual,
                start,
            ));
            parts.push(field_filter(
                field_path,
                structured_query::field_filter::Operator::LessThanOrEqual,
                end_inclusive,
            ));
        }
        QueryOp::Gt => {
            parts.push(field_filter(
                field_path,
                structured_query::field_filter::Operator::GreaterThan,
                end_inclusive,
            ));
        }
        QueryOp::Ge => {
            parts.push(field_filter(
                field_path,
                structured_query::field_filter::Operator::GreaterThanOrEqual,
                start,
            ));
        }
        QueryOp::Lt => {
            parts.push(field_filter(
                field_path,
                structured_query::field_filter::Operator::LessThan,
                start,
            ));
        }
        QueryOp::Le => {
            parts.push(field_filter(
                field_path,
                structured_query::field_filter::Operator::LessThanOrEqual,
                end_inclusive,
            ));
        }
        QueryOp::Ne
        | QueryOp::In
        | QueryOp::NotIn
        | QueryOp::ArrayContains
        | QueryOp::ArrayContainsAny => {
            return Err(format!("timestamp query op {op:?} is not a server prefilter").into());
        }
    }
    Ok(())
}

/// `__name__` is a document reference on the wire, while the public API uses
/// a relative path string.  Convert both strings and DocRefs recursively so
/// `==`, `in`, and nested membership values have the same meaning.
fn encode_document_id_query_value(
    project_id: &str,
    value: &Value,
) -> Result<gcloud_sdk::google::firestore::v1::Value, Box<dyn Error>> {
    match value {
        Value::Str(path) => {
            codec::encode_query_value(project_id, &Value::DocRef(DocRef { path: path.clone() }))
        }
        Value::Array(items) => Ok(gcloud_sdk::google::firestore::v1::Value {
            value_type: Some(
                gcloud_sdk::google::firestore::v1::value::ValueType::ArrayValue(
                    gcloud_sdk::google::firestore::v1::ArrayValue {
                        values: items
                            .iter()
                            .map(|item| encode_document_id_query_value(project_id, item))
                            .collect::<Result<Vec<_>, _>>()?,
                    },
                ),
            ),
        }),
        other => codec::encode_query_value(project_id, other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_fails_fast_without_emulator() {
        // OS に一時的に確保させ、接続していない loopback port を取得する。
        // discard port のように「通常誰も使わない」固定 port には依存しない。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        drop(listener);

        // 接続は構築時に確立する。届かない相手には connect deadline までに
        // エラーになる。
        let res = FirestoreEmulator::new_with_timeout(
            host,
            "p".to_string(),
            Some(std::time::Duration::from_millis(50)),
        );
        match res {
            Ok(_) => panic!("expected connection failure"),
            Err(e) => assert!(!format!("{e}").is_empty()),
        }
    }

    fn query() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("users".to_string()),
            filters: vec![],
            order_by: vec![],
            offset: Some(2),
            limit: Some(3),
        }
    }

    #[test]
    fn path_page_pushdown_is_limited_to_semantically_safe_queries() {
        let mut query = query();
        assert!(can_push_path_page(&query));

        let mut sq = structured_query("p", "users", false, &[]).unwrap();
        push_path_page(&query, &mut sq).unwrap();
        assert_eq!(sq.offset, 2);
        assert_eq!(sq.limit, Some(3));
        assert_eq!(sq.order_by.len(), 1);
        assert_eq!(
            sq.order_by[0]
                .field
                .as_ref()
                .map(|field| field.field_path.as_str()),
            Some("__name__")
        );

        query.filters.push(QueryFilter {
            field: "age".to_string(),
            op: QueryOp::Ge,
            value: Value::Int(20),
        });
        assert!(!can_push_path_page(&query));

        query.filters.clear();
        query
            .order_by
            .push(("ord".to_string(), crate::value::Direction::Asc));
        assert!(!can_push_path_page(&query));
    }

    #[test]
    fn path_page_pushdown_requires_fully_server_covered_filters() {
        let mut query = query();
        query.filters.push(QueryFilter {
            field: "kind".to_string(),
            op: QueryOp::Eq,
            value: Value::Str("match".to_string()),
        });
        assert!(can_push_path_page(&query));

        // Both filters are server-complete, but candidate narrowing sends
        // only one, so a server-side page would be sliced before the other
        // filter is evaluated locally (#525).
        query.filters.push(QueryFilter {
            field: "active".to_string(),
            op: QueryOp::Eq,
            value: Value::Bool(true),
        });
        assert!(!can_push_path_page(&query));

        query.filters.clear();
        query.filters.push(QueryFilter {
            field: "tags".to_string(),
            op: QueryOp::ArrayContains,
            value: Value::Str("z".to_string()),
        });
        assert!(!can_push_path_page(&query));

        query.filters.push(QueryFilter {
            field: "kind".to_string(),
            op: QueryOp::Eq,
            value: Value::Str("match".to_string()),
        });
        assert!(!can_push_path_page(&query));
    }

    #[test]
    fn path_page_pushdown_excludes_timestamp_equality_expanded_to_ranges() {
        // #525: `build_where` rewrites Timestamp `==` into `>=`/`<=` bounds.
        // Adding the `__name__` ORDER BY used by path-page pushdown then
        // produces a query Firestore rejects.
        let mut query = query();
        query.filters.push(QueryFilter {
            field: "ts".to_string(),
            op: QueryOp::Eq,
            value: Value::Timestamp(crate::value::Timestamp { seconds: 100 }),
        });
        assert!(filter_expands_to_range(&query.filters[0]));
        assert!(!can_push_path_page(&query));
    }

    #[test]
    fn path_page_pushdown_excludes_int_filters_from_server_coverage() {
        // #404: an `Int` `==` filter narrows candidates but may return a
        // `Double` row the local matcher drops, so the server's page is not
        // the final page.
        let mut query = query();
        query.filters.push(QueryFilter {
            field: "n".to_string(),
            op: QueryOp::Eq,
            value: Value::Int(1),
        });
        assert!(!can_push_path_page(&query));
    }

    #[test]
    fn aggregation_covers_filters_only_when_every_filter_is_transmitted() {
        assert!(aggregation_covers_filters(&[]));
        // Firestore compares `Int` and `Double` as numbers (#404), but the
        // local matcher treats `Double` as `Opaque`. An `Int` filter still
        // narrows candidates but cannot be counted as server-complete.
        assert!(!aggregation_covers_filters(&[QueryFilter {
            field: "age".to_string(),
            op: QueryOp::Ge,
            value: Value::Int(20),
        }]));
        assert!(!aggregation_covers_filters(&[QueryFilter {
            field: "age".to_string(),
            op: QueryOp::Eq,
            value: Value::Int(1),
        }]));
        assert!(aggregation_covers_filters(&[QueryFilter {
            field: "name".to_string(),
            op: QueryOp::Eq,
            value: Value::Str("alice".to_string()),
        }]));
        assert!(aggregation_covers_filters(&[QueryFilter {
            field: "ts".to_string(),
            op: QueryOp::Eq,
            value: Value::Timestamp(crate::value::Timestamp { seconds: 100 }),
        }]));
        // Candidate narrowing transmits only the first of these complete
        // filters; aggregation must fall back instead of over-counting (#525).
        assert!(!aggregation_covers_filters(&[
            QueryFilter {
                field: "kind".to_string(),
                op: QueryOp::Eq,
                value: Value::Str("match".to_string()),
            },
            QueryFilter {
                field: "active".to_string(),
                op: QueryOp::Eq,
                value: Value::Bool(true),
            },
        ]));
        assert!(!aggregation_covers_filters(&[QueryFilter {
            field: "tags".to_string(),
            op: QueryOp::ArrayContains,
            value: Value::Str("x".to_string()),
        }]));
        assert!(!aggregation_covers_filters(&[
            QueryFilter {
                field: "age".to_string(),
                op: QueryOp::Ge,
                value: Value::Int(20),
            },
            QueryFilter {
                field: "active".to_string(),
                op: QueryOp::Eq,
                value: Value::Bool(true),
            },
        ]));
    }

    #[test]
    fn count_aggregation_uses_unshaped_count_star_query() {
        let aggregation =
            count_aggregation_query(structured_query("p", "users", false, &[]).unwrap()).unwrap();
        assert_eq!(aggregation.aggregations.len(), 1);
        assert_eq!(aggregation.aggregations[0].alias, COUNT_ALIAS);
        assert!(matches!(
            aggregation.aggregations[0].operator.as_ref(),
            Some(structured_aggregation_query::aggregation::Operator::Count(
                structured_aggregation_query::aggregation::Count { up_to: None }
            ))
        ));
        let Some(structured_aggregation_query::QueryType::StructuredQuery(query)) =
            aggregation.query_type
        else {
            panic!("expected structured count query");
        };
        assert_eq!(query.offset, 0);
        assert_eq!(query.limit, None);
        assert!(query.order_by.is_empty());
    }

    #[test]
    fn build_where_encodes_doc_refs_for_reference_operators() {
        let ref_value = || {
            Value::DocRef(crate::value::DocRef {
                path: "users/owner".to_string(),
            })
        };
        let cases = [
            (QueryOp::Eq, ref_value()),
            (QueryOp::In, Value::Array(vec![ref_value()])),
            (QueryOp::ArrayContains, ref_value()),
        ];
        for (op, value) in cases {
            let filter = build_where(
                "query-project",
                &[QueryFilter {
                    field: "owner".to_string(),
                    op,
                    value,
                }],
            )
            .unwrap()
            .unwrap();
            let Some(structured_query::filter::FilterType::FieldFilter(field_filter)) =
                filter.filter_type
            else {
                panic!("expected field filter for {op:?}");
            };
            let encoded = field_filter.value.expect("filter value");
            match op {
                QueryOp::In => {
                    let Some(gcloud_sdk::google::firestore::v1::value::ValueType::ArrayValue(
                        values,
                    )) = encoded.value_type
                    else {
                        panic!("expected array filter value");
                    };
                    assert_eq!(values.values.len(), 1);
                    assert_eq!(
                        values.values[0].value_type,
                        Some(
                            gcloud_sdk::google::firestore::v1::value::ValueType::ReferenceValue(
                                "projects/query-project/databases/(default)/documents/users/owner"
                                    .to_string()
                            )
                        )
                    );
                }
                QueryOp::Eq | QueryOp::ArrayContains => assert_eq!(
                    encoded.value_type,
                    Some(
                        gcloud_sdk::google::firestore::v1::value::ValueType::ReferenceValue(
                            "projects/query-project/databases/(default)/documents/users/owner"
                                .to_string()
                        )
                    )
                ),
                other => panic!("unexpected test case: {other:?}"),
            }
        }
    }

    fn field_filters(filter: structured_query::Filter) -> Vec<structured_query::FieldFilter> {
        match filter.filter_type {
            Some(structured_query::filter::FilterType::FieldFilter(field_filter)) => {
                vec![field_filter]
            }
            Some(structured_query::filter::FilterType::CompositeFilter(composite)) => composite
                .filters
                .into_iter()
                .map(|part| match part.filter_type {
                    Some(structured_query::filter::FilterType::FieldFilter(field_filter)) => {
                        field_filter
                    }
                    other => panic!("expected field filter part, got {other:?}"),
                })
                .collect(),
            other => panic!("expected field or composite filter, got {other:?}"),
        }
    }

    fn timestamp_parts(value: &gcloud_sdk::google::firestore::v1::Value) -> (i64, i32) {
        match &value.value_type {
            Some(firestore_value::ValueType::TimestampValue(ts)) => (ts.seconds, ts.nanos),
            other => panic!("expected timestamp value, got {other:?}"),
        }
    }

    /// Wire bounds for a Flare second: inclusive start/end of that second.
    fn covers_stored_nanos(seconds: i64, nanos: i32, lower: (i64, i32), upper: (i64, i32)) -> bool {
        let stored = (seconds, nanos);
        stored >= lower && stored <= upper
    }

    #[test]
    fn build_where_expands_timestamp_equality_to_the_flare_second() {
        let filter = build_where(
            "p",
            &[QueryFilter {
                field: "ts".to_string(),
                op: QueryOp::Eq,
                value: Value::Timestamp(crate::value::Timestamp { seconds: 100 }),
            }],
        )
        .unwrap()
        .unwrap();
        let parts = field_filters(filter);
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0].op,
            structured_query::field_filter::Operator::GreaterThanOrEqual as i32
        );
        assert_eq!(
            parts[1].op,
            structured_query::field_filter::Operator::LessThanOrEqual as i32
        );
        let lower = timestamp_parts(parts[0].value.as_ref().unwrap());
        let upper = timestamp_parts(parts[1].value.as_ref().unwrap());
        assert_eq!(lower, (100, 0));
        assert_eq!(upper, (100, MAX_TIMESTAMP_NANOS));

        // Second start, mid-second, and adjacent seconds: only the matching
        // second stays inside the server prefilter window.
        let fixtures = [
            (100, 0, true),
            (100, 500_000_000, true),
            (100, MAX_TIMESTAMP_NANOS, true),
            (99, MAX_TIMESTAMP_NANOS, false),
            (101, 0, false),
        ];
        for (seconds, nanos, keep) in fixtures {
            assert_eq!(
                covers_stored_nanos(seconds, nanos, lower, upper),
                keep,
                "seconds={seconds} nanos={nanos}"
            );
        }
    }

    #[test]
    fn build_where_timestamp_ranges_match_flare_second_precision() {
        let cases = [
            (
                QueryOp::Ge,
                structured_query::field_filter::Operator::GreaterThanOrEqual,
                (100, 0),
            ),
            (
                QueryOp::Gt,
                structured_query::field_filter::Operator::GreaterThan,
                (100, MAX_TIMESTAMP_NANOS),
            ),
            (
                QueryOp::Lt,
                structured_query::field_filter::Operator::LessThan,
                (100, 0),
            ),
            (
                QueryOp::Le,
                structured_query::field_filter::Operator::LessThanOrEqual,
                (100, MAX_TIMESTAMP_NANOS),
            ),
        ];
        for (op, wire_op, bound) in cases {
            let filter = build_where(
                "p",
                &[QueryFilter {
                    field: "ts".to_string(),
                    op,
                    value: Value::Timestamp(crate::value::Timestamp { seconds: 100 }),
                }],
            )
            .unwrap()
            .unwrap();
            let parts = field_filters(filter);
            assert_eq!(parts.len(), 1, "{op:?}");
            assert_eq!(parts[0].op, wire_op as i32, "{op:?}");
            assert_eq!(
                timestamp_parts(parts[0].value.as_ref().unwrap()),
                bound,
                "{op:?}"
            );
        }
    }

    #[test]
    fn timestamp_equality_remains_a_server_prefilter() {
        assert!(is_server_prefilter_safe(&QueryFilter {
            field: "ts".to_string(),
            op: QueryOp::Eq,
            value: Value::Timestamp(crate::value::Timestamp { seconds: 1 }),
        }));
    }
}
