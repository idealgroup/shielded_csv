//! Bitcoin publisher using Taproot commit-reveal inscriptions.
//!
//! Data is embedded in a Taproot script-path spend using the
//! `OP_FALSE OP_IF <data chunks> OP_ENDIF` pattern. A two-transaction
//! protocol is used:
//!
//! 1. **Commit** – pays to a Taproot output whose script tree contains the
//!    data.
//! 2. **Reveal** – spends the commit output via the script path, making the
//!    data visible on-chain.
//!
//! The reveal transaction's `nSequence` is mined until its txid starts with
//! a configurable marker prefix, enabling efficient on-chain indexing.

use ::bitcoin::{
    absolute::LockTime,
    blockdata::{opcodes, script},
    hashes::Hash,
    key::TapTweak,
    locktime::absolute::Height,
    script::PushBytesBuf,
    secp256k1::{self, SECP256K1, SecretKey, XOnlyPublicKey},
    sighash::{Prevouts, SighashCache},
    taproot::{LeafVersion, TaprootBuilder, TaprootSpendInfo},
    transaction::Version,
    Address, Amount, Network, OutPoint, Script, ScriptBuf, Sequence, TapLeafHash,
    TapSighashType, Transaction, TxIn, TxOut, Txid, Weight, Witness,
};
use esplora_client::{r#async::DefaultSleeper, AsyncClient, Builder as EsploraBuilder};
use super::{PublicationId, Publisher};

/// Maximum bytes per script push (consensus limit).
const MAX_CHUNK_SIZE: usize = 520;

/// How many nonce values to try when mining the reveal txid prefix.
/// Calibrated to stay under ~30 s on a modern CPU at ~10–20 µs per
/// signing iteration. For the typical 2-byte marker prefix (expected
/// 65k attempts), this gives a per-publish failure rate of ~2.3e-7.
const MAX_MINING_ATTEMPTS: u32 = 1_000_000;

/// Seconds to wait between broadcasting commit and reveal.
const PROPAGATION_WAIT_SECS: u64 = 5;

/// Minimum satoshis required across publisher UTXOs.
const MIN_INSCRIPTION_AMOUNT: u64 = 800;

/// Maximum payload size we'll accept. The reveal tx must stay under
/// `MAX_STANDARD_TX_WEIGHT = 400_000` WU or relays will reject it; this
/// leaves comfortable headroom for envelope overhead.
const MAX_DATA_LEN: usize = 360_000;

/// Witness weight for a single Taproot key-path spend input:
///   1 (stack count varint) + 1 (sig len varint) + 64 (Schnorr sig) = 66
const COMMIT_WITNESS_WEIGHT: Weight = Weight::from_wu(66);

/// Fixed witness-weight contribution of a Taproot single-leaf script-path
/// spend: stack count + Schnorr signature + control block. Excludes the
/// reveal script itself, which is payload-dependent and added at fee time.
///   1 (stack count varint) + 1 (sig len) + 64 (sig) + 1 (cb len) + 33 (cb) = 100
const REVEAL_FIXED_WITNESS_WEIGHT: Weight = Weight::from_wu(100);

/// Identifies a commit-reveal inscription by its two transaction ids.
#[derive(Clone, Debug)]
pub struct InscriptionId {
    pub commit_txid: Txid,
    pub reveal_txid: Txid,
}

impl PublicationId for InscriptionId {}

impl core::fmt::Display for InscriptionId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}/{}", self.commit_txid, self.reveal_txid)
    }
}

/// Configuration for the Bitcoin publisher.
#[derive(Clone, Debug)]
pub struct BitcoinPublisher {
    /// Secret key used to sign transactions.
    secret_key: SecretKey,
    /// Esplora API base URL.
    esplora_url: String,
    /// Bitcoin network (mainnet / testnet / signet / regtest).
    network: Network,
    /// Decoded prefix that reveal txids must start with. Empty disables
    /// nSequence mining.
    marker_prefix: Vec<u8>,
}

