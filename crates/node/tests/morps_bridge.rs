//! A validator-sequenced follower decides and recovers real MORPS withdrawals.

use std::{fs, path::Path, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::StatusCode,
};
use glass_core::{
    account::AccountState,
    claim::{
        coin::{CoinHandoff, PendingCoin},
        deposit::{self, GenesisDeposit},
        sigil::{AccountStateCommitment, Nullifier, Receipt, ReceiptKey, list::tag, sigil_digest},
        withdrawal::{
            BridgeKey, WithdrawalClaim, WithdrawalOpening, WithdrawalPolicy, WithdrawalWindow,
        },
    },
    ledger::{Archival, Ledger, LedgerConfig, LedgerRef, Pruned, StateRoot, batch::Batch, share},
    parameters::{Consensus, ProofSystem, Sequencing},
    relations::{
        AccountProver, Mock,
        coin::SentCoin,
        landing::Landing,
        prepare::{PrepareProof, PrepareStatement, PrepareWitness, Prepared},
        state_transition::{deposit::DepositCoin, exclude::Exclusion},
    },
    resource::{
        id::{Address, IDSeed},
        value::Value,
    },
    testing::{SEED, catch_up, chain_between, genesis_account_state_at, test_validator},
    validator::ValidatorKey,
    vrpc::{Vrpc, VrpcConfig},
    wire,
};
use glass_morps::network::{Kind, NetworkProver};
use glass_node::{
    bridge::{self, Bridge, BridgeConfig, ClaimLogOfAnotherVerifier, ClaimState, LOG_FILE},
    provider::Provider,
    publications::{PublicationIndex, PublishedBlock, PublishedTx},
};
use hyper::{Request, service::Service};
use hyper_util::service::TowerToHyperService;
use tokio::sync::Mutex;

type Claim = WithdrawalClaim<NetworkProver>;

const BLIND: u128 = 0x5eed;
const ADDRESS_SEED: [u8; 32] = [1; 32];

fn opening(byte: u8) -> WithdrawalOpening {
    let mut script = vec![0, 20];
    script.extend([byte; 20]);
    WithdrawalOpening::Onchain {
        script,
        salt: [byte; 32],
    }
}

fn prepare_claims(
    ledger: &Ledger<Archival>,
    deposit: GenesisDeposit,
    prover: &NetworkProver,
    validator: &ValidatorKey,
) -> [Claim; 2] {
    let network = ledger.network();
    let genesis = LedgerRef::genesis_of(&network);
    let (id, record) = genesis_account_state_at(IDSeed(SEED), genesis);
    let mut account = prover.genesis(record.clone(), BLIND, SEED).unwrap();
    let mut state = AccountState::new(record, Vec::new(), Vec::new(), Vec::new()).unwrap();
    let (deposits, opening_proof) = deposit.tree(&network);
    let deposit = DepositCoin {
        ledger: genesis,
        deposits,
        coin: deposit.coin(&network),
        opening: opening_proof,
        inclusion: ledger
            .prove_nullifier_inclusion(&deposit::nullifier(&genesis))
            .unwrap(),
    };
    let anchor = deposit.check().unwrap();
    let absence = state
        .receive_deposit(&deposit.coin, &ADDRESS_SEED, anchor)
        .unwrap();
    account = prover
        .receive_deposit(
            account,
            state.record().clone(),
            &deposit,
            ADDRESS_SEED,
            &absence,
            &chain_between(ledger, &genesis, &anchor),
            SEED,
        )
        .unwrap();

    let openings = [opening(3), opening(4)];
    let sends = openings
        .clone()
        .map(|opening| (opening.commitment(), Value(1_000)));
    let coins = state.send(&sends).unwrap();
    account = prover
        .send(account, state.record().clone(), &coins, SEED)
        .unwrap();
    let nf = state.record().nf_cur;
    let (end, tiles, chain) = catch_up(
        ledger,
        Nullifier(nf),
        &StateRoot::of(&state.record().anchor),
        &anchor,
        &StateRoot::of(&anchor),
    );
    let exclusion = Exclusion::padded(end, chain, &tiles).unwrap();
    state.exclude(end, exclusion.head(&nf, state.record().q).unwrap());
    account = prover
        .exclude(account, state.record().clone(), &exclusion, SEED)
        .unwrap();
    let k = id.mac_key(0);
    let prepared = prover
        .prepare(
            &account,
            &PrepareWitness::Sigil {
                sigil_anchor: anchor,
                k,
            },
            SEED,
        )
        .unwrap();
    let core = AccountStateCommitment(state.record().core(BLIND));
    let digest = sigil_digest(&nf, &core, &anchor);
    let t = tag(&digest, &k);
    let sigil = id.genesis_privkey().sign_account_state(&core, &anchor, t);
    let receipt = Receipt::Validator(validator.receipt(&digest, &t).unwrap());

    std::array::from_fn(|slot| Claim {
        opening: openings[slot].clone(),
        handoff: CoinHandoff::Pending(Box::new(PendingCoin {
            coin: SentCoin {
                prepared: prepared.clone(),
                coin: coins[slot],
                opening: state.sent_opening(slot as u64).unwrap(),
                landing: None,
            },
            sigil,
            receipt: receipt.clone(),
        })),
    })
}

