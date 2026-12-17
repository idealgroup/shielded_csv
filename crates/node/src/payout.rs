//! Bitcoin payout transactions for withdrawals recorded by the [bridge](crate::bridge).
//!
//! A [`Payer`] holds one key. Its P2TR key-path address is the demo's
//! `BRIDGE_SCRIPT`: whatever is sent there is what the bridge can pay from.
//! Nothing ties that balance to the ledger's value: there are no deposits,
//! `mint` is unbacked, and the key is a single hot key rather than a
//! threshold of signers. It exists so the withdrawal flow can end in a real
//! transaction on a test chain.
//!
//! A payout spends the bridge's outputs to:
//!
//! 1. the withdrawal's script, with the coin's value less the transaction's
//!    fee (the spec's "pays `v`, less its fee");
//! 2. an `OP_RETURN` carrying the 32-byte withdrawal key, by which the
//!    sender recognises the payout and anyone can check from L1 that no key
//!    is paid twice;
//! 3. the bridge's own address, with the change, unless it would be dust.
//!
//! So a payout takes exactly the coin's value out of the bridge's balance
//! (plus a dust-sized remainder when there is no change output). The fee is
//! 1 sat/vB on test chains. Mainnet checks Core before signing and waits above 2 sat/vB.
//!
//! Building is pure ([`Payer::build`]); the bridge logs the signed
//! transaction before broadcasting it, and broadcasts that same transaction
//! again if the chain loses it. It never builds a second one for the same
//! withdrawal.

use std::collections::HashSet;
use std::time::Duration;

use ::bitcoin::{
    Address, Amount, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Txid, Witness,
    absolute::LockTime,
    secp256k1::{self, SECP256K1, SecretKey, XOnlyPublicKey},
    transaction::Version,
};

use crate::da::annex::{DaError, KEY_SPEND_WITNESS_WEIGHT, taproot_key_spend_sign};
use crate::da::fees::FeeRate;
use crate::da::network::{BitcoinNetwork, PayoutMempool};
use glass_core::claim::withdrawal::{ScriptType, WithdrawalPolicy};
use glass_core::hash::Digest;

/// The watch-only wallet an RPC backend keeps for the bridge's address,
/// apart from the publisher's.
pub const WATCH_WALLET: &str = "glass-coins-bridge";

/// The highest fee rate, 2 sat/vB, a mainnet payout is signed at
/// (`Payer::rate`); above it new payouts wait.
pub const MAINNET_FEE_CEILING: FeeRate = FeeRate::from_sat_per_kvb(2000);

/// How often, and how many times, a broadcast payout is looked for before
/// the pass gives up on it: the next payout's inputs are chosen only once
/// the backend reports this one's spend.
const INGEST_POLL: Duration = Duration::from_millis(500);
const INGEST_ATTEMPTS: u32 = 120;

/// Why a payout was not made.
#[derive(Debug)]
pub enum PayoutError {
    /// The bridge's spendable outputs sum to less than the withdrawal.
    InsufficientFunds { need: u64, have: u64 },
    /// The value less the fee is below the script's dust limit, so the
    /// transaction would not relay.
    BelowDust { value: u64, fee: u64 },
    /// The signed transaction would exceed standard relay policy.
    TooHeavy { weight: u64 },
    /// The chain backend failed: a query or the broadcast.
    Chain(DaError),
    /// The payout could not be logged before its broadcast.
    Log(std::io::Error),
    /// A broadcast payout did not show up at the backend in time.
    NotIngested(Txid),
}

impl std::fmt::Display for PayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InsufficientFunds { need, have } => write!(
                f,
                "the bridge address holds {have} spendable sats, {need} are needed"
            ),
            Self::BelowDust { value, fee } => write!(
                f,
                "{value} sats less the {fee} sat fee is below the script's dust limit"
            ),
            Self::TooHeavy { weight } => write!(
                f,
                "payout weight {weight} exceeds the standard relay limit {}",
                ::bitcoin::policy::MAX_STANDARD_TX_WEIGHT
            ),
            Self::Chain(e) => e.fmt(f),
            Self::Log(e) => write!(f, "cannot log the payout: {e}"),
            Self::NotIngested(txid) => {
                write!(f, "payout {txid} was broadcast but is not at the backend")
            }
        }
    }
}

