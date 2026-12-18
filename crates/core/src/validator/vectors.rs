use std::path::PathBuf;

use secp256k1::{Message, SECP256K1, SecretKey};
use serde_json::{Value as Json, json};

use super::*;
use crate::{
    claim::{
        coin::Coin,
        sigil::{
            AccountStateCommitment, Receipt, ReceiptKey, Sigil, Signature, bundle_signing_message,
            decode_bundle, encode_bundle, receipt_message, sigil_digest,
        },
        withdrawal::{
            BridgeKey, WithdrawalOpening, acknowledgement_message, verify_acknowledgement,
            withdrawal_key,
        },
    },
    hash::Untagged,
    ledger::{LedgerConfig, LedgerRef, Pruned, batch::Batch},
    parameters::Sequencing,
    resource::{id::PrivateKey, value::Value},
    testing::{MemoryLeafStore, publisher_key},
};

const MARKER: &str = "71ac";
const NONCE: Digest = [0xa7; 32];
const ACCOUNT_KEY: Digest = [0x21; 32];
const CORE: AccountStateCommitment = AccountStateCommitment([0x32; 32]);
const FIRST_TAG: Tag = [0x41; 16];
const SECOND_TAG: Tag = [0x42; 16];
const PUBLISHER_BYTE: u8 = 0x44;
const VALIDATOR_BYTE: u8 = 0x45;
const VALIDATOR_LEAVES: std::ops::Range<u64> = 0..8;

fn signing_preimage(tag: u8, parts: &[&[u8]], digest: &[u8]) -> String {
    let mut preimage = vec![tag];
    for part in parts {
        preimage.extend_from_slice(part);
    }
    assert_eq!(hash(Untagged, &[&preimage]).as_slice(), digest);
    hex::encode(preimage)
}

fn config(sequencing: Sequencing, validator: xmss::PublicKey) -> LedgerConfig {
    LedgerConfig {
        consensus: Consensus::new(2, 4)
            .with_sequencing(sequencing)
            .with_nonce(NONCE),
        marker: MARKER,
        unbound_for_testing: false,
        publisher: Some(publisher_key(PUBLISHER_BYTE).public()),
        validator: Some(validator),
        ..LedgerConfig::new(4)
    }
}

fn vector_validator() -> ValidatorKey {
    let secret = xmss::SecretKey::sparse_for_testing(VALIDATOR_BYTE, VALIDATOR_LEAVES).unwrap();
    let duties = Duties::of(VALIDATOR_LEAVES).unwrap();
    ValidatorKey::new(
        secret,
        DutyStores {
            roots: Box::new(MemoryLeafStore::at(duties.roots.start)),
            blocks: Box::new(MemoryLeafStore::at(duties.blocks.start)),
            receipts: Box::new(MemoryLeafStore::at(duties.receipts.start)),
            checkpoints: Box::<crate::testing::MemoryCheckpoints>::default(),
        },
    )
    .unwrap()
}

fn account_sigils(anchor: &LedgerRef) -> (Sigil, Sigil, Sigil, Json) {
    let key = PrivateKey(SecretKey::from_slice(&ACCOUNT_KEY).unwrap());
    let first = key.sign_account_state(&CORE, anchor, FIRST_TAG);
    let second = key.sign_account_state(&CORE, anchor, SECOND_TAG);
    let bound = StateRoot::of(anchor);
    assert!(first.verify(&bound));
    assert!(second.verify(&bound));
    assert_eq!(
        Sigil::from_canonical_bytes(&first.canonical_bytes()),
        Some(first)
    );
    let message = hash(Untagged, &[&[0x06], &CORE.0, &bound.0, &first.t]);
    let alternate = Sigil {
        sig: Signature(SECP256K1.sign_schnorr_with_aux_rand(
            &Message::from_digest(message),
            &key.keypair(),
            &[1; 32],
        )),
        ..first
    };
    assert!(alternate.verify(&bound));
    assert_ne!(first.sig, alternate.sig);
    assert!(!first.verify(&StateRoot([99; 32])));
    let input = json!({
        "anchor_history_root": hex::encode(anchor.root),
        "anchor_count": anchor.n,
        "anchor_bound_root": hex::encode(bound.0),
        "first_sigil": hex::encode(first.canonical_bytes()),
        "first_sigil_digest": hex::encode(sigil_digest(&first.nullifier().0, &first.msg, anchor)),
        "first_sigil_signing_preimage": signing_preimage(0x06, &[&CORE.0, &bound.0, &first.t], &message),
        "first_sigil_signing_digest": hex::encode(message),
        "alternate_signature_sigil": hex::encode(alternate.canonical_bytes()),
        "second_sigil": hex::encode(second.canonical_bytes()),
    });
    (first, second, alternate, input)
}

