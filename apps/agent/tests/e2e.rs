use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread;

use fs2::FileExt;
use ironvault_core::backup::snapshot_path_for_absolute;
use ironvault_core::config::{token_hash_hex, AgentAuthConfig, ServerConfig, ServerSettings};
use ironvault_core::manifest::SnapshotSummary;
use ironvault_core::retention::RetentionPolicy;
use ironvault_server::{build_app, generate_dev_certs};
use tempfile::TempDir;

struct Harness {
    dir: TempDir,
    config_path: PathBuf,
    source_dir: PathBuf,
    snapshot_prefix: String,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tls_dir = dir.path().join("tls");
        let (ca, cert, key) = generate_dev_certs(&tls_dir, &["127.0.0.1".to_string()]).unwrap();
        let token = "agent-test-token".to_string();
        let token_file = dir.path().join("token.txt");
        fs::write(&token_file, format!("{token}\n")).unwrap();
        let repo_dir = dir.path().join("repo");
        let state_dir = dir.path().join("state");
        let source_dir = dir.path().join("workspace/docs");
        fs::create_dir_all(source_dir.join("sub")).unwrap();

        let config = ServerConfig {
            config_version: 1,
            server: ServerSettings {
                listen: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
                cert_file: cert.clone(),
                key_file: key.clone(),
                repository: repo_dir,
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
                token_sha256: Some(token_hash_hex(&token)),
                scopes: vec!["backup".to_string(), "read".to_string()],
            }],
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

        // Wait for the server to accept TLS connections.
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

        let config_path = dir.path().join("agent.toml");
        let config_toml = format!(
            r#"
config_version = 1

[agent]
id = "laptop"
server_url = "{base}"
ca_cert = "{}"
token_file = "{}"
state_dir = "{}"

[[jobs]]
name = "docs"
paths = ["{}"]
exclude = ["*.tmp"]
"#,
            ca.display(),
            token_file.display(),
            state_dir.display(),
            source_dir.display()
        );
        fs::write(&config_path, config_toml).unwrap();
        let snapshot_prefix = snapshot_path_for_absolute(&source_dir).unwrap();

        Self {
            dir,
            config_path,
            source_dir,
            snapshot_prefix,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ironvault-agent"))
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

    fn history(&self) -> Vec<SnapshotSummary> {
        let out = self.run_ok(&["history", "--json"]);
        serde_json::from_str(&out).unwrap()
    }
}

fn snap_rel(h: &Harness, rel: &str) -> String {
    format!("{}/{rel}", h.snapshot_prefix)
}

#[test]
fn backup_history_diff_and_restore_acceptance_flow() {
    let h = Harness::new();
    let src = &h.source_dir;
    fs::write(src.join("a.txt"), "hello version one\n").unwrap();
    fs::write(src.join("sub/b.txt"), "stable content\n").unwrap();
    fs::write(src.join("binary.bin"), [0u8, 1, 2, 3, 0xff, 0xfe, 0, 42]).unwrap();
    fs::write(src.join("ignored.tmp"), "should be excluded").unwrap();

    // validate-config
    let out = h.run_ok(&["validate-config"]);
    assert!(out.contains("configuration is valid"));

    // First backup.
    let out = h.run_ok(&["backup", "--job", "docs"]);
    assert!(out.contains("snapshot"), "stdout: {out}");
    let history = h.history();
    assert_eq!(history.len(), 1);
    let snap1 = history[0].snapshot_id.clone();
    assert_eq!(history[0].status.as_str(), "complete");
    assert_eq!(history[0].file_count, 3); // ignored.tmp excluded

    // Browse snapshot contents.
    let browse = h.run_ok(&["browse", &snap1, "--path", &h.snapshot_prefix]);
    assert!(browse.contains("a.txt"));
    assert!(browse.contains("b.txt"));
    assert!(!browse.contains("ignored.tmp"));

    // Change and corrupt source files, then take a second backup.
    fs::write(src.join("a.txt"), "hello version two\n").unwrap();
    fs::write(src.join("binary.bin"), [0u8, 9, 9, 0, 7]).unwrap();
    let out = h.run_ok(&["backup", "--job", "docs"]);
    assert!(out.contains("snapshot"));
    let history = h.history();
    assert_eq!(history.len(), 2);
    let snap2 = history[0].snapshot_id.clone();
    assert_ne!(snap1, snap2);

    // Diff version one against version two.
    let path_a = snap_rel(&h, "a.txt");
    let diff = h.run_ok(&["diff", &snap1, &snap2, &path_a]);
    assert!(diff.contains("-hello version one"), "diff: {diff}");
    assert!(diff.contains("+hello version two"), "diff: {diff}");
    assert!(diff.contains("older"), "diff: {diff}");
    assert!(diff.contains("newer"), "diff: {diff}");

    // Binary files get a clear unsupported result.
    let path_bin = snap_rel(&h, "binary.bin");
    let diff = h.run_ok(&["diff", &snap1, &snap2, &path_bin]);
    assert!(
        diff.contains("unsupported comparison"),
        "binary diff output: {diff}"
    );

    // Restore the earlier version of a.txt to an alternate location.
    let alt = h.dir.path().join("restore-alt");
    let out = h.run_ok(&["restore", &snap1, &path_a, "--to", alt.to_str().unwrap()]);
    assert!(out.contains("restored 1 file"));
    let restored = fs::read_to_string(alt.join(&path_a)).unwrap();
    assert_eq!(restored, "hello version one\n");

    // Simulate a later corrupted backup, then restore the good version over
    // the original location with preservation enabled.
    fs::write(src.join("a.txt"), "completely corrupted\n").unwrap();
    h.run_ok(&["backup", "--job", "docs"]);
    assert_eq!(
        fs::read_to_string(src.join("a.txt")).unwrap(),
        "completely corrupted\n"
    );

    // Without --overwrite the existing file is left untouched.
    let failed = h.run(&["restore", &snap1, &path_a]);
    assert!(!failed.status.success());
    assert_eq!(
        fs::read_to_string(src.join("a.txt")).unwrap(),
        "completely corrupted\n"
    );

    let out = h.run_ok(&["restore", &snap1, &path_a, "--overwrite"]);
    assert!(out.contains("preserved previous version"), "stdout: {out}");
    assert_eq!(
        fs::read_to_string(src.join("a.txt")).unwrap(),
        "hello version one\n"
    );
    let backups: Vec<PathBuf> = fs::read_dir(src)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().contains("ironvault-backup"))
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        fs::read_to_string(&backups[0]).unwrap(),
        "completely corrupted\n"
    );

    // Run status is recorded locally for all jobs.
    let status = h.run_ok(&["status"]);
    assert!(status.contains("docs"));
    assert!(status.contains("success"));
}

