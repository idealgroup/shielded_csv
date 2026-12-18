use super::book::backoff;
use super::*;

/// The account identity of the wallet the logs here are of.
const WALLET: Digest = [7; 32];

/// A network name alone must never authorize the funded service.
#[test]
fn mainnet_payouts_are_refused() {
    let section = |network: &str| LightningSection {
        network: Some(network.into()),
        ..LightningSection::default()
    };
    for mainnet in ["bitcoin", "mainnet"] {
        let refused = lightning_network(&section(mainnet))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("disabled until launch"), "{refused}");
    }
    assert_eq!(
        lightning_network(&section("signet")).unwrap(),
        LightningNetwork::Signet
    );
    assert_eq!(
        lightning_network(&section("regtest")).unwrap(),
        LightningNetwork::Regtest
    );
}

#[test]
fn attempts_back_off_to_two_minutes() {
    assert_eq!(
        (1..=8).map(backoff).collect::<Vec<_>>(),
        [5, 10, 20, 40, 80, 120, 120, 120]
    );
}

/// A coin is decided once, when first seen: a second record of it, in the
/// log or appended, is refused, and the first stands as it was.
#[test]
fn a_coin_is_received_once() {
    let mut book = Book::open(
        None,
        Chain::Local,
        NetworkId::unbound(),
        None,
        "node",
        &WALLET,
    )
    .unwrap();
    let coin = [2; 32];
    let received = |withdrawal: &str| Entry::Received {
        fee_cap_sats: 0,
        coin: hex::encode(coin),
        at: 20,
        amount: 100,
        network: LightningNetwork::Signet,
        withdrawal: Some(withdrawal.into()),
        destination: None,
        refund: None,
        returned: None,
    };
    book.apply(received("original")).unwrap();
    let refused = book.apply(received("another")).unwrap_err().to_string();
    assert!(refused.contains("received twice"), "{refused}");
    assert_eq!(book.coins.len(), 1);
    assert_eq!(
        book.coin(&coin).unwrap().withdrawal.as_deref(),
        Some("original")
    );
    assert_eq!(book.withdrawal("another").count(), 0);

    // Replayed, a log naming a coin twice is refused.
    let dir = std::env::temp_dir().join(format!("glass-lightning-twice-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(LOG_FILE);
    let line = |entry: &Entry| format!("{}\n", serde_json::to_string(entry).unwrap());
    let header = line(&Entry::Format {
        version: LOG_FORMAT,
        node: "node".into(),
        wallet: Some(hex::encode(WALLET)),
    });
    std::fs::write(
        &path,
        format!(
            "{header}{}{}",
            line(&received("original")),
            line(&received("another"))
        ),
    )
    .unwrap();
    let refused = Book::open(
        Some(&path),
        Chain::Local,
        NetworkId::unbound(),
        None,
        "node",
        &WALLET,
    )
    .err()
    .unwrap();
    assert!(
        format!("{refused:#}").contains("received twice"),
        "{refused:#}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A coin's first taking in stands: a second record of it is refused.
#[test]
fn a_coin_arrives_once() {
    let mut book = Book::open(
        None,
        Chain::Local,
        NetworkId::unbound(),
        None,
        "node",
        &WALLET,
    )
    .unwrap();
    let coin = [3; 32];
    let arrived = |at| Entry::Arrived {
        coin: hex::encode(coin),
        at,
    };
    assert_eq!(book.arrived(&coin), None);
    book.apply(arrived(10)).unwrap();
    let refused = book.apply(arrived(20)).unwrap_err().to_string();
    assert!(refused.contains("arrives twice"), "{refused}");
    assert_eq!(book.arrived(&coin), Some(10));
}

/// A payout LND holds is accounted for only by an attempt of the coin its
/// tag names: the same hash under another coin's tag is no attempt of that
/// coin, whichever order the attempt and the payment reach the log in.
#[test]
fn a_payout_is_accounted_for_by_an_attempt_of_the_coin_its_tag_names() {
    let mut book = Book::open(
        None,
        Chain::Local,
        NetworkId::unbound(),
        None,
        "node",
        &WALLET,
    )
    .unwrap();
    let hash = [3; 32];
    let received = |coin: Digest| Entry::Received {
        fee_cap_sats: 0,
        coin: hex::encode(coin),
        at: 20,
        amount: 100,
        network: LightningNetwork::Signet,
        withdrawal: Some(hex::encode(coin)),
        destination: None,
        refund: None,
        returned: None,
    };
    let sending = |coin: Digest| Entry::Sending {
        coin: hex::encode(coin),
        at: 21,
        invoice: String::new(),
        hash: hex::encode(hash),
        node: "node".into(),
        fee_limit_sats: 0,
    };
    let seen = |coin: &Digest| Entry::Seen {
        record: base64_std(&super::pay::tag(coin)),
        hash: hex::encode(hash),
        invoice: String::new(),
    };
    let (coin, other) = ([2; 32], [4; 32]);
    book.apply(received(coin)).unwrap();
    book.apply(sending(coin)).unwrap();
    // Seen in flight, before it failed: still the coin's attempt.
    book.apply(seen(&coin)).unwrap();
    book.apply(Entry::Failed {
        coin: hex::encode(coin),
        at: 22,
        reason: "no route".into(),
    })
    .unwrap();
    assert_eq!(book.attempted(&coin), [hash]);
    assert_eq!(book.unaccounted(), None);
    // The same hash under another coin's tag, before that coin's attempt.
    book.apply(seen(&other)).unwrap();
    assert_eq!(book.unaccounted(), Some(hash));
    book.apply(received(other)).unwrap();
    book.apply(sending(other)).unwrap();
    assert_eq!(book.unaccounted(), None);
    assert_eq!(book.attempted(&other), [hash]);
}

/// A payment hash is spoken for by the coin with an attempt at it under
/// way or paid on it, and free again once that attempt fails.
#[test]
fn a_payment_hash_is_spoken_for_until_its_attempt_fails() {
    let mut book = Book::open(
        None,
        Chain::Local,
        NetworkId::unbound(),
        None,
        "node",
        &WALLET,
    )
    .unwrap();
    let hash = [3; 32];
    let coins = [[2; 32], [4; 32]];
    for coin in coins {
        book.apply(Entry::Received {
            fee_cap_sats: 0,
            coin: hex::encode(coin),
            at: 20,
            amount: 100,
            network: LightningNetwork::Signet,
            withdrawal: Some(hex::encode(coin)),
            destination: None,
            refund: None,
            returned: None,
        })
        .unwrap();
    }
    let sending = |coin: Digest| Entry::Sending {
        coin: hex::encode(coin),
        at: 21,
        invoice: String::new(),
        hash: hex::encode(hash),
        node: "node".into(),
        fee_limit_sats: 0,
    };
    assert_eq!(book.payer(&hash), None);
    book.apply(sending(coins[0])).unwrap();
    assert_eq!(book.payer(&hash), Some(coins[0]));
    book.apply(Entry::Failed {
        coin: hex::encode(coins[0]),
        at: 22,
        reason: "no route".into(),
    })
    .unwrap();
    assert_eq!(book.payer(&hash), None);
    book.apply(sending(coins[1])).unwrap();
    book.apply(Entry::Paid {
        coin: hex::encode(coins[1]),
        at: 23,
        preimage: String::new(),
        fee_msat: 0,
    })
    .unwrap();
    assert_eq!(book.payer(&hash), Some(coins[1]));
}

/// A log refused for not reaching its wallet's checkpoint is left whole:
/// its torn last line, which may name the invoice and hash an operator
/// needs to settle it with LND, is not cut off.
#[test]
fn a_refused_log_keeps_its_torn_last_line() {
    let dir = std::env::temp_dir().join(format!("glass-lightning-refused-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(LOG_FILE);
    let header = format!(
        "{}\n",
        serde_json::to_string(&Entry::Format {
            version: LOG_FORMAT,
            node: "node".into(),
            wallet: Some(hex::encode(WALLET)),
        })
        .unwrap()
    );
    let sending = format!(
        "{}\n",
        serde_json::to_string(&Entry::Sending {
            coin: hex::encode([1; 32]),
            at: 1,
            invoice: "lnbc1".into(),
            hash: hex::encode([2; 32]),
            node: "node".into(),
            fee_limit_sats: 10,
        })
        .unwrap()
    );
    let saved_at = Checkpoint::default()
        .after(header.as_bytes())
        .after(sending.as_bytes());
    let torn = format!("{header}{}", sending.trim_end());
    std::fs::write(&path, &torn).unwrap();
    let refused = Book::open(
        Some(&path),
        Chain::Local,
        NetworkId::unbound(),
        Some(saved_at),
        "node",
        &WALLET,
    );
    assert!(refused.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), torn);
    // No log at all, where the wallet was saved at a point of one.
    std::fs::remove_file(&path).unwrap();
    assert!(
        Book::open(
            Some(&path),
            Chain::Local,
            NetworkId::unbound(),
            Some(saved_at),
            "node",
            &WALLET,
        )
        .is_err()
    );
    assert!(!path.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A torn last record is cut off, so the next append is a record of its
/// own and survives the next restart; a whole record that does not
/// parse, or a log of another format, refuses the log.
#[test]
fn a_torn_last_line_is_cut_off_and_any_other_refused() {
    let dir = std::env::temp_dir().join(format!("glass-lightning-log-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(LOG_FILE);
    let failed = |coin: &str| Entry::Failed {
        coin: coin.into(),
        at: 1,
        reason: "x".into(),
    };
    let open = || {
        Book::open(
            Some(&path),
            Chain::Local,
            NetworkId::unbound(),
            None,
            "node",
            &WALLET,
        )
    };
    let header = format!(
        "{}\n",
        serde_json::to_string(&Entry::Format {
            version: LOG_FORMAT,
            node: "node".into(),
            wallet: Some(hex::encode(WALLET)),
        })
        .unwrap()
    );
    let whole = serde_json::to_string(&failed("aa")).unwrap();
    std::fs::write(&path, format!("{header}{}", &whole[..whole.len() / 2])).unwrap();
    let mut book = open().unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        header,
        "the torn line is cut off"
    );
    // The next record is written on a line of its own. (It names no
    // coin, so it fails to apply in memory; its bytes are what is
    // checked here. The integration tests replay whole logs.)
    assert!(book.record(failed("bb")).is_err());
    drop(book);
    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        written,
        format!(
            "{header}{}\n",
            serde_json::to_string(&failed("bb")).unwrap()
        )
    );
    // A whole line that does not parse is refused, the last one too.
    std::fs::write(&path, format!("{header}garbage\n")).unwrap();
    assert!(open().is_err());
    std::fs::write(
        &path,
        format!("{header}garbage\n{{\"event\":\"unrefunded\""),
    )
    .unwrap();
    assert!(open().is_err());
    // A log of another format, or of none, is refused as it is: the
    // format before this one too, whose coins could be received twice.
    let other = header.replace(&LOG_FORMAT.to_string(), "0");
    std::fs::write(&path, &other).unwrap();
    assert!(open().err().unwrap().to_string().contains("format 0"));
    assert_eq!(LOG_FORMAT, 3);
    let previous = header.replace(&LOG_FORMAT.to_string(), "2");
    std::fs::write(&path, &previous).unwrap();
    assert!(
        open()
            .err()
            .unwrap()
            .to_string()
            .contains("format 2, not 3")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), previous);
    let earlier = format!("{}\n", serde_json::to_string(&failed("cc")).unwrap());
    std::fs::write(&path, &earlier).unwrap();
    assert!(open().err().unwrap().to_string().contains("earlier format"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), earlier);
    // A new log starts with its format, and when it was started.
    std::fs::remove_file(&path).unwrap();
    drop(open().unwrap());
    let first: Entry = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        first,
        Entry::Format {
            version: LOG_FORMAT,
            node: "node".into(),
            wallet: Some(hex::encode(WALLET)),
        }
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A log is bound to the Glass wallet whose coins it records, as to its LND
/// node: its first line names the wallet's account identity, and a log
/// naming another wallet, or none, is refused and left as it was.
#[test]
fn a_log_is_refused_with_another_wallet() {
    let dir = std::env::temp_dir().join(format!("glass-lightning-wallet-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(LOG_FILE);
    let open = |wallet: &Digest| {
        Book::open(
            Some(&path),
            Chain::Local,
            NetworkId::unbound(),
            None,
            "node",
            wallet,
        )
    };
    drop(open(&WALLET).unwrap());
    let written = std::fs::read_to_string(&path).unwrap();
    drop(open(&WALLET).unwrap());
    let other = [8; 32];
    let refused = open(&other).err().unwrap().to_string();
    assert!(
        refused.contains(&format!(
            "records the coins of Glass wallet {}, not {}",
            hex::encode(WALLET),
            hex::encode(other)
        )),
        "{refused}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
    // A header of this format naming no wallet.
    let unbound = format!(
        "{}\n",
        serde_json::to_string(&Entry::Format {
            version: LOG_FORMAT,
            node: "node".into(),
            wallet: None,
        })
        .unwrap()
    );
    let unnamed = format!("{{\"event\":\"format\",\"version\":{LOG_FORMAT},\"node\":\"node\"}}\n");
    for header in [unbound, unnamed] {
        std::fs::write(&path, &header).unwrap();
        let refused = open(&WALLET).err().unwrap().to_string();
        assert!(refused.contains("names no Glass wallet"), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), header);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// The standing request is checked, as a payer reads it, against the wallet
/// that takes its coins: it must carry that wallet's identity, on an
/// address it issued whose mailbox takes note-derived coins.
#[test]
fn the_standing_request_is_checked_against_the_wallet_that_takes_its_coins() {
    use glass_wallet::Wallet;
    let mut rng = rand::make_rng::<rand::rngs::StdRng>();
    let mut wallet = Wallet::generate(&mut rng);
    let mut other = Wallet::generate(&mut rng);
    let network = wallet.network();
    let check = |wallet: &Wallet, request: &PaymentRequest| {
        check_standing_request(wallet, &request.encode().unwrap(), Chain::Local, network)
            .map_err(|e| e.to_string())
    };
    // A request on `wallet`'s address `index`, carrying `identity`, signed
    // by that address's own key.
    let carrying = |wallet: &Wallet, index, identity| {
        PaymentRequest {
            identity: Some(identity),
            ..PaymentRequest::new(Chain::Local, network, wallet.opening_at(index), [1; 16])
        }
        .signed(&wallet.mailbox_key(index))
        .unwrap()
    };
    let plain = wallet
        .signed_request(Chain::Local, 0, None, None, None)
        .unwrap();
    assert!(check(&wallet, &plain).unwrap_err().contains("identity"));
    let not_opted_in = carrying(&wallet, 0, wallet.identity());
    assert!(
        check(&wallet, &not_opted_in)
            .unwrap_err()
            .contains("does not take note-derived coins")
    );
    wallet.accept_noted_at(0).unwrap();
    let unissued = carrying(&wallet, 5, wallet.identity());
    assert!(
        check(&wallet, &unissued)
            .unwrap_err()
            .contains("not on an address the service's wallet issued")
    );
    let another_identity = carrying(&wallet, 0, other.identity());
    assert!(
        check(&wallet, &another_identity)
            .unwrap_err()
            .contains("does not carry the service wallet's identity")
    );
    // Another wallet's request, good for that wallet, is not this one's.
    other.accept_noted_at(0).unwrap();
    let others = other
        .signed_noted_request(Chain::Local, 0, None, None, None)
        .unwrap();
    assert_eq!(check(&other, &others), Ok(()));
    assert!(check(&wallet, &others).is_err());
    let own = wallet
        .signed_noted_request(Chain::Local, 0, None, None, None)
        .unwrap();
    assert_eq!(check(&wallet, &own), Ok(()));
}

#[test]
fn lifetime_budget_reserves_fees_and_survives_day_changes_and_replay() {
    let dir = std::env::temp_dir().join(format!("scsv-ln-budget-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(LOG_FILE);
    let open = || {
        Book::open(
            Some(&path),
            Chain::Local,
            NetworkId::unbound(),
            None,
            "node",
            &WALLET,
        )
        .unwrap()
    };
    let mut book = open();
    for (id, at) in [(1, 86399), (2, 86400), (3, 86401)] {
        book.record(Entry::Received {
            fee_cap_sats: 10,
            coin: hex::encode([id; 32]),
            at,
            amount: 110,
            network: LightningNetwork::Bitcoin,
            withdrawal: Some(hex::encode([id; 32])),
            destination: None,
            refund: None,
            returned: (id == 3).then(|| "outside budget".into()),
        })
        .unwrap();
    }
    assert_eq!(book.reserved(), 220);
    drop(book);
    assert_eq!(open().reserved(), 220);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rehearsal_only_allows_the_approved_invoice() {
    let provider = glass_node::provider::Provider {
        network_id: "ab".repeat(32),
        budget_sats: 110,
        opens_at: "2026-12-17T08:00:00Z".into(),
        rehearsal_target: Some("42".repeat(32)),
    };
    let invoice = |hash: &str| Destination::Invoice {
        invoice: String::new(),
        payment_hash: hash.repeat(32),
        expires_at: 100,
    };
    assert!(provider_destination(&provider, Some(&invoice("42"))));
    assert!(!provider_destination(&provider, Some(&invoice("41"))));
    assert!(!provider_destination(
        &provider,
        Some(&Destination::Address {
            address: "test@example.com".into(),
            metadata_hash: "42".repeat(32)
        })
    ));
    assert!(!provider_destination(&provider, None));
}

fn provider_startup_config(dir: &Path, rehearsal: bool) -> Config {
    use glass_node::{config::LndSection, provider::Provider};

    let origin = if rehearsal {
        "https://rehearsal.example"
    } else {
        "https://wallet.shieldedcsv.com"
    };
    let mut file = Config {
        da: Some("bitcoin".into()),
        sequencing: Some("validator".into()),
        lightning: LightningSection {
            provider: Some(Provider {
                network_id: String::new(),
                budget_sats: 110,
                opens_at: "2026-12-25T08:00:00Z".into(),
                rehearsal_target: rehearsal.then(|| "42".repeat(32)),
            }),
            addr: Some("127.0.0.1:9575".into()),
            data_dir: Some(dir.join("payouts")),
            network: Some("bitcoin".into()),
            lnd: LndSection {
                endpoint: Some("https://127.0.0.1:8080".into()),
                // Missing credentials make an accidental call to LND fail locally.
                macaroon_file: Some(dir.join("unused.macaroon")),
                tls_cert: Some(dir.join("unused.pem")),
                ..LndSection::default()
            },
            ..LightningSection::default()
        },
        ..Config::default()
    };
    let mut validator = [0x74; glass_core::xmss::PUBLIC_KEY_LEN];
    *validator.last_mut().unwrap() = 0x75;
    file.validator.service_key = Some(hex::encode(validator));
    file.wallet.courier = Some(format!("{origin}/courier"));
    file.wallet.withdraw = Some(format!("{origin}/bridge"));
    file.wallet.archive = Some(format!("{origin}/archive"));
    file.bridge.opens = Some("2026-12-25".into());
    file.bridge.closes = rehearsal.then(|| "2026-12-25".into());
    file
}

async fn refused_before_lnd(file: &mut Config, expected: &str) {
    let network = NetworkArgs::default().network(file).unwrap();
    file.lightning.provider.as_mut().unwrap().network_id = network.id().to_string();
    let error = Payouts::open(network, file)
        .await
        .err()
        .expect("funded provider accepted an invalid proof configuration");
    let error = format!("{error:#}");
    assert!(error.contains(expected), "{error}");
    assert!(!error.contains("connecting the Lightning payout service"));
    assert!(!file.lightning.data_dir.as_ref().unwrap().exists());
}

#[tokio::test]
async fn funded_providers_require_morps_before_lnd_or_storage() {
    let dir =
        std::env::temp_dir().join(format!("glass-lightning-prover-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let invalid_keys = dir.join("invalid-keys.bin");
    std::fs::write(&invalid_keys, b"invalid key directory").unwrap();

    for rehearsal in [false, true] {
        let mut file = provider_startup_config(&dir, rehearsal);
        refused_before_lnd(&mut file, "require MORPS").await;
        // The file path alone must never authorize a Mock-backed provider.
        file.morps_keys = Some(invalid_keys.clone());
        refused_before_lnd(&mut file, "require MORPS").await;
    }

    let mut file = provider_startup_config(&dir, false);
    file.morps_key = Some("invalid".into());
    let error = NetworkArgs::default().network(&file).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("morps_key must be 32 bytes of hex")
    );
    file.morps_key = Some("ab".repeat(32));
    refused_before_lnd(&mut file, "needs its key directory").await;
    file.morps_keys = Some(dir.join("missing-keys.bin"));
    refused_before_lnd(&mut file, "reading the MORPS keys").await;
    file.morps_keys = Some(invalid_keys);
    let consensus = NetworkArgs::default().network(&file).unwrap().consensus;
    let decode_error = NetworkProver::new(&consensus, Some(b"invalid key directory"))
        .unwrap_err()
        .to_string();
    refused_before_lnd(&mut file, &decode_error).await;

    std::fs::remove_dir_all(dir).unwrap();
}
