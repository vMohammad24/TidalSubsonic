use std::sync::OnceLock;

use aes_gcm::{
	Aes256Gcm, Key, Nonce,
	aead::{Aead, AeadCore, KeyInit, OsRng},
};
use base64::Engine;
use thiserror::Error;

pub const ENCRYPTION_KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

#[derive(Error, Debug)]
pub enum CryptoError {
	#[error("ENCRYPTION_KEY environment variable is missing")]
	MissingKey,
	#[error("Invalid encryption key length: expected {expected} bytes, got {actual}")]
	InvalidKeyLength { expected: usize, actual: usize },
	#[error("Failed to decode base64: {0}")]
	Base64Decode(#[from] base64::DecodeError),
	#[error("Encryption failed: {0}")]
	EncryptionFailed(String),
	#[error("Decryption failed: {0}")]
	DecryptionFailed(String),
	#[error("Ciphertext too short to contain nonce")]
	InvalidLength,
}

#[derive(Clone)]
pub struct CryptoCipher {
	cipher: Aes256Gcm,
}

impl CryptoCipher {
	pub fn from_bytes(key: &[u8; ENCRYPTION_KEY_LEN]) -> Self {
		Self {
			cipher: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key)),
		}
	}

	pub fn from_base64(key_b64: &str) -> Result<Self, CryptoError> {
		let key = validate_key(key_b64)?;
		Ok(Self::from_bytes(&key))
	}

	pub fn encrypt(&self, plaintext: &str) -> Result<String, CryptoError> {
		let nonce = Aes256Gcm::generate_nonce(&mut OsRng);

		let ciphertext = self
			.cipher
			.encrypt(&nonce, plaintext.as_bytes())
			.map_err(|e| CryptoError::EncryptionFailed(e.to_string()))?;

		let mut combined = Vec::with_capacity(NONCE_LEN + ciphertext.len());
		combined.extend_from_slice(&nonce);
		combined.extend_from_slice(&ciphertext);

		Ok(base64::engine::general_purpose::STANDARD.encode(combined))
	}

	pub fn decrypt(&self, encrypted_b64: &str) -> Result<String, CryptoError> {
		let combined = base64::engine::general_purpose::STANDARD.decode(encrypted_b64)?;

		if combined.len() < NONCE_LEN {
			return Err(CryptoError::InvalidLength);
		}

		let (nonce_bytes, ciphertext) = combined.split_at(NONCE_LEN);
		let nonce = Nonce::from_slice(nonce_bytes);

		let decrypted = self
			.cipher
			.decrypt(nonce, ciphertext)
			.map_err(|e| CryptoError::DecryptionFailed(e.to_string()))?;

		String::from_utf8(decrypted)
			.map_err(|_| CryptoError::DecryptionFailed("Invalid UTF-8".into()))
	}
}

pub fn validate_key(key_b64: &str) -> Result<[u8; ENCRYPTION_KEY_LEN], CryptoError> {
	let key_bytes = base64::engine::general_purpose::STANDARD.decode(key_b64.trim())?;
	let actual = key_bytes.len();
	key_bytes
		.try_into()
		.map_err(|_| CryptoError::InvalidKeyLength {
			expected: ENCRYPTION_KEY_LEN,
			actual,
		})
}

static CIPHER: OnceLock<CryptoCipher> = OnceLock::new();

fn load_cipher_from_env() -> Result<CryptoCipher, CryptoError> {
	let key_str = std::env::var("ENCRYPTION_KEY").map_err(|_| CryptoError::MissingKey)?;
	CryptoCipher::from_base64(&key_str)
}

pub fn init_from_env() -> Result<(), CryptoError> {
	if CIPHER.get().is_some() {
		return Ok(());
	}
	let cipher = load_cipher_from_env()?;
	let _ = CIPHER.set(cipher);
	Ok(())
}

fn global_cipher() -> Result<&'static CryptoCipher, CryptoError> {
	if let Some(cipher) = CIPHER.get() {
		return Ok(cipher);
	}
	init_from_env()?;
	CIPHER.get().ok_or(CryptoError::MissingKey)
}

pub fn encrypt_string(plain_password: &str) -> Result<String, CryptoError> {
	global_cipher()?.encrypt(plain_password)
}

