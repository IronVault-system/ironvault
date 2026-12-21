//! IronVault backup server: HTTPS API for backup agents and server-side
//! retention enforcement. Administrative operations (retention, GC, verify)
//! are performed locally through the server CLI, never over the agent API.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Utc;
use ironvault_core::config::{
    load_server_config, token_hash_hex, AgentAuthConfig, ServerConfig, ServerSettings, SCOPE_ADMIN,
    SCOPE_BACKUP, SCOPE_READ,
};
use ironvault_core::hash::{is_valid_hash, sha256_hex};
use ironvault_core::manifest::{Manifest, ManifestDraft, SnapshotSummary};
use ironvault_core::retention::RetentionPolicy;
use ironvault_core::store::{load_encryption_key, Repository};
use ironvault_core::{Error as CoreError, Result as CoreResult};
use serde::{Deserialize, Serialize};

const UI_INDEX_HTML: &str = include_str!("../web/index.html");
const UI_APP_CSS: &str = include_str!("../web/app.css");
const UI_APP_JS: &str = include_str!("../web/app.js");

/// Maximum accepted request body (large enough for manifests with many files;
/// block uploads are additionally checked against the chunk size limit).
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
struct AgentAuth {
    credential_id: String,
    /// Backup identity this credential maps to.
    agent_id: String,
    token_hash: Option<String>,
    login: Option<String>,
    password_hash: Option<String>,
    scopes: Vec<String>,
}

#[derive(Debug, Clone)]
struct SnapshotAccess {
    manifest: Arc<Manifest>,
    blocks: std::collections::HashSet<String>,
}

#[derive(Debug)]
struct RuntimeConfig {
    config: ServerConfig,
    agents: HashMap<String, AgentAuth>,
}

#[derive(Debug, Clone, Copy)]
struct LoginFailureState {
    failures: u32,
    window_start: Instant,
    locked_until: Option<Instant>,
}

#[derive(Debug)]
struct ConfigReloadOutcome {
    restart_required: bool,
    message: String,
}

#[derive(Debug)]
pub struct AppState {
    repo: Repository,
    /// Path passed to `ironvault-server run --config`, when available. The
    /// web configuration API reads/atomically rewrites this file and writes
    /// its sibling `audit.log`.
    config_path: Option<PathBuf>,
    runtime: RwLock<RuntimeConfig>,
    /// Serializes read-modify-write saves/reloads of the configuration file.
    config_save_lock: Mutex<()>,
    /// Immutable snapshot access cache: manifest + O(1) block membership
    /// set. Snapshots are never mutated after commit; existence is rechecked
    /// cheaply so retention/deletion still revokes access.
    manifest_cache: Mutex<HashMap<String, Arc<SnapshotAccess>>>,
    /// Cache of recently verified Basic auth headers (keyed by SHA-256 of the
    /// base64 credential) to avoid running Argon2 verification on every block
    /// request. Values are `(credential_id, expiry)`.
    basic_cache: Mutex<HashMap<String, (String, Instant)>>,
    /// Consecutive failed Basic login tracking/rate limiting.
    login_failures: Mutex<HashMap<String, LoginFailureState>>,
}

const BASIC_CACHE_TTL: Duration = Duration::from_secs(600);
const LOGIN_MAX_FAILURES: u32 = 5;
const LOGIN_WINDOW: Duration = Duration::from_secs(300);
const LOGIN_LOCKOUT: Duration = Duration::from_secs(300);
const MAX_TRACKED_LOGINS: usize = 4096;

fn build_agent_map(config: &ServerConfig) -> HashMap<String, AgentAuth> {
    let mut agents = HashMap::new();
    for agent in &config.agents {
        agents.insert(
            agent.id.clone(),
            AgentAuth {
                credential_id: agent.id.clone(),
                agent_id: agent.effective_agent_id().to_string(),
                token_hash: agent.token_sha256.clone(),
                login: agent.login.clone(),
                password_hash: agent.password_hash.clone(),
                scopes: agent.scopes.clone(),
            },
        );
    }
    agents
}

fn summarize_config_changes(
    old: &ServerConfig,
    new: &ServerConfig,
    restart_required: bool,
) -> (String, serde_json::Value) {
    let old_agents: HashMap<&str, &AgentAuthConfig> = old
        .agents
        .iter()
        .map(|agent| (agent.id.as_str(), agent))
        .collect();
    let new_agents: HashMap<&str, &AgentAuthConfig> = new
        .agents
        .iter()
        .map(|agent| (agent.id.as_str(), agent))
        .collect();
    let mut added: Vec<&str> = new_agents
        .keys()
        .filter(|id| !old_agents.contains_key(**id))
        .copied()
        .collect();
    let mut removed: Vec<&str> = old_agents
        .keys()
        .filter(|id| !new_agents.contains_key(**id))
        .copied()
        .collect();
    let mut updated: Vec<&str> = new_agents
        .iter()
        .filter(|(id, agent)| {
            old_agents
                .get(**id)
                .is_some_and(|old_agent| old_agent != *agent)
        })
        .map(|(id, _)| *id)
        .collect();
    added.sort_unstable();
    removed.sort_unstable();
    updated.sort_unstable();
    let retention_changed = old.retention != new.retention;
    let server_changed = old.server != new.server;
    let mut parts = Vec::new();
    if server_changed {
        parts.push("server settings changed".to_string());
    }
    if retention_changed {
        parts.push("retention changed".to_string());
    }
    if !added.is_empty() {
        parts.push(format!("agents added: {}", added.join(", ")));
    }
    if !removed.is_empty() {
        parts.push(format!("agents removed: {}", removed.join(", ")));
    }
    if !updated.is_empty() {
        parts.push(format!("agents updated: {}", updated.join(", ")));
    }
    if parts.is_empty() {
        parts.push("no effective changes".to_string());
    }
    let summary = parts.join("; ");
    let details = serde_json::json!({
        "restart_required": restart_required,
        "server_changed": server_changed,
        "retention_changed": retention_changed,
        "agents_added": added,
        "agents_removed": removed,
        "agents_updated": updated,
    });
    (summary, details)
}

