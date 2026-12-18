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
