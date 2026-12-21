# Agent protocol (v1, provisional)

Transport: **HTTPS with TLS** (rustls, ring provider). The server requires TLS;
agents reject non-`https://` server URLs at config validation. Default example
port: 8443. Agents always initiate outbound connections to the server.

Optional **mutual TLS (mTLS)**: when `server.client_ca_file` is configured, the
server requires a client certificate signed by that CA on every connection in
addition to the HTTP credential below. Agent/recovery configs provide
`client_cert_file` + `client_key_file` (both or neither). Client certificates
are issued by the administrator (`ironvault-server issue-client-cert`) and
revoked by adding the certificate's DER SHA-256 fingerprint (printed by
`issue-client-cert` / `cert-fingerprint`) to
`server.revoked_client_cert_sha256`; the TLS handshake rejects revoked
certificates (`CertificateError::Revoked`). Revocation lists are read at
server startup (restart required). Rotation is issue-new, deploy, revoke-old.

Authentication: on every agent API request (except `/api/v1/health`) use
either:

- `Authorization: Bearer <token>` — per-credential tokens; server config
  stores only hex SHA-256 of each token (`ironvault-server hash-token`).
- `Authorization: Basic base64(login:password)` — login/password credentials;
  server config stores an Argon2id PHC hash (`ironvault-server
  hash-password`), verified with the `argon2` crate. Successful Basic
  verifications are cached in server memory for 10 minutes to avoid running
  Argon2 on every block request.

Each credential has a scope list:

- `backup` — upload blocks, check block existence (HEAD), commit snapshots.
- `read` — list snapshots, fetch manifests, and download blocks referenced
  by snapshots for the credential's mapped `agent_id`.
- `admin` — read and save server configuration through the optional web
  configuration interface (`/ui/` and `/api/v1/admin/config`). This scope does
  not itself grant `backup` or `read`; do not give it to agents or read-only
  recovery credentials. The web UI signs in with an admin-scoped
  `login` + `password` credential using HTTP Basic over HTTPS.

Each credential entry has an `id`, an optional `agent_id` (defaults to `id`),
either `token_sha256` or `login` + `password_hash`, and scopes. Separate
credentials (for example a read-only recovery credential with
`agent_id = "laptop"` and `scopes = ["read"]`) can map to the same backup
identity with different permissions.

Missing/invalid token: `401`. Valid token without required scope: `403`.

All JSON errors use `{"error": "message"}` with an appropriate status code.
Online snapshot deletion/modification endpoints do not exist.

## Endpoints

### `GET /api/v1/health`
Unauthenticated liveness check. Returns `{"ok": true}`.

### `GET /api/v1/whoami`
Authenticated identity check (Bearer or Basic). Returns
`{"agent_id": "...", "scopes": ["backup", "read"]}`. Used by GUI login and
clients to verify credentials and resolve the mapped backup identity.

### `PUT /api/v1/blocks/{sha256}`
Scope: `backup`. Body: raw uncompressed block bytes (non-empty, <= 1 MiB).
Server verifies `SHA-256(body) == sha256` (mismatch -> `400`) and stores it
compressed. Idempotent/content-addressed: returns `200` with
`{"stored": true|false}` (`false` if the block already existed).

### `HEAD /api/v1/blocks/{sha256}`
Scope: `backup`. Returns `200` if the block exists, `404` otherwise. Used by
agents to skip re-uploading deduplicated blocks.

### `POST /api/v1/snapshots`
Scope: `backup`. Body: manifest draft JSON:

```json
{
  "format_version": 1,
  "agent_id": "laptop",
  "job": "home-docs",
  "status": "complete",
  "entries": [ ... ]
}
```

`agent_id` must match the authenticated agent (`403` otherwise). Server sets
authoritative `agent_id`, `snapshot_id`, and `created_at`, verifies all
referenced blocks exist (missing -> `404`), writes the manifest atomically,
then enforces retention. Returns `201` with the committed manifest.

### `GET /api/v1/snapshots`
Scope: `read`. Returns JSON array of snapshot summaries **owned by the
authenticated agent**, sorted by commit time:

```json
{
  "snapshot_id": "...",
  "agent_id": "laptop",
  "job": "home-docs",
  "created_at": "2026-12-20T12:00:00Z",
  "status": "complete",
  "file_count": 3,
  "directory_count": 1,
  "symlink_count": 0,
  "disk_image_count": 0,
  "total_bytes": 1234
}
```

### `GET /api/v1/snapshots/{snapshot_id}`
Scope: `read`. Returns the full manifest for an owned snapshot. Another
agent's snapshot returns `404` (existence is not revealed).

### `GET /api/v1/snapshots/{snapshot_id}/blocks/{sha256}`
Scope: `read`. Returns raw uncompressed block bytes only if the snapshot is
owned by the agent **and** the manifest references that block hash;
otherwise `404`. This keeps read credentials scoped to blocks belonging to
the agent's snapshots. Server verifies the stored block hash before returning.