impl AppState {
    pub fn new(config: ServerConfig) -> CoreResult<Self> {
        Self::new_with_config_path(config, None)
    }

    fn new_with_config_path(
        config: ServerConfig,
        config_path: Option<PathBuf>,
    ) -> CoreResult<Self> {
        config.validate()?;
        let key = match &config.server.encryption_key_file {
            Some(path) => Some(load_encryption_key(path)?),
            None => None,
        };
        let repo = Repository::open_with_key(&config.server.repository, key)?;
        let agents = build_agent_map(&config);
        Ok(Self {
            repo,
            config_path,
            runtime: RwLock::new(RuntimeConfig { config, agents }),
            config_save_lock: Mutex::new(()),
            manifest_cache: Mutex::new(HashMap::new()),
            basic_cache: Mutex::new(HashMap::new()),
            login_failures: Mutex::new(HashMap::new()),
        })
    }

    fn cached_snapshot(&self, snapshot_id: &str) -> CoreResult<Arc<SnapshotAccess>> {
        {
            let cache = self.manifest_cache.lock().unwrap();
            if let Some(entry) = cache.get(snapshot_id) {
                if self.repo.snapshot_exists(snapshot_id) {
                    return Ok(entry.clone());
                }
            }
        }
        if !self.repo.snapshot_exists(snapshot_id) {
            let mut cache = self.manifest_cache.lock().unwrap();
            cache.remove(snapshot_id);
            return Err(CoreError::SnapshotNotFound(snapshot_id.to_string()));
        }
        let manifest = Arc::new(self.repo.get_manifest(snapshot_id)?);
        let entry = Arc::new(SnapshotAccess {
            blocks: manifest.block_hashes(),
            manifest,
        });
        let mut cache = self.manifest_cache.lock().unwrap();
        if cache.len() >= 8 {
            cache.clear();
        }
        cache.insert(snapshot_id.to_string(), entry.clone());
        Ok(entry)
    }

    fn login_key(login: &str) -> String {
        login.to_ascii_lowercase()
    }

