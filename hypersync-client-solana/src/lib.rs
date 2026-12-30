pub mod arrow_reader;
pub mod config;
pub mod decode;
pub mod from_arrow;
pub mod rate_limit;
pub mod simple_types;
pub mod stream;
pub mod types;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use arrow::record_batch::RecordBatch;
use tokio::sync::mpsc;

use config::{ClientConfig, StreamConfig};
use hypersync_solana_net_types::query::SolanaQuery;
pub use rate_limit::{QueryResponseWithRateLimit, RateLimitInfo};
use simple_types::SolanaResponse;
use types::QueryResponse;

/// Solana HyperSync client.
///
/// Thread-safe and cheap to clone (wraps an `Arc`).
#[derive(Clone)]
pub struct Client {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    http: reqwest::Client,
    base_url: String,
    config: ClientConfig,
    /// Last observed rate limit headers and when they were captured, for the
    /// proactive sleep in [`Client::wait_for_rate_limit`].
    rate_limit_state: std::sync::Mutex<Option<(RateLimitInfo, Instant)>>,
    /// Server-issued query ids, keyed by [`query_cache_key`]. Only ids a
    /// server handed back are ever sent, so the client never has to match the
    /// server's hashing, and an old server simply never fills this.
    query_ids: std::sync::Mutex<HashMap<QueryCacheKey, QueryIdState>>,
}

/// Per-query cache state on the client.
#[derive(Default)]
struct QueryIdState {
    /// The last id the server issued for this query, if any.
    id: Option<String>,
    /// Misses since the last by-id hit.
    misses: u32,
    /// After [`MAX_CONSECUTIVE_MISSES`], the cache is skipped for this query
    /// until then (e.g. replicas without a shared cache that keep missing).
    paused_until: Option<Instant>,
}

/// Request header asking the server to cache the body.
const QUERY_CACHE_HEADER: &str = "x-hypersync-query-cache";
/// Response header carrying the id of a cached body.
const QUERY_ID_HEADER: &str = "x-hypersync-query-id";
/// Header naming the Arrow layout: asked for on requests, and carried back by a
/// response that uses it.
const ARROW_LAYOUT_HEADER: &str = "x-hypersync-arrow-layout";
/// The only layout this client reads.
const ARROW_LAYOUT: &str = "2";
/// Distinct queries remembered per client; one entry is evicted past this.
const MAX_QUERY_IDS: usize = 1024;
/// Consecutive by-id misses after which a query stops using the cache for
/// [`MISS_COOLDOWN`], so a deployment that always misses costs one request
/// per page again instead of two.
const MAX_CONSECUTIVE_MISSES: u32 = 3;
const MISS_COOLDOWN: Duration = Duration::from_secs(5 * 60);

type QueryCacheKey = [u8; 32];

/// Identifies a query independent of its slot range, so every page of one
/// query shares a key.
fn query_cache_key(query: &SolanaQuery) -> Result<QueryCacheKey> {
    use sha2::Digest;
    let canonical = SolanaQuery {
        from_slot: 0,
        to_slot: None,
        ..query.clone()
    };
    let json = serde_json::to_vec(&canonical).context("serialize query for cache key")?;
    Ok(sha2::Sha256::digest(json).into())
}

/// Body of `POST /query/arrow/by-id`.
#[derive(serde::Serialize)]
struct QueryById<'a> {
    query_id: &'a str,
    from_slot: u64,
    to_slot: Option<u64>,
}

/// Outcome of a single query POST, before retry logic.
enum PostError {
    /// Server responded with 429 Too Many Requests.
    RateLimited(RateLimitInfo),
    /// The query worked, but its response is not in layout 2. Asking again
    /// gives the same answer.
    OtherLayout(RateLimitInfo),
    /// Any other request or server error.
    Other(anyhow::Error),
}

impl Client {
    /// Create a new client with the given configuration.
    pub fn new(config: ClientConfig) -> Result<Self> {
        // hscs stands for hypersync client solana.
        let user_agent = format!("hscs/{}", env!("CARGO_PKG_VERSION"));
        Self::new_with_agent(config, user_agent)
    }

