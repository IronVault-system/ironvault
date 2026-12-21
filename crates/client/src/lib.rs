//! HTTPS client for the IronVault server API, implementing the shared
//! `BlockSink` (upload) and `BlockReader` (snapshot-scoped read) traits.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use base64::{engine::general_purpose::STANDARD, Engine};
use ironvault_core::backup::BlockSink;
use ironvault_core::config::AgentSettings;
use ironvault_core::manifest::{Manifest, ManifestDraft, SnapshotSummary};
use ironvault_core::restore::BlockReader;
use ironvault_core::{Error as CoreError, Result as CoreResult};
use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use reqwest::StatusCode;
use serde::Deserialize;

#[derive(Clone)]
pub struct RemoteClient {
    base: String,
    auth_header: String,
    http: Client,
    bandwidth_limit_bytes_per_sec: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WhoAmI {
    pub agent_id: String,
    pub scopes: Vec<String>,
}

#[derive(Deserialize)]
struct PutBlockResponse {
    stored: bool,
}

fn to_core(err: anyhow::Error) -> CoreError {
    CoreError::Io(std::io::Error::other(err.to_string()))
}

const MAX_RETRIES: u32 = 3;
const RETRY_BACKOFF_BASE_MS: u64 = 250;

fn retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

fn retry_backoff(attempt: u32) -> Duration {
    let millis = RETRY_BACKOFF_BASE_MS.saturating_mul(1u64 << attempt.min(4));
    Duration::from_millis(millis.min(4_000))
}

fn retry_after_delay(resp: &Response) -> Option<Duration> {
    let value = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    let seconds: u64 = value.trim().parse().ok()?;
    Some(Duration::from_secs(seconds.min(10)))
}

impl RemoteClient {
    fn send_with_retry<F>(
        &self,
        action: &str,
        idempotent: bool,
        mut build: F,
    ) -> anyhow::Result<Response>
    where
        F: FnMut() -> reqwest::blocking::RequestBuilder,
    {
        let mut attempt: u32 = 0;
        loop {
            match build().send() {
                Ok(resp) => {
                    if idempotent && attempt < MAX_RETRIES && retryable_status(resp.status()) {
                        let delay =
                            retry_after_delay(&resp).unwrap_or_else(|| retry_backoff(attempt));
                        std::thread::sleep(delay);
                        attempt += 1;
                        continue;
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    let retryable = if idempotent {
                        true
                    } else {
                        // A snapshot commit is not idempotent: only retry when
                        // the connection could not be established at all.
                        err.is_connect()
                    };
                    if attempt < MAX_RETRIES && retryable {
                        std::thread::sleep(retry_backoff(attempt));
                        attempt += 1;
                        continue;
                    }
                    return Err(anyhow::Error::new(err).context(action.to_string()));
                }
            }
        }
    }

    fn build_http(
        ca_cert: Option<&std::path::Path>,
        client_identity: Option<(&std::path::Path, &std::path::Path)>,
    ) -> anyhow::Result<Client> {
        let mut builder = Client::builder()
            .timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(15));
        if let Some(ca_path) = ca_cert {
            let pem = std::fs::read(ca_path)
                .with_context(|| format!("reading ca_cert {}", ca_path.display()))?;
            let cert = reqwest::Certificate::from_pem(&pem)
                .context("ca_cert is not a valid PEM certificate")?;
            builder = builder.add_root_certificate(cert);
        }
        if let Some((cert_path, key_path)) = client_identity {
            let cert = std::fs::read(cert_path)
                .with_context(|| format!("reading client_cert_file {}", cert_path.display()))?;
            let key = std::fs::read(key_path)
                .with_context(|| format!("reading client_key_file {}", key_path.display()))?;
            let mut pem = cert;
            pem.push(b'\n');
            pem.extend_from_slice(&key);
            let identity = reqwest::Identity::from_pem(&pem)
                .context("client_cert_file/client_key_file are not valid PEM")?;
            builder = builder.identity(identity);
        }
        builder.build().context("building HTTPS client")
    }

    /// Connect to a server using an explicit URL, optional CA certificate,
    /// and bearer token.
    pub fn connect(
        server_url: &str,
        ca_cert: Option<&std::path::Path>,
        token: &str,
    ) -> anyhow::Result<Self> {
        Self::connect_with_identity(server_url, ca_cert, None, token)
    }

    /// Connect with a bearer token and a PEM client certificate/key for mTLS.
    pub fn connect_with_client_cert(
        server_url: &str,
        ca_cert: Option<&std::path::Path>,
        client_cert: Option<&std::path::Path>,
        client_key: Option<&std::path::Path>,
        token: &str,
    ) -> anyhow::Result<Self> {
        let identity = match (client_cert, client_key) {
            (Some(cert), Some(key)) => Some((cert, key)),
            (None, None) => None,
            _ => bail!("client_cert and client_key must be provided together"),
        };
        Self::connect_with_identity(server_url, ca_cert, identity, token)
    }