    fn check_login_allowed(&self, login: &str) -> Result<(), ApiError> {
        let now = Instant::now();
        let key = Self::login_key(login);
        let mut failures = self.login_failures.lock().unwrap();
        failures.retain(|_, state| match state.locked_until {
            Some(until) => until > now,
            None => now.duration_since(state.window_start) < LOGIN_WINDOW,
        });
        if let Some(state) = failures.get(&key) {
            if let Some(until) = state.locked_until {
                if until > now {
                    let seconds = until.duration_since(now).as_secs().max(1);
                    return Err(ApiError::new(
                        StatusCode::TOO_MANY_REQUESTS,
                        format!("too many failed login attempts; try again in {seconds}s"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn record_login_failure(&self, login: &str) {
        let now = Instant::now();
        let key = Self::login_key(login);
        let mut failures = self.login_failures.lock().unwrap();
        failures.retain(|_, state| match state.locked_until {
            Some(until) => until > now,
            None => now.duration_since(state.window_start) < LOGIN_WINDOW,
        });
        let state = failures.entry(key.clone()).or_insert(LoginFailureState {
            failures: 0,
            window_start: now,
            locked_until: None,
        });
        if now.duration_since(state.window_start) >= LOGIN_WINDOW {
            state.failures = 0;
            state.window_start = now;
            state.locked_until = None;
        }
        state.failures = state.failures.saturating_add(1);
        if state.failures >= LOGIN_MAX_FAILURES {
            state.locked_until = Some(now + LOGIN_LOCKOUT);
        }
        while failures.len() > MAX_TRACKED_LOGINS {
            let victim = failures
                .keys()
                .find(|candidate| *candidate != &key)
                .cloned();
            match victim {
                Some(victim) => {
                    failures.remove(&victim);
                }
                None => break,
            }
        }
    }

    fn clear_login_failures(&self, login: &str) {
        self.login_failures
            .lock()
            .unwrap()
            .remove(&Self::login_key(login));
    }

    fn resolve_agent(&self, headers: &HeaderMap) -> Result<AgentAuth, ApiError> {
        let header_value = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "missing credentials"))?;
        if let Some(token) = header_value.strip_prefix("Bearer ") {
            let token = token.trim();
            if token.is_empty() {
                return Err(ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "missing bearer token",
                ));
            }
            let token_hash = sha256_hex(token.as_bytes());
            return self
                .runtime
                .read()
                .unwrap()
                .agents
                .values()
                .find(|a| a.token_hash.as_deref() == Some(token_hash.as_str()))
                .cloned()
                .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "invalid token"));
        }
        if let Some(basic) = header_value.strip_prefix("Basic ") {
            let encoded = basic.trim();
            if encoded.is_empty() {
                return Err(ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "missing login credentials",
                ));
            }
            let cache_key = sha256_hex(encoded.as_bytes());
            let cached_agent = {
                let cache = self.basic_cache.lock().unwrap();
                if let Some((credential_id, expiry)) = cache.get(&cache_key) {
                    if *expiry > Instant::now() {
                        self.runtime
                            .read()
                            .unwrap()
                            .agents
                            .get(credential_id)
                            .cloned()
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(agent) = cached_agent {
                if let Ok(decoded) = STANDARD.decode(encoded) {
                    if let Ok(text) = String::from_utf8(decoded) {
                        if let Some((login, _)) = text.split_once(':') {
                            // A cached successful password verification must not
                            // bypass an active brute-force lockout for that login.
                            self.check_login_allowed(login)?;
                            self.clear_login_failures(login);
                        }
                    }
                }
                return Ok(agent);
            }
            let invalid = || ApiError::new(StatusCode::UNAUTHORIZED, "invalid login or password");
            let decoded = STANDARD.decode(encoded).map_err(|_| invalid())?;
            let decoded = String::from_utf8(decoded).map_err(|_| invalid())?;
            let (login, password) = decoded.split_once(':').ok_or_else(invalid)?;
            self.check_login_allowed(login)?;
            let agent = self
                .runtime
                .read()
                .unwrap()
                .agents
                .values()
                .find(|a| a.login.as_deref() == Some(login) && a.password_hash.is_some())
                .cloned();
            let Some(agent) = agent else {
                self.record_login_failure(login);
                return Err(invalid());
            };
            let parsed = PasswordHash::new(agent.password_hash.as_deref().unwrap_or(""))
                .map_err(|_| invalid())?;
            if Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_err()
            {
                self.record_login_failure(login);
                return Err(invalid());
            }
            self.clear_login_failures(login);
            let credential_id = agent.credential_id.clone();
            {
                let mut cache = self.basic_cache.lock().unwrap();
                // Opportunistically drop expired entries.
                cache.retain(|_, (_, expiry)| *expiry > Instant::now());
                cache.insert(cache_key, (credential_id, Instant::now() + BASIC_CACHE_TTL));
            }
            return Ok(agent);
        }
        Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unsupported authorization scheme",
        ))
    }

    fn authenticate(&self, headers: &HeaderMap, required_scope: &str) -> Result<String, ApiError> {
        let agent = self.resolve_agent(headers)?;
        if !agent.scopes.iter().any(|s| s == required_scope) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                format!("credential does not have the required '{required_scope}' scope"),
            ));
        }
        Ok(agent.agent_id)
    }

    fn apply_runtime_config(&self, config: ServerConfig) {
        let agents = build_agent_map(&config);
        {
            let mut runtime = self.runtime.write().unwrap();
            runtime.config = config;
            runtime.agents = agents;
        }
        self.basic_cache.lock().unwrap().clear();
        self.login_failures.lock().unwrap().clear();
    }

    fn append_audit(
        &self,
        action: &str,
        actor: &str,
        summary: &str,
        details: serde_json::Value,
    ) -> Result<(), ApiError> {
        let Some(path) = self
            .config_path
            .as_ref()
            .map(|path| path.with_file_name("audit.log"))
        else {
            return Ok(());
        };
        let event = serde_json::json!({
            "time": Utc::now().to_rfc3339(),
            "action": action,
            "actor": actor,
            "summary": summary,
            "details": details,
        });
        let line = serde_json::to_string(&event).map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to serialize audit event: {e}"),
            )
        })?;
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let write = (|| -> std::io::Result<()> {
            let mut file = options.open(&path)?;
            writeln!(file, "{line}")?;
            file.sync_data()?;
            Ok(())
        })();
        if let Err(e) = write {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to write audit log {}: {e}", path.display()),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    fn reload_config_locked(
        &self,
        actor: &str,
        action: &str,
    ) -> Result<ConfigReloadOutcome, ApiError> {
        let path = self.config_path.clone().ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server configuration path is unavailable; start the server with --config to enable reloading",
            )
        })?;
        let new_config = load_server_config(&path).map_err(|e| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("cannot load server configuration {}: {e}", path.display()),
            )
        })?;
        let old_config = self.runtime.read().unwrap().config.clone();
        let restart_required = new_config.server != old_config.server;
        let (summary, details) =
            summarize_config_changes(&old_config, &new_config, restart_required);
        self.apply_runtime_config(new_config);
        self.append_audit(action, actor, &summary, details)?;
        let message = if restart_required {
            "Configuration reloaded for agents and retention. Restart the IronVault server to apply server settings changes."
        } else {
            "Configuration reloaded and applied."
        };
        Ok(ConfigReloadOutcome {
            restart_required,
            message: message.to_string(),
        })
    }

    fn reload_config_from_disk(&self, actor: &str) -> Result<ConfigReloadOutcome, ApiError> {
        let _guard = self.config_save_lock.lock().unwrap();
        self.reload_config_locked(actor, "config_reload")
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct ErrorBody {
            error: String,
        }
        (
            self.status,
            Json(ErrorBody {
                error: self.message,
            }),
        )
            .into_response()
    }
}