fn l1_vectors(conf: LedgerConfig, validator: &ValidatorKey) -> Json {
    let mut ledger = Ledger::<Pruned>::new(conf);
    let publisher = publisher_key(PUBLISHER_BYTE);
    let publisher_public = publisher.public();
    let anchor = ledger.ledger_ref_at(1).unwrap();
    let (first, second, alternate, sigils) = account_sigils(&anchor);

    let receipt = Receipt::L1(publisher.receipt(&first));
    let receipt_bytes = receipt.to_bytes();
    let key = ReceiptKey::L1(publisher_public);
    assert_eq!(Receipt::from_bytes(&receipt_bytes), Some(receipt.clone()));
    assert!(key.verify(&first, &anchor, &receipt));
    assert!(!key.verify(&alternate, &anchor, &receipt));
    assert!(!key.verify(&second, &anchor, &receipt));
    let wrong_publisher = ReceiptKey::L1(publisher_key(PUBLISHER_BYTE + 1).public());
    assert!(!wrong_publisher.verify(&first, &anchor, &receipt));
    assert!(!ReceiptKey::Validator(validator.service_key()).verify(&first, &anchor, &receipt));
    assert!(key.verify(
        &alternate,
        &anchor,
        &Receipt::L1(publisher.receipt(&alternate))
    ));
    assert!(Receipt::from_bytes(&receipt_bytes[..63]).is_none());
    let receipt_digest = receipt_message(&publisher_public, &first);

    let bundle = publisher.sign(vec![second, first], &ledger);
    let wire = encode_bundle(&bundle);
    let decoded = decode_bundle(&wire).unwrap();
    assert_eq!(decoded, bundle);
    assert!(decoded.verify(&ledger));
    let mut wrong_response = decoded.clone();
    wrong_response.response[31] ^= 1;
    assert!(!wrong_response.verify(&ledger));
    let mut wrong_group = decoded.clone();
    wrong_group.sigils[0].t[0] ^= 1;
    assert!(!wrong_group.verify(&ledger));
    let digest = bundle_signing_message(&publisher_public, &decoded.sigils, &decoded.response);
    let groups = &wire[128..];
    assert_eq!(groups.len(), 9 + 2 * 112);
    assert_eq!(ledger.ingest_block(1, [&wire]).accepted, 2);

    json!({
        "network_id": hex::encode(ledger.network().0),
        "publisher_public_key": hex::encode(publisher_public.to_bytes()),
        "sigils": sigils,
        "receipt": {
            "signing_preimage": signing_preimage(0x07, &[&publisher_public.to_bytes(), &first.canonical_bytes()], receipt_digest.as_ref()),
            "signing_digest": hex::encode(receipt_digest.as_ref()),
            "wire": hex::encode(receipt_bytes),
        },
        "bundle": {
            "signing_preimage": signing_preimage(0x26, &[&publisher_public.to_bytes(), &decoded.response, groups], digest.as_ref()),
            "signing_digest": hex::encode(digest.as_ref()),
            "wire": hex::encode(wire),
            "bound_root_after_ingest": hex::encode(ledger.root().0),
        },
    })
}