#[test]
fn overlapping_job_execution_is_rejected() {
    let h = Harness::new();
    fs::write(h.source_dir.join("a.txt"), "content\n").unwrap();
    let lock_dir = h.dir.path().join("state/locks");
    fs::create_dir_all(&lock_dir).unwrap();
    let lock_path = lock_dir.join("docs.lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    lock_file.lock_exclusive().unwrap();

    let blocked = h.run(&["backup", "--job", "docs"]);
    assert!(!blocked.status.success());
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(stderr.contains("already running"), "stderr: {stderr}");
    // No snapshot was committed while the lock was held.
    assert!(h.history().is_empty());

    lock_file.unlock().unwrap();
    let ok = h.run_ok(&["backup", "--job", "docs"]);
    assert!(ok.contains("snapshot"));
    assert_eq!(h.history().len(), 1);
}

#[test]
fn restore_missing_path_and_bad_config_fail_cleanly() {
    let h = Harness::new();
    fs::write(h.source_dir.join("a.txt"), "content\n").unwrap();
    h.run_ok(&["backup", "--job", "docs"]);
    let snap = h.history()[0].snapshot_id.clone();

    let out = h.run(&["restore", &snap, "does/not/exist"]);
    assert_eq!(out.status.code(), Some(1));

    let out = h.run(&["browse", &snap, "--path", "../etc"]);
    assert!(!out.status.success());

    let bad_config = h.dir.path().join("bad.toml");
    fs::write(&bad_config, "not valid toml = [").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ironvault-agent"))
        .arg("--config")
        .arg(&bad_config)
        .arg("validate-config")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));

    // Unknown config key is rejected by strict validation.
    let original = fs::read_to_string(&h.config_path).unwrap();
    let bad = format!("{original}\nextra_unknown_key = 1\n");
    fs::write(&bad_config, bad).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ironvault-agent"))
        .arg("--config")
        .arg(&bad_config)
        .arg("validate-config")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));

    // The agent never printed its token in any output.
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!combined.contains("agent-test-token"));
}

