//! Mutinynet data-availability backend using Taproot [annex]es.
//!
//! A publication is a single key-path spend whose input-0 annex carries the
//! payload, framed as:
//!
//! ```text
//! 0x50    annex prefix (BIP-341)
//! 0x00    non-consensus application tag
//! "SCSV"  protocol magic
//! data    payload
//! ```
//!
//! The tx `nSequence` is mined so its txid starts with a marker prefix, for
//! cheap on-chain indexing.
//!
//! A non-empty annex is non-standard in Bitcoin Core; Mutinynet's node runs
//! `-acceptnonstdtxn`, so `https://mutinynet.com/api` relays these out of the
//! box.
//!
//! [annex]: https://github.com/bitcoin/bips/blob/master/bip-0341.mediawiki

use super::{Handle, NullifierDa};
use ::bitcoin::{
    absolute::LockTime,
    hashes::Hash,
    key::TapTweak,
    locktime::absolute::Height,
    secp256k1::{self, SECP256K1, SecretKey, XOnlyPublicKey},
    sighash::{Annex, Prevouts, SighashCache},
    transaction::Version,
    Address, Amount, Network, OutPoint, ScriptBuf, Sequence, TapSighashType, Transaction, TxIn,
    TxOut, Txid, Weight, Witness,
};
use esplora_client::{r#async::DefaultSleeper, AsyncClient, Builder as EsploraBuilder};

/// Annex prefix byte (BIP-341).
const ANNEX_PREFIX: u8 = 0x50;

/// Non-consensus application-data tag (per Peter Todd), distinguishing our
/// payloads from future consensus-relevant annex fields.
const ANNEX_DATA_TAG: u8 = 0x00;

/// Protocol magic identifying a publication as ours.
const PROTOCOL_MAGIC: [u8; 4] = *b"SCSV";

/// Max nonce values tried when mining the txid marker prefix.
const MAX_MINING_ATTEMPTS: u32 = 1_000_000;

/// Maximum payload size; keeps the tx well under the block weight limit.
const MAX_DATA_LEN: usize = 360_000;

/// Witness weight of a plain Taproot key-path spend input (stack count + sig).
const KEY_SPEND_WITNESS_WEIGHT: Weight = Weight::from_wu(66);

/// Identifies an annex publication by the transaction that carries it.
#[derive(Clone, Debug)]
pub struct AnnexId(pub Txid);

impl Handle for AnnexId {}

impl core::fmt::Display for AnnexId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A publication discovered on-chain by a scan.
#[derive(Clone, Debug)]
pub struct Publication {
    /// Handle locating the publication (its transaction).
    pub handle: AnnexId,
    /// Block height the publication was confirmed in.
    pub height: u32,
    /// The recovered payload (annex contents after the framing header).
    pub data: Vec<u8>,
}

/// Configuration for the Mutinynet annex backend.
#[derive(Clone, Debug)]
pub struct MutinynetDa {
    /// Secret key used to sign transactions.
    secret_key: SecretKey,
    /// Esplora API base URL.
    esplora_url: String,
    /// Bitcoin network; only [`Network::Signet`] or [`Network::Regtest`].
    network: Network,
    /// Decoded prefix that publication txids must start with. Empty disables
    /// nSequence mining.
    marker_prefix: Vec<u8>,
    /// Highest block height scanned so far; `None` until the first scan.
    last_scanned: Option<u32>,
}

impl MutinynetDa {
    /// `marker_prefix` is hex-encoded; empty disables mining. Only
    /// [`Network::Signet`] and [`Network::Regtest`] are supported, and the
    /// Esplora URL must use `https://` (or `http://` for regtest).
    pub fn new(
        secret_key: SecretKey,
        esplora_url: String,
        network: Network,
        marker_prefix: &str,
    ) -> Result<Self, MutinynetError> {
        if !matches!(network, Network::Signet | Network::Regtest) {
            return Err(MutinynetError::UnsupportedNetwork(network));
        }

        let scheme = esplora_url
            .split_once("://")
            .map(|(s, _)| s.to_ascii_lowercase());
        match scheme.as_deref() {
            Some("https") => {}
            Some("http") if network == Network::Regtest => {}
            _ => return Err(MutinynetError::InsecureEsploraUrl),
        }

        let marker_prefix =
            hex::decode(marker_prefix).map_err(MutinynetError::InvalidMarkerPrefix)?;
        Ok(Self {
            secret_key,
            esplora_url,
            network,
            marker_prefix,
            last_scanned: None,
        })
    }

    /// Derive the publisher's P2TR address from the configured key.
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
    async fn fetch_utxo_outpoints(&self) -> Result<Vec<(OutPoint, u64)>, MutinynetError> {
        let utxos = self
            .esplora_client()
            .get_address_utxos(&self.address())
            .await
            .map_err(MutinynetError::Esplora)?;

        Ok(utxos
            .into_iter()
            .map(|u| (OutPoint::new(u.txid, u.vout), u.value.to_sat()))
            .collect())
    }

    /// Build and sign the publication transaction: a single key-path spend of
    /// `utxos` back to the publisher address, carrying `data` in the annex of
    /// input 0. If `marker_prefix` is set, `nSequence` is mined until the txid
    /// starts with that prefix.
    fn build_annex_tx(
        &self,
        data: &[u8],
        utxos: Vec<(OutPoint, u64)>,
    ) -> Result<Transaction, MutinynetError> {
        if utxos.is_empty() {
            return Err(MutinynetError::InsufficientFunds);
        }

        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let publisher_address = self.address();
        let total_sats = utxos
            .iter()
            .try_fold(0u64, |acc, (_, s)| acc.checked_add(*s))
            .ok_or(MutinynetError::InsufficientFunds)?;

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
                script_pubkey: publisher_address.script_pubkey(),
            }],
        };

        // Annex framing on input 0 (see module docs): prefix, tag, magic, data.
        let mut annex_bytes = Vec::with_capacity(2 + PROTOCOL_MAGIC.len() + data.len());
        annex_bytes.push(ANNEX_PREFIX);
        annex_bytes.push(ANNEX_DATA_TAG);
        annex_bytes.extend_from_slice(&PROTOCOL_MAGIC);
        annex_bytes.extend_from_slice(data);

        let fee = annex_min_fee(&tx, annex_bytes.len());
        let output_value = total_sats
            .checked_sub(fee)
            .ok_or(MutinynetError::InsufficientFunds)?;
        tx.output[0].value = Amount::from_sat(output_value);

        let prev_outs: Vec<TxOut> = utxos
            .iter()
            .map(|(_, sats)| TxOut {
                value: Amount::from_sat(*sats),
                script_pubkey: publisher_address.script_pubkey(),
            })
            .collect();

        // Mine the marker prefix before signing (txid is witness-independent).
        if !mine_nsequence(&mut tx, &self.marker_prefix, MAX_MINING_ATTEMPTS) {
            return Err(MutinynetError::MarkerNotFound);
        }
        sign_all_inputs(&mut tx, &prev_outs, &annex_bytes, &keypair);

        Ok(tx)
    }

    async fn broadcast(&self, tx: &Transaction) -> Result<AnnexId, MutinynetError> {
        self.esplora_client()
            .broadcast(tx)
            .await
            .map_err(MutinynetError::Esplora)?;
        Ok(AnnexId(tx.compute_txid()))
    }

    /// Highest block height scanned so far, or `None` before the first scan.
    /// Persist this to resume later: pass `height + 1` as the next
    /// [`scan_from`](Self::scan_from) start.
    pub fn last_scanned_height(&self) -> Option<u32> {
        self.last_scanned
    }

    /// Scan blocks `[from_height, tip]` for our publications and advance the
    /// stored cursor ([`last_scanned_height`](Self::last_scanned_height)) to the
    /// tip on success. Returns the publications found, in block order.
    ///
    /// On error the cursor is left unchanged, so the call can be retried from
    /// the same `from_height`. Note that the scan runs through the current tip,
    /// which can be reorged; to avoid acting on unstable blocks, scan with a
    /// confirmation margin or rescan the last few heights.
    pub async fn scan_from(
        &mut self,
        from_height: u32,
    ) -> Result<Vec<Publication>, MutinynetError> {
        let (publications, tip) = self.scan_range(from_height).await?;
        if tip >= from_height {
            self.last_scanned = Some(tip);
        }
        Ok(publications)
    }

    /// Scan blocks `[from_height, tip]` and return the publications found along
    /// with the tip height scanned through. Pure read — does not touch the
    /// cursor.
    ///
    /// For each block, txids are matched against `marker_prefix` (cheap, no
    /// fetch); only the few that match are downloaded and checked for our annex
    /// framing.
    async fn scan_range(
        &self,
        from_height: u32,
    ) -> Result<(Vec<Publication>, u32), MutinynetError> {
        let client = self.esplora_client();
        let tip = client.get_height().await.map_err(MutinynetError::Esplora)?;

        let mut publications = Vec::new();
        for height in from_height..=tip {
            let hash = client
                .get_block_hash(height)
                .await
                .map_err(MutinynetError::Esplora)?;
            let txids = client
                .get_block_txids(&hash)
                .await
                .map_err(MutinynetError::Esplora)?;

            for txid in txids {
                if !txid_matches_marker(&txid, &self.marker_prefix) {
                    continue;
                }
                let Some(tx) = client.get_tx(&txid).await.map_err(MutinynetError::Esplora)? else {
                    continue;
                };
                if let Some(data) = extract_payload(&tx) {
                    publications.push(Publication {
                        handle: AnnexId(txid),
                        height,
                        data,
                    });
                }
            }
        }

        Ok((publications, tip))
    }
}

