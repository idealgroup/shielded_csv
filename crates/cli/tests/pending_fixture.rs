//! The public pending-wallet fixture (`crates/wallet/tests/fixtures`), read
//! as the browser wallet reads a keyfile when it holds no MORPS keys: under
//! the network's prover, Mock's arm, at the window its account proof carries.

use glass_core::relations::Mock;
use glass_morps::network::NetworkProver;
use glass_wallet::{Wallet, WalletError};

fn open(bytes: &[u8]) -> Result<Wallet<NetworkProver>, WalletError> {
    Wallet::from_keyfile_with(bytes, |window| {
        Ok(NetworkProver::Mock(Mock {
            uniqueness_window: window,
        }))
    })
}

/// The fixture opens with its signed pending transaction and no history,
/// re-encodes byte for byte, and is refused truncated or extended.
#[test]
fn pending_keyfile_round_trips_exactly_and_requires_the_whole_file() {
    let bytes = include_bytes!("../../wallet/tests/fixtures/pending-format1-no-sent.bin");
    let wallet = open(bytes).unwrap();
    assert!(wallet.pending_transaction().is_some());
    assert!(wallet.history().is_empty());
    assert!(wallet.to_keyfile() == bytes);
    assert_eq!(
        open(&bytes[..bytes.len() - 1]).err(),
        Some(WalletError::BadKeyfile)
    );
    let mut trailing = bytes.to_vec();
    trailing.push(0);
    assert_eq!(open(&trailing).err(), Some(WalletError::BadKeyfile));
}

/// A Lightning payment's withdrawal token is kept in a keyfile of the same
/// format: the fixture, saved before there were any, opens and takes one,
/// which a reload finds and dropping the unpaid payment forgets, leaving the
/// keyfile as it was.
#[test]
fn a_keyfile_of_this_format_takes_a_lightning_payments_token() {
    use glass_core::resource::value::Value;
    use glass_wallet::{LightningDestination, LightningPayment, LightningState};
    let bytes = include_bytes!("../../wallet/tests/fixtures/pending-format1-no-sent.bin");
    let mut wallet = open(bytes).unwrap();
    let token = vec![7; 146];
    assert!(
        !wallet.set_lightning_token("p", token.clone()),
        "no payment"
    );
    wallet.add_lightning_payment(LightningPayment {
        payout: "p".into(),
        to: LightningDestination::Address {
            address: "a@b.c".into(),
            metadata_hash: [1; 32],
        },
        fee_cap_sats: 0,
        amount: Value(5),
        network: "signet".into(),
        service: "https://payouts.test".into(),
        request: String::new(),
        refund: String::new(),
        salt: String::new(),
        intent: Some("i".into()),
        payment: None,
        state: LightningState::Recorded,
        reason: None,
    });
    assert!(wallet.set_lightning_token("p", token.clone()));
    let mut reopened = open(&wallet.to_keyfile()).unwrap();
    assert_eq!(reopened.lightning_token("p"), Some(token.as_slice()));
    assert!(reopened.used_withdrawal_token(&token));
    let payment = reopened.lightning_payments()[0].clone();
    assert_eq!(
        reopened.lightning_instructions(&payment).token,
        Some(hex::encode(&token))
    );
    // Made again after its coin came back, under the same withdrawal: that
    // id is kept the same way.
    let mut returned = open(&wallet.to_keyfile()).unwrap();
    returned.lightning_payment_mut("p").unwrap().state = LightningState::Refunded;
    returned.add_lightning_payment(LightningPayment {
        payout: "q".into(),
        ..payment
    });
    assert!(returned.set_lightning_token("q", token.clone()));
    let mut returned = open(&returned.to_keyfile()).unwrap();
    assert_eq!(returned.lightning_withdrawal("q"), "p");
    returned.drop_unpaid_lightning("q");
    returned.lightning_payment_mut("p").unwrap().state = LightningState::Recorded;
    assert!(returned.to_keyfile() == wallet.to_keyfile());
    reopened.drop_unpaid_lightning("p");
    assert!(!reopened.used_withdrawal_token(&token));
    assert!(reopened.to_keyfile() == bytes);
}
