use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread;

use ironvault_core::backup::snapshot_path_for_absolute;
use ironvault_core::config::{token_hash_hex, AgentAuthConfig, ServerConfig, ServerSettings};
use ironvault_core::hash::sha256_hex;
use ironvault_core::manifest::{BlockRef, Entry, ManifestDraft, SnapshotStatus, FORMAT_VERSION};
use ironvault_core::retention::RetentionPolicy;
use ironvault_server::{build_app, generate_dev_certs};
use tempfile::TempDir;

struct Harness {
    dir: TempDir,
    config_path: PathBuf,
    snapshot_prefix: String,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (ca, cert, key) =
            generate_dev_certs(&dir.path().join("tls"), &["127.0.0.1".to_string()]).unwrap();
        let backup_token = "backup-token".to_string();
        let read_token = "recovery-read-token".to_string();
        let token_file = dir.path().join("recovery.token");
        fs::write(&token_file, format!("{read_token}\n")).unwrap();
        let source_dir = dir.path().join("machine/home/docs");
        fs::create_dir_all(&source_dir).unwrap();
        fs::write(source_dir.join("a.txt"), "good version\n").unwrap();

        let config = ServerConfig {
            config_version: 1,
            server: ServerSettings {
                listen: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
                cert_file: cert.clone(),
                key_file: key.clone(),
                repository: dir.path().join("repo"),
                encryption_key_file: None,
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
                    scopes: vec!["backup".to_string()],
                },
                AgentAuthConfig {
                    id: "recovery".to_string(),
                    agent_id: Some("laptop".to_string()),
                    login: None,
                    password_hash: None,
                    token_sha256: Some(token_hash_hex(&read_token)),
                    scopes: vec!["read".to_string()],
                },
            ],
        };
        let app = build_app(config).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async move {
                let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
                    .await
                    .unwrap();
                let _ = axum_server::from_tcp_rustls(listener, tls)
                    .serve(app.into_make_service())
                    .await;
            });
        });

        let pem = fs::read(&ca).unwrap();
        let root = reqwest::Certificate::from_pem(&pem).unwrap();
        let client = reqwest::blocking::Client::builder()
            .add_root_certificate(root)
            .build()
            .unwrap();
        let base = format!("https://{addr}");
        for _ in 0..100 {
            if client.get(format!("{base}/api/v1/health")).send().is_ok() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(50));
        }

        // Commit a snapshot directly using the backup token (simulating an
        // earlier agent backup).
        let content = b"good version\n";
        let hash = sha256_hex(content);
        let upload = client
            .put(format!("{base}/api/v1/blocks/{hash}"))
            .bearer_auth(&backup_token)
            .body(content.to_vec())
            .send()
            .unwrap();
        assert!(upload.status().is_success());
        let draft = ManifestDraft {
            format_version: FORMAT_VERSION,
            agent_id: "laptop".to_string(),
            job: "docs".to_string(),
            status: SnapshotStatus::Complete,
            entries: vec![Entry::File {
                path: format!("{}/a.txt", snapshot_path_for_absolute(&source_dir).unwrap()),
                size: content.len() as u64,
                content_hash: hash.clone(),
                blocks: vec![BlockRef {
                    hash,
                    size: content.len() as u64,
                }],
                mode: Some(0o644),
                mtime: Some(1),
            }],
        };
        let commit = client
            .post(format!("{base}/api/v1/snapshots"))
            .bearer_auth(&backup_token)
            .json(&draft)
            .send()
            .unwrap();
        assert!(commit.status().is_success());

        let config_path = dir.path().join("recovery.toml");
        fs::write(
            &config_path,
            format!(
                r#"
config_version = 1

[recovery]
server_url = "{base}"
ca_cert = "{}"
token_file = "{}"
"#,
                ca.display(),
                token_file.display()
            ),
        )
        .unwrap();
        let snapshot_prefix = snapshot_path_for_absolute(&source_dir).unwrap();
        Self {
            dir,
            config_path,
            snapshot_prefix,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ironvault-recovery"))
            .arg("--config")
            .arg(&self.config_path)
            .args(args)
            .output()
            .unwrap()
    }

    fn run_ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "command {:?} failed: status={:?}\nstdout: {}\nstderr: {}",
            args,
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }
}

#[test]
fn recovery_lists_and_restores_with_read_only_credential() {
    let h = Harness::new();
    let out = h.run_ok(&["validate-config"]);
    assert!(out.contains("recovery configuration is valid"));

    let history = h.run_ok(&["history", "--json"]);
    let summaries: Vec<serde_json::Value> = serde_json::from_str(&history).unwrap();
    assert_eq!(summaries.len(), 1);
    let snapshot_id = summaries[0]["snapshot_id"].as_str().unwrap().to_string();

    let browse = h.run_ok(&["browse", &snapshot_id, "--path", &h.snapshot_prefix]);
    assert!(browse.contains("a.txt"));

    let rel = format!("{}/a.txt", h.snapshot_prefix);

    // Target directory must exist and be mounted unless explicitly allowed.
    let not_mounted = h.dir.path().join("target-unmounted");
    fs::create_dir_all(&not_mounted).unwrap();
    let out = h.run(&[
        "restore",
        &snapshot_id,
        &rel,
        "--to",
        not_mounted.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not a mount point"), "stderr: {stderr}");

    let target = h.dir.path().join("target");
    fs::create_dir_all(&target).unwrap();
    let out = h.run_ok(&[
        "restore",
        &snapshot_id,
        &rel,
        "--to",
        target.to_str().unwrap(),
        "--allow-unmounted-target",
    ]);
    assert!(out.contains("restored 1 file"));
    let restored = fs::read_to_string(target.join(&rel)).unwrap();
    assert_eq!(restored, "good version\n");
}

#[test]
fn disks_command_reports_json_on_linux() {
    let h = Harness::new();
    let out = h.run_ok(&["disks", "--json"]);
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(parsed.is_array());
}
