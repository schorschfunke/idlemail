use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, OsRng, rand_core::RngCore},
};
use argon2::Argon2;
use base64::{Engine, engine::general_purpose::STANDARD};

const PREFIX: &str = "enc:v1:";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;

fn derive_key(master_key: &str, salt: &[u8]) -> Result<[u8; 32], String> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(master_key.as_bytes(), salt, &mut key)
        .map_err(|e| format!("Key derivation failed: {}", e))?;
    Ok(key)
}

/// Encrypts a password into a `enc:v1:<base64(salt|nonce|ciphertext)>` string.
/// The AES-256-GCM key is derived from the master key with Argon2id and a random salt.
pub fn encrypt_password(master_key: &str, password: &str) -> Result<String, String> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce);
    let key = derive_key(master_key, &salt)?;
    let ciphertext = Aes256Gcm::new(&key.into())
        .encrypt(Nonce::from_slice(&nonce), password.as_bytes())
        .map_err(|_| "Encryption failed".to_string())?;
    let mut blob = [salt.as_slice(), nonce.as_slice(), &ciphertext].concat();
    let encoded = STANDARD.encode(&blob);
    blob.clear();
    Ok(format!("{}{}", PREFIX, encoded))
}

pub fn decrypt_password(master_key: &str, encrypted: &str) -> Result<String, String> {
    let blob = encrypted
        .strip_prefix(PREFIX)
        .ok_or("Encrypted password must start with \"enc:v1:\"")
        .and_then(|b| STANDARD.decode(b).map_err(|_| "Invalid base64 in encrypted password"))?;
    if blob.len() <= SALT_LEN + NONCE_LEN {
        return Err("Encrypted password is truncated".to_string());
    }
    let (salt, rest) = blob.split_at(SALT_LEN);
    let (nonce, ciphertext) = rest.split_at(NONCE_LEN);
    let key = derive_key(master_key, salt)?;
    let plaintext = Aes256Gcm::new(&key.into())
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| "Failed to decrypt password: wrong master key or corrupted data".to_string())?;
    String::from_utf8(plaintext).map_err(|_| "Decrypted password is not valid UTF-8".to_string())
}

#[cfg(test)]
mod tests {
    use super::{decrypt_password, encrypt_password};

    #[test]
    fn roundtrip_and_wrong_key() {
        let encrypted = encrypt_password("master", "pässword").unwrap();
        assert!(!encrypted.contains("pässword"));
        assert_eq!(decrypt_password("master", &encrypted).unwrap(), "pässword");
        assert!(decrypt_password("other", &encrypted).is_err());
        assert!(decrypt_password("master", "enc:v1:AAAA").is_err());
        assert!(decrypt_password("master", "plain").is_err());
    }
}
