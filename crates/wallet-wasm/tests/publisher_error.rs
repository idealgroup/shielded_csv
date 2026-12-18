// The bindings are wasm-only; compile their real pure classifier natively so
// origin/status checks execute in the workspace suite, rather than testing a
// second implementation or parsing a remote error string in JavaScript.
#[path = "../src/errors.rs"]
mod errors;

use shielded_csv_wallet::publisher::ClientError;
use shielded_csv_wallet::service::Error;

#[test]
fn permanent_publisher_capacity_has_a_distinct_browser_code() {
    let refusal = Error::Publisher(ClientError::Rejected {
        status: 507,
        message: "persistence-required: configure durable publisher storage".into(),
    });
    assert_eq!(
        errors::publisher_code(&refusal),
        Some("PersistenceRequired")
    );
    for (status, message) in [
        (429, "backlogged: resend later"),
        (503, "persistence-required: not a 507"),
        (507, "another storage refusal"),
    ] {
        let refusal = Error::Publisher(ClientError::Rejected {
            status,
            message: message.into(),
        });
        assert_eq!(errors::publisher_code(&refusal), None);
    }
}

#[test]
fn another_service_cannot_impersonate_a_permanent_publisher_refusal() {
    let refusal = Error::Courier(shielded_csv_wallet::courier::ClientError::Rejected {
        status: 507,
        message: "persistence-required: configure durable publisher storage".into(),
    });
    assert_eq!(errors::publisher_code(&refusal), None);
    assert_eq!(errors::publisher_code(&Error::AlreadySwept), None);
    assert_eq!(errors::publisher_code(&Error::NothingToSweep), None);
}

#[test]
fn names_codes_come_from_documented_status_and_word_pairs_only() {
    use shielded_csv_wallet::names::ClientError as Names;
    let refused = |status, error: &str| {
        Error::Names(Names::Refused {
            status,
            error: error.into(),
        })
    };
    assert_eq!(
        errors::names_code(&refused(503, "exhausted")),
        Some("exhausted")
    );
    assert_eq!(
        errors::names_code(&Error::Names(Names::Exhausted)),
        Some("exhausted")
    );
    assert_eq!(errors::names_code(&refused(409, "bound")), Some("bound"));
    assert_eq!(
        errors::names_code(&refused(410, "taken_back")),
        Some("taken_back")
    );
    // A word under another status is the service's to say, not a code.
    assert_eq!(
        errors::names_code(&refused(500, "exhausted")),
        Some("refused")
    );
    assert_eq!(
        errors::names_code(&refused(409, "key_changed")),
        Some("refused")
    );
    assert_eq!(
        errors::names_code(&Error::Names(Names::Http("connection refused".into()))),
        Some("unreachable")
    );
    assert_eq!(
        errors::names_code(&Error::NameKeyChanged {
            handle: "carol".into()
        }),
        Some("key_changed")
    );
    assert_eq!(errors::names_code(&Error::BadHandle), Some("handle"));
    assert_eq!(
        errors::names_code(&Error::Names(Names::OtherNetwork { service: None })),
        Some("network")
    );
    assert_eq!(
        errors::names_code(&Error::Names(Names::OtherNetwork {
            service: Some("ab".repeat(32))
        })),
        Some("network")
    );
    assert_eq!(errors::names_code(&Error::AlreadySwept), None);
}