impl BitcoinPublisher {
    /// `marker_prefix` is hex-encoded; empty disables mining. The Esplora
    /// URL must use `https://` (or `http://` for `Network::Regtest`).
    /// Returns [`BitcoinPublishError::InvalidMarkerPrefix`] if the prefix
    /// is not valid hex, or [`BitcoinPublishError::InsecureEsploraUrl`]
    /// if the URL scheme is plaintext on a non-regtest network.
    pub fn new(
        secret_key: SecretKey,
        esplora_url: String,
        network: Network,
        marker_prefix: &str,
    ) -> Result<Self, BitcoinPublishError> {
        let scheme = esplora_url
            .split_once("://")
            .map(|(s, _)| s.to_ascii_lowercase());
        match scheme.as_deref() {
            Some("https") => {}
            Some("http") if network == Network::Regtest => {}
            _ => return Err(BitcoinPublishError::InsecureEsploraUrl),
        }

        let marker_prefix = hex::decode(marker_prefix)
            .map_err(BitcoinPublishError::InvalidMarkerPrefix)?;
        Ok(Self {
            secret_key,
            esplora_url,
            network,
            marker_prefix,
        })
    }

    /// Derive the publisher's P2TR address from the configured key.
    /// This is where funds need to land for the publisher to be able to
    /// publish.
    pub fn address(&self) -> Address {
        let kp = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let (xonly, _) = XOnlyPublicKey::from_keypair(&kp);
        Address::p2tr(SECP256K1, xonly, None, self.network)
    }

    fn esplora_client(&self) -> AsyncClient<DefaultSleeper> {
        EsploraBuilder::new(&self.esplora_url)
            .build_async()
            .expect("failed to build esplora client")
    }

    /// Fetch unspent outputs for the publisher address.
    ///
    /// Returns up to 500 UTXOs (Esplora's per-call cap).
    async fn fetch_utxo_outpoints(&self) -> Result<Vec<(OutPoint, u64)>, BitcoinPublishError> {
        let utxos = self
            .esplora_client()
            .get_address_utxos(&self.address())
            .await
            .map_err(BitcoinPublishError::Esplora)?;

        Ok(utxos
            .into_iter()
            .map(|u| (OutPoint::new(u.txid, u.vout), u.value.to_sat()))
            .collect())
    }

    fn build_inscription_txs(
        &self,
        data: &[u8],
        utxos: Vec<(OutPoint, u64)>,
    ) -> Result<(Transaction, Transaction), BitcoinPublishError> {
        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let (xonly, _) = XOnlyPublicKey::from_keypair(&keypair);

        let reveal_script = build_reveal_script(xonly, data);
        let taproot_info = TaprootBuilder::new()
            .add_leaf(0, reveal_script.clone())
            .unwrap()
            .finalize(SECP256K1, xonly)
            .unwrap();
        let commit_address = Address::p2tr_tweaked(taproot_info.output_key(), self.network);

        let commit_tx = self.build_commit_tx(&keypair, &utxos, &commit_address)?;
        let reveal_tx =
            self.build_reveal_tx(&keypair, &commit_tx, &taproot_info, &reveal_script)?;

        Ok((commit_tx, reveal_tx))
    }

    /// Build and sign the commit transaction. Spends `utxos` (key-path spend
    /// from the publisher's P2TR address) into a single output paying the
    /// taproot commitment address.
    fn build_commit_tx(
        &self,
        keypair: &secp256k1::Keypair,
        utxos: &[(OutPoint, u64)],
        commit_address: &Address,
    ) -> Result<Transaction, BitcoinPublishError> {
        let publisher_address = self.address();
        let total_sats = utxos
            .iter()
            .try_fold(0u64, |acc, (_, s)| acc.checked_add(*s))
            .ok_or(BitcoinPublishError::InsufficientFunds)?;

        let mut tx = Transaction {
            version: Version(1),
            lock_time: LockTime::Blocks(Height::ZERO),
            input: utxos
                .iter()
                .map(|(op, _)| TxIn {
                    previous_output: *op,
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                })
                .collect(),
            output: vec![TxOut {
                value: Amount::ZERO,
                script_pubkey: commit_address.script_pubkey(),
            }],
        };

        let fee = min_fee(&tx, Some(COMMIT_WITNESS_WEIGHT));
        let output_value = total_sats
            .checked_sub(fee)
            .ok_or(BitcoinPublishError::InsufficientFunds)?;
        tx.output[0].value = Amount::from_sat(output_value);

        let prev_outs: Vec<TxOut> = utxos
            .iter()
            .map(|(_, sats)| TxOut {
                value: Amount::from_sat(*sats),
                script_pubkey: publisher_address.script_pubkey(),
            })
            .collect();

        for idx in 0..utxos.len() {
            taproot_key_spend_sign(&mut tx, idx, &prev_outs, keypair);
        }

        Ok(tx)
    }

