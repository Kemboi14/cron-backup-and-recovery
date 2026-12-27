//! Key management, content addressing, compression and authenticated encryption.
//!
//! Every object stored in a repository (chunks, trees, snapshots) is a "blob":
//!
//! ```text
//! byte 0     : 0x00 = plaintext, 0x01 = encrypted (XChaCha20-Poly1305)
//! bytes 1..25: 24-byte random nonce            (encrypted only)
//! rest       : payload (ciphertext if encrypted)
//!
//! payload (after decryption):
//! byte 0     : 0x00 = stored, 0x01 = LZ4 compressed
//! rest       : data
//! ```

use anyhow::{anyhow, bail, Result};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};

const FLAG_PLAIN: u8 = 0x00;
const FLAG_ENCRYPTED: u8 = 0x01;
const COMP_NONE: u8 = 0x00;
const COMP_LZ4: u8 = 0x01;
const NONCE_LEN: usize = 24;

/// Repository keys. `enc` is `None` for unencrypted repositories.
#[derive(Clone)]
pub struct Keys {
    enc: Option<[u8; 32]>,
    id_key: [u8; 32],
}

/// Key derivation parameters + the sealed master keys, stored in the repo config.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct EncryptionInfo {
    pub kdf: String,
    pub salt: String,
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
    /// nonce || ciphertext of (enc_key || id_key), hex encoded.
    pub sealed_keys: String,
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf
}

pub fn derive_kek(password: &str, salt: &[u8], m: u32, t: u32, p: u32) -> Result<[u8; 32]> {
    let params = Params::new(m, t, p, Some(32)).map_err(|e| anyhow!("argon2 params: {e}"))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; 32];
    argon
        .hash_password_into(password.as_bytes(), salt, &mut out)
        .map_err(|e| anyhow!("argon2: {e}"))?;
    Ok(out)
}

fn encrypt_raw(key: &[u8; 32], plain: &[u8]) -> Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    let nonce: [u8; NONCE_LEN] = random_bytes();
    let ct = cipher
        .encrypt(XNonce::from_slice(&nonce), plain)
        .map_err(|_| anyhow!("encryption failed"))?;
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn decrypt_raw(key: &[u8; 32], data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < NONCE_LEN + 16 {
        bail!("encrypted data is truncated");
    }
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .decrypt(XNonce::from_slice(&data[..NONCE_LEN]), &data[NONCE_LEN..])
        .map_err(|_| anyhow!("decryption failed (wrong key or corrupted data)"))
}

impl Keys {
    /// Generate fresh random keys.
    pub fn generate(encrypted: bool) -> Keys {
        Keys {
            enc: encrypted.then(random_bytes::<32>),
            id_key: random_bytes(),
        }
    }

    /// Build unencrypted keys from a stored id key.
    pub fn plain(id_key_hex: &str) -> Result<Keys> {
        let raw = hex::decode(id_key_hex)?;
        let id_key: [u8; 32] = raw.try_into().map_err(|_| anyhow!("bad id key length"))?;
        Ok(Keys { enc: None, id_key })
    }

    pub fn is_encrypted(&self) -> bool {
        self.enc.is_some()
    }

    pub fn id_key_hex(&self) -> String {
        hex::encode(self.id_key)
    }

    /// Seal the master keys with a password-derived key.
    pub fn seal_with_password(&self, password: &str) -> Result<EncryptionInfo> {
        let enc = self.enc.ok_or_else(|| anyhow!("repository is not encrypted"))?;
        let salt: [u8; 16] = random_bytes();
        let (m, t, p) = (64 * 1024, 3, 1);
        let kek = derive_kek(password, &salt, m, t, p)?;
        let mut both = Vec::with_capacity(64);
        both.extend_from_slice(&enc);
        both.extend_from_slice(&self.id_key);
        Ok(EncryptionInfo {
            kdf: "argon2id".into(),
            salt: hex::encode(salt),
            m_cost: m,
            t_cost: t,
            p_cost: p,
            sealed_keys: hex::encode(encrypt_raw(&kek, &both)?),
        })
    }

