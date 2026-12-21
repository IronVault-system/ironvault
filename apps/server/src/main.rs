use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHasher};
use chrono::Utc;
use clap::{Args, Parser, Subcommand};
use ironvault_core::config::{load_server_config, token_hash_hex, ServerConfig};
use ironvault_core::store::{load_encryption_key, write_encryption_key_file, Repository};

#[derive(Parser, Debug)]
#[command(name = "ironvault-server", version, about = "IronVault backup server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Debug)]
struct ConfigArg {
    /// Path to the server TOML configuration file.
    #[arg(short, long)]
    config: PathBuf,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Start the HTTPS backup server.
    Run(ConfigArg),
    /// Validate a server configuration file.
    ValidateConfig(ConfigArg),
    /// Enforce the server retention policy (and optionally run GC).
    EnforceRetention {
        #[command(flatten)]
        config: ConfigArg,
        /// Run garbage collection after deleting expired snapshots.
        #[arg(long)]
        gc: bool,
    },
    /// Mark-and-sweep garbage collection of unreferenced blocks.
    Gc(ConfigArg),
    /// Verify every block referenced by committed snapshots.
    Verify(ConfigArg),
    /// Offline maintenance: re-encrypt every repository block under a new
    /// encryption key file (or enable encryption on a plaintext repository).
    /// Stop the server first, then update server.encryption_key_file to the
    /// new key file and restart.
    RotateKey {
        #[command(flatten)]
        config: ConfigArg,
        /// Path to the new 64-hex or raw 32-byte encryption key file.
        #[arg(long)]
        new_key_file: PathBuf,
    },
    /// Replicate committed snapshots, manifests, and referenced blocks to
    /// another repository directory (local/offsite mount). Idempotent.
    Mirror {
        #[command(flatten)]
        config: ConfigArg,
        /// Destination repository directory (created if missing).
        #[arg(long)]
        to: PathBuf,
        /// Optional encryption key file for the destination repository.
        #[arg(long)]
        encryption_key_file: Option<PathBuf>,
    },
    /// List committed snapshots.
    List(ConfigArg),
    /// Hash a bearer token read from stdin for use in server config.
    HashToken,
    /// Hash a login password read from stdin as an Argon2id PHC string.
    HashPassword,
    /// Generate a random repository encryption-at-rest key file (64 hex chars,
    /// written with mode 0600). Refuses to overwrite an existing file.
    GenEncryptionKey {
        /// Destination path for the key file (e.g. server.key).
        #[arg(long)]
        out: PathBuf,
    },
    /// Generate a development CA and server TLS certificate/key (PEM files).
    GenDevCerts {
        /// Directory to write ca.pem, ca-key.pem, server-cert.pem, and server-key.pem into.
        #[arg(long)]
        dir: PathBuf,
        /// Hostname or IP address to include in the certificate SAN list.
        #[arg(long = "host")]
        hosts: Vec<String>,
    },
    /// Issue a client certificate signed by an existing CA (for mTLS).
    IssueClientCert {
        /// PEM CA certificate.
        #[arg(long)]
        ca_cert: PathBuf,
        /// PEM CA private key (e.g. ca-key.pem from gen-dev-certs or your PKI).
        #[arg(long)]
        ca_key: PathBuf,
        /// Client common name (for identification in certificate logs/audits).
        #[arg(long)]
        name: String,
        /// Directory to write client-cert.pem and client-key.pem into.
        #[arg(long)]
        out: PathBuf,
        /// Validity period in days.
        #[arg(long, default_value_t = 365)]
        days: u32,
    },
    /// Print the SHA-256 fingerprint of a PEM certificate (for revocation lists).
    CertFingerprint {
        /// PEM certificate file.
        cert: PathBuf,
    },
}

fn load_or_exit(path: &Path) -> ServerConfig {
    match load_server_config(path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration error: {e}");
            std::process::exit(2);
        }
    }
}