    /// Build and sign the reveal transaction. Spends the commit output via
    /// the script path (which exposes the embedded data on-chain). If
    /// `marker_prefix` is set, the reveal's `nSequence` is mined until its
    /// txid starts with that prefix.
    fn build_reveal_tx(
        &self,
        keypair: &secp256k1::Keypair,
        commit_tx: &Transaction,
        taproot_info: &TaprootSpendInfo,
        reveal_script: &Script,
    ) -> Result<Transaction, BitcoinPublishError> {
        let publisher_address = self.address();
        let commit_value = commit_tx.output[0].value.to_sat();

        let mut tx = Transaction {
            version: Version(1),
            lock_time: LockTime::from_consensus(0),
            input: vec![TxIn {
                previous_output: OutPoint::new(commit_tx.compute_txid(), 0),
                script_sig: ScriptBuf::new(),
                witness: Witness::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            }],
            output: vec![TxOut {
                value: Amount::ZERO,
                script_pubkey: publisher_address.script_pubkey(),
            }],
        };

        // The reveal script is a witness item; its bytes (plus a 1- or 3-byte
        // length prefix) contribute to witness weight at 1 WU per byte.
        let script_len = reveal_script.len() as u64;
        let script_len_prefix = if script_len < 253 { 1 } else { 3 };
        let witness_weight =
            REVEAL_FIXED_WITNESS_WEIGHT + Weight::from_wu(script_len_prefix + script_len);
        let fee = min_fee(&tx, Some(witness_weight));
        let output_value = commit_value
            .checked_sub(fee)
            .ok_or(BitcoinPublishError::InsufficientFunds)?;
        tx.output[0].value = Amount::from_sat(output_value);

        let control_block = taproot_info
            .control_block(&(reveal_script.to_owned(), LeafVersion::TapScript))
            .unwrap()
            .serialize();
        let leaf_hash = TapLeafHash::from_script(reveal_script, LeafVersion::TapScript);
        let script_bytes = reveal_script.to_bytes();
        let commit_output = &commit_tx.output[0];

        let matched = mine_nsequence(&mut tx, &self.marker_prefix, MAX_MINING_ATTEMPTS, |tx| {
            taproot_script_spend_sign(
                tx,
                commit_output,
                leaf_hash,
                &script_bytes,
                &control_block,
                keypair,
            );
        });
        if !matched {
            return Err(BitcoinPublishError::MarkerNotFound);
        }

        Ok(tx)
    }

    async fn broadcast(
        &self,
        commit_tx: &Transaction,
        reveal_tx: &Transaction,
    ) -> Result<InscriptionId, BitcoinPublishError> {
        let client = self.esplora_client();

        client
            .broadcast(commit_tx)
            .await
            .map_err(BitcoinPublishError::Esplora)?;

        tokio::time::sleep(std::time::Duration::from_secs(PROPAGATION_WAIT_SECS)).await;

        client
            .broadcast(reveal_tx)
            .await
            .map_err(BitcoinPublishError::Esplora)?;

        Ok(InscriptionId {
            commit_txid: commit_tx.compute_txid(),
            reveal_txid: reveal_tx.compute_txid(),
        })
    }
}

impl Publisher for BitcoinPublisher {
    type Id = InscriptionId;
    type Error = BitcoinPublishError;

