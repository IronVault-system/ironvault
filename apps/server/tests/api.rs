use std::net::SocketAddr;
use std::path::PathBuf;
use std::thread;

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHasher};
use ironvault_core::config::{
    load_server_config, token_hash_hex, AgentAuthConfig, ServerConfig, ServerSettings,
};
use ironvault_core::hash::sha256_hex;
use ironvault_core::manifest::{
    BlockRef, Entry, Manifest, ManifestDraft, SnapshotStatus, FORMAT_VERSION,
};
use ironvault_core::retention::RetentionPolicy;
use ironvault_server::{build_app, build_app_with_config_path, generate_dev_certs};
use reqwest::blocking::Client;
use reqwest::StatusCode;
use tempfile::TempDir;

struct TestServer {
    dir: TempDir,
    base: String,
    ca_cert: PathBuf,
    backup_token: String,
    read_token: String,
    other_token: String,
    repo_dir: PathBuf,
    config_file: PathBuf,
}

fn start_server() -> TestServer {
    start_server_with_encryption(false)
}

fn start_server_with_encryption(encrypt: bool) -> TestServer {
    let dir = tempfile::tempdir().unwrap();
    let (ca, cert, key) =
        generate_dev_certs(&dir.path().join("tls"), &["127.0.0.1".to_string()]).unwrap();

    let backup_token = "backup-token-123".to_string();
    let read_token = "read-token-456".to_string();
    let other_token = "other-token-789".to_string();
    let repo_dir = dir.path().join("repo");
    let encryption_key_file = if encrypt {
        let key_path = dir.path().join("server.key");
        ironvault_core::store::write_encryption_key_file(&key_path).unwrap();
        Some(key_path)
    } else {
        None
    };
    let salt = SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
    let password_hash = Argon2::default()
        .hash_password(b"win-pass", &salt)
        .unwrap()
        .to_string();
    let admin_salt = SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
    let admin_password_hash = Argon2::default()
        .hash_password(b"admin-pass", &admin_salt)
        .unwrap()
        .to_string();

    let config = ServerConfig {
        config_version: 1,
        server: ServerSettings {
            listen: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
            cert_file: cert.clone(),
            key_file: key.clone(),
            repository: repo_dir.clone(),
            encryption_key_file,
            client_ca_file: None,
            revoked_client_cert_sha256: Vec::new(),
        },
        retention: RetentionPolicy::default(),
        agents: vec![
            AgentAuthConfig {
                id: "laptop".to_string(),
                agent_id: None,
                login: None,
                password_hash: None,
                token_sha256: Some(token_hash_hex(&backup_token)),
                scopes: vec!["backup".to_string(), "read".to_string()],
            },
            AgentAuthConfig {
                id: "restore-only".to_string(),
                agent_id: Some("laptop".to_string()),
                login: None,
                password_hash: None,
                token_sha256: Some(token_hash_hex(&read_token)),
                scopes: vec!["read".to_string()],
            },
            AgentAuthConfig {
                id: "other".to_string(),
                agent_id: None,
                login: None,
                password_hash: None,
                token_sha256: Some(token_hash_hex(&other_token)),
                scopes: vec!["backup".to_string(), "read".to_string()],
            },
            AgentAuthConfig {
                id: "laptop-login".to_string(),
                agent_id: Some("laptop".to_string()),
                login: Some("alice".to_string()),
                password_hash: Some(password_hash),
                token_sha256: None,
                scopes: vec!["backup".to_string(), "read".to_string()],
            },
            AgentAuthConfig {
                id: "admin".to_string(),
                agent_id: None,
                login: Some("admin".to_string()),
                password_hash: Some(admin_password_hash),
                token_sha256: None,
                scopes: vec!["admin".to_string()],
            },
        ],
    };
    let config_file = dir.path().join("server.toml");
    std::fs::write(&config_file, toml::to_string_pretty(&config).unwrap()).unwrap();

    let app = build_app_with_config_path(config.clone(), Some(config_file.clone())).unwrap();
    let tls_config = ironvault_server::build_server_tls_config(&config).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let tls =
                axum_server::tls_rustls::RustlsConfig::from_config(std::sync::Arc::new(tls_config));
            let _ = axum_server::from_tcp_rustls(listener, tls)
                .serve(app.into_make_service())
                .await;
        });
    });

    // Wait for the TLS listener to accept connections.
    let client = build_client(&ca);
    let base = format!("https://{addr}");
    for _ in 0..100 {
        if client.get(format!("{base}/api/v1/health")).send().is_ok() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
    TestServer {
        dir,
        base,
        ca_cert: ca,
        backup_token,
        read_token,
        other_token,
        repo_dir,
        config_file,
    }
}