    fn connect_with_identity(
        server_url: &str,
        ca_cert: Option<&std::path::Path>,
        identity: Option<(&std::path::Path, &std::path::Path)>,
        token: &str,
    ) -> anyhow::Result<Self> {
        let http = Self::build_http(ca_cert, identity)?;
        Ok(Self {
            base: server_url.trim_end_matches('/').to_string(),
            auth_header: format!("Bearer {token}"),
            http,
            bandwidth_limit_bytes_per_sec: None,
        })
    }

    /// Connect to a server using HTTP Basic authentication with a login name
    /// and password (verified against the server's Argon2 password hash).
    pub fn connect_basic(
        server_url: &str,
        ca_cert: Option<&std::path::Path>,
        login: &str,
        password: &str,
    ) -> anyhow::Result<Self> {
        Self::connect_basic_with_identity(server_url, ca_cert, None, login, password)
    }

    /// Connect with HTTP Basic auth and a PEM client certificate/key for mTLS.
    pub fn connect_basic_with_client_cert(
        server_url: &str,
        ca_cert: Option<&std::path::Path>,
        client_cert: Option<&std::path::Path>,
        client_key: Option<&std::path::Path>,
        login: &str,
        password: &str,
    ) -> anyhow::Result<Self> {
        let identity = match (client_cert, client_key) {
            (Some(cert), Some(key)) => Some((cert, key)),
            (None, None) => None,
            _ => bail!("client_cert and client_key must be provided together"),
        };
        Self::connect_basic_with_identity(server_url, ca_cert, identity, login, password)
    }

    fn connect_basic_with_identity(
        server_url: &str,
        ca_cert: Option<&std::path::Path>,
        identity: Option<(&std::path::Path, &std::path::Path)>,
        login: &str,
        password: &str,
    ) -> anyhow::Result<Self> {
        let http = Self::build_http(ca_cert, identity)?;
        let encoded = STANDARD.encode(format!("{login}:{password}"));
        Ok(Self {
            base: server_url.trim_end_matches('/').to_string(),
            auth_header: format!("Basic {encoded}"),
            http,
            bandwidth_limit_bytes_per_sec: None,
        })
    }

    pub fn from_settings(settings: &AgentSettings) -> anyhow::Result<Self> {
        let cert = settings.client_cert_file.as_deref();
        let key = settings.client_key_file.as_deref();
        let mut client = if let Some(login) = &settings.login {
            let password = settings
                .resolve_password()
                .map_err(|e| anyhow::anyhow!(e))?;
            Self::connect_basic_with_client_cert(
                &settings.server_url,
                settings.ca_cert.as_deref(),
                cert,
                key,
                login,
                password.expose(),
            )?
        } else {
            let token = settings.resolve_token().map_err(|e| anyhow::anyhow!(e))?;
            Self::connect_with_client_cert(
                &settings.server_url,
                settings.ca_cert.as_deref(),
                cert,
                key,
                token.expose(),
            )?
        };
        client.bandwidth_limit_bytes_per_sec = settings
            .bandwidth_limit_kib_per_sec
            .map(|kib| kib.saturating_mul(1024));
        Ok(client)
    }

    fn auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&self.auth_header)
                .expect("auth header contains invalid characters"),
        );
        headers
    }

    /// Return the authenticated backup identity and scopes from the server.
    pub fn whoami(&self) -> anyhow::Result<WhoAmI> {
        let resp = self.send_with_retry("checking login", true, || {
            self.http
                .get(self.url("/api/v1/whoami"))
                .headers(self.auth_headers())
        })?;
        let resp = Self::check(resp, "login check")?;
        resp.json().context("parsing login response")
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn check(resp: Response, action: &str) -> anyhow::Result<Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().unwrap_or_default();
        let snippet: String = body.chars().take(300).collect();
        bail!("server returned {status} for {action}: {snippet}");
    }

    pub fn head_block(&self, hash: &str) -> anyhow::Result<bool> {
        let resp = self.send_with_retry("contacting server", true, || {
            self.http
                .head(self.url(&format!("/api/v1/blocks/{hash}")))
                .headers(self.auth_headers())
        })?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let resp = Self::check(resp, "block existence check")?;
        Ok(resp.status() == StatusCode::OK)
    }

    pub fn put_block(&self, hash: &str, data: &[u8]) -> anyhow::Result<bool> {
        let started = Instant::now();
        let resp = self.send_with_retry("uploading block", true, || {
            self.http
                .put(self.url(&format!("/api/v1/blocks/{hash}")))
                .headers(self.auth_headers())
                .body(data.to_vec())
        })?;
        let resp = Self::check(resp, "block upload")?;
        let parsed: PutBlockResponse = resp.json().context("parsing block upload response")?;
        if let Some(limit) = self.bandwidth_limit_bytes_per_sec {
            if limit > 0 {
                let expected = Duration::from_secs_f64(data.len() as f64 / limit as f64);
                let elapsed = started.elapsed();
                if expected > elapsed {
                    std::thread::sleep(expected - elapsed);
                }
            }
        }
        Ok(parsed.stored)
    }

    pub fn commit(&self, draft: &ManifestDraft) -> anyhow::Result<Manifest> {
        let resp = self.send_with_retry("committing snapshot", false, || {
            self.http
                .post(self.url("/api/v1/snapshots"))
                .headers(self.auth_headers())
                .json(draft)
        })?;
        let resp = Self::check(resp, "snapshot commit")?;
        resp.json().context("parsing committed manifest")
    }

    pub fn list_snapshots(&self) -> anyhow::Result<Vec<SnapshotSummary>> {
        let resp = self.send_with_retry("listing snapshots", true, || {
            self.http
                .get(self.url("/api/v1/snapshots"))
                .headers(self.auth_headers())
        })?;
        let resp = Self::check(resp, "snapshot listing")?;
        resp.json().context("parsing snapshot listing")
    }

    pub fn get_manifest(&self, snapshot_id: &str) -> anyhow::Result<Manifest> {
        let resp = self.send_with_retry("fetching snapshot manifest", true, || {
            self.http
                .get(self.url(&format!("/api/v1/snapshots/{snapshot_id}")))
                .headers(self.auth_headers())
        })?;
        let resp = Self::check(resp, "snapshot manifest request")?;
        resp.json().context("parsing manifest")
    }

    pub fn get_snapshot_block(&self, snapshot_id: &str, hash: &str) -> anyhow::Result<Vec<u8>> {
        let resp = self.send_with_retry("fetching block", true, || {
            self.http
                .get(self.url(&format!("/api/v1/snapshots/{snapshot_id}/blocks/{hash}")))
                .headers(self.auth_headers())
        })?;
        let resp = Self::check(resp, "block download")?;
        Ok(resp.bytes().context("reading block body")?.to_vec())
    }
}

