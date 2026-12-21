# AI-assisted development disclosure

IronVault's source code, tests, documentation, packaging scripts, test
harnesses, and project website were produced with **substantial assistance
from AI coding agents** (including OpenCode agents powered by DeepSeek
models), working from human-provided product requirements and review.

This disclosure is provided so users and contributors can evaluate the
project with accurate expectations:

- **AI-generated code and documentation can contain mistakes.** Every change
  should be reviewed by a human maintainer before being relied on in
  production. Automated tests and recorded manual/integration tests reduce
  risk but do not prove correctness for every environment.
- **Review before production use.** Perform your own code review, security
  review, restore drills, and operational validation, especially before
  relying on IronVault for important data or exposing the server to a network.
- **Security-sensitive areas deserve extra scrutiny.** This includes
  authentication, authorization scopes, TLS/mTLS configuration, repository
  encryption, maintenance commands, installers, and the recovery environment.
- **Test coverage has boundaries.** Real test results are recorded in
  `docs/linux-freebsd-testing.md` and `docs/windows-winapps.md`; known gaps and
  limitations are documented in `docs/limitations.md`. Behavior not recorded
  there should not be assumed to have been tested on your platform,
  filesystem, hardware, or threat model.
- **Human maintainers remain responsible** for the project, its releases,
  licensing, and any production deployment. Mention of AI tools or models is
  not an endorsement by their vendors.

The project uses established cryptographic primitives and libraries
(SHA-256, Zstandard, Argon2id, rustls/ring, and optional XChaCha20-Poly1305)
rather than inventing new cryptography, but AI assistance is not a substitute
for independent cryptographic or security review.

Last updated: 2026-12-21.
