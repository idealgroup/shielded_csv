//! Stable browser-facing classifications of service errors. Peer messages
//! alone never supply a code: the service variant and HTTP status must match.

pub(crate) fn publisher_code(error: &glass_wallet::service::Error) -> Option<&'static str> {
    match error {
        glass_wallet::service::Error::Publisher(error) if error.is_persistence_required() => {
            Some("PersistenceRequired")
        }
        // A failure that names the payments it left in the wallet is still
        // the publisher's refusal underneath.
        glass_wallet::service::Error::PaymentAfterSpend { cause, .. } => publisher_code(cause),
        _ => None,
    }
}
