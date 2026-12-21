//! Versioned TOML configuration for agents and the server, with strict
//! validation (unknown fields are rejected).

use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use globset::Glob;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hash::{hash_token, is_valid_hash};
use crate::manifest::{validate_agent_id, validate_job_name};
use crate::retention::RetentionPolicy;

pub const CONFIG_VERSION: u32 = 1;

/// Wrapper for secrets that redacts itself in Debug output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSettings {
    pub id: String,
    /// Base URL of the backup server, e.g. `https://backup.example:8443`.
    pub server_url: String,
    /// PEM file containing the CA certificate used to verify the server.
    /// When omitted, system trust roots are used.
    #[serde(default)]
    pub ca_cert: Option<PathBuf>,
    /// Inline bearer token (discouraged; prefer `token_file`).
    #[serde(default)]
    pub token: Option<Secret>,
    /// File containing the bearer token.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// Login name for HTTP Basic (login + password) authentication.
    #[serde(default)]
    pub login: Option<String>,
    /// Inline password for login authentication (discouraged; prefer
    /// `password_file`; GUI URL sign-in keeps it in memory only).
    #[serde(default)]
    pub password: Option<Secret>,
    /// File containing the login password.
    #[serde(default)]
    pub password_file: Option<PathBuf>,
    /// Optional outbound upload bandwidth limit in KiB/s (0/None = unlimited).
    #[serde(default)]
    pub bandwidth_limit_kib_per_sec: Option<u64>,
    /// Optional PEM client certificate for mutual TLS (mTLS). Must be set
    /// together with `client_key_file`.
    #[serde(default)]
    pub client_cert_file: Option<PathBuf>,
    /// Optional PEM private key for `client_cert_file`.
    #[serde(default)]
    pub client_key_file: Option<PathBuf>,
    /// Local directory for run locks, run reports, and logs.
    pub state_dir: PathBuf,
}

impl AgentSettings {
    /// Resolve the bearer token from the configured source without logging it.
    pub fn resolve_token(&self) -> Result<Secret> {
        match (&self.token, &self.token_file) {
            (Some(t), None) => {
                if t.expose().trim().is_empty() {
                    return Err(Error::Config("agent.token must not be empty".to_string()));
                }
                Ok(Secret::new(t.expose().trim()))
            }
            (None, Some(path)) => {
                let raw = std::fs::read_to_string(path).map_err(|e| {
                    Error::Config(format!(
                        "cannot read agent token_file {}: {e}",
                        path.display()
                    ))
                })?;
                let token = raw.trim();
                if token.is_empty() {
                    return Err(Error::Config(format!(
                        "agent token_file {} is empty",
                        path.display()
                    )));
                }
                Ok(Secret::new(token))
            }
            (Some(_), Some(_)) => Err(Error::Config(
                "agent.token and agent.token_file are mutually exclusive".to_string(),
            )),
            (None, None) => Err(Error::Config(
                "agent.token or agent.token_file is required".to_string(),
            )),
        }
    }

    /// Resolve the login password from the configured source without logging it.
    pub fn resolve_password(&self) -> Result<Secret> {
        if let Some(login) = &self.login {
            if login.trim().is_empty() {
                return Err(Error::Config("agent.login must not be empty".to_string()));
            }
            if login.contains(':') {
                return Err(Error::Config(
                    "agent.login must not contain ':'".to_string(),
                ));
            }
        }
        match (&self.password, &self.password_file) {
            (Some(p), None) => {
                if p.expose().is_empty() {
                    return Err(Error::Config(
                        "agent.password must not be empty".to_string(),
                    ));
                }
                Ok(Secret::new(p.expose()))
            }
            (None, Some(path)) => {
                let raw = std::fs::read_to_string(path).map_err(|e| {
                    Error::Config(format!(
                        "cannot read agent password_file {}: {e}",
                        path.display()
                    ))
                })?;
                let password = raw.trim_end_matches(['\r', '\n']).to_string();
                if password.is_empty() {
                    return Err(Error::Config(format!(
                        "agent password_file {} is empty",
                        path.display()
                    )));
                }
                Ok(Secret::new(password))
            }
            (Some(_), Some(_)) => Err(Error::Config(
                "agent.password and agent.password_file are mutually exclusive".to_string(),
            )),
            (None, None) => Err(Error::Config(
                "agent.password or agent.password_file is required for login authentication"
                    .to_string(),
            )),
        }
    }
}

