//! Stable browser-facing classifications of service errors. Peer messages
//! alone never supply a code: the service variant and HTTP status must match.

pub(crate) fn publisher_code(error: &glass_wallet::service::Error) -> Option<&'static str> {
    match error {
        glass_wallet::service::Error::Publisher(error) if error.is_persistence_required() => {
            Some("PersistenceRequired")
        }
        _ => None,
    }
}
