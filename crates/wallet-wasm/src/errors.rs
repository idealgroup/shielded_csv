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

/// Whether `error` comes from a `503` one of the wallet's services answered,
/// as its client kept it (`serviceUnavailable`): the answer the public site
/// gives in a stopped service's place is one. A failure after coins were
/// saved, or a contact left in place, is told by its cause. A `503` the
/// client read as the service's own word (the names service's `exhausted`)
/// is not one, nor is a request that got no answer, another status, or a
/// local failure.
pub(crate) fn service_unavailable(error: &glass_wallet::service::Error) -> bool {
    use glass_wallet::service::Error;
    use glass_wallet::{bridge, courier, lightning, names, publisher, rpc};
    match error {
        // What `publish` makes of a `503` to its sigil.
        Error::PublisherBehind
        | Error::Publisher(publisher::ClientError::Rejected { status: 503, .. })
        | Error::Rpc(rpc::ClientError::Status(503))
        | Error::Courier(courier::ClientError::Rejected { status: 503, .. })
        | Error::Bridge(bridge::ClientError::Rejected { status: 503, .. })
        | Error::Payout(lightning::ClientError::Rejected { status: 503, .. }) => true,
        Error::Names(names::ClientError::Refused { status: 503, error }) => error != "exhausted",
        Error::PaymentAfterSpend { cause, .. }
        | Error::WithdrawalAfterSpend { cause, .. }
        | Error::ContactNotRemoved { cause, .. } => service_unavailable(cause),
        _ => false,
    }
}

/// A names-service failure as a fixed code (`namesCode`). A refusal maps
/// only when its HTTP status and the service's error word are a pair the
/// service documents (API.md, Names); any other refusal is `refused`, and a
/// service that could not be reached is `unreachable`.
pub(crate) fn names_code(error: &glass_wallet::service::Error) -> Option<&'static str> {
    use glass_wallet::names::ClientError;
    use glass_wallet::service::Error;
    Some(match error {
        Error::Names(ClientError::Http(_)) => "unreachable",
        Error::Names(ClientError::Exhausted) => "exhausted",
        Error::Names(ClientError::Malformed) => "malformed",
        // A service of another network than the wallet's: refused by it
        // (`409 network`), or its status naming another.
        Error::Names(ClientError::OtherNetwork { .. }) => "network",
        Error::Names(ClientError::Refused { status, error }) => match (*status, error.as_str()) {
            (503, "exhausted") => "exhausted",
            (409, "bound") => "bound",
            (404, "not_registered") => "not_registered",
            (404, "code") => "code",
            (410, "expired") => "expired",
            (410, "taken_back") => "taken_back",
            (409, "claimed") => "claimed",
            (429, "full") => "full",
            (400, "handle") => "handle",
            (401, "signature") => "signature",
            (403, "key") => "key",
            _ => "refused",
        },
        Error::BadHandle => "handle",
        Error::BadAccount => "account",
        Error::BadNameRequest(_) => "bad_bundle",
        Error::NameKeyChanged { .. } => "key_changed",
        Error::NoTipWaiting => "no_tip",
        Error::TipRouteChanged { .. } => "route_changed",
        Error::TipsLanding { .. } => "landing",
        Error::NamesServiceChanged { .. } => "other_service",
        Error::EscrowsFull => "escrows_full",
        _ => return None,
    })
}