fn validate_provider(ledger: &LedgerConfig, prover: &NetworkProver) {
    let consensus = ledger.consensus;
    let mut other_family = match consensus.proof_system {
        ProofSystem::Morps(family) => family,
        ProofSystem::Mock => unreachable!(),
    };
    other_family[0] ^= 1;
    let mismatches = [
        consensus.with_proof_system(ProofSystem::Morps(other_family)),
        consensus.with_proof_system(ProofSystem::Mock),
        Consensus {
            uniqueness_window: consensus.uniqueness_window + 1,
            ..consensus
        },
    ];
    let day = "2026-12-25";
    let id = ledger.network().to_string();
    let mock = NetworkProver::Mock(Mock {
        uniqueness_window: consensus.uniqueness_window,
    });
    for (origin, target) in [
        ("https://wallet.shieldedcsv.com", None),
        (
            "https://rehearsal.test",
            Some(hex::encode(opening(3).onchain_script())),
        ),
    ] {
        let window = WithdrawalWindow::parse(Some(day), target.as_ref().map(|_| day)).unwrap();
        let policy = Provider {
            network_id: id.clone(),
            budget_sats: 2_000,
            opens_at: format!("{day}T08:00:00Z"),
            rehearsal_target: target,
        };
        policy
            .validate(&id, window, 2_000, origin, &consensus, prover)
            .unwrap();
        assert!(
            policy
                .validate(&id, window, 2_000, origin, &consensus, &mock)
                .is_err()
        );
        for mismatch in &mismatches {
            assert!(
                policy
                    .validate(&id, window, 2_000, origin, mismatch, prover)
                    .is_err()
            );
        }
    }
}

fn corrupt(prepared: &mut Prepared<NetworkProver>) {
    let Kind::Morps(proof) = &mut prepared.proof else {
        panic!("expected a MORPS proof")
    };
    proof.0[0] ^= 1;
}

fn pending_mut(claim: &mut Claim) -> &mut PendingCoin<NetworkProver> {
    let CoinHandoff::Pending(handoff) = &mut claim.handoff else {
        panic!("expected a pending handoff")
    };
    handoff
}

