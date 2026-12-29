use std::time::Duration;

/// Configuration for the Solana HyperSync client.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Base URL of the HyperSync server (e.g. "https://solana.hypersync.xyz").
    pub url: String,
    /// Bearer token for authenticated requests.
    pub bearer_token: Option<String>,
    /// Timeout for individual HTTP requests.
    pub http_req_timeout: Duration,
    /// Maximum number of retries per request.
    pub max_num_retries: u32,
    /// Base delay for exponential backoff retries.
    pub retry_base_ms: u64,
    /// Maximum delay for exponential backoff retries.
    pub retry_ceiling_ms: u64,
    /// Whether to proactively sleep when the rate limit is exhausted instead of
    /// sending requests that will be rejected with 429.
    ///
    /// Enabled by default. Set to `false` to opt out and handle rate limits yourself.
    pub proactive_rate_limit_sleep: bool,
    /// Whether to let the server cache query bodies so later pages of the same
    /// query send a short id instead of the whole body.
    ///
    /// Enabled by default. Against a server without the cache this costs
    /// nothing: the client only sends ids the server has handed it.
    pub enable_query_cache: bool,
    /// Whether to ask the server for Arrow layout 2, a compact encoding of the
    /// same data that is much smaller on the wire.
    ///
    /// Enabled by default. Servers without support ignore the request. Every
    /// method returns the same types and values either way.
    pub enable_arrow_layout_2: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            bearer_token: None,
            http_req_timeout: Duration::from_secs(30),
            max_num_retries: 12,
            retry_base_ms: 500,
            retry_ceiling_ms: 5_000,
            proactive_rate_limit_sleep: true,
            enable_query_cache: true,
            enable_arrow_layout_2: true,
        }
    }
}

/// Configuration for concurrent streaming.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// Number of slots to request per chunk.
    pub batch_size: u64,
    /// Maximum batch size (for adaptive sizing).
    pub max_batch_size: u64,
    /// Minimum batch size (for adaptive sizing).
    pub min_batch_size: u64,
    /// Number of concurrent in-flight requests.
    pub concurrency: usize,
    /// Response byte threshold above which batch size shrinks.
    pub response_bytes_ceiling: u64,
    /// Response byte threshold below which batch size grows.
    pub response_bytes_floor: u64,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            batch_size: 1_000,
            max_batch_size: 200_000,
            min_batch_size: 100,
            concurrency: 10,
            response_bytes_ceiling: 500_000,
            response_bytes_floor: 250_000,
        }
    }
}
