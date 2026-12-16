use std::sync::OnceLock;

use aes_gcm::{
	Aes256Gcm, Key, Nonce, Tag,
	aead::{AeadCore, AeadInPlace, KeyInit, OsRng},
};
use base64::Engine;
use thiserror::Error;

pub const ENCRYPTION_KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const STACK_BUF_LEN: usize = 2048;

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
		let plain_bytes = plaintext.as_bytes();
		let data_end = NONCE_LEN + plain_bytes.len();
		let total_len = data_end + TAG_LEN;

		if total_len <= STACK_BUF_LEN {
			let mut buf = [0u8; STACK_BUF_LEN];
			buf[..NONCE_LEN].copy_from_slice(&nonce);
			buf[NONCE_LEN..data_end].copy_from_slice(plain_bytes);
			let tag = self
				.cipher
				.encrypt_in_place_detached(&nonce, b"", &mut buf[NONCE_LEN..data_end])
				.map_err(|e| CryptoError::EncryptionFailed(e.to_string()))?;
			buf[data_end..total_len].copy_from_slice(&tag);
			return Ok(base64::engine::general_purpose::STANDARD.encode(&buf[..total_len]));
		}

		let mut combined = Vec::with_capacity(total_len);
		combined.extend_from_slice(&nonce);
		combined.extend_from_slice(plain_bytes);
		let tag = self
			.cipher
			.encrypt_in_place_detached(&nonce, b"", &mut combined[NONCE_LEN..data_end])
			.map_err(|e| CryptoError::EncryptionFailed(e.to_string()))?;
		combined.extend_from_slice(&tag);

		Ok(base64::engine::general_purpose::STANDARD.encode(&combined))
	}

	fn decrypt_in_place<'a>(&self, combined: &'a mut [u8]) -> Result<&'a mut [u8], CryptoError> {
		if combined.len() < NONCE_LEN {
			return Err(CryptoError::InvalidLength);
		}
		if combined.len() < NONCE_LEN + TAG_LEN {
			return Err(CryptoError::DecryptionFailed("aead::Error".into()));
		}

		let (nonce_bytes, rest) = combined.split_at_mut(NONCE_LEN);
		let payload_len = rest.len() - TAG_LEN;
		let (payload, tag_bytes) = rest.split_at_mut(payload_len);

		self.cipher
			.decrypt_in_place_detached(
				Nonce::from_slice(nonce_bytes),
				b"",
				payload,
				Tag::from_slice(tag_bytes),
			)
			.map_err(|e| CryptoError::DecryptionFailed(e.to_string()))?;

		Ok(payload)
	}

	pub fn decrypt(&self, encrypted_b64: &str) -> Result<String, CryptoError> {
		if base64::decoded_len_estimate(encrypted_b64.len()) <= STACK_BUF_LEN {
			let mut stack_buf = [0u8; STACK_BUF_LEN];
			match base64::engine::general_purpose::STANDARD
				.decode_slice(encrypted_b64, &mut stack_buf)
			{
				Ok(decoded_len) => {
					let payload = self.decrypt_in_place(&mut stack_buf[..decoded_len])?;
					let result = std::str::from_utf8(payload)
						.map(String::from)
						.map_err(|_| CryptoError::DecryptionFailed("Invalid UTF-8".into()));
					payload.fill(0);
					return result;
				}
				Err(base64::DecodeSliceError::DecodeError(err)) => {
					return Err(CryptoError::Base64Decode(err));
				}
				Err(base64::DecodeSliceError::OutputSliceTooSmall) => {}
			}
		}

		let mut combined = base64::engine::general_purpose::STANDARD.decode(encrypted_b64)?;
		let payload_len = self.decrypt_in_place(&mut combined)?.len();
		combined.copy_within(NONCE_LEN..NONCE_LEN + payload_len, 0);
		combined.truncate(payload_len);

		String::from_utf8(combined)
			.map_err(|_| CryptoError::DecryptionFailed("Invalid UTF-8".into()))
	}

	pub fn with_decrypted<R>(
		&self,
		encrypted_b64: &str,
		f: impl FnOnce(&[u8]) -> R,
	) -> Result<R, CryptoError> {
		if base64::decoded_len_estimate(encrypted_b64.len()) <= STACK_BUF_LEN {
			let mut stack_buf = [0u8; STACK_BUF_LEN];
			match base64::engine::general_purpose::STANDARD
				.decode_slice(encrypted_b64, &mut stack_buf)
			{
				Ok(decoded_len) => {
					let payload = self.decrypt_in_place(&mut stack_buf[..decoded_len])?;
					let out = f(payload);
					payload.fill(0);
					return Ok(out);
				}
				Err(base64::DecodeSliceError::DecodeError(err)) => {
					return Err(CryptoError::Base64Decode(err));
				}
				Err(base64::DecodeSliceError::OutputSliceTooSmall) => {}
			}
		}

		let mut combined = base64::engine::general_purpose::STANDARD.decode(encrypted_b64)?;
		let payload = self.decrypt_in_place(&mut combined)?;
		let out = f(payload);
		payload.fill(0);
		Ok(out)
	}

	pub fn decrypt_eq(&self, encrypted_b64: &str, expected: &[u8]) -> Result<bool, CryptoError> {
		self.with_decrypted(encrypted_b64, |payload| {
			crate::util::constant_time_eq(payload, expected)
		})
	}
}