    async fn publish(&self, data: &[u8]) -> Result<InscriptionId, BitcoinPublishError> {
        if data.len() > MAX_DATA_LEN {
            return Err(BitcoinPublishError::DataTooLarge {
                len: data.len(),
                limit: MAX_DATA_LEN,
            });
        }

        let utxos = self.fetch_utxo_outpoints().await?;
        let total = utxos
            .iter()
            .try_fold(0u64, |acc, (_, sats)| acc.checked_add(*sats))
            .ok_or(BitcoinPublishError::InsufficientFunds)?;
        if total < MIN_INSCRIPTION_AMOUNT {
            return Err(BitcoinPublishError::InsufficientFunds);
        }

        let (commit_tx, reveal_tx) = self.build_inscription_txs(data, utxos)?;
        self.broadcast(&commit_tx, &reveal_tx).await
    }
}

#[derive(Debug)]
pub enum BitcoinPublishError {
    InsufficientFunds,
    InvalidMarkerPrefix(hex::FromHexError),
    MarkerNotFound,
    /// Esplora URL is plaintext `http://` and the network is not Regtest.
    InsecureEsploraUrl,
    /// Payload exceeds [`MAX_DATA_LEN`].
    DataTooLarge { len: usize, limit: usize },
    Esplora(esplora_client::Error),
}

impl core::fmt::Display for BitcoinPublishError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InsufficientFunds => write!(f, "no UTXOs with sufficient funds"),
            Self::InvalidMarkerPrefix(e) => write!(f, "invalid marker prefix hex: {e}"),
            Self::MarkerNotFound => write!(
                f,
                "exhausted nSequence search without finding a txid matching marker prefix"
            ),
            Self::InsecureEsploraUrl => write!(
                f,
                "esplora URL must use https:// (http:// only allowed for Regtest)"
            ),
            Self::DataTooLarge { len, limit } => {
                write!(f, "payload is {len} bytes but the limit is {limit}")
            }
            Self::Esplora(e) => write!(f, "esplora: {e}"),
        }
    }
}

impl std::error::Error for BitcoinPublishError {}

/// Sign a key-path Taproot spend on input `idx` of `tx`, populating its
/// witness with the resulting Schnorr signature.
fn taproot_key_spend_sign(
    tx: &mut Transaction,
    idx: usize,
    prev_outs: &[TxOut],
    keypair: &secp256k1::Keypair,
) {
    let mut cache = SighashCache::new(tx);
    let sighash = cache
        .taproot_key_spend_signature_hash(
            idx,
            &Prevouts::All(prev_outs),
            TapSighashType::Default,
        )
        .unwrap();
    let msg = secp256k1::Message::from_digest_slice(&sighash[..]).unwrap();
    let tweaked = keypair.tap_tweak(SECP256K1, None).to_keypair();
    let sig = SECP256K1.sign_schnorr(&msg, &tweaked);
    let witness = cache.witness_mut(idx).unwrap();
    witness.clear();
    witness.push(sig.as_ref());
}

/// Sign a single-leaf script-path Taproot spend on input 0 of `tx`,
/// populating its witness as `[sig, reveal_script, control_block]`.
///
/// `leaf_hash` and `script_bytes` are taken precomputed because callers
/// in a mining loop want to avoid hashing/cloning the script per
/// iteration.
fn taproot_script_spend_sign(
    tx: &mut Transaction,
    commit_output: &TxOut,
    leaf_hash: TapLeafHash,
    script_bytes: &[u8],
    control_block: &[u8],
    keypair: &secp256k1::Keypair,
) {
    let mut cache = SighashCache::new(tx);
    let sighash = cache
        .taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(&[commit_output]),
            leaf_hash,
            TapSighashType::Default,
        )
        .unwrap();
    let msg = secp256k1::Message::from_digest_slice(&sighash[..]).unwrap();
    let sig = SECP256K1.sign_schnorr(&msg, keypair);
    let witness = cache.witness_mut(0).unwrap();
    witness.clear();
    witness.push(sig.as_ref());
    witness.push(script_bytes);
    witness.push(control_block);
}