impl From<CoreError> for ApiError {
    fn from(err: CoreError) -> Self {
        let status = match &err {
            CoreError::BlockNotFound(_) | CoreError::SnapshotNotFound(_) => StatusCode::NOT_FOUND,
            CoreError::HashMismatch { .. }
            | CoreError::InvalidManifest(_)
            | CoreError::InvalidPath(_)
            | CoreError::Config(_) => StatusCode::BAD_REQUEST,
            CoreError::Conflict(_) => StatusCode::CONFLICT,
            CoreError::Unsupported(_) => StatusCode::BAD_REQUEST,
            CoreError::SnapshotExists { .. } => StatusCode::CONFLICT,
            CoreError::CorruptBlock(_)
            | CoreError::Io(_)
            | CoreError::Json(_)
            | CoreError::Lock(_)
            | CoreError::UnsafePath(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError::new(status, err.to_string())
    }
}

#[derive(Serialize)]
struct PutBlockResponse {
    stored: bool,
}

#[derive(Serialize)]
struct OkResponse {
    ok: bool,
}

async fn put_block(
    State(state): State<Arc<AppState>>,
    AxumPath(hash): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<PutBlockResponse>, ApiError> {
    state.authenticate(&headers, SCOPE_BACKUP)?;
    if !is_valid_hash(&hash) {
        return Err(ApiError::bad_request("invalid block hash"));
    }
    if body.len() > ironvault_core::chunk::MAX_CHUNK_SIZE_USIZE {
        return Err(ApiError::bad_request("block exceeds maximum chunk size"));
    }
    let stored = state.repo.put_block(&hash, &body)?;
    Ok(Json(PutBlockResponse { stored }))
}

async fn head_block(
    State(state): State<Arc<AppState>>,
    AxumPath(hash): AxumPath<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    state.authenticate(&headers, SCOPE_BACKUP)?;
    if !is_valid_hash(&hash) {
        return Err(ApiError::bad_request("invalid block hash"));
    }
    if state.repo.has_block(&hash) {
        Ok(StatusCode::OK)
    } else {
        Ok(StatusCode::NOT_FOUND)
    }
}

async fn create_snapshot(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<ironvault_core::manifest::Manifest>), ApiError> {
    let agent_id = state.authenticate(&headers, SCOPE_BACKUP)?;
    let mut draft: ManifestDraft = serde_json::from_slice(&body)
        .map_err(|e| ApiError::bad_request(format!("invalid manifest JSON: {e}")))?;
    if draft.agent_id != agent_id {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "manifest agent_id does not match authenticated agent",
        ));
    }
    // Server owns authoritative identity and commit time.
    draft.agent_id = agent_id;
    let manifest = state.repo.commit(draft)?;
    let retention = state.runtime.read().unwrap().config.retention.clone();
    if let Err(e) = state.repo.enforce_retention(&retention, Utc::now()) {
        eprintln!("warning: retention enforcement failed after commit: {e}");
    }
    Ok((StatusCode::CREATED, Json(manifest)))
}

async fn list_snapshots(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<SnapshotSummary>>, ApiError> {
    let agent_id = state.authenticate(&headers, SCOPE_READ)?;
    let manifests = state.repo.list_manifests()?;
    let summaries = manifests
        .iter()
        .filter(|m| m.agent_id == agent_id)
        .map(|m| m.summary())
        .collect();
    Ok(Json(summaries))
}

async fn get_snapshot(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<ironvault_core::manifest::Manifest>, ApiError> {
    let agent_id = state.authenticate(&headers, SCOPE_READ)?;
    let entry = state.cached_snapshot(&id)?;
    if entry.manifest.agent_id != agent_id {
        // Do not reveal whether another agent's snapshot exists.
        return Err(ApiError::new(StatusCode::NOT_FOUND, "snapshot not found"));
    }
    Ok(Json((*entry.manifest).clone()))
}

async fn get_snapshot_block(
    State(state): State<Arc<AppState>>,
    AxumPath((id, hash)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let agent_id = state.authenticate(&headers, SCOPE_READ)?;
    if !is_valid_hash(&hash) {
        return Err(ApiError::bad_request("invalid block hash"));
    }
    let entry = match state.cached_snapshot(&id) {
        Ok(entry) => entry,
        Err(_) => return Err(ApiError::new(StatusCode::NOT_FOUND, "snapshot not found")),
    };
    if entry.manifest.agent_id != agent_id {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "snapshot not found"));
    }
    if !entry.blocks.contains(&hash) {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "block is not referenced by this snapshot",
        ));
    }
    let data = state.repo.get_block(&hash)?;
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        data,
    )
        .into_response())
}

async fn health() -> Json<OkResponse> {
    Json(OkResponse { ok: true })
}

#[derive(Serialize)]
struct WhoAmIResponse {
    agent_id: String,
    scopes: Vec<String>,
}