fn open_repo(config: &ServerConfig) -> Repository {
    let key = match &config.server.encryption_key_file {
        Some(path) => match load_encryption_key(path) {
            Ok(k) => Some(k),
            Err(e) => {
                eprintln!("failed to load encryption key: {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };
    match Repository::open_with_key(&config.server.repository, key) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("failed to open repository: {e}");
            std::process::exit(1);
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::ValidateConfig(args) => {
            let config = load_or_exit(&args.config);
            if let Some(key_path) = &config.server.encryption_key_file {
                if let Err(e) = load_encryption_key(key_path) {
                    eprintln!("configuration error: {e}");
                    return ExitCode::FAILURE;
                }
            }
            println!("configuration is valid ({} agent(s))", config.agents.len());
            ExitCode::SUCCESS
        }
        Command::Run(args) => {
            let config = load_or_exit(&args.config);
            let runtime = match tokio::runtime::Runtime::new() {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("failed to start runtime: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let addr = config.server.listen;
            println!("IronVault server listening on https://{addr}");
            if let Err(e) = runtime.block_on(ironvault_server::serve_with_config_path(
                config,
                Some(args.config),
            )) {
                eprintln!("server error: {e}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Command::EnforceRetention { config, gc } => {
            let config = load_or_exit(&config.config);
            let repo = open_repo(&config);
            match repo.enforce_retention(&config.retention, Utc::now()) {
                Ok(outcome) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&outcome).unwrap_or_default()
                    );
                    if gc {
                        match repo.gc() {
                            Ok(stats) => println!(
                                "{}",
                                serde_json::to_string_pretty(&stats).unwrap_or_default()
                            ),
                            Err(e) => {
                                eprintln!("garbage collection failed: {e}");
                                return ExitCode::FAILURE;
                            }
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("retention enforcement failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Gc(args) => {
            let config = load_or_exit(&args.config);
            let repo = open_repo(&config);
            match repo.gc() {
                Ok(stats) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&stats).unwrap_or_default()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("garbage collection failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Verify(args) => {
            let config = load_or_exit(&args.config);
            let repo = open_repo(&config);
            match repo.verify_referenced_blocks() {
                Ok(problems) if problems.is_empty() => {
                    println!("all referenced blocks verified");
                    ExitCode::SUCCESS
                }
                Ok(problems) => {
                    for problem in &problems {
                        eprintln!("PROBLEM: {problem}");
                    }
                    eprintln!("{} problem(s) found", problems.len());
                    ExitCode::FAILURE
                }
                Err(e) => {
                    eprintln!("verification failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::RotateKey {
            config,
            new_key_file,
        } => {
            let config = load_or_exit(&config.config);
            let new_key = match load_encryption_key(&new_key_file) {
                Ok(k) => k,
                Err(e) => {
                    eprintln!("failed to load new encryption key: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let repo = open_repo(&config);
            match repo.reencrypt_blocks(Some(new_key)) {
                Ok(stats) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&stats).unwrap_or_default()
                    );
                    println!("update server.encryption_key_file to {} and restart the server (ensure no server is running during rotation)", new_key_file.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("key rotation failed (original blocks left untouched): {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Mirror {
            config,
            to,
            encryption_key_file,
        } => {
            let config = load_or_exit(&config.config);
            let dest_key = match encryption_key_file {
                Some(path) => match load_encryption_key(&path) {
                    Ok(k) => Some(k),
                    Err(e) => {
                        eprintln!("failed to load destination encryption key: {e}");
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            let repo = open_repo(&config);
            match repo.mirror_to(&to, dest_key) {
                Ok(stats) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&stats).unwrap_or_default()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("mirror failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::List(args) => {
            let config = load_or_exit(&args.config);
            let repo = open_repo(&config);
            match repo.list_manifests() {
                Ok(manifests) => {
                    let summaries: Vec<_> = manifests.iter().map(|m| m.summary()).collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&summaries).unwrap_or_default()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("listing failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::IssueClientCert {
            ca_cert,
            ca_key,
            name,
            out,
            days,
        } => match ironvault_server::issue_client_cert(&ca_cert, &ca_key, &name, &out, days) {
            Ok((cert, key, fingerprint)) => {
                println!("wrote client certificate {}", cert.display());
                println!("wrote client key       {}", key.display());
                println!("certificate SHA-256    {fingerprint}");
                println!(
                    "configure the client with client_cert_file/client_key_file; to revoke it, add the fingerprint to server.revoked_client_cert_sha256"
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("client certificate issuance failed: {e}");
                ExitCode::FAILURE
            }
        },
        Command::CertFingerprint { cert } => {
            match ironvault_server::certificate_sha256_pem(&cert) {
                Ok(fingerprint) => {
                    println!("{fingerprint}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("fingerprint failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::GenEncryptionKey { out } => match write_encryption_key_file(&out) {
            Ok(()) => {
                println!("wrote encryption key to {}", out.display());
                println!("keep this file secret and back it up separately from the repository");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("encryption key generation failed: {e}");
                ExitCode::FAILURE
            }
        },
        Command::HashToken => {
            let mut buf = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                eprintln!("failed to read stdin: {e}");
                return ExitCode::FAILURE;
            }
            println!("{}", token_hash_hex(&buf));
            ExitCode::SUCCESS
        }
        Command::HashPassword => {
            let mut buf = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                eprintln!("failed to read stdin: {e}");
                return ExitCode::FAILURE;
            }
            let password = buf.trim_end_matches(['\r', '\n']);
            if password.is_empty() {
                eprintln!("password must not be empty");
                return ExitCode::FAILURE;
            }
            let salt = SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
            match Argon2::default().hash_password(password.as_bytes(), &salt) {
                Ok(hash) => {
                    println!("{}", hash);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("password hashing failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::GenDevCerts { dir, hosts } => {
            let hosts = if hosts.is_empty() {
                vec!["localhost".to_string(), "127.0.0.1".to_string()]
            } else {
                hosts
            };
            match ironvault_server::generate_dev_certs(&dir, &hosts) {
                Ok((ca, cert, key)) => {
                    println!(
                        "wrote {}, {}, and {} (development CA key: {})",
                        ca.display(),
                        cert.display(),
                        key.display(),
                        dir.join("ca-key.pem").display()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("certificate generation failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
