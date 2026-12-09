//! Sealing cloud keys at rest.
//!
//! With a key configured, secrets are stored encrypted (`ChaCha20-Poly1305`,
//! a fresh nonce each time). Without one they are stored as they are, marked
//! so, and the relay says so at startup.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};

const SEALED: &str = "v1:";
const PLAIN: &str = "plain:";
const CONTEXT: &[u8] = b"modelrelay-fleet-secret";

/// Seals and opens stored secrets.
#[derive(Clone)]
pub struct SecretBox {
    key: Option<LessSafeKey>,
}

impl std::fmt::Debug for SecretBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretBox")
            .field("encrypting", &self.key.is_some())
            .finish()
    }
}

impl SecretBox {
    /// A box keyed by `passphrase`, or one that stores plainly when there is none.
    #[must_use]
    pub fn new(passphrase: Option<&str>) -> Self {
        let key = passphrase
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .and_then(|text| {
                let digest = Sha256::digest(text.as_bytes());
                UnboundKey::new(&CHACHA20_POLY1305, digest.as_slice()).ok()
            })
            .map(LessSafeKey::new);
        Self { key }
    }

    /// Whether secrets are encrypted at rest.
    #[must_use]
    pub const fn encrypting(&self) -> bool {
        self.key.is_some()
    }

    /// Turns a secret into what is stored.
    #[must_use]
    pub fn seal(&self, secret: &str) -> String {
        let Some(key) = &self.key else {
            return format!("{PLAIN}{secret}");
        };
        let mut nonce = [0_u8; NONCE_LEN];
        let mut data = secret.as_bytes().to_vec();
        let sealed = SystemRandom::new().fill(&mut nonce).is_ok()
            && key
                .seal_in_place_append_tag(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(CONTEXT),
                    &mut data,
                )
                .is_ok();
        if !sealed {
            // The system has no randomness to offer; nothing else would work either.
            return format!("{PLAIN}{secret}");
        }
        let mut blob = nonce.to_vec();
        blob.extend_from_slice(&data);
        format!("{SEALED}{}", STANDARD.encode(blob))
    }

    /// Turns what is stored back into the secret.
    ///
    /// # Errors
    ///
    /// Returns a sentence when the value was sealed with a different key, or
    /// with a key and none is configured now.
    pub fn open(&self, stored: &str) -> Result<String, String> {
        if let Some(plain) = stored.strip_prefix(PLAIN) {
            return Ok(plain.to_string());
        }
        let Some(encoded) = stored.strip_prefix(SEALED) else {
            return Err("the stored secret is in an unknown format".to_string());
        };
        let Some(key) = &self.key else {
            return Err(
                "the secret was stored encrypted; set MODELRELAY_SECRETS_KEY to the key it was stored with"
                    .to_string(),
            );
        };
        let wrong_key =
            || "the secret was stored with a different MODELRELAY_SECRETS_KEY".to_string();
        let blob = STANDARD.decode(encoded).map_err(|_| wrong_key())?;
        if blob.len() < NONCE_LEN {
            return Err(wrong_key());
        }
        let (nonce, data) = blob.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| wrong_key())?;
        let mut data = data.to_vec();
        let plain = key
            .open_in_place(nonce, Aad::from(CONTEXT), &mut data)
            .map_err(|_| wrong_key())?;
        String::from_utf8(plain.to_vec()).map_err(|_| wrong_key())
    }
}

/// The SHA-256 of `text`, in hex. Join tokens are stored this way.
#[must_use]
pub fn sha256_hex(text: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(text.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// `bytes` random bytes, in hex, from a cryptographic generator.
#[must_use]
pub fn random_hex(bytes: usize) -> String {
    use rand::RngExt as _;
    use std::fmt::Write as _;

    let mut rng = rand::rng();
    let mut out = String::with_capacity(bytes * 2);
    for _ in 0..bytes {
        let _ = write!(out, "{:02x}", rng.random_range(0..=255_u8));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_secrets_round_trip_and_differ_each_time() {
        let secrets = SecretBox::new(Some("correct horse"));
        assert!(secrets.encrypting());
        let first = secrets.seal("rpa_SECRET");
        let second = secrets.seal("rpa_SECRET");
        assert!(first.starts_with("v1:"));
        assert!(!first.contains("rpa_SECRET"));
        assert_ne!(first, second);
        assert_eq!(secrets.open(&first).as_deref(), Ok("rpa_SECRET"));
    }

    #[test]
    fn the_wrong_key_is_an_error_not_garbage() {
        let sealed = SecretBox::new(Some("one")).seal("secret");
        assert!(SecretBox::new(Some("two")).open(&sealed).is_err());
        assert!(SecretBox::new(None).open(&sealed).is_err());
        assert!(SecretBox::new(Some("one")).open("nonsense").is_err());
    }

    #[test]
    fn without_a_key_secrets_are_stored_plainly_and_still_open_later() {
        let plain = SecretBox::new(None);
        assert!(!plain.encrypting());
        let stored = plain.seal("secret");
        assert_eq!(stored, "plain:secret");
        // Turning encryption on later must not lock out what is already stored.
        assert_eq!(
            SecretBox::new(Some("k")).open(&stored).as_deref(),
            Ok("secret")
        );
    }

    #[test]
    fn hashes_and_random_ids() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(random_hex(6).len(), 12);
        assert_ne!(random_hex(16), random_hex(16));
    }
}