    /// Recover the master keys from a password.
    pub fn unseal(info: &EncryptionInfo, password: &str) -> Result<Keys> {
        if info.kdf != "argon2id" {
            bail!("unsupported key derivation function {}", info.kdf);
        }
        let salt = hex::decode(&info.salt)?;
        let kek = derive_kek(password, &salt, info.m_cost, info.t_cost, info.p_cost)?;
        let both = decrypt_raw(&kek, &hex::decode(&info.sealed_keys)?)
            .map_err(|_| anyhow!("wrong password"))?;
        if both.len() != 64 {
            bail!("corrupted key material");
        }
        let mut enc = [0u8; 32];
        let mut id_key = [0u8; 32];
        enc.copy_from_slice(&both[..32]);
        id_key.copy_from_slice(&both[32..]);
        Ok(Keys { enc: Some(enc), id_key })
    }

    /// Content address of a chunk: keyed BLAKE3, so ids do not leak content hashes.
    pub fn chunk_id(&self, data: &[u8]) -> String {
        blake3::keyed_hash(&self.id_key, data).to_hex().to_string()
    }

    /// Compress (if worthwhile) and encrypt (if enabled) data into a blob.
    pub fn seal(&self, data: &[u8]) -> Result<Vec<u8>> {
        let compressed = lz4_flex::compress_prepend_size(data);
        let mut payload = Vec::with_capacity(data.len().min(compressed.len()) + 1);
        if compressed.len() < data.len() {
            payload.push(COMP_LZ4);
            payload.extend_from_slice(&compressed);
        } else {
            payload.push(COMP_NONE);
            payload.extend_from_slice(data);
        }
        match &self.enc {
            Some(key) => {
                let ct = encrypt_raw(key, &payload)?;
                let mut out = Vec::with_capacity(ct.len() + 1);
                out.push(FLAG_ENCRYPTED);
                out.extend_from_slice(&ct);
                Ok(out)
            }
            None => {
                let mut out = Vec::with_capacity(payload.len() + 1);
                out.push(FLAG_PLAIN);
                out.extend_from_slice(&payload);
                Ok(out)
            }
        }
    }

    /// Reverse of [`Keys::seal`].
    pub fn open(&self, blob: &[u8]) -> Result<Vec<u8>> {
        let (flag, rest) = blob.split_first().ok_or_else(|| anyhow!("empty blob"))?;
        let payload = match (*flag, &self.enc) {
            (FLAG_ENCRYPTED, Some(key)) => decrypt_raw(key, rest)?,
            (FLAG_ENCRYPTED, None) => bail!("blob is encrypted but repository has no key"),
            (FLAG_PLAIN, None) => rest.to_vec(),
            (FLAG_PLAIN, Some(_)) => bail!("unexpected plaintext blob in encrypted repository"),
            (other, _) => bail!("unknown blob format {other:#x}"),
        };
        let (comp, data) = payload
            .split_first()
            .ok_or_else(|| anyhow!("empty payload"))?;
        match *comp {
            COMP_NONE => Ok(data.to_vec()),
            COMP_LZ4 => lz4_flex::decompress_size_prepended(data)
                .map_err(|e| anyhow!("decompression failed: {e}")),
            other => bail!("unknown compression {other:#x}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_roundtrip_encrypted_and_plain() {
        for encrypted in [true, false] {
            let keys = Keys::generate(encrypted);
            let data = b"hello hello hello hello hello hello hello".repeat(20);
            let blob = keys.seal(&data).unwrap();
            assert_eq!(keys.open(&blob).unwrap(), data);
            let tiny = b"x";
            assert_eq!(keys.open(&keys.seal(tiny).unwrap()).unwrap(), tiny);
        }
    }

    #[test]
    fn tamper_is_detected() {
        let keys = Keys::generate(true);
        let mut blob = keys.seal(b"secret data").unwrap();
        let last = blob.len() - 1;
        blob[last] ^= 0xff;
        assert!(keys.open(&blob).is_err());
    }

    #[test]
    fn password_unseal() {
        let keys = Keys::generate(true);
        let info = keys.seal_with_password("pw").unwrap();
        let back = Keys::unseal(&info, "pw").unwrap();
        assert_eq!(back.chunk_id(b"abc"), keys.chunk_id(b"abc"));
        assert!(Keys::unseal(&info, "wrong").is_err());
    }
}