impl BlockSink for RemoteClient {
    fn has_block(&self, hash: &str) -> CoreResult<bool> {
        self.head_block(hash).map_err(to_core)
    }

    fn put_block(&self, hash: &str, data: &[u8]) -> CoreResult<bool> {
        RemoteClient::put_block(self, hash, data).map_err(to_core)
    }
}

#[derive(Default)]
struct BlockCache {
    entries: HashMap<String, Arc<Vec<u8>>>,
    bytes: usize,
}

const BLOCK_CACHE_LIMIT_BYTES: usize = 64 * 1024 * 1024;

/// Snapshot-scoped block reader: blocks are fetched through the snapshot the
/// agent is authorized to read, and the server verifies membership. A bounded
/// in-memory cache avoids re-downloading repeated blocks (for example large
/// zero-filled regions in whole-disk images, whose identical chunks repeat
/// thousands of times).
pub struct SnapshotBlockReader<'a> {
    client: &'a RemoteClient,
    snapshot_id: String,
    cache: Mutex<BlockCache>,
}

impl<'a> SnapshotBlockReader<'a> {
    pub fn new(client: &'a RemoteClient, snapshot_id: impl Into<String>) -> Self {
        Self {
            client,
            snapshot_id: snapshot_id.into(),
            cache: Mutex::new(BlockCache::default()),
        }
    }
}

impl<'a> BlockReader for SnapshotBlockReader<'a> {
    fn get_block(&self, hash: &str) -> CoreResult<Vec<u8>> {
        if let Ok(cache) = self.cache.lock() {
            if let Some(data) = cache.entries.get(hash) {
                return Ok((**data).clone());
            }
        }
        let data = self
            .client
            .get_snapshot_block(&self.snapshot_id, hash)
            .map_err(to_core)?;
        if let Ok(mut cache) = self.cache.lock() {
            if data.len() <= BLOCK_CACHE_LIMIT_BYTES {
                if cache.bytes.saturating_add(data.len()) > BLOCK_CACHE_LIMIT_BYTES {
                    cache.entries.clear();
                    cache.bytes = 0;
                }
                cache.bytes += data.len();
                cache
                    .entries
                    .insert(hash.to_string(), Arc::new(data.clone()));
            }
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn retry_policy_classifies_transient_failures() {
        assert!(retryable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(retryable_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(retryable_status(StatusCode::GATEWAY_TIMEOUT));
        assert!(!retryable_status(StatusCode::BAD_REQUEST));
        assert!(!retryable_status(StatusCode::NOT_FOUND));
        assert_eq!(retry_backoff(0), Duration::from_millis(250));
        assert_eq!(retry_backoff(1), Duration::from_millis(500));
        assert_eq!(retry_backoff(10), Duration::from_millis(4_000));
    }

    #[test]
    fn retries_idempotent_requests_on_503_then_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for attempt in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                if attempt < 2 {
                    let body = r#"{"error":"temporarily unavailable"}"#;
                    let resp = format!(
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: 0\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let body = r#"{"agent_id":"laptop","scopes":["backup","read"]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });
        let client = RemoteClient::connect(&format!("http://{addr}"), None, "tok").unwrap();
        let who = client.whoami().unwrap();
        assert_eq!(who.agent_id, "laptop");
        assert_eq!(who.scopes, vec!["backup", "read"]);
        server.join().unwrap();
    }
}