async fn whoami(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<WhoAmIResponse>, ApiError> {
    let agent = state.resolve_agent(&headers)?;
    Ok(Json(WhoAmIResponse {
        agent_id: agent.agent_id,
        scopes: agent.scopes,
    }))
}

#[derive(Serialize)]
struct AdminAgentView {
    id: String,
    agent_id: Option<String>,
    auth_type: String,
    login: Option<String>,
    token_configured: bool,
    password_configured: bool,
    scopes: Vec<String>,
}

#[derive(Serialize)]
struct AdminConfigView {
    config_version: u32,
    server: ServerSettings,
    retention: RetentionPolicy,
    agents: Vec<AdminAgentView>,
    config_path: Option<String>,
}

#[derive(Serialize)]
struct AdminSaveResponse {
    saved: bool,
    restart_required: bool,
    message: String,
    config: AdminConfigView,
}

#[derive(Serialize)]
struct AdminReloadResponse {
    reloaded: bool,
    restart_required: bool,
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdminAgentUpdate {
    id: String,
    #[serde(default)]
    agent_id: Option<String>,
    auth_type: String,
    #[serde(default)]
    login: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdminConfigUpdate {
    config_version: u32,
    server: ServerSettings,
    #[serde(default)]
    retention: RetentionPolicy,
    #[serde(default)]
    agents: Vec<AdminAgentUpdate>,
}

fn admin_config_view(config: &ServerConfig, config_path: Option<&Path>) -> AdminConfigView {
    AdminConfigView {
        config_version: config.config_version,
        server: config.server.clone(),
        retention: config.retention.clone(),
        agents: config
            .agents
            .iter()
            .map(|agent| AdminAgentView {
                id: agent.id.clone(),
                agent_id: agent.agent_id.clone(),
                auth_type: if agent.token_sha256.is_some() {
                    "token".to_string()
                } else {
                    "login".to_string()
                },
                login: agent.login.clone(),
                token_configured: agent.token_sha256.is_some(),
                password_configured: agent.password_hash.is_some(),
                scopes: agent.scopes.clone(),
            })
            .collect(),
        config_path: config_path.map(|p| p.display().to_string()),
    }
}

fn hash_password_phc(password: &str) -> Result<String, ApiError> {
    let salt = SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("password hashing failed: {e}"),
            )
        })
}

fn merge_admin_config(
    existing: &ServerConfig,
    update: AdminConfigUpdate,
) -> Result<ServerConfig, ApiError> {
    let existing_by_id: HashMap<&str, &AgentAuthConfig> = existing
        .agents
        .iter()
        .map(|agent| (agent.id.as_str(), agent))
        .collect();
    let mut agents = Vec::with_capacity(update.agents.len());
    for item in update.agents {
        let id = item.id.trim().to_string();
        let existing_agent = existing_by_id.get(id.as_str()).copied();
        let agent_id = item
            .agent_id
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let scopes = item.scopes;
        let auth_type = item.auth_type.trim().to_ascii_lowercase();
        match auth_type.as_str() {
            "token" => {
                if item
                    .login
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|value| !value.is_empty())
                {
                    return Err(ApiError::bad_request(format!(
                        "agent {id}: token authentication must not include a login"
                    )));
                }
                if item
                    .password
                    .as_deref()
                    .is_some_and(|value| !value.is_empty())
                {
                    return Err(ApiError::bad_request(format!(
                        "agent {id}: token authentication must not include a password"
                    )));
                }
                let supplied = item.token.unwrap_or_default();
                let token_sha256 = if !supplied.trim().is_empty() {
                    Some(token_hash_hex(supplied.trim()))
                } else {
                    existing_agent.and_then(|agent| agent.token_sha256.clone())
                };
                let Some(token_sha256) = token_sha256 else {
                    return Err(ApiError::bad_request(format!(
                        "agent {id}: a new token is required for token authentication"
                    )));
                };
                agents.push(AgentAuthConfig {
                    id,
                    agent_id,
                    token_sha256: Some(token_sha256),
                    login: None,
                    password_hash: None,
                    scopes,
                });
            }
            "login" => {
                if item
                    .token
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|value| !value.is_empty())
                {
                    return Err(ApiError::bad_request(format!(
                        "agent {id}: login authentication must not include a token"
                    )));
                }
                let login = item
                    .login
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ApiError::bad_request(format!(
                            "agent {id}: a login is required for login authentication"
                        ))
                    })?;
                let supplied_password = item.password.unwrap_or_default();
                let password_hash = if !supplied_password.is_empty() {
                    Some(hash_password_phc(&supplied_password)?)
                } else {
                    existing_agent.and_then(|agent| agent.password_hash.clone())
                };
                let Some(password_hash) = password_hash else {
                    return Err(ApiError::bad_request(format!(
                        "agent {id}: a new password is required for login authentication"
                    )));
                };
                agents.push(AgentAuthConfig {
                    id,
                    agent_id,
                    token_sha256: None,
                    login: Some(login),
                    password_hash: Some(password_hash),
                    scopes,
                });
            }
            other => {
                return Err(ApiError::bad_request(format!(
                    "agent {id}: unknown auth_type {other:?} (expected token or login)"
                )));
            }
        }
    }
    let config = ServerConfig {
        config_version: update.config_version,
        server: update.server,
        retention: update.retention,
        agents,
    };
    config
        .validate()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let has_admin_login = config.agents.iter().any(|agent| {
        agent.scopes.iter().any(|scope| scope == SCOPE_ADMIN)
            && agent.login.is_some()
            && agent.password_hash.is_some()
    });
    if !has_admin_login {
        return Err(ApiError::bad_request(
            "configuration must include at least one admin-scoped login + password credential for the web interface",
        ));
    }
    Ok(config)
}