## Web configuration interface

The same HTTPS listener serves an embedded, self-hosted configuration UI (no
external scripts, styles, fonts, or CDNs):

- `GET /`, `GET /ui/`, `GET /ui/app.css`, `GET /ui/app.js` — static UI assets
  with `Cache-Control: no-store`, `X-Frame-Options: DENY`, `nosniff`, and a
  strict Content-Security-Policy (`default-src 'self'`). `/admin` redirects to
  `/ui/`.
- `GET /api/v1/admin/config` — scope `admin`. Returns a sanitized JSON view
  (`config_version`, `server`, `retention`, `agents` with `id`, `agent_id`,
  `auth_type`, `login`, `scopes`, `token_configured`/`password_configured`,
  and `config_path`). Plaintext tokens/passwords and stored SHA-256/Argon2
  hashes are never returned.
- `PUT /api/v1/admin/config` — scope `admin`. Accepts the same server,
  retention, and agent fields; for each agent, `auth_type` is `token` or
  `login` and optional plaintext `token` / `password` fields set new secrets.
  Blank/omitted secrets preserve the existing hash for that credential id.
  New tokens are hashed with SHA-256 (`hash_token`) and new passwords with
  Argon2id using the existing `argon2` crate. The resulting configuration is
  validated with `ServerConfig::validate`, must keep at least one
  admin-scoped login + password credential, and is written atomically (mode
  `0600`) to the `--config` file; invalid updates leave the file untouched.
  Agent and retention changes are applied to the running server immediately
  (including clearing the Basic-auth verification cache); changes to
  `[server]` settings (listen address, TLS/mTLS files, revocation list,
  repository, encryption key) require a restart. Returns `{"saved": true,
  "restart_required": false|true, "message": "...", "config": {...}}`.
- `POST /api/v1/admin/reload` — scope `admin`. Reloads `--config` from disk and
  applies agent/retention changes live (same rules as PUT); invalid files
  return `400` and leave the running configuration unchanged. Returns
  `{"reloaded": true, "restart_required": false|true, "message": "..."}`.
  On Unix, sending `SIGHUP` to `ironvault-server run` performs the same reload
  and logs/audits the outcome. Server settings still require a restart.
- Configuration changes and reloads append JSON-line audit events
  (`time`, `action`, `actor`, `summary`, `details`) to `audit.log` next to
  `server.toml` (mode `0600`); summaries include retention changes and agent
  ids added/removed/updated but never plaintext tokens/passwords or hashes.
- Authentication: the UI keeps HTTP Basic credentials in page memory only
  (no cookies, localStorage, or server-side sessions) and sends them on each
  admin API request over HTTPS. Missing/invalid credentials return `401`;
  valid credentials without the `admin` scope (for example read-only recovery
  or backup agents) return `403`. Five consecutive failed Basic logins for
  the same login name within 5 minutes lock that login for 5 minutes
  (`429 Too Many Requests`); a successful login resets the counter and bearer
  tokens/other logins are unaffected. Rate-limit state is in memory per server
  process.

The configuration UI cannot delete or mutate snapshots; those operations
remain local/server-side. Retention policy edited in the UI is saved to the
server configuration and applied to the running server (and remains
server-authoritative).

## Administrative operations

Performed on the host by the `ironvault-server` CLI: retention enforcement,
garbage collection, block verification, snapshot listing, token/password
hashing, dev certificate generation, offline key rotation, and repository
mirroring. These commands are not exposed as online endpoints; the web
configuration UI only reads and saves `server.toml`.

## Limits and validation

- Request body limit: 64 MiB (manifests with many entries); blocks are
  additionally limited to 1 MiB.
- Manifest validation rejects unknown JSON fields, invalid hashes, invalid
  snapshot paths, duplicate paths, entries nested under files, size mismatches,
  and wrong format versions.
- TLS certificate rotation currently requires replacing cert/key files and
  restarting the server; agents trust the configured CA file or system roots.
  Certificate issuance/revocation lists are admin CLI/config driven (no online
  enrollment protocol, CRL/OCSP, hot reload, or automatic rotation yet);
  clients must present a client certificate signed by `server.client_ca_file`
  when mTLS is enabled.
- Web configuration saving requires `ironvault-server run --config <path>`
  and a configuration directory writable by the server process (the atomic
  temp-file rename and sibling `audit.log` append happen in that directory).
  Saved configurations are mode `0600`. Agent/retention changes and
  `POST /api/v1/admin/reload` / `SIGHUP` apply live; `[server]` setting changes
  still require a restart (TLS/listen/repository/encryption/mTLS contexts are
  built at startup). Admin login rate limiting is per-login and in-memory
  (resets on restart; no IP-wide or distributed limiter). The FreeBSD
  installer creates `/usr/local/etc/ironvault` owned by the `ironvault`
  service user for this reason.
