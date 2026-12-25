//! Firestore SDK adapter for the local emulator (`FIRESTORE_EMULATOR_HOST`).

mod client;
mod codec;
mod path;
mod writes;

use std::collections::BTreeMap;
use std::env::{self, VarError};
use std::error::Error;
use std::time::Duration;

use gcloud_sdk::google::firestore::v1::{
    batch_get_documents_request, batch_get_documents_response, run_aggregation_query_request,
    run_query_request, structured_aggregation_query, structured_query, value as firestore_value,
    BatchGetDocumentsRequest, BeginTransactionRequest, GetDocumentRequest, RollbackRequest,
    RunAggregationQueryRequest, RunQueryRequest, StructuredAggregationQuery, StructuredQuery,
    Write,
};
use gcloud_sdk::tonic::{Code, Request};

use super::plan::WritePlan;
use super::{Firestore, Page, PreparedQuery, QueryCandidates, QueryFieldPath, WriteOp};
use crate::domain::accounting::TreeBudget;
use crate::domain::paths::DocumentPath;
use crate::limits::{RuntimeLimits, ValueLimits};
use crate::value::{QueryFilter, QueryOp, QueryRef, QuerySource, Shared, Timestamp, Value};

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
    value_limits: ValueLimits,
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
            value_limits: RuntimeLimits::unlimited().value_limits(),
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
        self.value_limits.max_depth
    }

    /// Return the currently configured per-operation deadline.
    pub fn operation_timeout(&self) -> Option<Duration> {
        self.client.operation_timeout
    }

    /// Check the writes of one commit and encode them.
    ///
    /// The Firestore emulator replaces a non-Map intermediate value with a Map,
    /// while the in-memory backend rejects it (spec §6). The adapter therefore
    /// reads each affected document first: an ordinary read outside a
    /// transaction, and the transaction snapshot inside one. Documents that no
    /// write needs to inspect are never read.
    fn prepare_writes(&self, writes: Vec<WriteOp>) -> Result<Vec<Write>, Box<dyn Error>> {
        let plans: Vec<_> = writes
            .into_iter()
            .map(WritePlan::new)
            .collect::<Result<_, _>>()?;
        let sdk_writes = plans
            .iter()
            .map(|plan| {
                writes::build_write(&self.client.project_id, plan, self.value_limits.max_depth)
            })
            .collect::<Result<_, _>>()?;
        writes::validate_write_plans(&plans, |path| {
            let document = if self.transaction_id.is_some() {
                self.transaction_get(path)?
            } else {
                self.get(path)?
            };
            match document {
                Some(Value::Map(fields)) => Ok(Some(fields.into_inner())),
                Some(other) => Err(format!(
                    "document {path} decoded to a non-map value: {}",
                    other.inspect()
                )
                .into()),
                None => Ok(None),
            }
        })?;
        Ok(sdk_writes)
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
    fn get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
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
                self.value_limits.max_depth,
            )
            .map(Some),
            Err(error) if is_not_found(error.as_ref()) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn apply(&mut self, writes: Vec<WriteOp>) -> Result<(), Box<dyn Error>> {
        let sdk_writes = self.prepare_writes(writes)?;
        writes::commit_writes(
            &self.client.db,
            &self.client.runtime,
            self.client.operation_timeout,
            sdk_writes,
            vec![],
        )
    }

    fn run_query(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        let prepared = PreparedQuery::new(query)?;
        self.matches(ServerQuery::new(self, query)?, &prepared)
    }

    fn run_query_page(&self, query: &QueryRef) -> Result<QueryCandidates, Box<dyn Error>> {
        if !can_push_path_page(query) {
            return self.run_query_bounded(query, usize::MAX);
        }
        let prepared = PreparedQuery::new(query)?;
        if query.limit == Some(0) {
            return Ok(Vec::new());
        }
        let mut server_query = ServerQuery::new(self, query)?;
        push_path_page(query, &mut server_query.query)?;
        self.matches(server_query, &prepared)
    }

    fn run_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<QueryCandidates, Box<dyn Error>> {
        let prepared = PreparedQuery::new(query)?;
        if query.limit == Some(0) {
            return Ok(Vec::new());
        }
        let mut page = Page::new(&prepared);
        // Without `offset` and `limit` the script gets the whole page, so the
        // first document that makes it too large can end the RPC.
        let whole = query.offset.is_none() && query.limit.is_none();
        let mut budget = TreeBudget::container(self.value_limits.cost());
        self.for_each_match(
            "query",
            ServerQuery::new(self, query)?,
            &prepared,
            max_results,
            |path, fields| {
                if whole && prepared.has_order_fields(&fields) {
                    budget.charge_value(&Value::Map(fields.clone()))?;
                }
                page.push(path, fields.into_inner());
                Ok(())
            },
        )?;
        Ok(page.finish())
    }

    /// Apply `RuntimeLimits::backend_timeout` to every subsequent RPC.
    fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.set_operation_timeout(timeout);
    }

    fn set_value_limits(&mut self, limits: ValueLimits) {
        self.value_limits = limits;
    }

    fn supports_backend_timeout(&self) -> bool {
        true
    }

    fn count_query_bounded(
        &self,
        query: &QueryRef,
        max_results: usize,
    ) -> Result<i64, Box<dyn Error>> {
        let prepared = PreparedQuery::new(query)?;
        let server_query = ServerQuery::new(self, query)?;
        // The server cannot be asked for the documents that have the fields of
        // `order_by`.
        if query.order_by.is_empty() && server_selects_exactly(&query.filters) {
            if let Some(count) = run_count_aggregation(self, server_query.clone())? {
                return super::bounded_count_result(count, max_results);
            }
        }
        let mut count = 0;
        self.for_each_match(
            "count",
            server_query,
            &prepared,
            max_results,
            |_, fields| {
                count += i64::from(prepared.has_order_fields(&fields));
                Ok(())
            },
        )?;
        Ok(count)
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

    fn transaction_get(&self, path: &DocumentPath) -> Result<Option<Value>, Box<dyn Error>> {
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
                    self.value_limits.max_depth,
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
        let sdk_writes = self.prepare_writes(writes)?;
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

/// Whether the server can cut the page out of the documents, ordered by their
/// paths. It wants the field of a range at the start of the order, and gets a
/// time as a range.
fn can_push_path_page(query: &QueryRef) -> bool {
    let range = |filter: &QueryFilter| {
        filter.op != QueryOp::Eq || matches!(filter.value, Value::Timestamp(_))
    };
    let fits = |count: Option<usize>| count.is_none_or(|count| i32::try_from(count).is_ok());
    (query.offset.is_some() || query.limit.is_some())
        && matches!(query.source, QuerySource::Collection(_))
        && query.order_by.is_empty()
        && server_selects_exactly(&query.filters)
        && !query.filters.iter().any(range)
        && fits(query.offset)
        && fits(query.limit)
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

fn count_aggregation_query(query: StructuredQuery) -> StructuredAggregationQuery {
    StructuredAggregationQuery {
        aggregations: vec![structured_aggregation_query::Aggregation {
            alias: COUNT_ALIAS.to_string(),
            operator: Some(structured_aggregation_query::aggregation::Operator::Count(
                structured_aggregation_query::aggregation::Count { up_to: None },
            )),
        }],
        query_type: Some(structured_aggregation_query::QueryType::StructuredQuery(
            query,
        )),
    }
}

/// `None` は aggregation RPC 非対応、または aggregation row を返さない場合。
/// 呼び出し側はこの印字を全件クエリへのフォールバックに使う。
fn run_count_aggregation(
    fs: &FirestoreEmulator,
    ServerQuery { parent, query }: ServerQuery,
) -> Result<Option<i64>, Box<dyn Error>> {
    let db = &fs.client.db;
    let query = count_aggregation_query(query);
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

/// The candidates that the server is asked for. Its filters only reduce their
/// number, `PreparedQuery` decides which of them match.
#[derive(Clone)]
struct ServerQuery {
    parent: String,
    query: StructuredQuery,
}

impl ServerQuery {
    fn new(fs: &FirestoreEmulator, query: &QueryRef) -> Result<Self, Box<dyn Error>> {
        let project_id = &fs.client.project_id;
        let (parent, collection_id, all_descendants) = match &query.source {
            QuerySource::Collection(path) => match path.rsplit_once('/') {
                Some((document, id)) => (path::document_name(project_id, document), id, false),
                None => (path::document_root(project_id), path.as_str(), false),
            },
            QuerySource::CollectionGroup(id) => {
                (path::document_root(project_id), id.as_str(), true)
            }
        };
        Ok(Self {
            parent,
            query: structured_query(collection_id, all_descendants, &query.filters),
        })
    }
}

impl FirestoreEmulator {
    fn matches(
        &self,
        server_query: ServerQuery,
        prepared: &PreparedQuery,
    ) -> Result<QueryCandidates, Box<dyn Error>> {
        let mut matches = Vec::new();
        self.for_each_match(
            "query",
            server_query,
            prepared,
            usize::MAX,
            |path, fields| {
                matches.push((path, fields.into_inner()));
                Ok(())
            },
        )?;
        Ok(matches)
    }

    /// Hand every match to `visit` as soon as it has arrived. An error of
    /// `visit` ends the RPC.
    ///
    /// The first match beyond `max_results` ends the call with an error, and
    /// with it the RPC. The budget is not compared with the number of
    /// candidates: the server sends more of them than there are matches, and a
    /// query has to be refused by both backends or by none.
    fn for_each_match(
        &self,
        operation: &'static str,
        ServerQuery { parent, query }: ServerQuery,
        prepared: &PreparedQuery,
        max_results: usize,
        mut visit: impl FnMut(
            DocumentPath,
            Shared<BTreeMap<String, Value>>,
        ) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        let db = &self.client.db;
        let mut remaining = max_results;
        client::run_operation(
            &self.client.runtime,
            self.client.operation_timeout,
            operation,
            async {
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
                while let Some(row) = stream.message().await? {
                    let Some(document) = row.document else {
                        continue;
                    };
                    let path = path::relative_document_name_for(
                        &document.name,
                        &self.client.project_id,
                        path::DEFAULT_DATABASE_ID,
                    )?;
                    let Value::Map(fields) = codec::decode_document_bounded(
                        &document,
                        db.get_documents_path(),
                        self.value_limits.max_depth,
                    )?
                    else {
                        return Err("query result must be a map".into());
                    };
                    if !prepared.matches(&path, &fields) {
                        continue;
                    }
                    remaining = remaining
                        .checked_sub(1)
                        .ok_or_else(|| super::query_result_limit_error(max_results))?;
                    visit(path, fields)?;
                }
                Ok::<_, Box<dyn Error>>(())
            },
        )
    }
}

fn is_not_found(error: &(dyn Error + 'static)) -> bool {
    error
        .downcast_ref::<gcloud_sdk::tonic::Status>()
        .is_some_and(|status| status.code() == Code::NotFound)
}

/// Whether the server selects the same documents as Flare, so that it can also
/// count them or cut out a page. It gets only one filter, and to it a Double
/// can be equal to an Int.
fn server_selects_exactly(filters: &[QueryFilter]) -> bool {
    match filters {
        [] => true,
        [filter] => server_filter(filter).is_some() && !matches!(filter.value, Value::Int(_)),
        _ => false,
    }
}

fn structured_query(
    collection_id: &str,
    all_descendants: bool,
    filters: &[QueryFilter],
) -> StructuredQuery {
    StructuredQuery {
        from: vec![structured_query::CollectionSelector {
            collection_id: collection_id.to_string(),
            all_descendants,
        }],
        r#where: filters.iter().find_map(server_filter),
        ..StructuredQuery::default()
    }
}

/// What the server can check of `filter`. It must not drop a document that
/// Flare selects, so it gets only the comparisons that mean the same to both.
fn server_filter(filter: &QueryFilter) -> Option<structured_query::Filter> {
    use firestore_value::ValueType;
    use structured_query::field_filter::Operator;
    use structured_query::filter::FilterType;

    let field = QueryFieldPath::parse(&filter.field).ok()?;
    // The server would need the full name of the document.
    if field.is_document_id() {
        return None;
    }
    let op = match filter.op {
        QueryOp::Eq => Operator::Equal,
        QueryOp::Gt => Operator::GreaterThan,
        QueryOp::Ge => Operator::GreaterThanOrEqual,
        QueryOp::Lt => Operator::LessThan,
        QueryOp::Le => Operator::LessThanOrEqual,
        _ => return None,
    };
    let compare = |op: Operator, value| structured_query::Filter {
        filter_type: Some(FilterType::FieldFilter(structured_query::FieldFilter {
            field: Some(structured_query::FieldReference {
                field_path: field.wire().to_string(),
            }),
            op: op.into(),
            value: Some(gcloud_sdk::google::firestore::v1::Value {
                value_type: Some(value),
            }),
        })),
    };
    Some(match &filter.value {
        Value::Int(number) => compare(op, ValueType::IntegerValue(*number)),
        Value::Str(text) => compare(op, ValueType::StringValue(text.to_string())),
        Value::Bool(value) => compare(op, ValueType::BooleanValue(*value)),
        // A time stands for a whole second, but the server keeps nanoseconds.
        Value::Timestamp(Timestamp { seconds }) => {
            let at = |nanos| {
                let seconds = *seconds;
                ValueType::TimestampValue(prost_types::Timestamp { seconds, nanos })
            };
            let (first, last) = (at(0), at(999_999_999));
            match op {
                Operator::Equal => structured_query::Filter {
                    filter_type: Some(FilterType::CompositeFilter(
                        structured_query::CompositeFilter {
                            op: structured_query::composite_filter::Operator::And.into(),
                            filters: vec![
                                compare(Operator::GreaterThanOrEqual, first),
                                compare(Operator::LessThanOrEqual, last),
                            ],
                        },
                    )),
                },
                Operator::GreaterThan | Operator::LessThanOrEqual => compare(op, last),
                _ => compare(op, first),
            }
        }
        _ => return None,
    })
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

    fn filter(op: QueryOp, value: Value) -> QueryFilter {
        QueryFilter {
            field: "f".to_string(),
            op,
            value,
        }
    }

    fn time(seconds: i64) -> Value {
        Value::Timestamp(Timestamp { seconds })
    }

    /// The operators and values of the comparisons in a filter.
    fn comparisons(filter: structured_query::Filter) -> Vec<(i32, firestore_value::ValueType)> {
        use structured_query::filter::FilterType;
        match filter.filter_type.unwrap() {
            FilterType::FieldFilter(filter) => {
                assert_eq!(filter.field.unwrap().field_path, "f");
                vec![(filter.op, filter.value.unwrap().value_type.unwrap())]
            }
            FilterType::CompositeFilter(all) => {
                all.filters.into_iter().flat_map(comparisons).collect()
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_server_gets_the_comparisons_that_mean_the_same_to_it() {
        use firestore_value::ValueType::{BooleanValue, IntegerValue, StringValue, TimestampValue};
        use structured_query::field_filter::Operator;
        let at = |nanos| {
            TimestampValue(prost_types::Timestamp {
                seconds: 100,
                nanos,
            })
        };
        let last = 999_999_999;
        let cases = [
            (
                QueryOp::Eq,
                Value::Int(3),
                vec![(Operator::Equal, IntegerValue(3))],
            ),
            (
                QueryOp::Eq,
                Value::Bool(true),
                vec![(Operator::Equal, BooleanValue(true))],
            ),
            (
                QueryOp::Ge,
                Value::from("a"),
                vec![(Operator::GreaterThanOrEqual, StringValue("a".to_string()))],
            ),
            (
                QueryOp::Eq,
                time(100),
                vec![
                    (Operator::GreaterThanOrEqual, at(0)),
                    (Operator::LessThanOrEqual, at(last)),
                ],
            ),
            (
                QueryOp::Gt,
                time(100),
                vec![(Operator::GreaterThan, at(last))],
            ),
            (
                QueryOp::Ge,
                time(100),
                vec![(Operator::GreaterThanOrEqual, at(0))],
            ),
            (QueryOp::Lt, time(100), vec![(Operator::LessThan, at(0))]),
            (
                QueryOp::Le,
                time(100),
                vec![(Operator::LessThanOrEqual, at(last))],
            ),
        ];
        for (op, value, expected) in cases {
            let sent = server_filter(&filter(op, value)).unwrap();
            let expected: Vec<_> = expected
                .into_iter()
                .map(|(op, value)| (op as i32, value))
                .collect();
            assert_eq!(comparisons(sent), expected, "{op:?}");
        }

        let name = QueryFilter {
            field: "__name__".to_string(),
            ..filter(QueryOp::Eq, Value::from("users/a"))
        };
        let list = || Value::from(vec![Value::Int(1)]);
        for filter in [
            name,
            filter(QueryOp::Ne, Value::Int(1)),
            filter(QueryOp::In, list()),
            filter(QueryOp::NotIn, list()),
            filter(QueryOp::ArrayContains, Value::Int(1)),
            filter(QueryOp::ArrayContainsAny, list()),
            filter(QueryOp::Eq, Value::Nil),
            filter(QueryOp::Eq, list()),
            filter(QueryOp::Eq, Value::Bytes(vec![1].into())),
        ] {
            assert_eq!(server_filter(&filter), None, "{filter:?}");
        }
    }

    #[test]
    fn the_server_counts_and_pages_only_what_it_selects_exactly() {
        let text = || filter(QueryOp::Eq, Value::from("a"));
        // Filters, whether the server can count, and whether it can page.
        let cases = [
            (vec![], true, true),
            (vec![text()], true, true),
            // The range would have to be in the order.
            (vec![filter(QueryOp::Ge, Value::from("a"))], true, false),
            (vec![filter(QueryOp::Eq, time(100))], true, false),
            // To the server, 1 and 1.0 are equal (#404).
            (vec![filter(QueryOp::Eq, Value::Int(1))], false, false),
            // It does not get this one.
            (
                vec![filter(QueryOp::ArrayContains, Value::from("a"))],
                false,
                false,
            ),
            // It gets only the first one (#525).
            (vec![text(), text()], false, false),
        ];
        for (filters, count, page) in cases {
            assert_eq!(server_selects_exactly(&filters), count, "{filters:?}");
            let query = QueryRef {
                filters,
                ..page_of_users()
            };
            assert_eq!(can_push_path_page(&query), page, "{query:?}");
        }
    }

    fn page_of_users() -> QueryRef {
        QueryRef {
            source: QuerySource::Collection("users".parse().unwrap()),
            filters: vec![],
            order_by: vec![],
            offset: Some(2),
            limit: Some(3),
        }
    }

    #[test]
    fn the_server_pages_a_collection_in_the_order_of_the_paths() {
        let refused = [
            QueryRef {
                source: QuerySource::CollectionGroup("users".parse().unwrap()),
                ..page_of_users()
            },
            QueryRef {
                order_by: vec![("ord".to_string(), crate::value::Direction::Asc)],
                ..page_of_users()
            },
            QueryRef {
                offset: None,
                limit: None,
                ..page_of_users()
            },
            QueryRef {
                offset: Some(i32::MAX as usize + 1),
                ..page_of_users()
            },
        ];
        for query in refused {
            assert!(!can_push_path_page(&query), "{query:?}");
        }

        let mut query = structured_query("users", false, &[]);
        push_path_page(&page_of_users(), &mut query).unwrap();
        assert_eq!((query.offset, query.limit), (2, Some(3)));
        let order: Vec<_> = query
            .order_by
            .iter()
            .map(|order| order.field.as_ref().unwrap().field_path.as_str())
            .collect();
        assert_eq!(order, ["__name__"]);
    }

    #[test]
    fn count_aggregation_uses_unshaped_count_star_query() {
        let query = structured_query("users", false, &[]);
        let aggregation = count_aggregation_query(query);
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
}