async fn post_claim(router: &Router, claim: &Claim) -> (StatusCode, String) {
    let request = Request::post("/claims")
        .body(Body::from(wire::encode(claim)))
        .unwrap();
    let response = TowerToHyperService::new(router.clone())
        .call(request)
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 4096).await.unwrap();
    (parts.status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn alter_log(dir: &Path, original: &str, mut alter: impl FnMut(&mut serde_json::Value)) -> String {
    let mut log = String::new();
    for line in original.lines() {
        let mut entry = serde_json::from_str(line).unwrap();
        alter(&mut entry);
        log.push_str(&entry.to_string());
        log.push('\n');
    }
    assert_ne!(log, original);
    fs::write(dir.join(LOG_FILE), &log).unwrap();
    log
}

#[tokio::test]
async fn follower_decides_and_recovers_morps_withdrawals() {
    let (keys, family) = glass_morps::keygen().unwrap();
    let consensus = Consensus::DEFAULT
        .with_sequencing(Sequencing::Validator)
        .with_proof_system(ProofSystem::Morps(family));
    assert!(NetworkProver::new(&consensus, None).is_err());
    let prover = NetworkProver::new(&consensus, Some(&keys)).unwrap();
    let validator = test_validator();
    let mut ledger_config = LedgerConfig {
        consensus,
        marker: "5c05",
        unbound_for_testing: false,
        validator: Some(validator.service_key()),
        scan_start_height: Some(1),
        ..LedgerConfig::new(consensus.uniqueness_window)
    };
    let genesis = LedgerRef::genesis_of(&ledger_config.network());
    let (_, record) = genesis_account_state_at(IDSeed(SEED), genesis);
    let deposit = GenesisDeposit {
        recipient: Address::open(&record.identity, &ADDRESS_SEED),
        amount: Value(2_000),
    };
    ledger_config.genesis_deposit = Some(deposit);
    validate_provider(&ledger_config, &prover);
    let mut source = Ledger::<Archival>::new(ledger_config);
    let [pending_claim, mut completed_claim] =
        prepare_claims(&source, deposit, &prover, &validator);
    let CoinHandoff::Pending(pending) = &pending_claim.handoff else {
        unreachable!()
    };

    let follower = Arc::new(Mutex::new(Vrpc::with_ledger(
        VrpcConfig {
            uniqueness_window: consensus.uniqueness_window,
            max_anchor_age: consensus.max_anchor_age,
            retention: consensus.uniqueness_window,
        },
        share(Ledger::<Pruned>::new(ledger_config)),
    )));
    let index = PublicationIndex::default();
    let config = BridgeConfig {
        key: BridgeKey::new(secp256k1::SecretKey::from_slice(&[3; 32]).unwrap()),
        receipt_key: ReceiptKey::Validator(validator.service_key()),
        depth: 1,
        policy: WithdrawalPolicy::default(),
        lightning: "http://127.0.0.1:8160".into(),
    };
    let dir =
        std::env::temp_dir().join(format!("glass-morps-bridge-{:016x}", rand::random::<u64>()));
    let open = || {
        Bridge::open_with_prover(
            config.clone(),
            prover.clone(),
            follower.clone(),
            index.clone(),
            Some(&dir),
        )
    };
    let bridge = Arc::new(open().await.unwrap());
    let router = bridge::router(bridge.clone());

    let mut invalid = pending_claim.clone();
    corrupt(&mut pending_mut(&mut invalid).coin.prepared);
    assert_eq!(
        post_claim(&router, &invalid).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let prepared = &mut pending_mut(&mut invalid).coin.prepared;
    prepared.proof = Kind::Mock(PrepareProof(prepared.statement.digest()));
    assert!(
        NetworkProver::Mock(Mock {
            uniqueness_window: consensus.uniqueness_window
        })
        .verify_prepared(prepared)
    );
    assert_eq!(
        post_claim(&router, &invalid).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let mut wrong_statement = pending_claim.clone();
    let handoff = pending_mut(&mut wrong_statement);
    let PrepareStatement::Sigil { entry, .. } = &mut handoff.coin.prepared.statement else {
        unreachable!()
    };
    entry.t[0] ^= 1;
    assert!(handoff.names_its_sigil());
    assert_eq!(
        post_claim(&router, &wrong_statement).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let mut wrong_window = pending_claim.clone();
    pending_mut(&mut wrong_window)
        .coin
        .prepared
        .uniqueness_window += 1;
    assert_eq!(
        post_claim(&router, &wrong_window).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let mut wrong_receipt = pending_claim.clone();
    let handoff = pending_mut(&mut wrong_receipt);
    handoff.receipt = Receipt::Validator(validator.receipt(&[0x5d; 32], &handoff.sigil.t).unwrap());
    assert_eq!(
        post_claim(&router, &wrong_receipt).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    assert!(bridge.records().is_empty());
    let response = post_claim(&router, &pending_claim).await;
    assert_eq!(response.0, StatusCode::CREATED, "{}", response.1);
    let pending_log = fs::read_to_string(dir.join(LOG_FILE)).unwrap();

    let published = source
        .sequence_block(&[pending.sigil], &validator)
        .unwrap()
        .unwrap();
    let hash = [2; 32];
    let landing = {
        let mut follower = follower.lock().await;
        let batch = Batch::encode_blocks(std::slice::from_ref(&published), &source);
        assert_eq!(follower.commit_block(2, hash, [batch]).unwrap().accepted, 1);
        let PrepareStatement::Sigil {
            excluded, entry, ..
        } = pending.coin.prepared.statement
        else {
            unreachable!()
        };
        let after = StateRoot::of(&excluded.anchor);
        let landed = follower.landing(pending.nullifier(), entry, after).unwrap();
        let prefix = follower
            .root_consistency_between(&after, &landed.root)
            .unwrap()
            .proof;
        Landing::new(landed.inclusion, landed.rest, prefix)
    };
    index
        .record(PublishedBlock {
            ordinal: Some(published.ordinal),
            height: 2,
            block_hash: hex::encode(hash),
            root: hex::encode(published.root.digest()),
            complete: true,
            txs: vec![PublishedTx {
                txid: hex::encode([3; 32]),
                nullifiers: vec![pending.nullifier().to_string()],
            }],
            median_time: None,
        })
        .unwrap();
    let CoinHandoff::Pending(handoff) = completed_claim.handoff else {
        unreachable!()
    };
    completed_claim.handoff =
        CoinHandoff::Coin(Box::new(handoff.complete(landing, &prover).unwrap()));
    let response = post_claim(&router, &completed_claim).await;
    assert_eq!(response.0, StatusCode::CREATED, "{}", response.1);
    assert_eq!(
        bridge.settle().await.unwrap().recorded,
        [pending_claim.key(), completed_claim.key()]
    );

    let held = bridge.record(&pending_claim.key()).unwrap();
    assert!(matches!(held.state, ClaimState::Recorded { .. }));
    drop(router);
    drop(bridge);

    let original = fs::read_to_string(dir.join(LOG_FILE)).unwrap();
    let restarted = open().await.unwrap();
    let retry = restarted.submit(pending_claim.clone()).await.unwrap();
    assert!(!retry.new);
    assert_eq!(retry.acknowledgement, held.acknowledgement);
    assert_eq!(retry.state, held.state);
    assert_eq!(restarted.payouts().len(), 2);
    assert_eq!(fs::read_to_string(dir.join(LOG_FILE)).unwrap(), original);
    drop(restarted);

    for field in ["claim", "completed", "key", "opening"] {
        let log = if field == "completed" {
            &original
        } else {
            &pending_log
        };
        let changed = alter_log(&dir, log, |entry| {
            let event = entry["event"].as_str().unwrap();
            if event == "settled" && field == "completed" {
                if let Some(proof) = entry["completed"].as_str() {
                    let mut proof: SentCoin<NetworkProver> = proof.parse().unwrap();
                    corrupt(&mut proof.prepared);
                    entry["completed"] = proof.to_string().into();
                }
            } else if event == "claimed" && entry["key"] == hex::encode(pending_claim.key()) {
                let mut claim = pending_claim.clone();
                match field {
                    "claim" => {
                        corrupt(&mut pending_mut(&mut claim).coin.prepared);
                        entry["claim"] = claim.to_string().into();
                    }
                    "key" => entry["key"] = hex::encode([0; 32]).into(),
                    "opening" => {
                        claim.opening = opening(5);
                        entry["claim"] = claim.to_string().into();
                    }
                    _ => {}
                }
            }
        });
        let error = open().await.err().expect("corrupted claim log opened");
        assert!(
            error
                .get_ref()
                .is_some_and(|inner| inner.is::<ClaimLogOfAnotherVerifier>()),
            "{field}: {error}"
        );
        assert_eq!(fs::read_to_string(dir.join(LOG_FILE)).unwrap(), changed);
    }
    fs::remove_dir_all(dir).unwrap();
}