impl NullifierDa for MutinynetDa {
    type Handle = AnnexId;
    type Error = MutinynetError;

    async fn publish(&self, data: &[u8]) -> Result<AnnexId, MutinynetError> {
        if data.len() > MAX_DATA_LEN {
            return Err(MutinynetError::DataTooLarge {
                len: data.len(),
                limit: MAX_DATA_LEN,
            });
        }

        // Spend every UTXO (no coin selection): this consolidates the publisher
        // wallet down to the single change output, which the next publish then
        // reuses. Assumes sequential publishing — a second publish before this
        // tx is visible would double-spend the same inputs.
        let utxos = self.fetch_utxo_outpoints().await?;
        // build_annex_tx returns InsufficientFunds if utxos are empty or don't
        // cover the fee.
        let tx = self.build_annex_tx(data, utxos)?;
        self.broadcast(&tx).await
    }

    async fn scan(&self) -> Result<Vec<Vec<u8>>, MutinynetError> {
        // Full scan from genesis, returning payloads in publication order. For
        // bounded/incremental scans with a cursor, use
        // [`MutinynetDa::scan_from`].
        let (publications, _tip) = self.scan_range(0).await?;
        Ok(publications.into_iter().map(|p| p.data).collect())
    }

    async fn retrieve(&self, handle: &AnnexId) -> Result<Vec<u8>, MutinynetError> {
        // Planned: fetch the tx by `handle`, strip the `0x50 0x00 SCSV` header
        // from its input-0 annex, and return the payload.
        let _ = handle;
        todo!("fetch tx by handle and extract its annex payload")
    }
}