fn rewrite_hooks(h: &Harness, pre: &[String], post: &[String]) {
    let config = fs::read_to_string(&h.config_path).unwrap();
    let toml_array = |commands: &[String]| {
        commands
            .iter()
            .map(|command| serde_json::to_string(command).unwrap())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut extra = String::new();
    if !pre.is_empty() {
        extra.push_str(&format!("pre_backup = [{}]\n", toml_array(pre)));
    }
    if !post.is_empty() {
        extra.push_str(&format!("post_backup = [{}]\n", toml_array(post)));
    }
    let updated = config.replace(
        "exclude = [\"*.tmp\"]\n",
        &format!("exclude = [\"*.tmp\"]\n{extra}"),
    );
    assert_ne!(updated, config);
    fs::write(&h.config_path, updated).unwrap();
}

#[test]
fn backup_hooks_run_before_and_after_scan_and_receive_environment() {
    let h = Harness::new();
    let pre_marker = h.dir.path().join("pre-hook.txt");
    let post_marker = h.dir.path().join("post-hook.txt");
    let pre_created = h.source_dir.join("pre-created.txt");
    let post_created = h.source_dir.join("post-created.txt");
    let pre = format!(
        "printf '%s|%s|%s' \"$IRONVAULT_JOB\" \"$IRONVAULT_AGENT_ID\" \"$IRONVAULT_HOOK\" > '{}'; printf 'from pre hook\\n' > '{}'",
        pre_marker.display(),
        pre_created.display()
    );
    let post = format!(
        "printf '%s' \"$IRONVAULT_HOOK\" > '{}'; printf 'from post hook\\n' > '{}'",
        post_marker.display(),
        post_created.display()
    );
    rewrite_hooks(&h, &[pre], &[post]);
    fs::write(h.source_dir.join("base.txt"), "base\n").unwrap();

    let out = h.run_ok(&["validate-config"]);
    assert!(out.contains("configuration is valid"), "{out}");
    let out = h.run_ok(&["backup", "--job", "docs"]);
    assert!(out.contains("snapshot"), "{out}");

    assert_eq!(
        fs::read_to_string(&pre_marker).unwrap(),
        "docs|laptop|pre_backup"
    );
    assert_eq!(fs::read_to_string(&post_marker).unwrap(), "post_backup");
    assert!(post_created.exists(), "post hook did not run");

    let history = h.history();
    assert_eq!(history.len(), 1);
    let snap = history[0].snapshot_id.clone();
    let browse = h.run_ok(&["browse", &snap, "--path", &h.snapshot_prefix]);
    assert!(browse.contains("pre-created.txt"), "browse: {browse}");
    assert!(browse.contains("base.txt"), "browse: {browse}");
    assert!(
        !browse.contains("post-created.txt"),
        "post-hook file should be created after scan and not in snapshot: {browse}"
    );
    let status = h.run_ok(&["status"]);
    assert!(
        status.contains("docs") && status.contains("success"),
        "{status}"
    );
}

#[test]
fn failed_pre_hook_aborts_backup_and_runs_post_cleanup() {
    let h = Harness::new();
    let cleanup_marker = h.dir.path().join("cleanup.txt");
    let post = format!("printf 'cleaned' > '{}'", cleanup_marker.display());
    rewrite_hooks(&h, &["exit 7".to_string()], &[post]);
    fs::write(h.source_dir.join("a.txt"), "data\n").unwrap();

    let out = h.run(&["backup", "--job", "docs"]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("pre_backup hook 1 failed") && stderr.contains("exit code 7"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(fs::read_to_string(cleanup_marker).unwrap(), "cleaned");
    assert!(
        h.history().is_empty(),
        "failed pre hook must not commit a snapshot"
    );
    let status = h.run_ok(&["status"]);
    assert!(
        status.contains("docs") && status.contains("failure"),
        "{status}"
    );
}

#[test]
fn failed_post_hook_marks_committed_backup_partial() {
    let h = Harness::new();
    let post_ran = h.dir.path().join("post-ran.txt");
    let post = format!("printf 'post-ran' > '{}'; exit 9", post_ran.display());
    rewrite_hooks(&h, &[], &[post]);
    fs::write(h.source_dir.join("a.txt"), "data\n").unwrap();

    let out = h.run(&["backup", "--job", "docs"]);
    assert_eq!(out.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("snapshot"), "stdout: {stdout}");
    assert!(
        stderr.contains("post_backup hook 1 failed") && stderr.contains("exit code 9"),
        "stderr: {stderr}"
    );
    assert_eq!(fs::read_to_string(post_ran).unwrap(), "post-ran");
    let history = h.history();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status.as_str(), "complete");
}