/// Mine `tx`'s `nSequence` (input 0) until its txid begins with
/// `target_prefix`, then `sign` exactly once with the chosen sequence.
/// If `target_prefix` is empty, signs immediately with `nSequence`
/// untouched.
///
/// Note that `compute_txid` does not depend on the witness, so we can
/// search nonces without re-signing each iteration.
///
/// Returns `true` on success, `false` if `max_attempts` was exhausted
/// without finding a matching txid (`sign` is not called in that case).
fn mine_nsequence<F>(
    tx: &mut Transaction,
    target_prefix: &[u8],
    max_attempts: u32,
    sign: F,
) -> bool
where
    F: FnOnce(&mut Transaction),
{
    if target_prefix.is_empty() {
        sign(tx);
        return true;
    }
    for nonce in 0..max_attempts {
        tx.input[0].sequence = Sequence(nonce);
        if tx.compute_txid().as_byte_array().starts_with(target_prefix) {
            sign(tx);
            return true;
        }
    }
    false
}

/// Build the data-embedding reveal script:
/// `<pk> OP_CHECKSIG OP_FALSE OP_IF <data chunks> OP_ENDIF`.
fn build_reveal_script(xonly: XOnlyPublicKey, data: &[u8]) -> ScriptBuf {
    let mut sb = script::Builder::new()
        .push_slice(xonly.serialize())
        .push_opcode(opcodes::all::OP_CHECKSIG)
        .push_opcode(opcodes::OP_FALSE)
        .push_opcode(opcodes::all::OP_IF);

    for chunk in data.chunks(MAX_CHUNK_SIZE) {
        let buf = PushBytesBuf::try_from(chunk.to_vec()).unwrap();
        sb = sb.push_slice(buf);
    }

    sb.push_opcode(opcodes::all::OP_ENDIF).into_script()
}