fn write_server_config_atomic(path: &Path, config: &ServerConfig) -> Result<(), ApiError> {
    let body = toml::to_string_pretty(config).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to serialize server configuration: {e}"),
        )
    })?;
    let text = format!(
        "# Updated by IronVault web configuration interface on {}\n{}",
        Utc::now().to_rfc3339(),
        body
    );
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("server.toml");
    let tmp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let write_result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "failed to save server configuration {}: {e}",
                path.display()
            ),
        ));
    }
    Ok(())
}

async fn admin_get_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<AdminConfigView>, ApiError> {
    state.authenticate(&headers, SCOPE_ADMIN)?;
    let _guard = state.config_save_lock.lock().unwrap();
    let config = if let Some(path) = &state.config_path {
        load_server_config(path).map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("cannot read server configuration {}: {e}", path.display()),
            )
        })?
    } else {
        state.runtime.read().unwrap().config.clone()
    };
    Ok(Json(admin_config_view(
        &config,
        state.config_path.as_deref(),
    )))
}

async fn admin_put_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<AdminSaveResponse>, ApiError> {
    let actor = state.authenticate(&headers, SCOPE_ADMIN)?;
    let update: AdminConfigUpdate = serde_json::from_slice(&body)
        .map_err(|e| ApiError::bad_request(format!("invalid configuration JSON: {e}")))?;
    let path = state.config_path.clone().ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server configuration path is unavailable; start the server with --config to enable saving",
        )
    })?;
    let _guard = state.config_save_lock.lock().unwrap();
    let existing = if path.exists() {
        load_server_config(&path).map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("cannot read current configuration {}: {e}", path.display()),
            )
        })?
    } else {
        state.runtime.read().unwrap().config.clone()
    };
    let new_config = merge_admin_config(&existing, update)?;
    let restart_required = new_config.server != existing.server;
    let (summary, details) = summarize_config_changes(&existing, &new_config, restart_required);
    write_server_config_atomic(&path, &new_config)?;
    state.apply_runtime_config(new_config.clone());
    state.append_audit("config_saved", &actor, &summary, details)?;
    let message = if restart_required {
        "Configuration saved; agent and retention changes are active now. Restart the IronVault server to apply server settings changes."
    } else {
        "Configuration saved and applied."
    };
    Ok(Json(AdminSaveResponse {
        saved: true,
        restart_required,
        message: message.to_string(),
        config: admin_config_view(&new_config, Some(&path)),
    }))
}

async fn admin_reload_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<AdminReloadResponse>, ApiError> {
    let actor = state.authenticate(&headers, SCOPE_ADMIN)?;
    let _guard = state.config_save_lock.lock().unwrap();
    let outcome = state.reload_config_locked(&actor, "config_reload")?;
    Ok(Json(AdminReloadResponse {
        reloaded: true,
        restart_required: outcome.restart_required,
        message: outcome.message,
    }))
}

fn static_ui_response(body: &'static str, content_type: &'static str, html: bool) -> Response {
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    if html {
        headers.insert(
            HeaderName::from_static("content-security-policy"),
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
            ),
        );
    }
    response
}

async fn ui_index() -> Response {
    static_ui_response(UI_INDEX_HTML, "text/html; charset=utf-8", true)
}

async fn ui_css() -> Response {
    static_ui_response(UI_APP_CSS, "text/css; charset=utf-8", false)
}

async fn ui_js() -> Response {
    static_ui_response(UI_APP_JS, "application/javascript; charset=utf-8", false)
}

async fn admin_redirect() -> Redirect {
    Redirect::to("/ui/")
}

/// Build the router for the agent API and optional configuration web UI.
pub fn build_app(config: ServerConfig) -> CoreResult<Router> {
    build_app_with_config_path(config, None)
}

fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(ui_index))
        .route("/ui", get(ui_index))
        .route("/ui/", get(ui_index))
        .route("/ui/app.css", get(ui_css))
        .route("/ui/app.js", get(ui_js))
        .route("/admin", get(admin_redirect))
        .route(
            "/api/v1/admin/config",
            get(admin_get_config).put(admin_put_config),
        )
        .route("/api/v1/admin/reload", post(admin_reload_config))
        .route("/api/v1/health", get(health))
        .route("/api/v1/whoami", get(whoami))
        .route("/api/v1/blocks/:hash", put(put_block).head(head_block))
        .route(
            "/api/v1/snapshots",
            post(create_snapshot).get(list_snapshots),
        )
        .route("/api/v1/snapshots/:id", get(get_snapshot))
        .route(
            "/api/v1/snapshots/:id/blocks/:hash",
            get(get_snapshot_block),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

/// Build the router with the path of the configuration file used by `run`.
/// When present, the admin web interface reads and atomically rewrites it.
pub fn build_app_with_config_path(
    config: ServerConfig,
    config_path: Option<PathBuf>,
) -> CoreResult<Router> {
    let state = Arc::new(AppState::new_with_config_path(config, config_path)?);
    Ok(build_router(state))
}

/// Run the HTTPS server until shutdown.
pub async fn serve(config: ServerConfig) -> anyhow::Result<()> {
    serve_with_config_path(config, None).await
}

/// Run the HTTPS server with a configuration file path so the web interface
/// can save configuration updates and SIGHUP can reload agents/retention.
pub async fn serve_with_config_path(
    config: ServerConfig,
    config_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    let state = Arc::new(AppState::new_with_config_path(
        config.clone(),
        config_path.clone(),
    )?);
    #[cfg(unix)]
    if config_path.is_some() {
        let signal_state = state.clone();
        tokio::spawn(async move {
            let mut signal =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                    Ok(signal) => signal,
                    Err(e) => {
                        eprintln!("warning: cannot install SIGHUP reload handler: {e}");
                        return;
                    }
                };
            while signal.recv().await.is_some() {
                match signal_state.reload_config_from_disk("sighup") {
                    Ok(outcome) => eprintln!("config reload: {}", outcome.message),
                    Err(e) => eprintln!("config reload failed: {}", e.message),
                }
            }
        });
    }
    #[cfg(not(unix))]
    let _ = &config_path;
    let app = build_router(state);
    let tls_config = build_server_tls_config(&config)?;
    let tls = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls_config));
    let addr: SocketAddr = config.server.listen;
    axum_server::bind_rustls(addr, tls)
        .serve(app.into_make_service())
        .await?;
    Ok(())
}

/// Build the rustls server configuration for an IronVault server.
///
/// When `server.client_ca_file` is configured, client certificates are
/// mandatory and must chain to that CA. Certificates whose DER SHA-256
/// fingerprint appears in `server.revoked_client_cert_sha256` are rejected at
/// TLS handshake time.
pub fn build_server_tls_config(config: &ServerConfig) -> anyhow::Result<rustls::ServerConfig> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::fs::File;
    use std::io::BufReader;
    use std::sync::Arc;

    let cert_file = File::open(&config.server.cert_file).map_err(|e| {
        anyhow::anyhow!(
            "opening server certificate {}: {e}",
            config.server.cert_file.display()
        )
    })?;
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut BufReader::new(cert_file))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("parsing server certificate: {e}"))?;
    if certs.is_empty() {
        anyhow::bail!("server certificate file contains no certificates");
    }
    let key_file = File::open(&config.server.key_file).map_err(|e| {
        anyhow::anyhow!(
            "opening server private key {}: {e}",
            config.server.key_file.display()
        )
    })?;
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut BufReader::new(key_file))
        .map_err(|e| anyhow::anyhow!("parsing server private key: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("server private key file contains no private key"))?;

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("configuring TLS protocol versions: {e}"))?;
    let mut tls = if let Some(ca_path) = &config.server.client_ca_file {
        let ca_data = std::fs::read(ca_path)
            .map_err(|e| anyhow::anyhow!("reading client CA {}: {e}", ca_path.display()))?;
        let mut roots = rustls::RootCertStore::empty();
        for cert in rustls_pemfile::certs(&mut ca_data.as_slice()) {
            roots
                .add(cert.map_err(|e| anyhow::anyhow!("parsing client CA certificate: {e}"))?)
                .map_err(|e| anyhow::anyhow!("adding client CA certificate: {e}"))?;
        }
        if roots.is_empty() {
            anyhow::bail!(
                "client CA file contains no certificates: {}",
                ca_path.display()
            );
        }
        let inner =
            rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .map_err(|e| anyhow::anyhow!("building client certificate verifier: {e}"))?;
        let verifier: Arc<dyn rustls::server::danger::ClientCertVerifier> =
            if config.server.revoked_client_cert_sha256.is_empty() {
                inner
            } else {
                Arc::new(RevocationAwareClientVerifier {
                    inner,
                    revoked: config
                        .server
                        .revoked_client_cert_sha256
                        .iter()
                        .cloned()
                        .collect(),
                })
            };
        builder
            .with_client_cert_verifier(verifier)
            .with_single_cert(certs, key)
            .map_err(|e| anyhow::anyhow!("configuring server TLS certificate: {e}"))?
    } else {
        builder
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| anyhow::anyhow!("configuring server TLS certificate: {e}"))?
    };
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(tls)
}

/// Wraps the standard WebPKI client certificate verifier to reject revoked
/// client certificate fingerprints before running normal chain validation.
#[derive(Debug)]
struct RevocationAwareClientVerifier {
    inner: Arc<dyn rustls::server::danger::ClientCertVerifier>,
    revoked: std::collections::HashSet<String>,
}

impl rustls::server::danger::ClientCertVerifier for RevocationAwareClientVerifier {
    fn offer_client_auth(&self) -> bool {
        self.inner.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.inner.client_auth_mandatory()
    }

    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        let fingerprint = sha256_hex(end_entity.as_ref());
        if self.revoked.contains(&fingerprint) {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::Revoked,
            ));
        }
        self.inner
            .verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Return the lowercase hex SHA-256 fingerprint of the first PEM certificate
