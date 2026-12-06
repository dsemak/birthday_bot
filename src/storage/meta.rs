//! Keys of the operational `meta` table. Keys are a closed enum, so no
//! caller can store arbitrary data; values never contain personal data.

/// Known keys of the `meta` table.
// The variants mirror the stored key names, which all start with `last_`.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MetaKey {
    /// Start of the last scheduler tick, unix seconds.
    LastTickAt,
    /// Last delivery that was sent completely, unix seconds.
    LastSuccessfulDeliveryAt,
    /// Last successful backup, unix seconds.
    LastBackupAt,
    /// Code of the last backup failure; removed after a success.
    LastBackupError,
    /// Last maintainer alert, unix seconds (at most one per hour).
    LastAlertAt,
}

impl MetaKey {
    /// Value stored in `meta.key`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LastTickAt => "last_tick_at",
            Self::LastSuccessfulDeliveryAt => "last_successful_delivery_at",
            Self::LastBackupAt => "last_backup_at",
            Self::LastBackupError => "last_backup_error",
            Self::LastAlertAt => "last_alert_at",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_keys_are_distinct() {
        let all = [
            MetaKey::LastTickAt,
            MetaKey::LastSuccessfulDeliveryAt,
            MetaKey::LastBackupAt,
            MetaKey::LastBackupError,
            MetaKey::LastAlertAt,
        ];
        let mut keys: Vec<&str> = all.iter().map(|k| k.as_str()).collect();
        assert!(keys.contains(&"last_tick_at"));
        assert!(keys.contains(&"last_backup_at"));
        assert!(keys.contains(&"last_successful_delivery_at"));
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), all.len());
    }
}