/// Estimate the minimum fee (at 1 sat/vB) for a transaction, accounting
/// for witness weight that hasn't been filled in yet.
fn min_fee(tx: &Transaction, unsigned_input_witness_weight: Option<Weight>) -> u64 {
    let mut weight = tx.weight().to_wu();
    if let Some(w) = unsigned_input_witness_weight {
        let unsigned_count = tx
            .input
            .iter()
            .filter(|i| i.witness.is_empty())
            .count() as u64;
        weight += w.to_wu() * unsigned_count;
    }
    weight.div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::bitcoin::script::Instruction;
    use std::str::FromStr;

    /// The reveal script must (a) start with `<pk> OP_CHECKSIG OP_FALSE
    /// OP_IF`, (b) contain the payload split across `OP_PUSHBYTES_*`
    /// instructions in 520-byte chunks, and (c) end with `OP_ENDIF`.
    /// This exercises the envelope structure by walking the instructions
    /// of a freshly-built script and recovering the payload.
    #[test]
    fn build_reveal_script_roundtrips_payload() {
        let sk = SecretKey::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let kp = secp256k1::Keypair::from_secret_key(SECP256K1, &sk);
        let (xonly, _) = XOnlyPublicKey::from_keypair(&kp);

        let cases: &[&[u8]] = &[
            b"",
            b"hello",
            &[0x42; MAX_CHUNK_SIZE],     // exactly one chunk
            &[0x42; MAX_CHUNK_SIZE + 1], // spills to two chunks
            &[0x42; 1500],               // multi-chunk
        ];

        for &payload in cases {
            let script = build_reveal_script(xonly, payload);

            let mut recovered = Vec::new();
            let mut in_envelope = false;
            let mut closed = false;

            for inst in script.instructions() {
                match inst.unwrap() {
                    Instruction::Op(op) if op == opcodes::all::OP_IF => in_envelope = true,
                    Instruction::Op(op) if op == opcodes::all::OP_ENDIF => {
                        closed = true;
                        break;
                    }
                    Instruction::PushBytes(b) if in_envelope => {
                        recovered.extend_from_slice(b.as_bytes());
                    }
                    _ => {}
                }
            }

            assert!(closed, "envelope must close with OP_ENDIF (payload len {})", payload.len());
            assert_eq!(
                recovered, payload,
                "payload roundtrip failed for {} bytes",
                payload.len()
            );
        }
    }

    /// Verify that the witness-weight constants used in `min_fee` match
    /// the actual weight of signed witnesses, exactly. An under-estimate
    /// would under-fee the tx (relay rejection); an over-estimate would
    /// silently overpay.
    #[test]
    fn witness_weight_estimates_match_actual_signed_size() {
        let sk = SecretKey::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let publisher = BitcoinPublisher::new(
            sk,
            "http://example.test".to_string(),
            Network::Regtest,
            "", // no mining → one signing pass
        )
        .unwrap();

        for &size in &[0usize, 100, 519, 520, 521, 1500, 5000] {
            let data = vec![0x42u8; size];
            // A single fake UTXO; signing only inspects what we feed it.
            let utxos = vec![(
                OutPoint::new(Txid::all_zeros(), 0),
                100_000_000,
            )];

            let (commit, reveal) = publisher
                .build_inscription_txs(&data, utxos)
                .expect("build");

            // Commit: key-path spend witness is exactly
            //   varint(stack_size=1) + varint(sig_len=64) + sig(64) = 66
            for (idx, input) in commit.input.iter().enumerate() {
                let actual = input.witness.size() as u64;
                assert_eq!(
                    actual,
                    COMMIT_WITNESS_WEIGHT.to_wu(),
                    "commit input {idx}: actual {actual} WU vs estimate {} (data size {size})",
                    COMMIT_WITNESS_WEIGHT.to_wu(),
                );
            }

            // Reveal: script-path witness is exactly
            //   varint(stack_size=3) + varint(64) + sig(64)
            //   + varint(script_len) + script
            //   + varint(33) + control_block(33)
            // i.e. REVEAL_FIXED_WITNESS_WEIGHT + script_varint + script_len.
            let reveal_witness = &reveal.input[0].witness;
            let script_bytes = reveal_witness.nth(1).expect("reveal script in witness");
            let script_len = script_bytes.len() as u64;
            let script_varint = if script_len < 253 { 1 } else { 3 };
            let estimate =
                REVEAL_FIXED_WITNESS_WEIGHT.to_wu() + script_varint + script_len;
            let actual = reveal_witness.size() as u64;
            assert_eq!(
                actual, estimate,
                "reveal: actual {actual} WU vs estimate {estimate} (data size {size})",
            );
        }
    }

    /// End-to-end publish against Mutinynet (custom Bitcoin signet, ~30s blocks).
    ///
    /// `#[ignore]` because it needs network access *and* a funded address.
    ///
    /// To run:
    /// 1. `cargo test --features bitcoin publish_to_mutinynet -- --ignored --nocapture`
    /// 2. Fund the printed publisher address from a Mutinynet faucet
    ///    (≥800 sats is enough):
    ///      - <https://faucet.mutinynet.com/>
    ///      - <https://supertestnet.github.io/faucet_generator/>
    /// 3. Wait ~30s for confirmation, then re-run.
    ///    The reveal txid (printed on success) is viewable at
    ///    <https://mutinynet.com/tx/{txid}>.
    #[tokio::test]
    #[ignore]
    async fn publish_to_mutinynet() {
        // Test-only key — anyone with this hex can spend the publisher's
        // funds. Only ever fund it on Mutinynet.
        let secret_key = SecretKey::from_str(
            "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        )
        .expect("hardcoded test key parses");

        let publisher = BitcoinPublisher::new(
            secret_key,
            "https://mutinynet.com/api".to_string(),
            Network::Signet,
            "4242",
        )
        .expect("config validates");

        println!("Publisher address: {}", publisher.address());
        println!("Fund via https://faucet.mutinynet.com/ if InsufficientFunds below.");

        let id = publisher
            .publish(b"hello from shielded_csv")
            .await
            .expect("publish");

        println!("commit txid: {}", id.commit_txid);
        println!("reveal txid: {} (https://mutinynet.com/tx/{})", id.reveal_txid, id.reveal_txid);
    }
}
