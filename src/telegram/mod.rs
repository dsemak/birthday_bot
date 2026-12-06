//! Telegram layer: the only place that talks to the Bot API.
//!
//! Code outside this module must not call raw Bot API methods or set a parse mode: every
//! outgoing text is an [`Html`] passed to [`TelegramApi`].

pub mod api;
pub mod callback;
pub mod commands;
pub mod errors;
#[cfg(test)]
pub mod fake;
pub mod format;
pub mod keyboards;

pub use api::{
    ApiResult, MemberStatus, SendOptions, SharedTelegram, TelegramApi, TeloxideApi,
    DOWNLOAD_LIMIT_EXCEEDED,
};
pub use callback::{CallbackData, Nonce};
pub use errors::{ApiError, ChatGoneReason, ErrorKind};
#[cfg(test)]
pub use fake::FakeTelegram;
pub use format::{Html, MAX_MESSAGE_UTF16};
pub use keyboards::{InlineButton, InlineKeyboard};

/// Initial download buffer capacity, so a large `limit` does not reserve memory up front.
const DOWNLOAD_INITIAL_CAPACITY: u64 = 64 * 1024;

/// Download buffer that refuses to grow past a limit, whatever size Telegram reported.
struct LimitedBuffer {
    bytes: Vec<u8>,
    limit: u64,
}

impl LimitedBuffer {
    /// Empty buffer accepting at most `limit` bytes.
    pub fn new(limit: u64) -> Self {
        let capacity = usize::try_from(limit.min(DOWNLOAD_INITIAL_CAPACITY)).unwrap_or(0);
        Self {
            bytes: Vec::with_capacity(capacity),
            limit,
        }
    }

    /// Fails with [`DOWNLOAD_LIMIT_EXCEEDED`], appending nothing, if the total would exceed the limit.
    pub fn push(&mut self, chunk: &[u8]) -> ApiResult<()> {
        let current = u64::try_from(self.bytes.len()).unwrap_or(u64::MAX);
        let incoming = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        if current.saturating_add(incoming) > self.limit {
            return Err(ApiError::permanent(DOWNLOAD_LIMIT_EXCEEDED));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(())
    }

    /// Collected bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limited_buffer_accepts_up_to_limit_across_chunks() {
        let mut buffer = LimitedBuffer::new(10);
        buffer.push(b"abcd").unwrap();
        buffer.push(b"").unwrap();
        buffer.push(b"efghij").unwrap();
        assert_eq!(buffer.into_bytes(), b"abcdefghij");
    }

    #[test]
    fn limited_buffer_rejects_limit_plus_one() {
        let mut buffer = LimitedBuffer::new(10);
        buffer.push(b"abcdefgh").unwrap();
        let error = buffer.push(b"ijk").unwrap_err();
        assert_eq!(error.code(), DOWNLOAD_LIMIT_EXCEEDED);
        assert_eq!(error.kind(), ErrorKind::Permanent);
        assert_eq!(buffer.into_bytes(), b"abcdefgh");
        let mut empty = LimitedBuffer::new(0);
        assert!(empty.push(b"").is_ok());
        assert!(empty.push(b"x").is_err());
    }

    #[test]
    fn limited_buffer_does_not_reserve_the_whole_limit() {
        let buffer = LimitedBuffer::new(u64::MAX);
        let reserved = u64::try_from(buffer.bytes.capacity()).unwrap();
        assert!(reserved <= DOWNLOAD_INITIAL_CAPACITY);
    }
}
