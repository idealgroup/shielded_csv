// The bindings are wasm-only; compile their real pure classifier natively so
// origin/status checks execute in the workspace suite, rather than testing a
// second implementation or parsing a remote error string in JavaScript.
#[path = "../src/errors.rs"]
mod errors;

use glass_wallet::publisher::ClientError;
use glass_wallet::service::Error;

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
    let refusal = Error::Courier(glass_wallet::courier::ClientError::Rejected {
        status: 507,
        message: "persistence-required: configure durable publisher storage".into(),
    });
    assert_eq!(errors::publisher_code(&refusal), None);
    assert_eq!(errors::publisher_code(&Error::AlreadySwept), None);
    assert_eq!(errors::publisher_code(&Error::NothingToSweep), None);
}