    /// Create a new client with the given configuration and a custom user agent.
    ///
    /// This mirrors the EVM and Fuel HyperSync clients and is intended for use by
    /// language bindings (Node.js) and downstream tools that want to identify
    /// themselves to the server.
    pub fn new_with_agent(config: ClientConfig, user_agent: impl Into<String>) -> Result<Self> {
        anyhow::ensure!(!config.url.is_empty(), "url must not be empty");

        let mut builder = reqwest::Client::builder()
            .timeout(config.http_req_timeout)
            .user_agent(user_agent.into());

        if let Some(ref token) = config.bearer_token {
            use reqwest::header;
            let mut headers = header::HeaderMap::new();
            let val = header::HeaderValue::from_str(&format!("Bearer {}", token))
                .context("invalid bearer token")?;
            headers.insert(header::AUTHORIZATION, val);
            builder = builder.default_headers(headers);
        }

        let http = builder.build().context("build HTTP client")?;
        let base_url = config.url.trim_end_matches('/').to_owned();

        Ok(Self {
            inner: Arc::new(ClientInner {
                http,
                base_url,
                config,
                rate_limit_state: std::sync::Mutex::new(None),
                query_ids: std::sync::Mutex::new(HashMap::new()),
            }),
        })
    }

    /// Get the current chain height (latest slot).
    pub async fn get_height(&self) -> Result<u64> {
        let url = format!("{}/height", self.inner.base_url);
        let resp = self
            .request_with_retry(|| self.inner.http.get(&url))
            .await
            .context("get height")?;

        let text = resp.text().await.context("read height response")?;
        text.trim()
            .parse()
            .with_context(|| format!("parse height '{}'", text.trim()))
    }

    /// Execute a single query and return Arrow data, with the column types the
    /// server sent: see [`hypersync_solana_schema::layout2`].
    pub async fn get_arrow(&self, query: &SolanaQuery) -> Result<QueryResponse> {
        Ok(self.get_arrow_with_rate_limit(query).await?.response)
    }

    /// Executes query with retries and returns the response in Arrow format
    /// along with rate limit information from the server.
    ///
    /// This is useful for consumers that want to inspect rate limit headers and
    /// implement their own rate limiting logic in external systems. Retry and
    /// back-off behaviour is identical to [`get_arrow`](Self::get_arrow):
    /// a 429 is slept out against `x-ratelimit-reset` and retried.
    pub async fn get_arrow_with_rate_limit(
        &self,
        query: &SolanaQuery,
    ) -> Result<QueryResponseWithRateLimit<QueryResponse>> {
        let (resp_bytes, rate_limit) = self.post_with_retry(query).await.context("query arrow")?;

        let response =
            arrow_reader::decode_response(&resp_bytes).context("decode arrow response")?;
        Ok(QueryResponseWithRateLimit {
            response,
            rate_limit,
        })
    }

    /// Executes query with retries and returns typed Rust structs along with
    /// rate limit information from the server.
    ///
    /// This is useful for consumers that want to inspect rate limit headers and
    /// implement their own rate limiting logic in external systems. Retry and
    /// back-off behaviour is identical to [`get`](Self::get).
    pub async fn get_with_rate_limit(
        &self,
        query: &SolanaQuery,
    ) -> Result<QueryResponseWithRateLimit<SolanaResponse>> {
        let result = self.get_arrow_with_rate_limit(query).await?;
        Ok(QueryResponseWithRateLimit {
            response: decode_response_tables(result.response)?,
            rate_limit: result.rate_limit,
        })
    }