fn validator_vectors(conf: LedgerConfig, validator: &ValidatorKey) -> Json {
    let key = validator.service_key();
    let other_key = xmss::PublicKey::from_bytes(&[99; xmss::PUBLIC_KEY_LEN]).unwrap();
    let service_id = key.service_id();
    let mut ledger = Ledger::<Pruned>::new(conf);
    let mut follower = Ledger::<Pruned>::new(conf);
    let network = ledger.network();
    let other_network = NetworkId([99; 32]);
    let anchor = ledger.ledger_ref_at(1).unwrap();
    let (first, second, alternate, sigils) = account_sigils(&anchor);
    let d = sigil_digest(&first.nullifier().0, &first.msg, &anchor);
    let tm = xmss::receipt_digest(&service_id, &d, &first.t);
    let sig = validator.receipt(&d, &first.t).unwrap();
    assert_eq!(sig, validator.receipt(&d, &first.t).unwrap());
    let receipt = Receipt::Validator(sig);
    let receipt_bytes = receipt.to_bytes();
    let receipt_key = ReceiptKey::Validator(key);
    assert_eq!(Receipt::from_bytes(&receipt_bytes), Some(receipt.clone()));
    for sigil in [first, alternate] {
        assert!(receipt_key.verify(&sigil, &anchor, &receipt));
    }
    assert!(!receipt_key.verify(&second, &anchor, &receipt));
    assert!(!receipt_key.verify(&first, &LedgerRef { n: 2, ..anchor }, &receipt));
    assert!(!receipt_key.verify(
        &first,
        &LedgerRef {
            root: [99; 32],
            ..anchor
        },
        &receipt
    ));
    assert!(!ReceiptKey::Validator(other_key).verify(&first, &anchor, &receipt));
    assert!(!ReceiptKey::L1(conf.publisher.unwrap()).verify(&first, &anchor, &receipt));
    assert!(Receipt::from_bytes(&receipt_bytes[..receipt_bytes.len() - 1]).is_none());
    let mut invalid_receipt = receipt_bytes.clone();
    invalid_receipt[4] ^= 1;
    assert!(!receipt_key.verify(
        &first,
        &anchor,
        &Receipt::from_bytes(&invalid_receipt).unwrap()
    ));

    let block = ledger
        .sequence_block(&[second, first], validator)
        .unwrap()
        .unwrap();
    let wire = Batch::encode_blocks(&[block], &ledger);
    let batch = Batch::decode(&wire).unwrap();
    assert_eq!(batch.encode(), wire);
    let carried = &batch.blocks[0];
    assert!(carried.signed_by(&key, &network));
    assert!(batch.verify_accounts(&follower));
    let groups = &wire[44..44 + 9 + 2 * 112];
    let body = block_body_digest(&carried.sigils);
    let bm = block_digest(&network, carried.ordinal, &carried.sigils, &carried.root);
    assert!(!carried.signed_by(&other_key, &network));
    assert!(!carried.signed_by(&key, &other_network));
    let mut altered = carried.clone();
    altered.ordinal += 1;
    assert!(!altered.signed_by(&key, &network));
    altered.ordinal = carried.ordinal;
    altered.root.0[0] ^= 1;
    assert!(!altered.signed_by(&key, &network));
    altered.root = carried.root;
    altered.sigils[0].t[0] ^= 1;
    assert!(!altered.signed_by(&key, &network));

    let mut wrong_aggregate = batch.clone();
    wrong_aggregate.response[31] ^= 1;
    assert!(wrong_aggregate.blocks[0].signed_by(&key, &network));
    assert!(!wrong_aggregate.verify_accounts(&follower));
    assert_eq!(
        follower
            .ingest_block(1, [wrong_aggregate.encode()])
            .accepted,
        0
    );
    assert_eq!(follower.root(), StateRoot::of(&anchor));
    assert_eq!(follower.ingest_block(2, [&wire]).root, ledger.root());

    let root = validator.attest(&ledger, &ledger.root()).unwrap();
    let after = ledger.ledger_ref_at(2).unwrap();
    assert_eq!(
        root.checked_root(&key, &network),
        Some(StateRoot::of(&after))
    );
    assert_eq!(root.checked_root(&key, &other_network), None);
    assert_eq!(root.checked_root(&other_key, &network), None);
    assert!(!xmss::verify(&key, &bm, &root.signature));
    let rm = root_digest(&network, &root.root);

    json!({
        "network_id": hex::encode(network.0),
        "validator_public_key": hex::encode(key.to_bytes()),
        "validator_service_id": hex::encode(service_id),
        "service_id_preimage": signing_preimage(0x3b, &[&key.to_bytes()], &service_id),
        "sigils": sigils,
        "receipt": {
            "signing_preimage": signing_preimage(0x33, &[&service_id, &d, &first.t], &tm),
            "signing_digest": hex::encode(tm),
            "wire": hex::encode(receipt_bytes),
        },
        "block": {
            "ordinal": carried.ordinal,
            "body_preimage": signing_preimage(0x2e, &[groups], &body),
            "body_digest": hex::encode(body),
            "signing_preimage": signing_preimage(0x13, &[&network.0, &carried.ordinal.to_le_bytes(), &body, &carried.root.0], &bm),
            "signing_digest": hex::encode(bm),
            "batch_wire": hex::encode(wire),
        },
        "root_attestation": {
            "history_root": hex::encode(after.root),
            "leaf_count": after.n,
            "bound_root": hex::encode(root.root.0),
            "signing_preimage": signing_preimage(0x2d, &[&network.0, &root.root.0], &rm),
            "signing_digest": hex::encode(rm),
            "signature": hex::encode(root.signature.to_bytes()),
        },
    })
}

