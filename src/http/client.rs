use crate::errors::{ClobError, ClobResult};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Response};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Static set of default headers shared by every request method.
///
/// Building this map once (rather than per-call) saves a few microseconds and
/// avoids per-call allocation of the four owned `String`s. Caller-provided
/// headers can still override these by calling `.headers()` after this map is
/// applied to the request.
static DEFAULT_HEADERS: LazyLock<HeaderMap> = LazyLock::new(|| {
    let mut h = HeaderMap::with_capacity(4);
    h.insert(
        reqwest::header::USER_AGENT,
        HeaderValue::from_static("@polymarket/clob-client"),
    );
    h.insert(reqwest::header::ACCEPT, HeaderValue::from_static("*/*"));
    h.insert(
        reqwest::header::CONNECTION,
        HeaderValue::from_static("keep-alive"),
    );
    h.insert(
        reqwest::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h
});

/// Same as `DEFAULT_HEADERS` but with `Accept-Encoding: gzip` for GET requests.
static DEFAULT_GET_HEADERS: LazyLock<HeaderMap> = LazyLock::new(|| {
    let mut h = DEFAULT_HEADERS.clone();
    h.insert(
        reqwest::header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip"),
    );
    h
});

/// HTTP client for making requests to the CLOB API
pub struct HttpClient {
    client: Client,
    base_url: String,
    geo_block_token: Option<String>,
}

impl HttpClient {
    /// Apply the connection-pool / TCP tunings used by every constructor.
    ///
    /// - `pool_max_idle_per_host(8)` keeps a small per-host connection pool so
    ///   bursts of orders don't pay TLS+TCP handshake costs every time.
    /// - `pool_idle_timeout(90s)` matches reqwest's previous default and is
    ///   well within the CLOB load balancer's idle window.
    /// - `tcp_nodelay(true)` disables Nagle's algorithm so small POST bodies
    ///   ship immediately instead of waiting for ACKs to coalesce.
    /// - `tcp_keepalive(30s)` keeps NAT/firewall mappings warm and lets us
    ///   notice broken sockets before the next order tries to use them.
    fn apply_pool_tunings(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        builder
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Some(std::time::Duration::from_secs(90)))
            .tcp_nodelay(true)
            .tcp_keepalive(Some(std::time::Duration::from_secs(30)))
    }

    /// Create a new HTTP client with the given base URL
    pub fn new(base_url: String) -> Self {
        // Constructor stays infallible: fall back to `Client::new()` only if
        // the tuned builder somehow fails (it shouldn't on any supported
        // platform).
        let client = Self::apply_pool_tunings(Client::builder())
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            client,
            base_url,
            geo_block_token: None,
        }
    }

    /// Create a new HTTP client with proxy support
    /// proxy_url format: http://user:pass@host:port
    pub fn with_proxy(base_url: String, proxy_url: &str) -> ClobResult<Self> {
        let proxy = reqwest::Proxy::all(proxy_url)
            .map_err(|e| ClobError::Other(format!("Invalid proxy URL: {}", e)))?;

        let client = Self::apply_pool_tunings(Client::builder().proxy(proxy))
            .build()
            .map_err(|e| ClobError::Other(format!("Failed to build client with proxy: {}", e)))?;

        Ok(Self {
            client,
            base_url,
            geo_block_token: None,
        })
    }

    /// Set a geo-block token for bypassing geographic restrictions
    pub fn with_geo_block_token(mut self, token: String) -> Self {
        self.geo_block_token = Some(token);
        self
    }

    /// Build the final `HeaderMap` for a request: start from the static
    /// defaults appropriate for the HTTP method, then layer caller-provided
    /// headers on top (caller wins, matching the previous semantics where
    /// `entry().or_insert_with()` only set the default when no caller value
    /// was present, but `final_headers` was iterated last so caller values
    /// were the ones actually applied).
    fn build_headers(method: &str, caller: Option<HashMap<String, String>>) -> HeaderMap {
        let mut h = if method == "GET" {
            DEFAULT_GET_HEADERS.clone()
        } else {
            DEFAULT_HEADERS.clone()
        };
        if let Some(caller_headers) = caller {
            for (k, v) in caller_headers {
                if let (Ok(name), Ok(val)) =
                    (HeaderName::try_from(k.as_str()), HeaderValue::try_from(v))
                {
                    // `insert` replaces any existing value for `name`, so
                    // caller-provided headers override the static defaults.
                    h.insert(name, val);
                }
            }
        }
        h
    }

    /// Send a GET request
    pub async fn get<T>(
        &self,
        endpoint: &str,
        headers: Option<HashMap<String, String>>,
        params: Option<HashMap<String, String>>,
    ) -> ClobResult<T>
    where
        T: serde::de::DeserializeOwned,
    {
        let url = format!("{}{}", self.base_url, endpoint);
        let mut request = self
            .client
            .get(&url)
            .headers(Self::build_headers("GET", headers));

        // Add query parameters
        let mut query_params = params.unwrap_or_default();
        if let Some(token) = &self.geo_block_token {
            query_params.insert("geo_block_token".to_string(), token.clone());
        }
        if !query_params.is_empty() {
            request = request.query(&query_params);
        }

        // Send request and handle response
        let response = request.send().await?;
        self.handle_response(response).await
    }

    /// Send a POST request
    pub async fn post<T, B>(
        &self,
        endpoint: &str,
        headers: Option<HashMap<String, String>>,
        body: Option<B>,
        params: Option<HashMap<String, String>>,
    ) -> ClobResult<T>
    where
        T: serde::de::DeserializeOwned,
        B: Serialize,
    {
        let url = format!("{}{}", self.base_url, endpoint);
        let mut request = self
            .client
            .post(&url)
            .headers(Self::build_headers("POST", headers));

        // Add body
        if let Some(body_data) = body {
            request = request.json(&body_data);
        }

        // Add query parameters
        let mut query_params = params.unwrap_or_default();
        if let Some(token) = &self.geo_block_token {
            query_params.insert("geo_block_token".to_string(), token.clone());
        }
        if !query_params.is_empty() {
            request = request.query(&query_params);
        }

        // Send request and handle response
        let response = request.send().await?;
        self.handle_response(response).await
    }

    /// Send a DELETE request
    pub async fn delete<T, B>(
        &self,
        endpoint: &str,
        headers: Option<HashMap<String, String>>,
        body: Option<B>,
        params: Option<HashMap<String, String>>,
    ) -> ClobResult<T>
    where
        T: serde::de::DeserializeOwned,
        B: Serialize,
    {
        let url = format!("{}{}", self.base_url, endpoint);
        let mut request = self
            .client
            .delete(&url)
            .headers(Self::build_headers("DELETE", headers));

        // Add body (for delete with payload)
        if let Some(body_data) = body {
            request = request.json(&body_data);
        }

        // Add query parameters
        let mut query_params = params.unwrap_or_default();
        if let Some(token) = &self.geo_block_token {
            query_params.insert("geo_block_token".to_string(), token.clone());
        }
        if !query_params.is_empty() {
            request = request.query(&query_params);
        }

        // Send request and handle response
        let response = request.send().await?;
        self.handle_response(response).await
    }

    /// Handle HTTP response and parse JSON or return error
    async fn handle_response<T>(&self, response: Response) -> ClobResult<T>
    where
        T: serde::de::DeserializeOwned,
    {
        let status = response.status();
        let url = response.url().clone();

        if status.is_success() {
            // Parse successful response
            let data = response.json::<T>().await.map_err(|e| {
                // Convert reqwest error to JSON error via string. Use
                // the `tracing` log facade rather than `eprintln!` so
                // consumers (e.g. a TUI) can route the message through
                // their normal log layer instead of having raw stderr
                // bytes splatter the screen and break the layout.
                let error_msg = format!("Failed to parse JSON response: {}", e);
                tracing::warn!(target: "rs_clob_client_v2", "{}", error_msg);
                ClobError::Other(error_msg)
            })?;
            Ok(data)
        } else {
            // Handle error response with structured logging via
            // `tracing` (was `eprintln!` to stderr — see comment in
            // success branch above).
            let status_code = status.as_u16();
            let status_text = status.canonical_reason().unwrap_or("Unknown");
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());

            tracing::warn!(
                target: "rs_clob_client_v2",
                status = status_code,
                status_text = %status_text,
                url = %url,
                data = %error_text,
                "CLOB request error"
            );

            Err(ClobError::ApiError {
                message: error_text,
                status: status_code,
            })
        }
    }
}
