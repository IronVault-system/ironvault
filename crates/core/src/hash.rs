//! Cryptographic hashing helpers.
//!
//! Currently SHA-256 (lowercase hex, 64 characters) is used for both block
//! hashes and whole-file content hashes. The choice is provisional and
//! centralized here so it can be revisited as one documented format decision.

use sha2::{Digest, Sha256};

pub const HASH_ALGORITHM: &str = "sha256";
pub const HASH_HEX_LEN: usize = 64;

/// Compute the lowercase hex SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Streaming SHA-256 hasher producing lowercase hex.
#[derive(Clone, Default)]
pub struct ContentHasher {
    inner: Sha256,
}

impl ContentHasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub fn finalize_hex(self) -> String {
        hex::encode(self.inner.finalize())
    }
}

/// Return true if `s` is a syntactically valid lowercase hex SHA-256 hash.
pub fn is_valid_hash(s: &str) -> bool {
    s.len() == HASH_HEX_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validate a hash string, returning a descriptive error if invalid.
pub fn validate_hash(s: &str) -> crate::Result<()> {
    if is_valid_hash(s) {
        Ok(())
    } else {
        Err(crate::Error::InvalidManifest(format!(
            "invalid content hash: {s:?}"
        )))
    }
}

/// SHA-256 hash of an authentication token, used by server configuration so
/// that plaintext agent tokens are not stored on the server.
pub fn hash_token(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_sha256_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hashes_are_validated() {
        assert!(is_valid_hash(&sha256_hex(b"")));
        assert!(!is_valid_hash("ABC"));
        assert!(!is_valid_hash(&"z".repeat(64)));
        assert!(!is_valid_hash(&"a".repeat(63)));
    }

    #[test]
    fn streaming_matches_one_shot() {
        let mut h = ContentHasher::new();
        h.update(b"ab");
        h.update(b"c");
        assert_eq!(h.finalize_hex(), sha256_hex(b"abc"));
    }
}
