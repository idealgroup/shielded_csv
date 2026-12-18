//! A deterministic, public companion to docs/spec/ratchet-vectors.json.

use std::{fs, path::Path};

use secp256k1::SECP256K1;
use serde_json::{Value as Json, json};

use super::{
    AccountStateCommitment, Nullifier, Sigil, Signature, decode_bundle, encode_bundle,
    list::{EMPTY, Entry, link, segment, tag},
    sigil_digest, signing_message,
};
use crate::{
    account::AccountState,
    archive::Archive,
    claim::deposit::{self, GenesisDeposit},
    ledger::{LedgerConfig, LedgerRef, StateRoot, genesis_leaf},
    parameters::Consensus,
    relations::{
        AccountProver, Mock, RelationError,
        coin::SentCoin,
        landing::{Landing, next},
        prepare::{Form, PrepareStatement, Prepared},
        state_transition::{
            Account,
            deposit::DepositCoin,
            disprove::{Disproof, Fold, Own},
            exclude::Exclusion,
        },
    },
    resource::{
        id::{Address, ID, IDSeed},
        value::Value,
    },
    testing::{
        SEED, catch_up, chain_between, genesis_account_state_at, publisher_key, sigil_witness,
    },
};

const BLIND: u128 = 0x5eed;
const A: u32 = 4;
const B: u32 = 8;
const SENDER_SEED: u8 = 1;
const RECIPIENT_SEED: u8 = 2;
const PUBLISHER_SEED: u8 = 0x53;
const PROVER: Mock = Mock {
    uniqueness_window: B,
};

/// Credit the genesis deposit, send one coin and exclude through the
/// deposit block where the sender will anchor its sigil.
fn prepare_sender() -> (Archive, ID, Account, AccountState, LedgerRef) {
    let config = LedgerConfig {
        consensus: Consensus::new(A, B),
        unbound_for_testing: false,
        scan_start_height: Some(1),
        publisher: Some(publisher_key(PUBLISHER_SEED).public()),
        ..LedgerConfig::unbounded_retention(B)
    };
    let network = config.network();
    let genesis = LedgerRef::genesis_of(&network);
    let (id, record) = genesis_account_state_at(IDSeed([SENDER_SEED; 32]), genesis);
    let account = PROVER.genesis(record.clone(), BLIND, SEED).unwrap();
    let mut state = AccountState::new(record, vec![], vec![], vec![]).unwrap();
    let sender_blind = [SENDER_SEED; 32];
    let deposit = GenesisDeposit {
        recipient: Address::open(&state.record().identity, &sender_blind),
        amount: Value(20),
    };
    let mut archive = Archive::with_config(LedgerConfig {
        genesis_deposit: Some(deposit),
        ..config
    });
    archive.ingest_block(1, std::iter::empty::<Vec<u8>>());
    let (deposits, opening) = deposit.tree(&network);
    let coin = DepositCoin {
        ledger: genesis,
        deposits,
        coin: deposit.coin(&network),
        opening,
        inclusion: archive
            .ledger()
            .prove_nullifier_inclusion(&deposit::nullifier(&genesis))
            .unwrap(),
    };
    let anchor = coin.check().unwrap();
    let absence = state
        .receive_deposit(&coin.coin, &sender_blind, anchor)
        .unwrap();
    let account = PROVER
        .receive_deposit(
            account,
            state.record().clone(),
            &coin,
            sender_blind,
            &absence,
            &chain_between(&archive, &genesis, &anchor),
            BLIND,
            SEED,
        )
        .unwrap();

    let (_, recipient) = genesis_account_state_at(IDSeed([RECIPIENT_SEED; 32]), genesis);
    let pay_to = Address::open(&recipient.identity, &[RECIPIENT_SEED; 32]);
    let coins = state.send(&[(pay_to, Value(5))]).unwrap();
    let account = PROVER
        .send(account, state.record().clone(), &coins, BLIND, SEED)
        .unwrap();
    let (to, tiles, chain) = catch_up(
        &archive,
        Nullifier(state.record().nf_cur),
        &StateRoot::of(&genesis),
        &anchor,
        &StateRoot::of(&anchor),
    );
    assert_eq!(to, anchor);
    let exclusion = Exclusion::padded(to, chain, &tiles).unwrap();
    let head = exclusion
        .head(&state.record().nf_cur, state.record().q)
        .unwrap();
    state.exclude(to, head);
    let account = PROVER
        .exclude(account, state.record().clone(), &exclusion, SEED)
        .unwrap();
    (archive, id, account, state, anchor)
}

fn prepare_within(account: &Account, step: &Disproof, id: &ID, anchor: LedgerRef) -> Prepared {
    let mut claimed = account.state.clone();
    let (q, x, mode) = step.fold(&claimed, BLIND).unwrap();
    claimed.disprove(q, x, mode);
    let disproved = PROVER
        .disprove(account.clone(), claimed, step, SEED)
        .unwrap();
    PROVER
        .prepare(&disproved, &sigil_witness(id, anchor), SEED)
        .unwrap()
}