pub fn decrypt_string(encrypted_b64: &str) -> Result<String, CryptoError> {
	global_cipher()?.decrypt(encrypted_b64)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn test_key_bytes() -> [u8; ENCRYPTION_KEY_LEN] {
		[0x42u8; ENCRYPTION_KEY_LEN]
	}

	fn test_cipher() -> CryptoCipher {
		CryptoCipher::from_bytes(&test_key_bytes())
	}

	#[test]
	fn test_encrypt_decrypt_roundtrip() {
		let cipher = test_cipher();
		let secret = "super_secret_password_123!";
		let encrypted = cipher.encrypt(secret).expect("Encryption failed");
		assert_ne!(secret, encrypted);

		let decrypted = cipher.decrypt(&encrypted).expect("Decryption failed");
		assert_eq!(secret, decrypted);
	}

	#[test]
	fn test_encrypt_uses_unique_nonces() {
		let cipher = test_cipher();
		let first = cipher.encrypt("same_secret").expect("First encryption");
		let second = cipher.encrypt("same_secret").expect("Second encryption");
		assert_ne!(first, second);
		assert_eq!(cipher.decrypt(&first).unwrap(), "same_secret");
		assert_eq!(cipher.decrypt(&second).unwrap(), "same_secret");
	}

	#[test]
	fn test_decrypt_with_wrong_key_fails() {
		let cipher_a = CryptoCipher::from_bytes(&[0x11u8; ENCRYPTION_KEY_LEN]);
		let cipher_b = CryptoCipher::from_bytes(&[0x22u8; ENCRYPTION_KEY_LEN]);
		let encrypted = cipher_a.encrypt("secret").expect("Encryption failed");
		let result = cipher_b.decrypt(&encrypted);
		assert!(matches!(result, Err(CryptoError::DecryptionFailed(_))));
	}

	#[test]
	fn test_decrypt_invalid_base64() {
		let cipher = test_cipher();
		let result = cipher.decrypt("invalid_base64!!!");
		assert!(matches!(result, Err(CryptoError::Base64Decode(_))));
	}

	#[test]
	fn test_decrypt_short_ciphertext() {
		let cipher = test_cipher();
		let short_b64 = base64::engine::general_purpose::STANDARD.encode([1u8; 5]);
		let result = cipher.decrypt(&short_b64);
		assert!(matches!(result, Err(CryptoError::InvalidLength)));
	}

	#[test]
	fn test_decrypt_corrupted_ciphertext() {
		let cipher = test_cipher();
		let corrupted_b64 = base64::engine::general_purpose::STANDARD.encode([0u8; 30]);
		let result = cipher.decrypt(&corrupted_b64);
		assert!(matches!(result, Err(CryptoError::DecryptionFailed(_))));
	}

	#[test]
	fn test_validate_key_accepts_32_byte_base64() {
		let key = test_key_bytes();
		let key_b64 = base64::engine::general_purpose::STANDARD.encode(key);
		let decoded = validate_key(&key_b64).expect("Valid 32-byte key should pass");
		assert_eq!(decoded, key);

		let cipher = CryptoCipher::from_base64(&key_b64).expect("Cipher should initialize");
		let encrypted = cipher.encrypt("roundtrip").expect("Encrypt");
		assert_eq!(cipher.decrypt(&encrypted).expect("Decrypt"), "roundtrip");
	}

	#[test]
	fn test_validate_key_rejects_invalid_base64_and_wrong_lengths() {
		assert!(matches!(
			validate_key("not-valid-base64!!!"),
			Err(CryptoError::Base64Decode(_))
		));

		let short_b64 = base64::engine::general_purpose::STANDARD.encode([7u8; 16]);
		assert!(matches!(
			validate_key(&short_b64),
			Err(CryptoError::InvalidKeyLength {
				expected: 32,
				actual: 16
			})
		));

		let long_b64 = base64::engine::general_purpose::STANDARD.encode([7u8; 48]);
		assert!(matches!(
			validate_key(&long_b64),
			Err(CryptoError::InvalidKeyLength {
				expected: 32,
				actual: 48
			})
		));

		let empty_b64 = base64::engine::general_purpose::STANDARD.encode([]);
		assert!(matches!(
			validate_key(&empty_b64),
			Err(CryptoError::InvalidKeyLength {
				expected: 32,
				actual: 0
			})
		));
	}
}