#[derive(Debug)]
pub enum MutinynetError {
    InsufficientFunds,
    InvalidMarkerPrefix(hex::FromHexError),
    MarkerNotFound,
    /// Esplora URL is plaintext `http://` and the network is not Regtest.
    InsecureEsploraUrl,
    /// Network is neither Signet nor Regtest.
    UnsupportedNetwork(Network),
    /// Payload exceeds [`MAX_DATA_LEN`].
    DataTooLarge { len: usize, limit: usize },
    Esplora(esplora_client::Error),
}

impl core::fmt::Display for MutinynetError {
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
            Self::UnsupportedNetwork(n) => {
                write!(f, "unsupported network {n}; only signet or regtest")
            }
            Self::DataTooLarge { len, limit } => {
                write!(f, "payload is {len} bytes but the limit is {limit}")
            }
            Self::Esplora(e) => write!(f, "esplora: {e}"),
        }
    }
}

impl std::error::Error for MutinynetError {}

/// Whether `txid`'s displayed (big-endian) form starts with `marker`. An empty
/// marker matches everything. Mirrors the byte order used by `mine_nsequence`.
fn txid_matches_marker(txid: &Txid, marker: &[u8]) -> bool {
    if marker.is_empty() {
        return true;
    }
    let mut bytes = txid.to_byte_array();
    bytes.reverse();
    bytes.starts_with(marker)
}