fn vectors() -> Json {
    let (mut archive, id, account, mut state, anchor) = prepare_sender();
    let network = archive.ledger().network();
    let genesis = LedgerRef::genesis_of(&network);
    let deposit = archive
        .ledger()
        .prove_nullifier_inclusion(&deposit::nullifier(&genesis))
        .unwrap();
    let publisher = publisher_key(PUBLISHER_SEED);
    let signing_key = id.genesis_privkey();
    let k = id.mac_key(0);
    let nf = account.state.nf_cur;
    let first = PROVER
        .prepare(&account, &sigil_witness(&id, anchor), SEED)
        .unwrap();
    let tag_for = |core| tag(&sigil_digest(&nf, &core, &anchor), &k);

    // All three candidates share an anchor and key. The two extreme cores
    // sort on either side of the sender's actual core within the group.
    let low = AccountStateCommitment([0; 32]);
    let core = AccountStateCommitment(state.record().core(BLIND));
    let high = AccountStateCommitment([0xff; 32]);
    assert!(low.0 < core.0 && core.0 < high.0);
    let mut invalid_tag = tag_for(low);
    invalid_tag[0] ^= 1;
    let bad = signing_key.sign_account_state(&low, &anchor, invalid_tag);
    let winner = signing_key.sign_account_state(&core, &anchor, tag_for(core));
    let later = signing_key.sign_account_state(&high, &anchor, tag_for(high));
    let signed_root = StateRoot::of(&anchor);
    assert!(bad.verify(&signed_root));
    let mut altered_tag = winner;
    altered_tag.t[0] ^= 1;
    assert!(!altered_tag.verify(&signed_root));
    let wrong_root = LedgerRef {
        root: [9; 32],
        ..anchor
    };
    assert!(!winner.verify(&StateRoot::of(&wrong_root)));
    let mut wrong_count = winner;
    wrong_count.anchor = genesis.n;
    assert!(!wrong_count.verify(&StateRoot::of(&genesis)));

    let message = signing_message(&core, &signed_root, &winner.t);
    let retry = Sigil {
        sig: Signature(SECP256K1.sign_schnorr_with_aux_rand(
            &message,
            &signing_key.keypair(),
            &[7; 32],
        )),
        ..winner
    };
    assert_ne!(retry.sig, winner.sig);
    assert!(retry.verify(&signed_root));
    let bundle = publisher.sign(vec![later, winner, bad], archive.ledger());
    let payload = encode_bundle(&bundle);
    assert_eq!(payload.len(), 473);
    assert!(decode_bundle(&payload[..payload.len() - 1]).is_none());
    let oversized_tag = [&payload[..], &[0; 16]].concat();
    assert!(decode_bundle(&oversized_tag).is_none());
    let retry_payload = encode_bundle(&publisher.sign(vec![retry], archive.ledger()));
    let outcome = archive.ingest_block(2, [&payload, &retry_payload]);
    assert_eq!((outcome.accepted, outcome.rejected), (3, 1));

    let ledger = archive.ledger();
    let n = ledger.history_leaf_count() - 1;
    let blocks = ledger.list_blocks(&winner.nullifier(), n, n).unwrap();
    let [block] = blocks.as_slice() else {
        panic!("one block of entries");
    };
    let expected_entries = [bad, winner, later].map(|sigil| Entry {
        d: sigil_digest(&nf, &sigil.msg, &anchor),
        t: sigil.t,
    });
    assert_eq!(block.entries, expected_entries);
    let block_segment = segment(&block.entries);
    let head = link(&EMPTY, &block_segment, n);
    let openings = block
        .entries
        .iter()
        .map(|entry| {
            let (inclusion, suffix) = ledger.landing(&winner.nullifier(), entry, n).unwrap();
            assert!(inclusion.verify(&outcome.root, &winner.nullifier()));
            assert_eq!(inclusion.record.head, head);
            (inclusion, suffix)
        })
        .collect::<Vec<_>>();
    let (inclusion, rest) = &openings[1];
    let prefix = archive
        .root_consistency_between(&signed_root, &outcome.root)
        .unwrap()
        .proof;
    let landing = Landing::new(inclusion.clone(), *rest, prefix);
    let not_next = RelationError::Violated(
        "landing's list head is not the sigil's segment over the excluded head",
    );
    assert_eq!(next(&first.statement, &landing, B), Err(not_next));

    let mut step = Disproof {
        k,
        own: Some(Own {
            sigil_anchor: anchor,
            rest: *rest,
        }),
        slots: vec![Fold {
            entry: Some(block.entries[0]),
            end: None,
        }],
    };
    let within = prepare_within(&account, &step, &id, anchor);
    assert!(
        matches!(within.statement, PrepareStatement::Sigil { entry, form: Form::Within, .. } if entry == block.entries[1])
    );
    assert_eq!(
        next(&within.statement, &landing, B),
        Ok(landing.published_at)
    );
    step.slots.clear();
    let omitted = prepare_within(&account, &step, &id, anchor);
    assert_eq!(next(&omitted.statement, &landing, B), Err(not_next));
    step.slots.push(Fold {
        entry: Some(block.entries[1]),
        end: None,
    });
    assert_eq!(
        step.fold(&account.state, BLIND),
        Err(RelationError::Violated("a disproved entry's tag is valid"))
    );

    let pending = state.record().pending_root();
    let sent = SentCoin {
        prepared: within.clone(),
        coin: state.sent_coins()[0],
        opening: state.sent_opening(0).unwrap(),
        landing: Some(landing.clone()),
    };
    assert_eq!(sent.check(&PROVER), Ok(landing.published_at));
    let finalised = state.record().clone();
    let current = (id.nullifier_digest(1), id.mac_commitment(1));
    state
        .ratchet(current, id.key_slot(2), landing.published_at)
        .unwrap();
    let claimed = state.record().clone();
    assert!(
        PROVER
            .ratchet(
                &first,
                finalised.clone(),
                BLIND,
                claimed.clone(),
                &landing,
                BLIND,
                SEED
            )
            .is_err()
    );
    let ratcheted = PROVER
        .ratchet(&within, finalised, BLIND, claimed, &landing, BLIND, SEED)
        .unwrap();
    assert!(ratcheted.verify(&PROVER));

    let candidates = [bad, winner, later].into_iter().zip(&block.entries).zip(&openings)
        .map(|((sigil, entry), (opening, suffix))| json!({
            "standalone": hex::encode(sigil.canonical_bytes()),
            "d": hex::encode(entry.d),
            "tag": hex::encode(entry.t),
            "mac_valid": entry.t == tag(&entry.d, &k),
            "signing_digest": hex::encode(signing_message(&sigil.msg, &signed_root, &sigil.t).as_ref()),
            "auth": hex::encode(entry.auth()),
            "sigil_leaf": hex::encode(opening.record.inclusion_leaf()),
            "rest": hex::encode(suffix),
        }))
        .collect::<Vec<_>>();
    json!({
        "description": "Public deterministic L1 history. Hex strings encode bytes.",
        "inputs": {
            "consensus_version": Consensus::new(A, B).version,
            "max_anchor_age": A,
            "uniqueness_window": B,
            "proof_system": "Mock",
            "sender_seed": hex::encode([SENDER_SEED; 32]),
            "recipient_seed": hex::encode([RECIPIENT_SEED; 32]),
            "publisher_test_key": hex::encode([PUBLISHER_SEED; 32]),
            "account_blind_le128": hex::encode(BLIND.to_le_bytes()),
            "genesis_deposit_sats": 20,
            "send_sats": 5,
        },
        "network_id": hex::encode(network.0),
        "genesis": {
            "leaf": hex::encode(genesis_leaf(&network)),
            "raw_root": hex::encode(genesis.root),
            "bound_root": hex::encode(StateRoot::of(&genesis).digest()),
        },
        "deposit_anchor": {
            "leaf_count": anchor.n,
            "raw_root": hex::encode(anchor.root),
            "bound_root": hex::encode(signed_root.digest()),
            "deposit_leaf": hex::encode(deposit.record.inclusion_leaf()),
            "window_root": hex::encode(deposit.block.smt_root),
        },
        "account": {
            "id": hex::encode(account.state.identity),
            "nullifier": hex::encode(nf),
            "core": hex::encode(core.0),
            "pending_root": hex::encode(pending.root),
            "pending_count": pending.n,
        },
        "candidates_in_accepted_order": candidates,
        "publication": {
            "bundle": hex::encode(payload),
            "duplicate_bundle": hex::encode(retry_payload),
            "accepted": outcome.accepted,
            "rejected": outcome.rejected,
            "ordinal": n,
            "leaf_count": landing.published_at.n,
            "raw_root": hex::encode(landing.published_at.root),
            "bound_root": hex::encode(outcome.root.digest()),
            "window_root": hex::encode(inclusion.block.smt_root),
            "sigil_root": hex::encode(inclusion.block.sigil_root),
            "history_leaf": hex::encode(inclusion.block.leaf()),
            "segment": hex::encode(block_segment),
            "head": hex::encode(head),
        },
        "ratchet": {
            "winner_index": 1,
            "first_prepare_digest": hex::encode(first.statement.digest()),
            "within_prepare_digest": hex::encode(within.statement.digest()),
            "omitted_entry_prepare_digest": hex::encode(omitted.statement.digest()),
            "finalisation_leaf": hex::encode(state.finalisations()[0].leaf()),
            "output_commitment": hex::encode(ratcheted.proof.commitment.0),
            "new_current_nullifier": hex::encode(ratcheted.state.nf_cur),
            "new_current_mac_commitment": hex::encode(ratcheted.state.c_cur),
            "new_next_key_slot": hex::encode(ratcheted.state.next_slot),
        },
    })
}

#[test]
fn deployed_ratchet_vectors() {
    let actual = vectors();
    if let Some(output) = std::env::var_os("GLASS_RATCHET_VECTOR_OUTPUT") {
        fs::write(
            output,
            format!("{}\n", serde_json::to_string_pretty(&actual).unwrap()),
        )
        .unwrap();
    } else {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/spec/ratchet-vectors.json");
        let expected: Json = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(
            expected, actual,
            "Ratchet vectors differ from the actual builders"
        );
    }
}