/// Optional Linux/FreeBSD filesystem snapshot provider used to read a
/// consistent point-in-time view of each job source while recording the
/// original source paths in the snapshot manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FilesystemSnapshot {
    /// Read live files directly (default).
    #[default]
    None,
    /// Snapshot each source as a read-only Btrfs subvolume snapshot.
    Btrfs,
    /// Snapshot the ZFS dataset containing each source and read through
    /// `.zfs/snapshot/<name>`.
    Zfs,
    /// Create a read-only LVM snapshot LV, mount it temporarily, and read
    /// through the mounted snapshot.
    Lvm,
}

impl FilesystemSnapshot {
    pub fn as_str(&self) -> &'static str {
        match self {
            FilesystemSnapshot::None => "none",
            FilesystemSnapshot::Btrfs => "btrfs",
            FilesystemSnapshot::Zfs => "zfs",
            FilesystemSnapshot::Lvm => "lvm",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    pub name: String,
    /// Absolute source paths. Snapshot paths are derived from these paths with
    /// the leading `/` removed (e.g. `/home/u/docs` -> `home/u/docs`).
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Windows only: create a VSS shadow copy of each source volume while
    /// reading files for consistency with open/locked files. Requires an
    /// elevated agent process; if VSS creation fails the job fails rather than
    /// silently falling back to live file reads. Ignored on non-Windows.
    #[serde(default)]
    pub use_vss: bool,
    /// Optional shell commands run in order before filesystem snapshot/scan
    /// (for example database dumps or quiescing). A non-zero exit aborts the
    /// backup before scanning; `post_backup` hooks still run for cleanup.
    #[serde(default)]
    pub pre_backup: Vec<String>,
    /// Optional shell commands run in order after scan/upload (and snapshot
    /// cleanup), even when the scan or commit fails. Non-zero exit marks the
    /// run partially failed.
    #[serde(default)]
    pub post_backup: Vec<String>,
    /// Optional native filesystem snapshot provider for consistent reads on
    /// Unix. When set, source paths are mapped to the read-only snapshot view
    /// while manifests keep the original source paths.
    #[serde(default)]
    pub filesystem_snapshot: FilesystemSnapshot,
    /// Optional base directory for temporary snapshots: Btrfs snapshot targets
    /// (must be on the same filesystem as the source and outside the source
    /// tree) or the LVM mount root (defaults to the system temp directory).
    #[serde(default)]
    pub snapshot_temp_dir: Option<PathBuf>,
    /// Optional LVM snapshot size such as `1G` or `10%ORIGIN`. Required by
    /// classic LVM snapshots; thin snapshots can omit it.
    #[serde(default)]
    pub snapshot_size: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub config_version: u32,
    pub agent: AgentSettings,
    #[serde(default)]
    pub jobs: Vec<JobConfig>,
}

impl AgentConfig {
    pub fn validate(&self) -> Result<()> {
        if self.config_version != CONFIG_VERSION {
            return Err(Error::Config(format!(
                "unsupported agent config_version {} (expected {CONFIG_VERSION})",
                self.config_version
            )));
        }
        validate_agent_id(&self.agent.id).map_err(|e| Error::Config(e.to_string()))?;
        if !self.agent.server_url.starts_with("https://") {
            return Err(Error::Config(
                "agent.server_url must use https:// (TLS is required)".to_string(),
            ));
        }
        let has_token = self.agent.token.is_some() || self.agent.token_file.is_some();
        let has_basic = self.agent.login.is_some()
            || self.agent.password.is_some()
            || self.agent.password_file.is_some();
        if has_token && has_basic {
            return Err(Error::Config(
                "configure either agent token/token_file or agent login + password/password_file, not both"
                    .to_string(),
            ));
        }
        if !has_token && !has_basic {
            return Err(Error::Config(
                "agent authentication requires token/token_file or login + password/password_file"
                    .to_string(),
            ));
        }
        if has_token {
            if self.agent.token.is_some() == self.agent.token_file.is_some() {
                return Err(Error::Config(
                    "exactly one of agent.token or agent.token_file is required".to_string(),
                ));
            }
            if let Some(token) = &self.agent.token {
                if token.expose().trim().is_empty() {
                    return Err(Error::Config("agent.token must not be empty".to_string()));
                }
            }
        } else {
            let Some(login) = &self.agent.login else {
                return Err(Error::Config(
                    "agent.login is required for login authentication".to_string(),
                ));
            };
            if login.trim().is_empty() {
                return Err(Error::Config("agent.login must not be empty".to_string()));
            }
            if login.contains(':') {
                return Err(Error::Config(
                    "agent.login must not contain ':'".to_string(),
                ));
            }
            if self.agent.password.is_some() == self.agent.password_file.is_some() {
                return Err(Error::Config(
                    "exactly one of agent.password or agent.password_file is required".to_string(),
                ));
            }
            if let Some(password) = &self.agent.password {
                if password.expose().is_empty() {
                    return Err(Error::Config(
                        "agent.password must not be empty".to_string(),
                    ));
                }
            }
        }
        if let Some(limit) = self.agent.bandwidth_limit_kib_per_sec {
            if limit == 0 {
                return Err(Error::Config(
                    "agent.bandwidth_limit_kib_per_sec must be greater than zero when set"
                        .to_string(),
                ));
            }
        }
        if self.agent.client_cert_file.is_some() != self.agent.client_key_file.is_some() {
            return Err(Error::Config(
                "agent.client_cert_file and agent.client_key_file must be configured together"
                    .to_string(),
            ));
        }
        if self.agent.state_dir.as_os_str().is_empty() {
            return Err(Error::Config(
                "agent.state_dir must not be empty".to_string(),
            ));
        }
        // Jobs may be empty for read-only/restore-only agents signed in with a
        // server URL and token; Backup simply has no configured jobs then.
        let mut names = std::collections::HashSet::new();
        for job in &self.jobs {
            validate_job_name(&job.name).map_err(|e| Error::Config(e.to_string()))?;
            if !names.insert(job.name.as_str()) {
                return Err(Error::Config(format!("duplicate job name: {}", job.name)));
            }
            if job.paths.is_empty() {
                return Err(Error::Config(format!("job {} has no paths", job.name)));
            }
            for path in &job.paths {
                if !path.is_absolute() {
                    return Err(Error::Config(format!(
                        "job {} path must be absolute: {}",
                        job.name,
                        path.display()
                    )));
                }
            }
            for pattern in &job.exclude {
                Glob::new(pattern).map_err(|e| {
                    Error::Config(format!(
                        "job {} has invalid exclude pattern {pattern:?}: {e}",
                        job.name
                    ))
                })?;
            }
            for (phase, commands) in [
                ("pre_backup", &job.pre_backup),
                ("post_backup", &job.post_backup),
            ] {
                for command in commands {
                    if command.trim().is_empty() {
                        return Err(Error::Config(format!(
                            "job {} has an empty {phase} command",
                            job.name
                        )));
                    }
                }
            }
            if job.use_vss && job.filesystem_snapshot != FilesystemSnapshot::None {
                return Err(Error::Config(format!(
                    "job {} cannot combine use_vss with filesystem_snapshot = {}",
                    job.name,
                    job.filesystem_snapshot.as_str()
                )));
            }
            if let Some(dir) = &job.snapshot_temp_dir {
                if !dir.is_absolute() {
                    return Err(Error::Config(format!(
                        "job {} snapshot_temp_dir must be absolute: {}",
                        job.name,
                        dir.display()
                    )));
                }
            }
            if let Some(size) = &job.snapshot_size {
                let size = size.trim();
                if size.is_empty()
                    || size.starts_with('-')
                    || !size
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '%' | '.' | '_' | '+'))
                {
                    return Err(Error::Config(format!(
                        "job {} snapshot_size is invalid: {:?} (examples: 1G, 512M, 10%ORIGIN)",
                        job.name, size
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn job(&self, name: &str) -> Option<&JobConfig> {
        self.jobs.iter().find(|j| j.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSettings {
    pub listen: SocketAddr,
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
    pub repository: PathBuf,
    /// Optional encryption-at-rest key file (hex or raw 32-byte key).
    #[serde(default)]
    pub encryption_key_file: Option<PathBuf>,
    /// Optional PEM CA used to verify client certificates for mutual TLS.
    /// When set, every connection must present a valid client certificate
    /// signed by this CA.
    #[serde(default)]
    pub client_ca_file: Option<PathBuf>,
    /// Optional SHA-256 hex fingerprints of client certificates (DER) that
    /// must be rejected at TLS handshake time, even if otherwise valid.
    #[serde(default)]
    pub revoked_client_cert_sha256: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentAuthConfig {
    /// Unique credential/agent identifier.
    pub id: String,
    /// Backup identity whose snapshots this credential may access. Defaults
    /// to `id`. Separate credentials (e.g. a read-only recovery credential)
    /// can share the same `agent_id` with different scopes.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// Hex SHA-256 of the agent's bearer token (alternative to login +
    /// password_hash).
    #[serde(default)]
    pub token_sha256: Option<String>,
    /// Login name for HTTP Basic (login + password) authentication.
    #[serde(default)]
    pub login: Option<String>,
    /// Argon2id PHC password hash for `login` (generate with
    /// `ironvault-server hash-password`).
    #[serde(default)]
    pub password_hash: Option<String>,
    /// Allowed scopes: `backup` (upload blocks/snapshots) and/or `read`
    /// (list/browse/download snapshots for the mapped agent identity).
    /// Unknown scopes are rejected.
    pub scopes: Vec<String>,
}

impl AgentAuthConfig {
    /// The backup identity this credential maps to.
    pub fn effective_agent_id(&self) -> &str {
        self.agent_id.as_deref().unwrap_or(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub config_version: u32,
    pub server: ServerSettings,
    #[serde(default)]
    pub retention: RetentionPolicy,
    #[serde(default)]
    pub agents: Vec<AgentAuthConfig>,
}

pub const SCOPE_BACKUP: &str = "backup";
pub const SCOPE_READ: &str = "read";
/// Administrative scope for the optional web configuration interface.
pub const SCOPE_ADMIN: &str = "admin";

impl ServerConfig {
    pub fn validate(&self) -> Result<()> {
        if self.config_version != CONFIG_VERSION {
            return Err(Error::Config(format!(
                "unsupported server config_version {} (expected {CONFIG_VERSION})",
                self.config_version
            )));
        }
        self.retention.validate()?;
        if !self.server.revoked_client_cert_sha256.is_empty()
            && self.server.client_ca_file.is_none()
        {
            return Err(Error::Config(
                "server.revoked_client_cert_sha256 requires server.client_ca_file (mTLS)"
                    .to_string(),
            ));
        }
        for fingerprint in &self.server.revoked_client_cert_sha256 {
            if !is_valid_hash(fingerprint) {
                return Err(Error::Config(format!(
                    "server.revoked_client_cert_sha256 entries must be 64-character lowercase hex SHA-256 fingerprints (got {fingerprint:?})"
                )));
            }
        }
        let mut ids = std::collections::HashSet::new();
        let mut logins: std::collections::HashSet<String> = std::collections::HashSet::new();
        for agent in &self.agents {
            validate_agent_id(&agent.id).map_err(|e| Error::Config(e.to_string()))?;
            validate_agent_id(agent.effective_agent_id())
                .map_err(|e| Error::Config(e.to_string()))?;
            if !ids.insert(agent.id.as_str()) {
                return Err(Error::Config(format!(
                    "duplicate agent id in server config: {}",
                    agent.id
                )));
            }
            let has_token = agent.token_sha256.is_some();
            let has_login = agent.login.is_some() || agent.password_hash.is_some();
            if has_token == has_login {
                return Err(Error::Config(format!(
                    "agent {} must configure either token_sha256 or login + password_hash, not both/neither",
                    agent.id
                )));
            }
            if let Some(token_hash) = &agent.token_sha256 {
                if !is_valid_hash(token_hash) {
                    return Err(Error::Config(format!(
                        "agent {} token_sha256 must be a 64-character lowercase hex SHA-256",
                        agent.id
                    )));
                }
            } else {
                let (Some(login), Some(password_hash)) = (&agent.login, &agent.password_hash)
                else {
                    return Err(Error::Config(format!(
                        "agent {} login authentication requires both login and password_hash",
                        agent.id
                    )));
                };
                if login.is_empty()
                    || login.len() > 64
                    || login.contains(':')
                    || login.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(Error::Config(format!(
                        "agent {} login is invalid (1-64 chars, no colon/whitespace)",
                        agent.id
                    )));
                }
                if !logins.insert(login.to_ascii_lowercase()) {
                    return Err(Error::Config(format!(
                        "duplicate agent login in server config: {login}"
                    )));
                }
                if !password_hash.starts_with("$argon2") || password_hash.len() < 20 {
                    return Err(Error::Config(format!(
                        "agent {} password_hash must be an Argon2 PHC string (use ironvault-server hash-password)",
                        agent.id
                    )));
                }
            }
            if agent.scopes.is_empty() {
                return Err(Error::Config(format!("agent {} has no scopes", agent.id)));
            }
            for scope in &agent.scopes {
                if scope != SCOPE_BACKUP && scope != SCOPE_READ && scope != SCOPE_ADMIN {
                    return Err(Error::Config(format!(
                        "agent {} has unknown scope {scope:?} (allowed: backup, read, admin)",
                        agent.id
                    )));
                }
            }
        }
        Ok(())
    }
}

pub fn load_agent_config(path: &Path) -> Result<AgentConfig> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Config(format!("cannot read agent config {}: {e}", path.display())))?;
    let config: AgentConfig = toml::from_str(&text)
        .map_err(|e| Error::Config(format!("invalid agent config {}: {e}", path.display())))?;
    config.validate()?;
    Ok(config)
}

pub fn load_server_config(path: &Path) -> Result<ServerConfig> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Config(format!("cannot read server config {}: {e}", path.display())))?;
    let config: ServerConfig = toml::from_str(&text)
        .map_err(|e| Error::Config(format!("invalid server config {}: {e}", path.display())))?;
    config.validate()?;
    Ok(config)
}

/// Convenience for server setup tooling: hash a plaintext token.
pub fn token_hash_hex(token: &str) -> String {
    hash_token(token.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGENT_TOML: &str = r#"
config_version = 1

[agent]
id = "laptop"
server_url = "https://backup.example:8443"
ca_cert = "/etc/ironvault/ca.pem"
token = "super-secret-token"
state_dir = "/var/lib/ironvault-agent"

[[jobs]]
name = "docs"
paths = ["/home/user/docs"]
exclude = ["*.tmp"]
"#;

    #[test]
    fn parses_valid_agent_config_and_redacts_token() {
        let config: AgentConfig = toml::from_str(AGENT_TOML).unwrap();
        config.validate().unwrap();
        let debug = format!("{:?}", config);
        assert!(!debug.contains("super-secret-token"));
        assert_eq!(
            config.agent.resolve_token().unwrap().expose(),
            "super-secret-token"
        );
    }

    #[test]
    fn rejects_unknown_fields_and_bad_urls() {
        let bad = format!("{AGENT_TOML}\nunknown_key = 1\n");
        assert!(toml::from_str::<AgentConfig>(&bad).is_err());

        let http = AGENT_TOML.replace("https://", "http://");
        let config: AgentConfig = toml::from_str(&http).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn accepts_login_and_password_authentication() {
        let toml = AGENT_TOML.replace(
            "token = \"super-secret-token\"",
            "login = \"alice\"\npassword = \"correct horse battery staple\"",
        );
        let config: AgentConfig = toml::from_str(&toml).unwrap();
        config.validate().unwrap();
        assert_eq!(config.agent.login.as_deref(), Some("alice"));
        assert_eq!(
            config.agent.resolve_password().unwrap().expose(),
            "correct horse battery staple"
        );
        let debug = format!("{:?}", config);
        assert!(!debug.contains("correct horse battery staple"));
    }

    #[test]
    fn rejects_mixed_or_incomplete_authentication() {
        let mixed = AGENT_TOML.replace(
            "token = \"super-secret-token\"",
            "token = \"x\"\nlogin = \"alice\"\npassword = \"pw\"",
        );
        let config: AgentConfig = toml::from_str(&mixed).unwrap();
        assert!(config.validate().is_err());

        let missing_password =
            AGENT_TOML.replace("token = \"super-secret-token\"", "login = \"alice\"");
        let config: AgentConfig = toml::from_str(&missing_password).unwrap();
        assert!(config.validate().is_err());

        let missing_login =
            AGENT_TOML.replace("token = \"super-secret-token\"", "password = \"pw\"");
        let config: AgentConfig = toml::from_str(&missing_login).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_inline_and_file_token_together() {
        let toml = AGENT_TOML.replace(
            "token = \"super-secret-token\"",
            "token = \"x\"\ntoken_file = \"/tmp/token\"",
        );
        let config: AgentConfig = toml::from_str(&toml).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn parses_and_validates_mtls_agent_and_server_fields() {
        let with_mtls = AGENT_TOML.replace(
            "token = \"super-secret-token\"",
            "token = \"super-secret-token\"\nclient_cert_file = \"/etc/ironvault/client-cert.pem\"\nclient_key_file = \"/etc/ironvault/client-key.pem\"",
        );
        let config: AgentConfig = toml::from_str(&with_mtls).unwrap();
        config.validate().unwrap();
        assert!(config.agent.client_cert_file.is_some());

        let incomplete = AGENT_TOML.replace(
            "token = \"super-secret-token\"",
            "token = \"super-secret-token\"\nclient_cert_file = \"/only-cert.pem\"",
        );
        let config: AgentConfig = toml::from_str(&incomplete).unwrap();
        assert!(config.validate().is_err());

        let token_hash = token_hash_hex("tok");
        let server_toml = format!(
            r#"
config_version = 1

[server]
listen = "127.0.0.1:8443"
cert_file = "/etc/ironvault/server.pem"
key_file = "/etc/ironvault/server.key"
repository = "/var/lib/ironvault/repo"
client_ca_file = "/etc/ironvault/client-ca.pem"
revoked_client_cert_sha256 = ["{token_hash}"]

[[agents]]
id = "laptop"
token_sha256 = "{token_hash}"
scopes = ["backup", "read"]
"#
        );
        let config: ServerConfig = toml::from_str(&server_toml).unwrap();
        config.validate().unwrap();
        assert_eq!(config.server.revoked_client_cert_sha256.len(), 1);

        let no_ca = server_toml.replace("client_ca_file = \"/etc/ironvault/client-ca.pem\"\n", "");
        let config: ServerConfig = toml::from_str(&no_ca).unwrap();
        assert!(config.validate().is_err());

        let bad_fp = server_toml.replace(&token_hash, "not-a-fingerprint");
        let config: ServerConfig = toml::from_str(&bad_fp).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn validates_server_config() {
        let token_hash = token_hash_hex("tok");
        let toml = format!(
            r#"
config_version = 1

[server]
listen = "127.0.0.1:8443"
cert_file = "/etc/ironvault/server.pem"
key_file = "/etc/ironvault/server.key"
repository = "/var/lib/ironvault/repo"

[retention]
daily_days = 30
monthly_months = 12
yearly_years = 1

[[agents]]
id = "laptop"
token_sha256 = "{token_hash}"
scopes = ["backup", "read"]

[[agents]]
id = "laptop-recovery"
agent_id = "laptop"
token_sha256 = "{token_hash}"
scopes = ["read"]
"#
        );
        let config: ServerConfig = toml::from_str(&toml).unwrap();
        config.validate().unwrap();
        assert_eq!(config.agents[1].effective_agent_id(), "laptop");

        let bad_scope = toml.replace("\"read\"", "\"delete\"");
        let config: ServerConfig = toml::from_str(&bad_scope).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn parses_and_validates_backup_hooks_and_filesystem_snapshot_jobs() {
        let toml = AGENT_TOML.replace(
            "exclude = [\"*.tmp\"]",
            r#"exclude = ["*.tmp"]
pre_backup = ["pg_dump --file /tmp/db.dump mydb"]
post_backup = ["rm -f /tmp/db.dump"]
filesystem_snapshot = "zfs"
snapshot_temp_dir = "/var/tmp/ironvault-snapshots"
snapshot_size = "1G""#,
        );
        let config: AgentConfig = toml::from_str(&toml).unwrap();
        config.validate().unwrap();
        assert_eq!(config.jobs[0].pre_backup.len(), 1);
        assert_eq!(config.jobs[0].post_backup.len(), 1);
        assert_eq!(config.jobs[0].filesystem_snapshot, FilesystemSnapshot::Zfs);
        assert_eq!(
            config.jobs[0].snapshot_temp_dir.as_deref(),
            Some(Path::new("/var/tmp/ironvault-snapshots"))
        );
        assert_eq!(config.jobs[0].snapshot_size.as_deref(), Some("1G"));

        let empty_hook = AGENT_TOML.replace(
            "exclude = [\"*.tmp\"]",
            "exclude = [\"*.tmp\"]\npre_backup = [\"   \"]",
        );
        let config: AgentConfig = toml::from_str(&empty_hook).unwrap();
        assert!(config.validate().is_err());

        let relative_temp = AGENT_TOML.replace(
            "exclude = [\"*.tmp\"]",
            "exclude = [\"*.tmp\"]\nfilesystem_snapshot = \"btrfs\"\nsnapshot_temp_dir = \"relative\"",
        );
        let config: AgentConfig = toml::from_str(&relative_temp).unwrap();
        assert!(config.validate().is_err());

        let conflict = AGENT_TOML.replace(
            "exclude = [\"*.tmp\"]",
            "exclude = [\"*.tmp\"]\nuse_vss = true\nfilesystem_snapshot = \"zfs\"",
        );
        let config: AgentConfig = toml::from_str(&conflict).unwrap();
        assert!(config.validate().is_err());

        let bad_size = AGENT_TOML.replace(
            "exclude = [\"*.tmp\"]",
            "exclude = [\"*.tmp\"]\nfilesystem_snapshot = \"lvm\"\nsnapshot_size = \"--bad\"",
        );
        let config: AgentConfig = toml::from_str(&bad_size).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn accepts_admin_scope_for_web_configuration() {
        let token_hash = token_hash_hex("tok");
        let toml = format!(
            r#"
config_version = 1

[server]
listen = "127.0.0.1:8443"
cert_file = "/etc/ironvault/server.pem"
key_file = "/etc/ironvault/server.key"
repository = "/var/lib/ironvault/repo"

[[agents]]
id = "admin"
login = "admin"
password_hash = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA"
scopes = ["admin"]

[[agents]]
id = "laptop"
token_sha256 = "{token_hash}"
scopes = ["backup", "read"]
"#
        );
        let config: ServerConfig = toml::from_str(&toml).unwrap();
        config.validate().unwrap();
        assert_eq!(config.agents[0].scopes, vec!["admin".to_string()]);
    }
}