/// in `path` (the DER encoding, matching `revoked_client_cert_sha256`).
pub fn certificate_sha256_pem(path: &Path) -> anyhow::Result<String> {
    let data = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("reading certificate {}: {e}", path.display()))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut data.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("parsing certificate {}: {e}", path.display()))?;
    let cert = certs.first().ok_or_else(|| {
        anyhow::anyhow!(
            "certificate file contains no certificate: {}",
            path.display()
        )
    })?;
    Ok(sha256_hex(cert.as_ref()))
}

/// Issue a client certificate signed by an existing CA certificate/key pair
/// (for example the development CA written by [`generate_dev_certs`]).
/// Writes `client-cert.pem` and `client-key.pem` into `out_dir` (refusing to
/// overwrite existing files) and returns `(cert_path, key_path, sha256_fingerprint)`.
pub fn issue_client_cert(
    ca_cert_path: &Path,
    ca_key_path: &Path,
    name: &str,
    out_dir: &Path,
    days: u32,
) -> anyhow::Result<(PathBuf, PathBuf, String)> {
    use rcgen::{
        CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
    };

    let name = name.trim();
    if name.is_empty() || name.len() > 128 || name.chars().any(|c| c.is_control()) {
        anyhow::bail!("client name must be 1-128 printable characters");
    }
    if days == 0 || days > 3650 {
        anyhow::bail!("certificate validity days must be between 1 and 3650");
    }
    let ca_pem = std::fs::read_to_string(ca_cert_path)
        .map_err(|e| anyhow::anyhow!("reading CA certificate {}: {e}", ca_cert_path.display()))?;
    let ca_key_pem = std::fs::read_to_string(ca_key_path)
        .map_err(|e| anyhow::anyhow!("reading CA key {}: {e}", ca_key_path.display()))?;
    let ca_params = CertificateParams::from_ca_cert_pem(&ca_pem)
        .map_err(|e| anyhow::anyhow!("parsing CA certificate: {e}"))?;
    let ca_key = KeyPair::from_pem(&ca_key_pem)
        .map_err(|e| anyhow::anyhow!("parsing CA private key: {e}"))?;
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|e| anyhow::anyhow!("preparing CA certificate for signing: {e}"))?;

    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params
        .distinguished_name
        .push(DnType::CommonName, name.to_string());
    params.is_ca = IsCa::NoCa;
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::hours(1);
    params.not_after = now + time::Duration::days(i64::from(days));
    let key = KeyPair::generate()?;
    let cert = params
        .signed_by(&key, &ca_cert, &ca_key)
        .map_err(|e| anyhow::anyhow!("signing client certificate: {e}"))?;

    let out_dir = out_dir.to_path_buf();
    std::fs::create_dir_all(&out_dir)?;
    let cert_path = out_dir.join("client-cert.pem");
    let key_path = out_dir.join("client-key.pem");
    if cert_path.exists() || key_path.exists() {
        anyhow::bail!(
            "refusing to overwrite existing client certificate/key in {}",
            out_dir.display()
        );
    }
    std::fs::write(&cert_path, cert.pem())?;
    std::fs::write(&key_path, key.serialize_pem())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let fingerprint = sha256_hex(cert.der());
    Ok((cert_path, key_path, fingerprint))
}

/// Generate a development CA plus a server certificate signed by that CA.
///
/// Writes `ca.pem`, `server-cert.pem` (leaf + CA chain), and `server-key.pem`
/// into `dir` and returns their paths. This is intended for local testing and
/// initial setup; production deployments should use certificates from their
/// normal PKI. Refuses to overwrite existing files.
pub fn generate_dev_certs(
    dir: &Path,
    hosts: &[String],
) -> anyhow::Result<(PathBuf, PathBuf, PathBuf)> {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
        KeyUsagePurpose,
    };

    std::fs::create_dir_all(dir)?;
    let ca_path = dir.join("ca.pem");
    let ca_key_path = dir.join("ca-key.pem");
    let cert_path = dir.join("server-cert.pem");
    let key_path = dir.join("server-key.pem");
    if ca_path.exists() || ca_key_path.exists() || cert_path.exists() || key_path.exists() {
        anyhow::bail!(
            "refusing to overwrite existing certificate or key file in {}",
            dir.display()
        );
    }
    if hosts.is_empty() {
        anyhow::bail!("at least one hostname or IP address is required for the certificate");
    }

    let mut ca_params = CertificateParams::new(Vec::<String>::new())?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "IronVault Development CA");
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_key = KeyPair::generate()?;
    let ca_cert = ca_params.self_signed(&ca_key)?;

    let mut server_params = CertificateParams::new(hosts.to_vec())?;
    server_params
        .distinguished_name
        .push(DnType::CommonName, hosts[0].clone());
    server_params.is_ca = IsCa::NoCa;
    server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let leaf_key = KeyPair::generate()?;
    let leaf_cert = server_params.signed_by(&leaf_key, &ca_cert, &ca_key)?;

    std::fs::write(&ca_path, ca_cert.pem())?;
    std::fs::write(&ca_key_path, ca_key.serialize_pem())?;
    std::fs::write(
        &cert_path,
        format!("{}\n{}", leaf_cert.pem(), ca_cert.pem()),
    )?;
    std::fs::write(&key_path, leaf_key.serialize_pem())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ca_key_path, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok((ca_path, cert_path, key_path))
}