impl std::error::Error for PayoutError {}

impl From<DaError> for PayoutError {
    fn from(e: DaError) -> Self {
        Self::Chain(e)
    }
}

/// A signed payout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedPayout {
    pub tx: Transaction,
    /// Fee deducted from the withdrawal, plus any dust change on test chains.
    pub fee: u64,
}

impl SignedPayout {
    pub fn txid(&self) -> Txid {
        self.tx.compute_txid()
    }

    /// Satoshis the withdrawal's script receives: output 0.
    pub fn paid(&self) -> u64 {
        self.tx.output[0].value.to_sat()
    }
}

/// The bridge's L1 key and the chain it pays on.
pub struct Payer {
    secret_key: SecretKey,
    backend: BitcoinNetwork,
    descriptor: String,
}

impl std::fmt::Debug for Payer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Payer")
            .field("address", &self.address().to_string())
            .finish_non_exhaustive()
    }
}

impl Payer {
    /// A payer on `backend`'s chain, through a watch-only wallet of its own
    /// ([`WATCH_WALLET`]).
    pub fn new(secret_key: SecretKey, backend: &BitcoinNetwork) -> Self {
        let xonly = Self::xonly(&secret_key);
        Self {
            secret_key,
            backend: backend.with_watch_wallet(WATCH_WALLET),
            descriptor: format!("tr({})", hex::encode(xonly.serialize())),
        }
    }