    /// Execute a query that may span many server responses, paginating automatically.
    /// Returns a single merged response.
    pub async fn collect_arrow(
        self: &Arc<Self>,
        query: SolanaQuery,
        config: StreamConfig,
    ) -> Result<QueryResponse> {
        let mut rx = self.stream_arrow(query, config);
        let mut merged: Option<QueryResponse> = None;
        let mut tables: BTreeMap<&'static str, Vec<RecordBatch>> = BTreeMap::new();

        while let Some(result) = rx.recv().await {
            let mut page = result?;
            for (name, batch) in std::mem::take(&mut page.data.tables) {
                let batches = tables.entry(name).or_default();
                // An empty table still tells its columns, if no page has rows.
                if batch.num_rows() > 0 || batches.is_empty() {
                    if batches.first().is_some_and(|b| b.num_rows() == 0) {
                        batches.clear();
                    }
                    batches.push(batch);
                }
            }
            merged = Some(match merged {
                None => page,
                Some(earlier) => QueryResponse {
                    next_slot: page.next_slot,
                    response_bytes: earlier.response_bytes + page.response_bytes,
                    // Keep the most recent page's guard; a page without one
                    // (head not in memory) must not erase an earlier guard
                    // that still covers merged rows.
                    rollback_guard: page.rollback_guard.or(earlier.rollback_guard),
                    data: page.data,
                },
            });
        }

        let mut merged = merged.ok_or_else(|| anyhow::anyhow!("no data returned"))?;
        // Joined once at the end: per page would copy all earlier rows again.
        for (name, batches) in tables {
            let batch = arrow_reader::join(name, batches)
                .with_context(|| format!("concat {name} batches"))?;
            merged.data.tables.insert(name, batch);
        }
        Ok(merged)
    }

    /// Stream query results with concurrent fetching and adaptive batch sizing.
    ///
    /// Returns an mpsc receiver that yields `QueryResponse` items in slot order.
    pub fn stream_arrow(
        self: &Arc<Self>,
        query: SolanaQuery,
        config: StreamConfig,
    ) -> mpsc::Receiver<Result<QueryResponse>> {
        stream::stream_arrow(self.clone(), query, config)
    }

    /// Execute a single query and return typed Rust structs.
    ///
    /// Like [`Client::get_arrow`], but decodes the Arrow tables into the
    /// `Vec<T>` shapes in [`crate::simple_types`].
    pub async fn get(&self, query: &SolanaQuery) -> Result<SolanaResponse> {
        let arrow = self.get_arrow(query).await?;
        decode_response_tables(arrow)
    }

    /// Execute a query that may span many server responses, paginating
    /// automatically, and return typed Rust structs.
    ///
    /// This is the typed counterpart of [`Client::collect_arrow`].
    pub async fn collect(
        self: &Arc<Self>,
        query: SolanaQuery,
        config: StreamConfig,
    ) -> Result<SolanaResponse> {
        let mut rx = self.stream_arrow(query, config);
        let mut merged: Option<SolanaResponse> = None;
        // Decoded page by page, so the Arrow data of one page is held at a time.
        while let Some(result) = rx.recv().await {
            let page = decode_response_tables(result?)?;
            merged = Some(match merged {
                None => page,
                Some(earlier) => append_page(earlier, page),
            });
        }
        merged.ok_or_else(|| anyhow::anyhow!("no data returned"))
    }

