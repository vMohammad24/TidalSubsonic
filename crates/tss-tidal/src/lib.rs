pub mod api;
pub mod config;
pub mod error;
pub mod event_batch;
pub mod favorites;
pub mod http_client;
#[cfg(feature = "media")]
pub mod media;
pub mod models;
pub mod observability;
pub mod session;

pub mod tidal {
	#[cfg(feature = "media")]
	pub use crate::media;
	pub use crate::{api, config, error, event_batch, favorites, models, observability, session};
}
mod util {
	pub use crate::http_client::http_client_ref;
}

pub(crate) mod stack_buf {
	use std::fmt;

	pub(crate) struct IntBuf {
		buf: [u8; 24],
		start: usize,
	}

	impl IntBuf {
		#[inline]
		pub(crate) fn new() -> Self {
			Self {
				buf: [0; 24],
				start: 24,
			}
		}

		#[inline]
		pub(crate) fn format_u64(&mut self, mut value: u64) -> &str {
			let mut pos = self.buf.len();
			if value == 0 {
				pos -= 1;
				self.buf[pos] = b'0';
			} else {
				while value > 0 {
					pos -= 1;
					self.buf[pos] = b'0' + (value % 10) as u8;
					value /= 10;
				}
			}
			self.start = pos;
			std::str::from_utf8(&self.buf[self.start..]).unwrap_or("")
		}

		#[inline]
		pub(crate) fn format_u32(&mut self, value: u32) -> &str {
			self.format_u64(u64::from(value))
		}

		#[inline]
		pub(crate) fn format_i64(&mut self, value: i64) -> &str {
			let negative = value < 0;
			let mut abs = value.unsigned_abs();
			let mut pos = self.buf.len();
			if abs == 0 {
				pos -= 1;
				self.buf[pos] = b'0';
			} else {
				while abs > 0 {
					pos -= 1;
					self.buf[pos] = b'0' + (abs % 10) as u8;
					abs /= 10;
				}
				if negative {
					pos -= 1;
					self.buf[pos] = b'-';
				}
			}
			self.start = pos;
			std::str::from_utf8(&self.buf[self.start..]).unwrap_or("")
		}
	}

	pub(crate) struct StackStr<const N: usize> {
		buf: [u8; N],
		len: usize,
		overflow: Option<String>,
	}

	impl<const N: usize> StackStr<N> {
		#[inline]
		pub(crate) fn new() -> Self {
			Self {
				buf: [0; N],
				len: 0,
				overflow: None,
			}
		}

		#[inline]
		pub(crate) fn push_str(&mut self, s: &str) {
			if let Some(ref mut ov) = self.overflow {
				ov.push_str(s);
				return;
			}
			let bytes = s.as_bytes();
			if self.len + bytes.len() <= N {
				self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
				self.len += bytes.len();
			} else {
				let mut ov = String::with_capacity(self.len + bytes.len());
				if let Ok(existing) = std::str::from_utf8(&self.buf[..self.len]) {
					ov.push_str(existing);
				}
				ov.push_str(s);
				self.overflow = Some(ov);
			}
		}

		#[inline]
		pub(crate) fn push_i64(&mut self, value: i64) {
			let mut int_buf = IntBuf::new();
			self.push_str(int_buf.format_i64(value));
		}

		#[inline]
		pub(crate) fn push_u32(&mut self, value: u32) {
			let mut int_buf = IntBuf::new();
			self.push_str(int_buf.format_u32(value));
		}

		#[inline]
		pub(crate) fn as_str(&self) -> &str {
			if let Some(ref ov) = self.overflow {
				ov.as_str()
			} else {
				std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
			}
		}
	}

	impl<const N: usize> fmt::Write for StackStr<N> {
		fn write_str(&mut self, s: &str) -> fmt::Result {
			self.push_str(s);
			Ok(())
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn test_int_buf_formats_edge_values() {
			let mut buf = IntBuf::new();
			assert_eq!(buf.format_u64(0), "0");
			assert_eq!(buf.format_u64(u64::MAX), u64::MAX.to_string());
			assert_eq!(buf.format_u32(42), "42");
			assert_eq!(buf.format_i64(0), "0");
			assert_eq!(buf.format_i64(-1), "-1");
			assert_eq!(buf.format_i64(i64::MIN), i64::MIN.to_string());
			assert_eq!(buf.format_i64(i64::MAX), i64::MAX.to_string());
		}

		#[test]
		fn test_stack_str_inline_and_overflow() {
			let mut s = StackStr::<16>::new();
			s.push_str("/tracks/");
			s.push_i64(12345);
			assert!(s.overflow.is_none());
			assert_eq!(s.as_str(), "/tracks/12345");

			s.push_str("/recommendations");
			assert!(s.overflow.is_some());
			assert_eq!(s.as_str(), "/tracks/12345/recommendations");
		}
	}
}