    fn xonly(secret_key: &SecretKey) -> XOnlyPublicKey {
        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, secret_key);
        XOnlyPublicKey::from_keypair(&keypair).0
    }

    /// The address payouts are made from: fund it to let the bridge pay.
    pub fn address(&self) -> Address {
        Address::p2tr(
            SECP256K1,
            Self::xonly(&self.secret_key),
            None,
            self.backend.network(),
        )
    }

    /// The bridge's spendable outputs: the confirmed ones, and unconfirmed
    /// outputs of its own payouts (`own`), which is its change. A payment
    /// anyone else sent that is still in the mempool is left alone: its
    /// sender could replace it and take a payout down with it.
    pub async fn utxos(
        &self,
        own: &HashSet<Txid>,
        mempool: Option<&PayoutMempool>,
    ) -> Result<Vec<(OutPoint, u64)>, DaError> {
        let utxos = self
            .backend
            .payout_utxos(&self.address(), &self.descriptor, mempool)
            .await?;
        Ok(utxos
            .into_iter()
            .filter(|(outpoint, _, confirmed)| *confirmed || own.contains(&outpoint.txid))
            .map(|(outpoint, sats, _)| (outpoint, sats))
            .collect())
    }

    /// Minimum fee with one input, no change, and the mandatory key output.
    /// No input selection can make a smaller standard payout at our fee rate.
    pub fn minimum_fee(script: &[u8]) -> u64 {
        Self::minimum_fee_at(script, FeeRate::from_sat_per_kvb(1000))
    }

    /// [`Self::minimum_fee`] at `rate` instead of 1 sat/vB.
    pub fn minimum_fee_at(script: &[u8], rate: FeeRate) -> u64 {
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: ScriptBuf::from_bytes(script.to_vec()),
                },
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: ScriptBuf::new_op_return([0; 32]),
                },
            ],
        };
        rate.fee_for_weight(tx.weight().to_wu() + 2 + KEY_SPEND_WITNESS_WEIGHT.to_wu())
    }

    /// The least coin a payout to `script` can carry: [`Self::minimum_fee`]
    /// plus the script's dust limit. The bridge admits no smaller coin.
    pub fn minimum_value(script: &[u8]) -> u64 {
        Self::minimum_fee(script)
            + ScriptBuf::from_bytes(script.to_vec())
                .minimal_non_dust()
                .to_sat()
    }

    /// [`Self::minimum_value`] of every script of type `kind`: a standard
    /// type's scripts share one length and one dust limit.
    pub fn minimum_value_of(kind: ScriptType) -> u64 {
        Self::minimum_value(&Self::script_of(kind))
    }

    /// [`Self::minimum_fee`] of every script of type `kind`: a standard
    /// type's scripts share one length. What `GET /status` reports as the
    /// fee a payout to that type pays when one input covers it.
    pub fn minimum_fee_of(kind: ScriptType) -> u64 {
        Self::minimum_fee(&Self::script_of(kind))
    }

    /// [`Self::minimum_fee_of`] at `rate` instead of 1 sat/vB. Providers
    /// quote this single-input, no-change fee at [`MAINNET_FEE_CEILING`].
    pub fn minimum_fee_of_at(kind: ScriptType, rate: FeeRate) -> u64 {
        Self::minimum_fee_at(&Self::script_of(kind), rate)
    }

    /// A script of type `kind`, over zeroes.
    fn script_of(kind: ScriptType) -> Vec<u8> {
        match kind {
            ScriptType::P2wpkh => [&[0x00, 0x14][..], &[0; 20]].concat(),
            ScriptType::P2wsh => [&[0x00, 0x20][..], &[0; 32]].concat(),
            ScriptType::P2tr => [&[0x51, 0x20][..], &[0; 32]].concat(),
            ScriptType::P2pkh => [&[0x76, 0xa9, 0x14][..], &[0; 20], &[0x88, 0xac]].concat(),
            ScriptType::P2sh => [&[0xa9, 0x14][..], &[0; 20], &[0x87]].concat(),
        }
    }

    /// Whether `policy.min_value` covers a payout to every script type the
    /// policy pays; if not, the first type it does not cover and what that
    /// type needs. A lower minimum would advertise withdrawals the bridge
    /// then refuses, after the wallet has spent the coin.
    pub fn covers_minimum(policy: &WithdrawalPolicy) -> Result<(), (ScriptType, u64)> {
        match policy
            .scripts
            .iter()
            .map(|kind| (*kind, Self::minimum_value_of(*kind)))
            .find(|(_, needed)| policy.min_value.0 < *needed)
        {
            Some(short) => Err(short),
            None => Ok(()),
        }
    }

    pub fn change_script(&self) -> ScriptBuf {
        self.address().script_pubkey()
    }

    /// Build and sign the payout of `value` to `script` for withdrawal
    /// `key`, spending from `utxos` (largest first, as few as cover the
    /// value).
    pub fn build(
        &self,
        utxos: &[(OutPoint, u64)],
        script: &[u8],
        value: u64,
        key: &Digest,
    ) -> Result<SignedPayout, PayoutError> {
        self.build_at(utxos, script, value, key, FeeRate::from_sat_per_kvb(1000))
    }

    // Wait above the ceiling. Only new transactions may choose a rate.
    // Recovery always broadcasts exactly the logged bytes.
    pub(crate) async fn rate(&self) -> Result<Option<FeeRate>, PayoutError> {
        let floor = FeeRate::from_sat_per_kvb(1000);
        if !matches!(self.backend, BitcoinNetwork::Mainnet(_)) {
            return Ok(Some(floor));
        }
        let Some(minimum) = self.backend.mempool_fees().await?.mempool_min else {
            return Ok(None);
        };
        let estimate = self.backend.fee_estimate(6).await?.unwrap_or(floor);
        let rate = minimum.max(estimate).max(floor);
        Ok((rate <= MAINNET_FEE_CEILING).then_some(rate))
    }

    pub(crate) fn build_at(
        &self,
        utxos: &[(OutPoint, u64)],
        script: &[u8],
        value: u64,
        key: &Digest,
        rate: FeeRate,
    ) -> Result<SignedPayout, PayoutError> {
        let have: u64 = utxos.iter().map(|(_, sats)| sats).sum();
        let mut sorted = utxos.to_vec();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut spent = Vec::new();
        let mut total = 0u64;
        for (outpoint, sats) in sorted {
            if total >= value {
                break;
            }
            total += sats;
            spent.push((outpoint, sats));
        }
        if total < value {
            return Err(PayoutError::InsufficientFunds { need: value, have });
        }

        let own_script = self.address().script_pubkey();
        let payout_script = ScriptBuf::from_bytes(script.to_vec());
        let change = total - value;
        let mut output = vec![
            TxOut {
                value: Amount::from_sat(value),
                script_pubkey: payout_script.clone(),
            },
            TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::new_op_return(key),
            },
        ];
        // Change too small to relay as an output is left to the fee.
        let keeps_change = change >= own_script.minimal_non_dust().to_sat();
        // A mainnet lifetime reservation includes the fee. Never spend a
        // dust remainder on top of it. Wait for different inputs instead.
        if matches!(self.backend, BitcoinNetwork::Mainnet(_)) && !keeps_change && change > 0 {
            return Err(PayoutError::BelowDust {
                value: change,
                fee: 0,
            });
        }
        if keeps_change {
            output.push(TxOut {
                value: Amount::from_sat(change),
                script_pubkey: own_script.clone(),
            });
        }
        let mut tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: spent
                .iter()
                .map(|(outpoint, _)| TxIn {
                    previous_output: *outpoint,
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::MAX,
                    witness: Witness::new(),
                })
                .collect(),
            output,
        };
        // The weight without witnesses, the segwit marker and
        // flag, and a key-path witness per input.
        let weight =
            tx.weight().to_wu() + 2 + KEY_SPEND_WITNESS_WEIGHT.to_wu() * tx.input.len() as u64;
        if weight > u64::from(::bitcoin::policy::MAX_STANDARD_TX_WEIGHT) {
            return Err(PayoutError::TooHeavy { weight });
        }
        let fee = rate.fee_for_weight(weight);
        let paid = value.saturating_sub(fee);
        if paid < payout_script.minimal_non_dust().to_sat() {
            return Err(PayoutError::BelowDust { value, fee });
        }
        tx.output[0].value = Amount::from_sat(paid);

        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let prev_outs: Vec<TxOut> = spent
            .iter()
            .map(|(_, sats)| TxOut {
                value: Amount::from_sat(*sats),
                script_pubkey: own_script.clone(),
            })
            .collect();
        for idx in 0..prev_outs.len() {
            taproot_key_spend_sign(&mut tx, idx, &prev_outs, None, &keypair);
        }
        Ok(SignedPayout {
            tx,
            fee: if keeps_change { fee } else { fee + change },
        })
    }

    pub async fn broadcast(&self, tx: &Transaction) -> Result<(), DaError> {
        self.backend.broadcast(tx).await
    }

    pub async fn payout_snapshot(&self) -> Result<(Option<PayoutMempool>, u32), DaError> {
        let mempool = self.backend.payout_mempool(&self.address()).await?;
        Ok((mempool, self.backend.tip_height().await?))
    }

    pub async fn payout_depth(
        &self,
        txid: Txid,
        mempool: Option<&PayoutMempool>,
        tip: u32,
    ) -> Result<Option<u32>, DaError> {
        self.backend
            .payout_depth(txid, &self.address(), &self.descriptor, mempool, tip)
            .await
    }

    /// Wait for the backend to report a broadcast `txid`, so the next
    /// payout's inputs exclude what it spends.
    pub async fn wait_until_ingested(&self, txid: Txid) -> Result<(), PayoutError> {
        for _ in 0..INGEST_ATTEMPTS {
            if self.payout_depth(txid, None, 0).await?.is_some() {
                return Ok(());
            }
            tokio::time::sleep(INGEST_POLL).await;
        }
        Err(PayoutError::NotIngested(txid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::da::network::RpcConfig;
    use ::bitcoin::hashes::Hash;

    fn payer() -> Payer {
        Payer::new(
            SecretKey::from_slice(&[7u8; 32]).unwrap(),
            &BitcoinNetwork::regtest(RpcConfig::new("http://127.0.0.1:18443")),
        )
    }

    fn utxo(n: u8, sats: u64) -> (OutPoint, u64) {
        (OutPoint::new(Txid::from_byte_array([n; 32]), 0), sats)
    }

    #[test]
    fn bounded_rate_is_deducted_from_recipient() {
        let p = payer();
        let inputs = [utxo(1, 5000)];
        let slow = p.build(&inputs, &p2wpkh(), 2000, &[0; 32]).unwrap();
        let fast = p
            .build_at(
                &inputs,
                &p2wpkh(),
                2000,
                &[0; 32],
                FeeRate::from_sat_per_kvb(2000),
            )
            .unwrap();
        assert_eq!(fast.fee, slow.fee * 2);
        assert_eq!(fast.paid() + fast.fee, 2000);
    }

    fn p2wpkh() -> Vec<u8> {
        let mut script = vec![0x00, 0x14];
        script.extend([0xab; 20]);
        script
    }

    /// The payout pays the script the value less the fee, names the
    /// withdrawal key in an `OP_RETURN`, returns the change, and takes
    /// exactly the value out of the bridge's balance at 1 sat/vB.
    #[test]
    fn a_payout_pays_the_script_names_the_key_and_keeps_the_change() {
        let payer = payer();
        let key = [0x5c; 32];
        let signed = payer
            .build(&[utxo(1, 2_000), utxo(2, 50_000)], &p2wpkh(), 10_000, &key)
            .unwrap();
        let tx = &signed.tx;
        assert_eq!(tx.input.len(), 1, "the larger output covers it alone");
        assert_eq!(tx.input[0].previous_output, utxo(2, 0).0);
        assert_eq!(tx.output.len(), 3);
        assert_eq!(tx.output[0].script_pubkey.as_bytes(), p2wpkh());
        assert_eq!(signed.paid(), 10_000 - signed.fee);
        let mut op_return = vec![0x6a, 0x20];
        op_return.extend(key);
        assert_eq!(tx.output[1].script_pubkey.as_bytes(), op_return);
        assert_eq!(tx.output[1].value, Amount::ZERO);
        assert_eq!(tx.output[2].script_pubkey, payer.address().script_pubkey());
        assert_eq!(tx.output[2].value.to_sat(), 40_000);
        // The estimate is the signed transaction's size, rounded up.
        assert_eq!(signed.fee, tx.weight().to_wu().div_ceil(4));
        assert_eq!(tx.input[0].witness.len(), 1);
    }

    #[test]
    fn several_outputs_are_spent_when_one_is_not_enough() {
        let signed = payer()
            .build(
                &[utxo(1, 4_000), utxo(2, 3_000), utxo(3, 6_000)],
                &p2wpkh(),
                9_500,
                &[1; 32],
            )
            .unwrap();
        assert_eq!(signed.tx.input.len(), 2);
        assert_eq!(signed.tx.output.len(), 3);
        assert_eq!(signed.tx.output[2].value.to_sat(), 500);
        assert_eq!(signed.fee, signed.tx.weight().to_wu().div_ceil(4));
    }

    /// Change below the dust limit has no output: it goes to the fee, and
    /// the script is still paid the value less the 1 sat/vB fee.
    #[test]
    fn dust_change_is_left_to_the_fee() {
        let signed = payer()
            .build(&[utxo(1, 10_100)], &p2wpkh(), 10_000, &[1; 32])
            .unwrap();
        assert_eq!(signed.tx.output.len(), 2);
        let size_fee = signed.tx.weight().to_wu().div_ceil(4);
        assert_eq!(signed.paid(), 10_000 - size_fee);
        assert_eq!(signed.fee, size_fee + 100);
        assert_eq!(size_fee, Payer::minimum_fee(&p2wpkh()));
        let minimum = Payer::minimum_value(&p2wpkh());
        assert!(
            payer()
                .build(&[utxo(2, minimum)], &p2wpkh(), minimum, &[2; 32])
                .is_ok()
        );
        assert!(matches!(
            payer().build(&[utxo(2, minimum)], &p2wpkh(), minimum - 1, &[2; 32]),
            Err(PayoutError::BelowDust { .. })
        ));
    }

    /// Each type's minimum is that of a script the type's test recognises,
    /// the default policy covers all five, and a minimum between a type's
    /// dust limit and its payout minimum is named as too low.
    #[test]
    fn a_policy_minimum_must_cover_every_script_type_it_pays() {
        use glass_core::resource::value::Value;
        // Type, dust limit, payout minimum: the figures the example config
        // quotes.
        let all = [
            (ScriptType::P2wpkh, 294, 436),
            (ScriptType::P2wsh, 330, 484),
            (ScriptType::P2tr, 330, 484),
            (ScriptType::P2pkh, 546, 691),
            (ScriptType::P2sh, 540, 683),
        ];
        for (kind, dust, quoted) in all {
            let script = Payer::script_of(kind);
            assert_eq!(ScriptType::of(&script), Some(kind));
            let minimum = Payer::minimum_value_of(kind);
            assert_eq!(minimum, Payer::minimum_fee(&script) + dust);
            assert_eq!(minimum, quoted, "{kind:?}");
            assert!(minimum <= WithdrawalPolicy::default().min_value.0);
        }
        assert_eq!(
            Payer::minimum_value_of(ScriptType::P2wpkh),
            Payer::minimum_value(&p2wpkh())
        );
        let policy = |min: u64, scripts: &[ScriptType]| WithdrawalPolicy {
            scripts: scripts.to_vec(),
            min_value: Value(min),
            max_value: None,
        };
        let every: Vec<_> = all.iter().map(|(kind, ..)| *kind).collect();
        assert_eq!(Payer::covers_minimum(&policy(1_000, &every)), Ok(()));
        let wpkh = Payer::minimum_value_of(ScriptType::P2wpkh);
        assert_eq!(
            Payer::covers_minimum(&policy(400, &[ScriptType::P2wpkh])),
            Err((ScriptType::P2wpkh, wpkh))
        );
        assert_eq!(
            Payer::covers_minimum(&policy(wpkh, &[ScriptType::P2wpkh])),
            Ok(())
        );
        // Enough for P2WPKH, not for the larger P2PKH output beside it.
        assert_eq!(
            Payer::covers_minimum(&policy(wpkh, &[ScriptType::P2wpkh, ScriptType::P2pkh])),
            Err((
                ScriptType::P2pkh,
                Payer::minimum_value_of(ScriptType::P2pkh)
            ))
        );
    }

    #[test]
    fn oversized_payout_is_refused_before_signing_but_consolidated_inputs_work() {
        let payer = payer();
        let fragmented: Vec<_> = (0..2_000)
            .map(|vout| (OutPoint::new(Txid::from_byte_array([1; 32]), vout), 1_000))
            .collect();
        assert!(
            matches!(payer.build(&fragmented, &p2wpkh(), 2_000_000, &[1;32]),
            Err(PayoutError::TooHeavy { weight }) if weight == 460_346 && weight > u64::from(::bitcoin::policy::MAX_STANDARD_TX_WEIGHT))
        );
        let signed = payer
            .build(&[utxo(2, 2_000_000)], &p2wpkh(), 2_000_000, &[1; 32])
            .unwrap();
        assert!(signed.tx.weight().to_wu() <= u64::from(::bitcoin::policy::MAX_STANDARD_TX_WEIGHT));
    }

    #[test]
    fn a_payout_the_bridge_cannot_fund_or_relay_is_refused() {
        let payer = payer();
        assert!(matches!(
            payer.build(&[utxo(1, 4_000)], &p2wpkh(), 5_000, &[1; 32]),
            Err(PayoutError::InsufficientFunds {
                need: 5_000,
                have: 4_000
            })
        ));
        assert!(matches!(
            payer.build(&[utxo(1, 4_000)], &p2wpkh(), 300, &[1; 32]),
            Err(PayoutError::BelowDust { value: 300, .. })
        ));
    }
}