pub fn validate_key(key_b64: &str) -> Result<[u8; ENCRYPTION_KEY_LEN], CryptoError> {
	let trimmed = key_b64.trim();
	if base64::decoded_len_estimate(trimmed.len()) <= 64 {
		let mut stack_buf = [0u8; 64];
		match base64::engine::general_purpose::STANDARD.decode_slice(trimmed, &mut stack_buf) {
			Ok(actual) => {
				if actual == ENCRYPTION_KEY_LEN {
					let mut key = [0u8; ENCRYPTION_KEY_LEN];
					key.copy_from_slice(&stack_buf[..ENCRYPTION_KEY_LEN]);
					return Ok(key);
				}
				return Err(CryptoError::InvalidKeyLength {
					expected: ENCRYPTION_KEY_LEN,
					actual,
				});
			}
			Err(base64::DecodeSliceError::DecodeError(err)) => {
				return Err(CryptoError::Base64Decode(err));
			}
			Err(base64::DecodeSliceError::OutputSliceTooSmall) => {}
		}
	}

	let key_bytes = base64::engine::general_purpose::STANDARD.decode(trimmed)?;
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

pub fn decrypt_and_compare(encrypted_b64: &str, expected: &[u8]) -> Result<bool, CryptoError> {
	global_cipher()?.decrypt_eq(encrypted_b64, expected)
}

pub fn with_decrypted<R>(
	encrypted_b64: &str,
	f: impl FnOnce(&[u8]) -> R,
) -> Result<R, CryptoError> {
	global_cipher()?.with_decrypted(encrypted_b64, f)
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

	#[test]
	fn test_encrypt_decrypt_large_payload_heap_fallback() {
		let cipher = test_cipher();
		let large_secret = "x".repeat(STACK_BUF_LEN + 1024);
		let encrypted = cipher.encrypt(&large_secret).expect("encrypt large");
		let decrypted = cipher.decrypt(&encrypted).expect("decrypt large");
		assert_eq!(decrypted, large_secret);
		assert!(
			cipher
				.decrypt_eq(&encrypted, large_secret.as_bytes())
				.expect("decrypt_eq large")
		);
		assert!(
			!cipher
				.decrypt_eq(&encrypted, b"wrong")
				.expect("decrypt_eq mismatch large")
		);
	}

	#[test]
	fn test_decrypt_eq_stack_fast_path() {
		let cipher = test_cipher();
		let encrypted = cipher.encrypt("p@ssword!").expect("encrypt");
		assert!(cipher.decrypt_eq(&encrypted, b"p@ssword!").unwrap());
		assert!(!cipher.decrypt_eq(&encrypted, b"p@ssword?").unwrap());
		assert!(!cipher.decrypt_eq(&encrypted, b"short").unwrap());
	}
}
