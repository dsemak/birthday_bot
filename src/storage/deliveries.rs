//! Deliveries (one message to one chat per local slot date) and their items.
//!
//! An item's `(chat_id, birthday_id, occurrence_date, days_before)` is the
//! idempotency key: a reminder that already has an item is never taken again.

use std::fmt;

use chrono::NaiveDate;

use super::StorageError;

/// Status of a delivery (`deliveries.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeliveryStatus {
    /// Written before the first send request.
    Sending,
    /// All parts were sent.
    Sent,
    /// Waiting for `next_attempt_at`.
    Retry,
    /// Given up; terminal.
    Failed,
}

impl DeliveryStatus {
    /// Value stored in `deliveries.status`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Retry => "retry",
            Self::Failed => "failed",
        }
    }

    /// Parses a stored value.
    pub fn parse(value: &str) -> Result<Self, StorageError> {
        match value {
            "sending" => Ok(Self::Sending),
            "sent" => Ok(Self::Sent),
            "retry" => Ok(Self::Retry),
            "failed" => Ok(Self::Failed),
            _ => Err(StorageError::CorruptValue {
                column: "deliveries.status",
            }),
        }
    }
}

/// Idempotency key of one reminder without the chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NewItem {
    /// Must belong to the delivery's chat.
    pub birthday_id: i64,
    /// This year's birthday, after the 29.02 rule.
    pub occurrence_date: NaiveDate,
    /// Days before the birthday (0 = on the day).
    pub days_before: u8,
}

/// A row of `delivery_items`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryItem {
    /// Delivery carrying the reminder.
    pub delivery_id: i64,
    /// Chat.
    pub chat_id: i64,
    /// Record id.
    pub birthday_id: i64,
    /// This year's birthday.
    pub occurrence_date: NaiveDate,
    /// Days before the birthday.
    pub days_before: u8,
}

/// A row of `deliveries`. Contains no personal data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// Delivery id.
    pub id: i64,
    /// Target chat.
    pub chat_id: i64,
    /// Local date of the slot.
    pub slot_date: NaiveDate,
    /// Slot instant, unix seconds.
    pub due_at: i64,
    /// When the last part was sent, unix seconds.
    pub sent_at: Option<i64>,
    /// Current status.
    pub status: DeliveryStatus,
    /// Failed attempts so far.
    pub attempts: u32,
    /// When a `retry` (or pending `sending`) row is due, unix seconds.
    pub next_attempt_at: Option<i64>,
    /// Parts of the message already sent.
    pub parts_sent: u32,
    /// Classification code of the last error.
    pub last_error: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub updated_at: i64,
}

/// Result of [`super::DeliveryRepository::create_sending_delivery`].
#[derive(Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    /// A delivery was written with the items that were still free.
    Created {
        /// Id of the new delivery.
        delivery_id: i64,
        /// Items written, in input order.
        items: Vec<NewItem>,
        /// Items whose key was already taken.
        skipped: usize,
    },
    /// Every item was already taken (or none was given): nothing written.
    NothingNew {
        /// Items whose key was already taken.
        skipped: usize,
    },
}

impl fmt::Debug for CreateOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Created {
                delivery_id,
                items,
                skipped,
            } => f
                .debug_struct("Created")
                .field("delivery_id", delivery_id)
                .field("items", &items.len())
                .field("skipped", skipped)
                .finish(),
            Self::NothingNew { skipped } => f
                .debug_struct("NothingNew")
                .field("skipped", skipped)
                .finish(),
        }
    }
}

/// Deliveries by outcome since an instant, for `/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryCounts {
    /// `sent` by `sent_at`.
    pub sent: i64,
    /// `retry` or `sending` by `updated_at`.
    pub retry: i64,
    /// `failed` by `updated_at`.
    pub failed: i64,
    /// `sent` whose slot was due before the process started.
    pub catch_up: i64,
}

/// Deliveries by outcome in a window, for the maintainer alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryWindowCounts {
    /// `failed` by `updated_at`.
    pub failed: i64,
    /// `failed` because the chat is gone.
    pub failed_chat_gone: i64,
    /// `sent` by `sent_at`, only slots due at or after the start.
    pub sent: i64,
    /// Those of `sent` that were later than the lag objective.
    pub late: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_status_round_trips_and_rejects_unknown() {
        for status in [
            DeliveryStatus::Sending,
            DeliveryStatus::Sent,
            DeliveryStatus::Retry,
            DeliveryStatus::Failed,
        ] {
            assert_eq!(DeliveryStatus::parse(status.as_str()).unwrap(), status);
        }
        assert!(matches!(
            DeliveryStatus::parse("unknown"),
            Err(StorageError::CorruptValue { .. })
        ));
    }
}