    /// Executes the query POST once. 429 responses become
    /// [`PostError::RateLimited`] with the parsed rate limit headers; every
    /// successful response's headers are returned so callers can track their
    /// quota.
    ///
    /// With a known query id this first sends just the id. A cache miss
    /// (404, or 405 from a proxy without the route) falls back to the full
    /// body within the same attempt; any other error is returned as is, so
    /// an auth or validation failure is not paid for twice.
    async fn post_once(
        &self,
        query: &SolanaQuery,
        cache_key: Option<&QueryCacheKey>,
    ) -> std::result::Result<(Vec<u8>, RateLimitInfo), PostError> {
        let (known_id, use_cache) = match cache_key {
            Some(key) => {
                let ids = self.lock_query_ids();
                match ids.get(key) {
                    Some(st) if st.paused_until.is_some_and(|t| t > Instant::now()) => {
                        (None, false)
                    }
                    Some(st) => (st.id.clone(), true),
                    None => (None, true),
                }
            }
            None => (None, false),
        };
        let mut store = use_cache;

        if let (Some(key), Some(id)) = (cache_key, known_id) {
            let url = format!("{}/query/arrow/by-id", self.inner.base_url);
            let resp = self
                .post_arrow(&url)
                .json(&QueryById {
                    query_id: &id,
                    from_slot: query.from_slot,
                    to_slot: query.to_slot,
                })
                .send()
                .await
                .map_err(|e| {
                    PostError::Other(anyhow::Error::from(e).context("execute http req"))
                })?;
            let status = resp.status();
            if status == reqwest::StatusCode::NOT_FOUND
                || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
            {
                tracing::debug!(%status, "query id not cached, sending the full query");
                store = self.record_query_id_miss(key, &id);
            } else {
                if status.is_success() {
                    if let Some(st) = self.lock_query_ids().get_mut(key) {
                        st.misses = 0;
                    }
                }
                return read_query_response(resp).await;
            }
        }

        let url = format!("{}/query/arrow", self.inner.base_url);
        let mut req = self.post_arrow(&url).json(query);
        if store {
            req = req.header(QUERY_CACHE_HEADER, "store");
        }
        let resp = req
            .send()
            .await
            .map_err(|e| PostError::Other(anyhow::Error::from(e).context("execute http req")))?;
        let issued_id = resp
            .headers()
            .get(QUERY_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let res = read_query_response(resp).await?;
        if let (Some(key), Some(id), true) = (cache_key, issued_id, store) {
            let mut ids = self.lock_query_ids();
            if ids.len() >= MAX_QUERY_IDS && !ids.contains_key(key) {
                if let Some(evict) = ids.keys().next().copied() {
                    ids.remove(&evict);
                }
            }
            ids.entry(*key).or_default().id = Some(id);
        }
        Ok(res)
    }

    /// A POST to one of the Arrow endpoints.
    fn post_arrow(&self, url: &str) -> reqwest::RequestBuilder {
        self.inner
            .http
            .post(url)
            .header(ARROW_LAYOUT_HEADER, ARROW_LAYOUT)
    }

    /// Records a by-id miss for `missed_id` and returns whether the fallback
    /// should still ask the server to store the body. Only clears the id if
    /// it is still the one that missed: a concurrent request may already have
    /// stored a fresh one.
    fn record_query_id_miss(&self, key: &QueryCacheKey, missed_id: &str) -> bool {
        let mut ids = self.lock_query_ids();
        let st = ids.entry(*key).or_default();
        if st.id.as_deref() == Some(missed_id) {
            st.id = None;
            st.misses += 1;
            if st.misses >= MAX_CONSECUTIVE_MISSES {
                tracing::debug!("query id keeps missing, pausing the query cache for this query");
                st.misses = 0;
                st.paused_until = Some(Instant::now() + MISS_COOLDOWN);
                return false;
            }
        }
        true
    }

    /// Executes the query with retries.
    ///
    /// A 429 sleeps until the window resets and retries; other transient errors
    /// use the generic exponential back-off. Once the retries are spent, the
    /// caller receives the accumulated attempt errors.
    async fn post_with_retry(&self, query: &SolanaQuery) -> Result<(Vec<u8>, RateLimitInfo)> {
        let cfg = &self.inner.config;
        let mut err = anyhow::anyhow!("");

        // Proactive throttling: if we know we're rate limited, wait before sending.
        if cfg.proactive_rate_limit_sleep {
            self.wait_for_rate_limit().await;
        }

        // Computed once per call: hashing a large query is not free.
        let cache_key = if cfg.enable_query_cache {
            match query_cache_key(query) {
                Ok(key) => Some(key),
                Err(e) => {
                    tracing::warn!(error = ?e, "query cache key failed, sending full queries");
                    None
                }
            }
        } else {
            None
        };

        for attempt in 0..=cfg.max_num_retries {
            match self.post_once(query, cache_key.as_ref()).await {
                Ok((bytes, rate_limit)) => {
                    self.update_rate_limit_state(&rate_limit);
                    return Ok((bytes, rate_limit));
                }
                Err(PostError::OtherLayout(rate_limit)) => {
                    self.update_rate_limit_state(&rate_limit);
                    anyhow::bail!(
                        "the server did not answer in Arrow layout 2, the only one this client \
                         reads. Either the server is older than layout 2, or layout 2 is turned \
                         off there, or this response holds a value layout 2 cannot represent. \
                         Retrying will not help; hypersync-client-solana 0.3 reads such responses"
                    );
                }
                Err(PostError::RateLimited(rate_limit)) => {
                    self.update_rate_limit_state(&rate_limit);
                    err = err.context(format!(
                        "rate limited by server ({rate_limit}). To increase your rate limits, upgrade your plan at https://envio.dev/app/api-tokens"
                    ));
                    if attempt == cfg.max_num_retries {
                        return Err(err);
                    }

                    let wait_secs = rate_limit.suggested_wait_secs().unwrap_or(1) + 1;
                    tracing::warn!(
                        attempt,
                        %rate_limit,
                        wait_secs,
                        "rate limited by server, waiting before retry. To increase your rate limits, upgrade your plan at https://envio.dev/app/api-tokens. For more info: https://docs.envio.dev/docs/HyperSync/api-tokens"
                    );
                    tokio::time::sleep(Duration::from_secs(wait_secs)).await;
                    continue;
                }
                Err(PostError::Other(e)) => {
                    tracing::warn!(attempt, error = ?e, "Query failed");
                    err = err.context(format!("{e:?}"));
                    if attempt == cfg.max_num_retries {
                        return Err(err);
                    }

                    let delay_ms = cfg.retry_base_ms * 2u64.pow((attempt + 1).min(5));
                    let delay_ms = delay_ms.min(cfg.retry_ceiling_ms);
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }

        Err(err)
    }

    /// Locks the rate limit state, recovering from a poisoned mutex.
    ///
    /// The state is advisory metadata, so a stale value is always preferable to
    /// bricking every later call on a client whose lock holder happened to panic.
    fn lock_rate_limit_state(&self) -> std::sync::MutexGuard<'_, Option<(RateLimitInfo, Instant)>> {
        self.inner
            .rate_limit_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Locks the query id map, recovering from a poisoned mutex (a lost id
    /// only costs a full-body request).
    fn lock_query_ids(&self) -> std::sync::MutexGuard<'_, HashMap<QueryCacheKey, QueryIdState>> {
        self.inner
            .query_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Returns the most recently observed rate limit information, if any.
    ///
    /// Updated after successful and 429 query responses that contain rate limit
    /// headers.
    pub fn rate_limit_info(&self) -> Option<RateLimitInfo> {
        self.lock_rate_limit_state()
            .as_ref()
            .map(|(info, _captured_at)| info.clone())
    }

    /// Waits until the current rate limit window resets, if the client is rate limited.
    ///
    /// Returns immediately if:
    /// - No rate limit information has been observed yet
    /// - There is remaining quota in the current window
    ///
    /// This method is useful for consumers who want to explicitly wait before making
    /// requests, for example when coordinating rate limits across multiple systems.
    pub async fn wait_for_rate_limit(&self) {
        let wait_info = {
            let state = self.lock_rate_limit_state();
            match state.as_ref() {
                Some((info, captured_at)) if info.is_rate_limited() => {
                    info.suggested_wait_secs().map(|secs| {
                        let elapsed = captured_at.elapsed().as_secs();
                        let remaining_wait = secs.saturating_sub(elapsed);
                        (remaining_wait, info.clone())
                    })
                }
                _ => None,
            }
        };
        if let Some((secs, info)) = wait_info {
            if secs > 0 {
                tracing::warn!(
                    rate_limit = %info,
                    wait_secs = secs,
                    "rate limit exhausted, proactively waiting for window reset. To increase your rate limits, upgrade your plan at https://envio.dev/app/api-tokens. For more info: https://docs.envio.dev/docs/HyperSync/api-tokens"
                );
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
        }
    }

    /// Updates the internally tracked rate limit state with the current timestamp.
    fn update_rate_limit_state(&self, rate_limit: &RateLimitInfo) {
        // Only update if the response actually contained rate limit headers
        if rate_limit.limit.is_some()
            || rate_limit.remaining.is_some()
            || rate_limit.reset_secs.is_some()
        {
            *self.lock_rate_limit_state() = Some((rate_limit.clone(), Instant::now()));
        }
    }

    async fn request_with_retry<F>(&self, make_request: F) -> Result<reqwest::Response>
    where
        F: Fn() -> reqwest::RequestBuilder,
    {
        let cfg = &self.inner.config;
        let mut last_err = None;

        for attempt in 0..=cfg.max_num_retries {
            if attempt > 0 {
                let delay_ms = cfg.retry_base_ms * 2u64.pow(attempt.min(5));
                let delay_ms = delay_ms.min(cfg.retry_ceiling_ms);
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            match make_request().send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        return Ok(resp);
                    }
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    tracing::warn!(attempt, status = %status, "Request failed");
                    last_err = Some(anyhow::anyhow!("HTTP {}: {}", status, body));
                }
                Err(e) => {
                    tracing::warn!(attempt, error = ?e, "Request error");
                    last_err = Some(e.into());
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("request failed after retries")))
    }
}

/// Reads a query response: 429 becomes [`PostError::RateLimited`], any other
/// non-success status an error carrying the body.
async fn read_query_response(
    resp: reqwest::Response,
) -> std::result::Result<(Vec<u8>, RateLimitInfo), PostError> {
    let status = resp.status();
    let rate_limit = RateLimitInfo::from_response(&resp);

    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(PostError::RateLimited(rate_limit));
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(PostError::Other(anyhow::anyhow!(
            "query returned {}: {}",
            status,
            body
        )));
    }
    let layout = resp.headers().get(ARROW_LAYOUT_HEADER);
    if layout.map_or(true, |v| v != ARROW_LAYOUT) {
        return Err(PostError::OtherLayout(rate_limit));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| PostError::Other(anyhow::Error::from(e).context("read response body")))?;
    Ok((bytes.into(), rate_limit))
}

/// The rows of both, with the last page's `next_slot` and the latest guard.
fn append_page(mut all: SolanaResponse, page: SolanaResponse) -> SolanaResponse {
    all.next_slot = page.next_slot;
    all.response_bytes += page.response_bytes;
    all.rollback_guard = page.rollback_guard.or(all.rollback_guard);
    all.blocks.extend(page.blocks);
    all.transactions.extend(page.transactions);
    all.instruction_calls.extend(page.instruction_calls);
    all.logs.extend(page.logs);
    all.account_activity.extend(page.account_activity);
    all.rewards.extend(page.rewards);
    all
}

fn decode_response_tables(arrow: QueryResponse) -> Result<SolanaResponse> {
    let mut resp = SolanaResponse {
        next_slot: arrow.next_slot,
        rollback_guard: arrow.rollback_guard,
        response_bytes: arrow.response_bytes,
        ..Default::default()
    };
    for (name, batch) in arrow.data.tables {
        match name {
            "blocks" => {
                resp.blocks = from_arrow::blocks_from_arrow(&batch).context("decode blocks")?
            }
            "transactions" => {
                resp.transactions =
                    from_arrow::transactions_from_arrow(&batch).context("decode transactions")?
            }
            "instruction_calls" => {
                resp.instruction_calls = from_arrow::instruction_calls_from_arrow(&batch)
                    .context("decode instruction_calls")?
            }
            "logs" => resp.logs = from_arrow::logs_from_arrow(&batch).context("decode logs")?,
            "account_activity" => {
                resp.account_activity = from_arrow::account_activity_from_arrow(&batch)
                    .context("decode account_activity")?
            }
            "rewards" => {
                resp.rewards = from_arrow::rewards_from_arrow(&batch).context("decode rewards")?
            }
            other => {
                tracing::debug!(table = other, "ignoring unknown table in response");
            }
        }
    }
    Ok(resp)
}