/// Recover our payload from a transaction's input-0 annex, if it carries our
/// framing (`0x50 || 0x00 || "SCSV"`). Returns `None` for anything else.
fn extract_payload(tx: &Transaction) -> Option<Vec<u8>> {
    let annex = tx.input.first()?.witness.taproot_annex()?;
    let header_len = 2 + PROTOCOL_MAGIC.len();
    let (header, payload) = annex.split_at_checked(header_len)?;
    if header[0] == ANNEX_PREFIX && header[1] == ANNEX_DATA_TAG && header[2..] == PROTOCOL_MAGIC {
        Some(payload.to_vec())
    } else {
        None
    }
}

/// Sign every input of `tx` as a Taproot key-path spend. Input 0 carries the
/// data annex (`annex_bytes`); the rest are plain key-path spends.
fn sign_all_inputs(
    tx: &mut Transaction,
    prev_outs: &[TxOut],
    annex_bytes: &[u8],
    keypair: &secp256k1::Keypair,
) {
    taproot_key_spend_sign(tx, 0, prev_outs, Some(annex_bytes), keypair);
    for idx in 1..prev_outs.len() {
        taproot_key_spend_sign(tx, idx, prev_outs, None, keypair);
    }
}

/// Sign a key-path Taproot spend on input `idx` of `tx`, populating its witness
/// with the Schnorr signature and, if `annex_bytes` is given, the annex. The
/// signature commits to the annex per BIP-341, so it must be included in the
/// sighash here.
fn taproot_key_spend_sign(
    tx: &mut Transaction,
    idx: usize,
    prev_outs: &[TxOut],
    annex_bytes: Option<&[u8]>,
    keypair: &secp256k1::Keypair,
) {
    let annex = annex_bytes.map(|b| Annex::new(b).expect("annex begins with 0x50"));
    let mut cache = SighashCache::new(tx);
    let sighash = cache
        .taproot_signature_hash(
            idx,
            &Prevouts::All(prev_outs),
            annex,
            None,
            TapSighashType::Default,
        )
        .unwrap();
    let msg = secp256k1::Message::from_digest_slice(&sighash[..]).unwrap();
    let tweaked = keypair.tap_tweak(SECP256K1, None).to_keypair();
    let sig = SECP256K1.sign_schnorr(&msg, &tweaked);
    let witness = cache.witness_mut(idx).unwrap();
    witness.clear();
    witness.push(sig.as_ref());
    if let Some(b) = annex_bytes {
        witness.push(b);
    }
}

/// Mine `tx`'s `nSequence` (input 0) until its txid begins with
/// `target_prefix`, leaving the matching sequence in place. If `target_prefix`
/// is empty, returns immediately with `nSequence` untouched.
///
/// The caller signs afterwards: `compute_txid` does not depend on the witness,
/// so we can search nonces without signing, then sign once over the chosen
/// sequence.
///
/// Returns `true` on success, `false` if `max_attempts` was exhausted without
/// finding a matching txid.
fn mine_nsequence(tx: &mut Transaction, target_prefix: &[u8], max_attempts: u32) -> bool {
    if target_prefix.is_empty() {
        return true;
    }
    for nonce in 0..max_attempts {
        tx.input[0].sequence = Sequence(nonce);
        // Match the *displayed* txid (big-endian). `Txid` stores its bytes in
        // reverse of the hex shown by explorers, so reverse before comparing —
        // otherwise the marker would land at the end of the displayed txid.
        let mut txid = tx.compute_txid().to_byte_array();
        txid.reverse();
        if txid.starts_with(target_prefix) {
            return true;
        }
    }
    false
}

/// Estimate the minimum fee (at 1 sat/vB) for the publication transaction.
/// The transaction is passed with empty witnesses, so `tx.weight()` is the
/// non-witness weight (no segwit marker/flag). We add: the 2-WU segwit
/// marker+flag, input 0's key-spend-with-annex witness, and a plain key-spend
/// witness for every other input.
fn annex_min_fee(tx: &Transaction, annex_len: usize) -> u64 {
    let annex_len = annex_len as u64;
    let mut weight = tx.weight().to_wu();
    weight += 2; // segwit marker + flag, 1 WU each
    // input 0: 1 (stack count=2) + 1 (sig len) + 64 (sig)
    //          + compact_size(annex_len) + annex_len
    weight += 1 + 1 + 64 + compact_size_len(annex_len) + annex_len;
    // remaining inputs: plain key-spend witness
    weight += KEY_SPEND_WITNESS_WEIGHT.to_wu() * (tx.input.len() as u64 - 1);
    weight.div_ceil(4)
}