fn build_client(ca_cert: &PathBuf) -> Client {
    let pem = std::fs::read(ca_cert).unwrap();
    let cert = reqwest::Certificate::from_pem(&pem).unwrap();
    Client::builder()
        .add_root_certificate(cert)
        .build()
        .unwrap()
}

impl TestServer {
    fn client(&self) -> Client {
        build_client(&self.ca_cert)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }
}

fn draft(agent_id: &str, content: &[u8], path: &str) -> ManifestDraft {
    ManifestDraft {
        format_version: FORMAT_VERSION,
        agent_id: agent_id.to_string(),
        job: "docs".to_string(),
        status: SnapshotStatus::Complete,
        entries: vec![Entry::File {
            path: path.to_string(),
            size: content.len() as u64,
            content_hash: sha256_hex(content),
            blocks: vec![BlockRef {
                hash: sha256_hex(content),
                size: content.len() as u64,
            }],
            mode: Some(0o644),
            mtime: Some(1),
        }],
    }
}

#[test]
fn end_to_end_api_flow_and_authorization() {
    let server = start_server();
    let client = server.client();

    // Unauthenticated requests are rejected.
    let resp = client.get(server.url("/api/v1/snapshots")).send().unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Invalid token rejected.
    let resp = client
        .get(server.url("/api/v1/snapshots"))
        .bearer_auth("wrong")
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Basic auth with login/password works and identifies the mapped agent.
    let resp = client
        .get(server.url("/api/v1/whoami"))
        .basic_auth("alice", Some("win-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let who: serde_json::Value = resp.json().unwrap();
    assert_eq!(who["agent_id"], "laptop");
    assert_eq!(who["scopes"], serde_json::json!(["backup", "read"]));

    let resp = client
        .get(server.url("/api/v1/whoami"))
        .basic_auth("alice", Some("wrong-password"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = client
        .get(server.url("/api/v1/whoami"))
        .basic_auth("nobody", Some("win-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Read-only token cannot upload blocks.
    let content = b"some file content for upload";
    let hash = sha256_hex(content);
    let resp = client
        .put(server.url(&format!("/api/v1/blocks/{hash}")))
        .bearer_auth(&server.read_token)
        .body(content.to_vec())
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Mismatched hash is rejected and not stored.
    let wrong_hash = sha256_hex(b"something else");
    let resp = client
        .put(server.url(&format!("/api/v1/blocks/{wrong_hash}")))
        .bearer_auth(&server.backup_token)
        .body(content.to_vec())
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Valid upload, then dedup on repeat.
    let resp = client
        .put(server.url(&format!("/api/v1/blocks/{hash}")))
        .bearer_auth(&server.backup_token)
        .body(content.to_vec())
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["stored"], true);

    let resp = client
        .put(server.url(&format!("/api/v1/blocks/{hash}")))
        .bearer_auth(&server.backup_token)
        .body(content.to_vec())
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["stored"], false);

    // HEAD reports existence.
    let resp = client
        .head(server.url(&format!("/api/v1/blocks/{hash}")))
        .bearer_auth(&server.backup_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let missing = sha256_hex(b"missing block");
    let resp = client
        .head(server.url(&format!("/api/v1/blocks/{missing}")))
        .bearer_auth(&server.backup_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Spoofing another agent id is forbidden.
    let spoof = draft("other", content, "home/user/a.txt");
    let resp = client
        .post(server.url("/api/v1/snapshots"))
        .bearer_auth(&server.backup_token)
        .json(&spoof)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Commit referencing a missing block fails.
    let missing_draft = draft("laptop", b"never uploaded", "home/user/b.txt");
    let resp = client
        .post(server.url("/api/v1/snapshots"))
        .bearer_auth(&server.backup_token)
        .json(&missing_draft)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Commit succeeds and server assigns id/timestamp.
    let good = draft("laptop", content, "home/user/a.txt");
    let resp = client
        .post(server.url("/api/v1/snapshots"))
        .bearer_auth(&server.backup_token)
        .json(&good)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let manifest: Manifest = resp.json().unwrap();
    assert_eq!(manifest.agent_id, "laptop");
    assert!(!manifest.snapshot_id.is_empty());
    assert!(manifest.created_at.ends_with('Z'));

    // History listing requires read scope.
    let resp = client
        .get(server.url("/api/v1/snapshots"))
        .bearer_auth(&server.read_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let list: Vec<serde_json::Value> = resp.json().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["snapshot_id"], manifest.snapshot_id);

    // Password login also grants read access for its mapped identity.
    let resp = client
        .get(server.url("/api/v1/snapshots"))
        .basic_auth("alice", Some("win-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let basic_list: Vec<serde_json::Value> = resp.json().unwrap();
    assert_eq!(basic_list.len(), 1);

    // Another agent's read token sees nothing and cannot fetch the snapshot.
    let resp = client
        .get(server.url("/api/v1/snapshots"))
        .bearer_auth(&server.other_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let other_list: Vec<serde_json::Value> = resp.json().unwrap();
    assert!(other_list.is_empty());
    let resp = client
        .get(server.url(&format!("/api/v1/snapshots/{}", manifest.snapshot_id)))
        .bearer_auth(&server.other_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Snapshot-scoped block download works with read token and verifies content.
    let resp = client
        .get(server.url(&format!(
            "/api/v1/snapshots/{}/blocks/{}",
            manifest.snapshot_id, hash
        )))
        .bearer_auth(&server.read_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.bytes().unwrap().as_ref(), content);

    // A block not referenced by the snapshot cannot be fetched through it.
    let other_content = b"unrelated upload";
    let other_hash = sha256_hex(other_content);
    let resp = client
        .put(server.url(&format!("/api/v1/blocks/{other_hash}")))
        .bearer_auth(&server.backup_token)
        .body(other_content.to_vec())
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = client
        .get(server.url(&format!(
            "/api/v1/snapshots/{}/blocks/{}",
            manifest.snapshot_id, other_hash
        )))
        .bearer_auth(&server.read_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Malformed manifest JSON is rejected cleanly.
    let resp = client
        .post(server.url("/api/v1/snapshots"))
        .bearer_auth(&server.backup_token)
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Snapshot ID path traversal attempt is rejected.
    let resp = client
        .get(server.url("/api/v1/snapshots/..%2F..%2Fetc%2Fpasswd"))
        .bearer_auth(&server.read_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Repository on disk contains exactly the committed snapshot.
    let manifests = ironvault_core::store::Repository::open(&server.repo_dir)
        .unwrap()
        .list_manifests()
        .unwrap();
    assert_eq!(manifests.len(), 1);
    let _ = server.dir.path();
}

#[test]
fn encrypted_repository_roundtrip_and_key_requirement() {
    let server = start_server_with_encryption(true);
    let client = server.client();
    let content = b"top secret payload for encrypted repository";
    let hash = sha256_hex(content);
    let resp = client
        .put(server.url(&format!("/api/v1/blocks/{hash}")))
        .bearer_auth(&server.backup_token)
        .body(content.to_vec())
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let block_path = server.repo_dir.join("blocks").join(&hash[..2]).join(&hash);
    let raw = std::fs::read(&block_path).unwrap();
    assert!(raw.starts_with(b"IVB1"));
    assert!(!raw.windows(content.len()).any(|w| w == content));

    let good = draft("laptop", content, "home/user/secret.txt");
    let resp = client
        .post(server.url("/api/v1/snapshots"))
        .bearer_auth(&server.backup_token)
        .json(&good)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let manifest: Manifest = resp.json().unwrap();

    let resp = client
        .get(server.url(&format!(
            "/api/v1/snapshots/{}/blocks/{}",
            manifest.snapshot_id, hash
        )))
        .bearer_auth(&server.read_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.bytes().unwrap().as_ref(), content);

    // Reading the repository without the key fails closed.
    let plain = ironvault_core::store::Repository::open(&server.repo_dir).unwrap();
    assert!(plain.get_block(&hash).is_err());

    let key_path = server.dir.path().join("server.key");
    let key = ironvault_core::store::load_encryption_key(&key_path).unwrap();
    let keyed =
        ironvault_core::store::Repository::open_with_key(&server.repo_dir, Some(key)).unwrap();
    assert_eq!(keyed.get_block(&hash).unwrap(), content);
    assert!(keyed.verify_referenced_blocks().unwrap().is_empty());
}

fn client_with_identity(ca_cert: &PathBuf, client_cert: &PathBuf, client_key: &PathBuf) -> Client {
    let ca_pem = std::fs::read(ca_cert).unwrap();
    let mut pem = std::fs::read(client_cert).unwrap();
    pem.push(b'\n');
    pem.extend_from_slice(&std::fs::read(client_key).unwrap());
    let root = reqwest::Certificate::from_pem(&ca_pem).unwrap();
    let identity = reqwest::Identity::from_pem(&pem).unwrap();
    Client::builder()
        .add_root_certificate(root)
        .identity(identity)
        .build()
        .unwrap()
}

fn spawn_test_https(config: ServerConfig, ready_client: &Client) -> String {
    let app = build_app(config.clone()).unwrap();
    let tls_config = ironvault_server::build_server_tls_config(&config).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let tls =
                axum_server::tls_rustls::RustlsConfig::from_config(std::sync::Arc::new(tls_config));
            let _ = axum_server::from_tcp_rustls(listener, tls)
                .serve(app.into_make_service())
                .await;
        });
    });
    let base = format!("https://{addr}");
    for _ in 0..100 {
        if ready_client
            .get(format!("{base}/api/v1/health"))
            .send()
            .is_ok()
        {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
    base
}

#[test]
fn mtls_client_cert_issue_rotation_and_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let tls_dir = dir.path().join("tls");
    let (ca, cert, key) = generate_dev_certs(&tls_dir, &["127.0.0.1".to_string()]).unwrap();
    let ca_key = tls_dir.join("ca-key.pem");
    assert!(ca_key.exists());

    let (cert1, key1, fp1) =
        ironvault_server::issue_client_cert(&ca, &ca_key, "agent-one", &dir.path().join("c1"), 30)
            .unwrap();
    let (cert2, key2, fp2) =
        ironvault_server::issue_client_cert(&ca, &ca_key, "agent-two", &dir.path().join("c2"), 30)
            .unwrap();
    assert_ne!(fp1, fp2);
    assert_eq!(
        ironvault_server::certificate_sha256_pem(&cert1).unwrap(),
        fp1
    );
    // Refuses to overwrite existing client cert/key files.
    assert!(ironvault_server::issue_client_cert(
        &ca,
        &ca_key,
        "agent-one",
        &dir.path().join("c1"),
        30
    )
    .is_err());

    // A certificate issued by a different CA must be rejected.
    let other_dir = dir.path().join("other-tls");
    let (other_ca, _, _) = generate_dev_certs(&other_dir, &["127.0.0.1".to_string()]).unwrap();
    let (other_cert, other_key, _) = ironvault_server::issue_client_cert(
        &other_ca,
        &other_dir.join("ca-key.pem"),
        "outsider",
        &dir.path().join("cother"),
        30,
    )
    .unwrap();

    let token = "mtls-token";
    let make_config = |revoked: Vec<String>| ServerConfig {
        config_version: 1,
        server: ServerSettings {
            listen: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
            cert_file: cert.clone(),
            key_file: key.clone(),
            repository: dir.path().join("repo"),
            encryption_key_file: None,
            client_ca_file: Some(ca.clone()),
            revoked_client_cert_sha256: revoked,
        },
        retention: RetentionPolicy::default(),
        agents: vec![AgentAuthConfig {
            id: "laptop".to_string(),
            agent_id: None,
            login: None,
            password_hash: None,
            token_sha256: Some(token_hash_hex(token)),
            scopes: vec!["backup".to_string(), "read".to_string()],
        }],
    };

    let client1 = client_with_identity(&ca, &cert1, &key1);
    let client2 = client_with_identity(&ca, &cert2, &key2);
    let base = spawn_test_https(make_config(Vec::new()), &client1);

    // Valid client certificate + token works through the shared RemoteClient.
    let remote = ironvault_client::RemoteClient::connect_with_client_cert(
        &base,
        Some(&ca),
        Some(&cert1),
        Some(&key1),
        token,
    )
    .unwrap();
    assert_eq!(remote.whoami().unwrap().agent_id, "laptop");
    let who2: serde_json::Value = client2
        .get(format!("{base}/api/v1/whoami"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(who2["agent_id"], "laptop");

    // No client certificate fails the TLS handshake.
    let plain = build_client(&ca);
    assert!(plain.get(format!("{base}/api/v1/health")).send().is_err());
    assert!(
        ironvault_client::RemoteClient::connect(&base, Some(&ca), token)
            .unwrap()
            .whoami()
            .is_err()
    );

    // Certificate from an untrusted CA is rejected.
    let outsider = client_with_identity(&other_ca, &other_cert, &other_key);
    assert!(outsider
        .get(format!("{base}/api/v1/health"))
        .send()
        .is_err());

    // Rotation/revocation: cert1 is revoked, cert2 remains accepted.
    let base_revoked = spawn_test_https(make_config(vec![fp1.clone()]), &client2);
    assert!(client1
        .get(format!("{base_revoked}/api/v1/health"))
        .send()
        .is_err());
    assert_eq!(
        client2
            .get(format!("{base_revoked}/api/v1/health"))
            .send()
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Revocation list without mTLS is rejected by config validation.
    let mut invalid = make_config(vec![fp1]);
    invalid.server.client_ca_file = None;
    assert!(invalid.validate().is_err());
}

fn update_from_view(view: &serde_json::Value) -> serde_json::Value {
    let agents: Vec<serde_json::Value> = view["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| {
            serde_json::json!({
                "id": agent["id"],
                "agent_id": agent["agent_id"],
                "auth_type": agent["auth_type"],
                "login": agent["login"],
                "scopes": agent["scopes"],
            })
        })
        .collect();
    serde_json::json!({
        "config_version": view["config_version"],
        "server": view["server"],
        "retention": view["retention"],
        "agents": agents,
    })
}

fn start_secondary_server(
    config: ServerConfig,
    config_path: Option<PathBuf>,
    ca_cert: PathBuf,
) -> String {
    let app = build_app_with_config_path(config.clone(), config_path).unwrap();
    let tls_config = ironvault_server::build_server_tls_config(&config).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let tls =
                axum_server::tls_rustls::RustlsConfig::from_config(std::sync::Arc::new(tls_config));
            let _ = axum_server::from_tcp_rustls(listener, tls)
                .serve(app.into_make_service())
                .await;
        });
    });
    let client = build_client(&ca_cert);
    let base = format!("https://{addr}");
    for _ in 0..100 {
        if client.get(format!("{base}/api/v1/health")).send().is_ok() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
    base
}

#[test]
fn web_ui_and_admin_config_api_require_admin_scope() {
    let server = start_server();
    let client = server.client();

    let resp = client.get(server.url("/")).send().unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    let csp = resp
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("script-src 'self'"));
    let html = resp.text().unwrap();
    assert!(html.contains("IronVault"));
    assert!(html.contains("/ui/app.js"));
    assert!(html.contains("/ui/app.css"));
    assert!(html.contains("AI-assisted development"));

    let resp = client.get(server.url("/ui/")).send().unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.text().unwrap().contains("Server configuration"));

    let resp = client.get(server.url("/ui/app.css")).send().unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/css"));
    assert!(resp.text().unwrap().contains(".login-card"));

    let resp = client.get(server.url("/ui/app.js")).send().unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("application/javascript"));
    assert!(resp.text().unwrap().contains("/api/v1/admin/config"));

    // Admin API is not public and requires the explicit admin scope.
    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .bearer_auth(&server.backup_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .bearer_auth(&server.read_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // A read-only recovery credential must not gain admin access via login.
    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .basic_auth("alice", Some("win-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("wrong-password"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: serde_json::Value = resp.json().unwrap();
    assert_eq!(view["retention"]["daily_days"], 30);
    assert_eq!(
        view["config_path"].as_str().unwrap(),
        server.config_file.to_str().unwrap()
    );
    assert!(view["server"].get("cert_file").is_some());
    let agents = view["agents"].as_array().unwrap();
    let admin = agents.iter().find(|a| a["id"] == "admin").unwrap();
    assert_eq!(admin["auth_type"], "login");
    assert_eq!(admin["password_configured"], true);
    assert_eq!(admin["token_configured"], false);
    for agent in agents {
        assert!(agent.get("password_hash").is_none());
        assert!(agent.get("token_sha256").is_none());
        assert!(agent.get("password").is_none());
        assert!(agent.get("token").is_none());
    }
    let serialized = serde_json::to_string(&view).unwrap();
    assert!(!serialized.contains("admin-pass"));
    assert!(!serialized.contains("win-pass"));
}

#[test]
fn admin_config_put_validates_updates_file_and_reloads_credentials() {
    let server = start_server();
    let client = server.client();
    let initial_config = load_server_config(&server.config_file).unwrap();
    let initial_read_hash = initial_config
        .agents
        .iter()
        .find(|a| a.id == "restore-only")
        .unwrap()
        .token_sha256
        .clone()
        .unwrap();
    let before = std::fs::read(&server.config_file).unwrap();

    let admin_get = |client: &Client| {
        client
            .get(server.url("/api/v1/admin/config"))
            .basic_auth("admin", Some("admin-pass"))
            .send()
            .unwrap()
            .json::<serde_json::Value>()
            .unwrap()
    };
    let view = admin_get(&client);
    let base_update = update_from_view(&view);

    // Non-admin credentials cannot change configuration.
    for (kind, expected, resp) in [
        (
            "unauth",
            StatusCode::UNAUTHORIZED,
            client
                .put(server.url("/api/v1/admin/config"))
                .json(&base_update)
                .send()
                .unwrap(),
        ),
        (
            "backup token",
            StatusCode::FORBIDDEN,
            client
                .put(server.url("/api/v1/admin/config"))
                .bearer_auth(&server.backup_token)
                .json(&base_update)
                .send()
                .unwrap(),
        ),
        (
            "read-only token",
            StatusCode::FORBIDDEN,
            client
                .put(server.url("/api/v1/admin/config"))
                .bearer_auth(&server.read_token)
                .json(&base_update)
                .send()
                .unwrap(),
        ),
        (
            "backup/read login",
            StatusCode::FORBIDDEN,
            client
                .put(server.url("/api/v1/admin/config"))
                .basic_auth("alice", Some("win-pass"))
                .json(&base_update)
                .send()
                .unwrap(),
        ),
    ] {
        assert_eq!(resp.status(), expected, "{kind}");
    }
    assert_eq!(std::fs::read(&server.config_file).unwrap(), before);

    // Unknown scope is rejected and the file is untouched.
    let mut invalid = base_update.clone();
    invalid["agents"][0]["scopes"] = serde_json::json!(["delete"]);
    let resp = client
        .put(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .json(&invalid)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read(&server.config_file).unwrap(), before);

    // Removing the last admin login must be rejected to avoid locking out
    // the web interface.
    let mut invalid = base_update.clone();
    for agent in invalid["agents"].as_array_mut().unwrap() {
        if agent["id"] == "admin" {
            agent["scopes"] = serde_json::json!(["read"]);
        }
    }
    let resp = client
        .put(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .json(&invalid)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read(&server.config_file).unwrap(), before);

    // Valid update: change retention, rotate laptop token, change admin
    // password, preserve unchanged secrets, and add a read-only credential.
    let mut update = base_update.clone();
    update["retention"]["daily_days"] = serde_json::json!(45);
    update["retention"]["monthly_months"] = serde_json::json!(6);
    update["retention"]["yearly_years"] = serde_json::json!(2);
    for agent in update["agents"].as_array_mut().unwrap() {
        match agent["id"].as_str().unwrap() {
            "laptop" => agent["token"] = serde_json::json!("rotated-laptop-token-123"),
            "admin" => agent["password"] = serde_json::json!("new-admin-pass-456"),
            _ => {}
        }
    }
    update["agents"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": "new-recovery",
            "agent_id": "laptop",
            "auth_type": "token",
            "token": "new-recovery-token-789",
            "scopes": ["read"],
        }));
    let resp = client
        .put(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .json(&update)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let saved: serde_json::Value = resp.json().unwrap();
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["restart_required"], false);
    assert_eq!(saved["message"], "Configuration saved and applied.");
    assert_eq!(saved["config"]["retention"]["daily_days"], 45);
    let saved_text = serde_json::to_string(&saved).unwrap();
    assert!(!saved_text.contains("rotated-laptop-token-123"));
    assert!(!saved_text.contains("new-admin-pass-456"));
    assert!(!saved_text.contains("new-recovery-token-789"));

    let new_config = load_server_config(&server.config_file).unwrap();
    assert_eq!(new_config.retention.daily_days, 45);
    assert_eq!(new_config.retention.monthly_months, 6);
    assert_eq!(new_config.retention.yearly_years, 2);
    let laptop = new_config.agents.iter().find(|a| a.id == "laptop").unwrap();
    assert_eq!(
        laptop.token_sha256.as_deref(),
        Some(token_hash_hex("rotated-laptop-token-123").as_str())
    );
    let restore_only = new_config
        .agents
        .iter()
        .find(|a| a.id == "restore-only")
        .unwrap();
    assert_eq!(
        restore_only.token_sha256.as_deref(),
        Some(initial_read_hash.as_str())
    );
    let admin = new_config.agents.iter().find(|a| a.id == "admin").unwrap();
    let password_hash = admin.password_hash.as_deref().unwrap();
    assert!(password_hash.starts_with("$argon2"));
    assert_ne!(password_hash, "new-admin-pass-456");
    let new_recovery = new_config
        .agents
        .iter()
        .find(|a| a.id == "new-recovery")
        .unwrap();
    assert_eq!(new_recovery.effective_agent_id(), "laptop");
    assert_eq!(new_recovery.scopes, vec!["read".to_string()]);
    let raw = String::from_utf8(std::fs::read(&server.config_file).unwrap()).unwrap();
    assert!(!raw.contains("rotated-laptop-token-123"));
    assert!(!raw.contains("new-admin-pass-456"));
    assert!(!raw.contains("new-recovery-token-789"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&server.config_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // The saved agent/retention changes are applied live on the running
    // server; the old admin password and old laptop token no longer work.
    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("new-admin-pass-456"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let saved_view: serde_json::Value = resp.json().unwrap();
    assert_eq!(saved_view["retention"]["daily_days"], 45);
    assert!(saved_view["agents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == "new-recovery"));

    let resp = client
        .get(server.url("/api/v1/whoami"))
        .bearer_auth(&server.backup_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = client
        .get(server.url("/api/v1/whoami"))
        .bearer_auth("rotated-laptop-token-123")
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Audit log is written next to server.toml with mode 0600 and contains no
    // plaintext secrets.
    let audit_path = server.dir.path().join("audit.log");
    let audit = std::fs::read_to_string(&audit_path).unwrap();
    assert!(audit.contains("\"action\":\"config_saved\""));
    assert!(audit.contains("\"actor\":\"admin\""));
    assert!(audit.contains("new-recovery"));
    assert!(audit.contains("restart_required\":false"));
    assert!(!audit.contains("rotated-laptop-token-123"));
    assert!(!audit.contains("new-admin-pass-456"));
    assert!(!audit.contains("new-recovery-token-789"));
    assert!(!audit.contains("$argon2"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&audit_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Simulate a restart with the saved configuration: new credentials work,
    // old credentials are rejected, and read-only credentials stay read-only.
    let restarted = start_secondary_server(
        new_config,
        Some(server.config_file.clone()),
        server.ca_cert.clone(),
    );
    let secondary = server.client();
    let resp = secondary
        .get(format!("{restarted}/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = secondary
        .get(format!("{restarted}/api/v1/admin/config"))
        .basic_auth("admin", Some("new-admin-pass-456"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = secondary
        .get(format!("{restarted}/api/v1/whoami"))
        .bearer_auth("rotated-laptop-token-123")
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let who: serde_json::Value = resp.json().unwrap();
    assert_eq!(who["agent_id"], "laptop");
    assert_eq!(who["scopes"], serde_json::json!(["backup", "read"]));

    let resp = secondary
        .get(format!("{restarted}/api/v1/whoami"))
        .bearer_auth(&server.backup_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Existing read-only recovery token still works after config save.
    let resp = secondary
        .get(format!("{restarted}/api/v1/whoami"))
        .bearer_auth(&server.read_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let who: serde_json::Value = resp.json().unwrap();
    assert_eq!(who["agent_id"], "laptop");
    assert_eq!(who["scopes"], serde_json::json!(["read"]));

    // Read-only recovery credentials still cannot access configuration or
    // upload blocks.
    let resp = secondary
        .get(format!("{restarted}/api/v1/admin/config"))
        .bearer_auth(&server.read_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = secondary
        .put(format!(
            "{restarted}/api/v1/blocks/{}",
            sha256_hex(b"should not upload")
        ))
        .bearer_auth(&server.read_token)
        .body(b"should not upload".to_vec())
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Newly added read-only credential can authenticate but not administer.
    let resp = secondary
        .get(format!("{restarted}/api/v1/whoami"))
        .bearer_auth("new-recovery-token-789")
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let who: serde_json::Value = resp.json().unwrap();
    assert_eq!(who["agent_id"], "laptop");
    assert_eq!(who["scopes"], serde_json::json!(["read"]));
}

#[test]
fn basic_login_rate_limiting_locks_out_after_repeated_failures() {
    let server = start_server();
    let client = server.client();

    // Four failures do not lock; a successful login resets the counter.
    for _ in 0..4 {
        let resp = client
            .get(server.url("/api/v1/admin/config"))
            .basic_auth("admin", Some("wrong-password"))
            .send()
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    for _ in 0..4 {
        let resp = client
            .get(server.url("/api/v1/admin/config"))
            .basic_auth("admin", Some("wrong-password"))
            .send()
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Five consecutive failures lock that login even for the correct password.
    for _ in 0..5 {
        let resp = client
            .get(server.url("/api/v1/admin/config"))
            .basic_auth("admin", Some("wrong-password"))
            .send()
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let resp = client
        .get(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let body: serde_json::Value = resp.json().unwrap();
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("too many failed login attempts"));

    // Other login accounts and bearer tokens are unaffected.
    let resp = client
        .get(server.url("/api/v1/whoami"))
        .basic_auth("alice", Some("win-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = client
        .get(server.url("/api/v1/whoami"))
        .bearer_auth(&server.backup_token)
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[test]
fn admin_reload_applies_external_config_changes_and_audits() {
    let server = start_server();
    let client = server.client();
    let mut config = load_server_config(&server.config_file).unwrap();
    config.retention.daily_days = 7;
    config.agents.push(AgentAuthConfig {
        id: "reloaded-read".to_string(),
        agent_id: Some("laptop".to_string()),
        token_sha256: Some(token_hash_hex("reloaded-token-abc")),
        login: None,
        password_hash: None,
        scopes: vec!["read".to_string()],
    });
    std::fs::write(
        &server.config_file,
        toml::to_string_pretty(&config).unwrap(),
    )
    .unwrap();

    let resp = client
        .post(server.url("/api/v1/admin/reload"))
        .basic_auth("admin", Some("admin-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["reloaded"], true);
    assert_eq!(body["restart_required"], false);
    assert_eq!(body["message"], "Configuration reloaded and applied.");

    let resp = client
        .get(server.url("/api/v1/whoami"))
        .bearer_auth("reloaded-token-abc")
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let who: serde_json::Value = resp.json().unwrap();
    assert_eq!(who["agent_id"], "laptop");
    assert_eq!(who["scopes"], serde_json::json!(["read"]));

    let view: serde_json::Value = client
        .get(server.url("/api/v1/admin/config"))
        .basic_auth("admin", Some("admin-pass"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(view["retention"]["daily_days"], 7);

    let audit = std::fs::read_to_string(server.dir.path().join("audit.log")).unwrap();
    assert!(audit.contains("\"action\":\"config_reload\""));
    assert!(audit.contains("retention changed"));
    assert!(audit.contains("agents added: reloaded-read"));
    assert!(!audit.contains("reloaded-token-abc"));

    // Invalid on-disk config is rejected by reload without replacing the
    // currently active credentials.
    let good = std::fs::read_to_string(&server.config_file).unwrap();
    std::fs::write(
        &server.config_file,
        format!("{good}\nthis is not valid toml = ["),
    )
    .unwrap();
    let resp = client
        .post(server.url("/api/v1/admin/reload"))
        .basic_auth("admin", Some("admin-pass"))
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = client
        .get(server.url("/api/v1/whoami"))
        .bearer_auth("reloaded-token-abc")
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    std::fs::write(&server.config_file, good).unwrap();
}

#[cfg(unix)]
#[test]
fn sighup_reloads_agent_credentials_and_audits() {
    use std::process::{Child, Command, Stdio};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let tls_dir = dir.path().join("tls");
    let (ca, cert, key) = generate_dev_certs(&tls_dir, &["127.0.0.1".to_string()]).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let config_file = dir.path().join("server.toml");
    let config = ServerConfig {
        config_version: 1,
        server: ServerSettings {
            listen: addr,
            cert_file: cert,
            key_file: key,
            repository: dir.path().join("repo"),
            encryption_key_file: None,
            client_ca_file: None,
            revoked_client_cert_sha256: Vec::new(),
        },
        retention: RetentionPolicy::default(),
        agents: vec![AgentAuthConfig {
            id: "laptop".to_string(),
            agent_id: None,
            login: None,
            password_hash: None,
            token_sha256: Some(token_hash_hex("sighup-original-token")),
            scopes: vec!["backup".to_string(), "read".to_string()],
        }],
    };
    std::fs::write(&config_file, toml::to_string_pretty(&config).unwrap()).unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_ironvault-server"))
        .arg("run")
        .arg("--config")
        .arg(&config_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let child = ChildGuard(child);

    let client = build_client(&ca);
    let base = format!("https://{addr}");
    let mut ready = false;
    for _ in 0..100 {
        if client.get(format!("{base}/api/v1/health")).send().is_ok() {
            ready = true;
            break;
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(ready, "spawned server did not become ready");

    let resp = client
        .get(format!("{base}/api/v1/whoami"))
        .bearer_auth("sighup-original-token")
        .send()
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let mut updated = config.clone();
    updated.retention.daily_days = 9;
    updated.agents.push(AgentAuthConfig {
        id: "sighup-read".to_string(),
        agent_id: Some("laptop".to_string()),
        token_sha256: Some(token_hash_hex("sighup-new-token")),
        login: None,
        password_hash: None,
        scopes: vec!["read".to_string()],
    });
    std::fs::write(&config_file, toml::to_string_pretty(&updated).unwrap()).unwrap();

    let status = Command::new("kill")
        .arg("-HUP")
        .arg(child.0.id().to_string())
        .status()
        .unwrap();
    assert!(status.success());

    let mut reloaded = false;
    for _ in 0..60 {
        let resp = client
            .get(format!("{base}/api/v1/whoami"))
            .bearer_auth("sighup-new-token")
            .send()
            .unwrap();
        if resp.status() == StatusCode::OK {
            let who: serde_json::Value = resp.json().unwrap();
            assert_eq!(who["agent_id"], "laptop");
            assert_eq!(who["scopes"], serde_json::json!(["read"]));
            reloaded = true;
            break;
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(reloaded, "SIGHUP did not reload agent credentials");

    let audit = std::fs::read_to_string(dir.path().join("audit.log")).unwrap();
    assert!(audit.contains("\"action\":\"config_reload\""));
    assert!(audit.contains("\"actor\":\"sighup\""));
    assert!(audit.contains("agents added: sighup-read"));
}