fn bridge_vector() -> Json {
    let byte = 0x46;
    let bridge = BridgeKey::new(SecretKey::from_slice(&[byte; 32]).unwrap());
    let script = [0x51, 32].into_iter().chain([0x47; 32]).collect();
    let salt = [0x48; 32];
    let opening = WithdrawalOpening::Onchain { script, salt };
    let coin = Coin {
        seed: [0x49; 32],
        recipient: opening.commitment(),
        amount: Value(12_345),
        anchor: StateRoot::empty(),
    };
    let w = withdrawal_key(&coin);
    let message = acknowledgement_message(&bridge.public(), &w);
    let signature = bridge.acknowledge(&w);
    assert!(verify_acknowledgement(&bridge.public(), &w, &signature));
    assert!(!verify_acknowledgement(
        &bridge.public(),
        &[99; 32],
        &signature
    ));
    json!({
        "test_key": hex::encode([byte; 32]),
        "public_key": hex::encode(bridge.public().to_bytes()),
        "script": hex::encode(opening.onchain_script()),
        "salt": hex::encode(salt),
        "coin_seed": hex::encode(coin.seed),
        "amount_sats": coin.amount.0,
        "withdrawal_key": hex::encode(w),
        "signing_preimage": signing_preimage(0x10, &[&bridge.public().to_bytes(), &w], message.as_ref()),
        "signing_digest": hex::encode(message.as_ref()),
        "signature": hex::encode(signature.0.serialize()),
    })
}

#[test]
fn deployed_signing_vectors() {
    let validator = vector_validator();
    let l1 = config(Sequencing::L1, validator.service_key());
    let sequenced = config(Sequencing::Validator, validator.service_key());
    let vectors = json!({
        "description": "Public test inputs and hexadecimal wire bytes. Signing preimages include the protocol label before hash framing. The two networks use the current consensus version and distinct sequencing modes.",
        "inputs": {
            "account_private_key": hex::encode(ACCOUNT_KEY),
            "core": hex::encode(CORE.0),
            "tags": [hex::encode(FIRST_TAG), hex::encode(SECOND_TAG)],
            "alternate_schnorr_aux": hex::encode([1; 32]),
            "l1_publisher_private_key": hex::encode([PUBLISHER_BYTE; 32]),
            "validator_sparse_test_key_byte": hex::encode([VALIDATOR_BYTE]),
            "validator_sparse_active_leaves": [VALIDATOR_LEAVES.start, VALIDATOR_LEAVES.end],
            "network": {
                "consensus_version": l1.consensus.version,
                "max_anchor_age": l1.consensus.max_anchor_age,
                "uniqueness_window": l1.consensus.uniqueness_window,
                "marker": MARKER,
                "nonce": hex::encode(NONCE),
                "proof_system": "Mock",
            },
        },
        "l1_sequencing": l1_vectors(l1, &validator),
        "validator_sequencing": validator_vectors(sequenced, &validator),
        "bridge_acknowledgement": bridge_vector(),
    });
    let output = serde_json::to_string_pretty(&vectors).unwrap() + "\n";
    if let Some(path) = std::env::var_os("GLASS_VALIDATOR_VECTOR_OUTPUT") {
        std::fs::write(PathBuf::from(path), output).unwrap();
    } else {
        assert_eq!(
            output,
            include_str!("../../../../docs/spec/validator-vectors.json"),
            "signing vectors differ from the current builders"
        );
    }
}