/// Byte length of a Bitcoin compact-size (varint) encoding of `n`.
fn compact_size_len(n: u64) -> u64 {
    if n < 253 {
        1
    } else if n <= 0xffff {
        3
    } else if n <= 0xffff_ffff {
        5
    } else {
        9
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn test_key() -> SecretKey {
        SecretKey::from_str("1111111111111111111111111111111111111111111111111111111111111111")
            .unwrap()
    }

    fn fake_utxos(n: usize) -> Vec<(OutPoint, u64)> {
        (0..n)
            .map(|i| (OutPoint::new(Txid::all_zeros(), i as u32), 100_000_000))
            .collect()
    }

    /// The payload must round-trip through the annex of input 0: the witness's
    /// taproot annex is `0x50 || 0x00 || "SCSV" || payload`.
    #[test]
    fn build_annex_tx_roundtrips_payload() {
        let da = MutinynetDa::new(
            test_key(),
            "http://example.test".to_string(),
            Network::Regtest,
            "", // no mining → one signing pass
        )
        .unwrap();

        let cases: &[&[u8]] = &[b"", b"hello", &[0x42; 520], &[0x42; 1500], &[0x42; 5000]];

        for &payload in cases {
            let tx = da.build_annex_tx(payload, fake_utxos(1)).expect("build");
            let annex = tx.input[0]
                .witness
                .taproot_annex()
                .expect("input 0 carries an annex");

            let header_len = 2 + PROTOCOL_MAGIC.len();
            assert_eq!(annex[0], ANNEX_PREFIX, "annex must start with 0x50");
            assert_eq!(annex[1], ANNEX_DATA_TAG, "annex tag must be 0x00");
            assert_eq!(&annex[2..header_len], &PROTOCOL_MAGIC, "protocol magic");
            assert_eq!(
                &annex[header_len..],
                payload,
                "payload roundtrip failed for {} bytes",
                payload.len()
            );
        }
    }

    /// The fee estimate must match the actual signed transaction exactly: at
    /// 1 sat/vB the deducted fee equals the signed tx's vsize. An under-estimate
    /// would under-fee the tx (relay rejection); an over-estimate would
    /// silently overpay. Exercised across payload sizes and input counts (the
    /// extra inputs are plain key-spends without an annex).
    #[test]
    fn fee_estimate_matches_actual_signed_size() {
        let da = MutinynetDa::new(
            test_key(),
            "http://example.test".to_string(),
            Network::Regtest,
            "",
        )
        .unwrap();

        for &size in &[0usize, 100, 252, 253, 1500, 5000] {
            for &n_inputs in &[1usize, 3] {
                let data = vec![0x42u8; size];
                let utxos = fake_utxos(n_inputs);
                let total: u64 = utxos.iter().map(|(_, s)| *s).sum();

                let tx = da.build_annex_tx(&data, utxos).expect("build");
                let fee = total - tx.output[0].value.to_sat();

                assert_eq!(
                    fee,
                    tx.weight().to_vbytes_ceil(),
                    "fee {fee} vs actual vsize {} (size {size}, {n_inputs} inputs)",
                    tx.weight().to_vbytes_ceil(),
                );

                // Only input 0 carries the annex.
                assert!(tx.input[0].witness.taproot_annex().is_some());
                for input in &tx.input[1..] {
                    assert!(input.witness.taproot_annex().is_none());
                }
            }
        }
    }

    /// `extract_payload` recovers exactly what `build_annex_tx` framed, and
    /// returns `None` for a transaction without our annex.
    #[test]
    fn extract_payload_roundtrips() {
        let da = MutinynetDa::new(
            test_key(),
            "http://example.test".to_string(),
            Network::Regtest,
            "",
        )
        .unwrap();

        for &payload in &[&b""[..], b"hello", &[0x42; 1000]] {
            let tx = da.build_annex_tx(payload, fake_utxos(1)).expect("build");
            assert_eq!(extract_payload(&tx).as_deref(), Some(payload));
        }

        // A transaction with no annex (empty witness) is not ours.
        let mut bare = da.build_annex_tx(b"x", fake_utxos(1)).expect("build");
        bare.input[0].witness = Witness::new();
        assert_eq!(extract_payload(&bare), None);
    }

    /// Mining yields a txid whose *displayed* hex starts with the marker, and
    /// `txid_matches_marker` agrees with that displayed order.
    #[test]
    fn mined_txid_matches_displayed_marker() {
        let da = MutinynetDa::new(
            test_key(),
            "http://example.test".to_string(),
            Network::Regtest,
            "ab", // 1 byte → ~256 attempts on average
        )
        .unwrap();

        let tx = da.build_annex_tx(b"hello", fake_utxos(1)).expect("build");
        let txid = tx.compute_txid();
        assert!(txid.to_string().starts_with("ab"), "displayed txid: {txid}");
        assert!(txid_matches_marker(&txid, &[0xab]));
        assert!(!txid_matches_marker(&txid, &[0xff]));
    }

    /// End-to-end publish against Mutinynet (custom Bitcoin signet, ~30s blocks).
    ///
    /// `#[ignore]` because it needs network access and a funded address.
    /// Mutinynet's hosted node accepts non-standard (annex-bearing)
    /// transactions, so no extra node setup is required.
    ///
    /// To run:
    /// 1. `cargo test publish_to_mutinynet -- --ignored --nocapture`
    /// 2. Fund the printed publisher address from a Mutinynet faucet
    ///    (≥800 sats is enough):
    ///      - <https://faucet.mutinynet.com/>
    ///      - <https://supertestnet.github.io/faucet_generator/>
    /// 3. Wait ~30s for confirmation, then re-run.
    ///    The publication txid (printed on success) is viewable at
    ///    <https://mutinynet.com/tx/{txid}>.
    ///
    /// The signed raw-tx hex is printed before broadcast. If the programmatic
    /// broadcast is rejected as non-standard, paste that hex into
    /// <https://mutinynet.com/tx/push> to confirm whether the node accepts the
    /// annex transaction and to read the exact rejection reason — both paths hit
    /// the same `POST /api/tx` endpoint and the same bitcoind.
    #[tokio::test]
    #[ignore]
    async fn publish_to_mutinynet() {
        // Test-only key — anyone with this hex can spend the publisher's
        // funds. Only ever fund it on Mutinynet.
        let secret_key = SecretKey::from_str(
            "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        )
        .expect("hardcoded test key parses");

        let da = MutinynetDa::new(
            secret_key,
            "https://mutinynet.com/api".to_string(),
            Network::Signet,
            "4242",
        )
        .expect("config validates");

        println!("Publisher address: {}", da.address());
        println!("Fund via https://faucet.mutinynet.com/ if InsufficientFunds below.");

        // Build and sign first, then print the raw hex, so it's available even
        // if the broadcast below is rejected — push it manually at
        // https://mutinynet.com/tx/push to test annex acceptance directly.
        let utxos = da.fetch_utxo_outpoints().await.expect("fetch utxos");
        let tx = da
            .build_annex_tx(b"hello from shielded_csv", utxos)
            .expect("build (fund the address above if this is InsufficientFunds)");
        println!(
            "signed tx hex (push at https://mutinynet.com/tx/push):\n{}",
            ::bitcoin::consensus::encode::serialize_hex(&tx)
        );

        let id = da.broadcast(&tx).await.expect("broadcast");
        println!(
            "publication txid: {} (https://mutinynet.com/tx/{})",
            id.0, id.0
        );
    }

    /// End-to-end scan against Mutinynet: finds publications made by
    /// `publish_to_mutinynet` (same key/marker).
    ///
    /// Run after publishing:
    /// `cargo test scan_mutinynet -- --ignored --nocapture`
    /// Scans a recent window; widen `WINDOW` if your publication is older.
    #[tokio::test]
    #[ignore]
    async fn scan_mutinynet() {
        const WINDOW: u32 = 300;

        let secret_key = SecretKey::from_str(
            "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        )
        .expect("hardcoded test key parses");

        let mut da = MutinynetDa::new(
            secret_key,
            "https://mutinynet.com/api".to_string(),
            Network::Signet,
            "4242",
        )
        .expect("config validates");

        let tip = da.esplora_client().get_height().await.expect("height");
        let from = tip.saturating_sub(WINDOW);
        println!("scanning [{from}, {tip}]…");

        let pubs = da.scan_from(from).await.expect("scan");
        println!(
            "found {} publication(s); last scanned height {:?}",
            pubs.len(),
            da.last_scanned_height()
        );
        for p in &pubs {
            println!(
                "  {} @ {}: {:?}",
                p.handle,
                p.height,
                String::from_utf8_lossy(&p.data)
            );
        }
    }
}
