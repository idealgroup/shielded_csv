//! BOLT11 invoice parsing for the Lightning payout service and the wallets
//! that pay through it.
//!
//! Invoice parsing only: nothing here is a protocol commitment, a hash
//! preimage or a wire format. A Lightning payment is an ordinary Shielded CSV
//! payment to the Lightning payout service's wallet; the service pays the invoice
//! itself. Callers check an invoice's remaining lifetime against their own
//! needs from [`LightningInvoiceInfo::expires_at`].

use bitcoin::hashes::Hash;
use lightning_invoice::{Bolt11Invoice, Currency};

use crate::{claim::withdrawal::L1Network, hash::Digest, resource::value::Value};

/// Longest BOLT11 invoice accepted by the invoice parser.
pub const MAX_INVOICE_BYTES: usize = lightning_invoice::MAX_LENGTH;

/// Validated BOLT11 invoice, with canonical lowercase encoding.
///
/// An invoice either names no amount, and the payer chooses what it pays,
/// or names exactly the amount paid ([`LightningInvoiceInfo::check_amount`]):
/// LNURL-pay services (Lightning addresses) answer with invoices for the
/// amount asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LightningInvoiceInfo {
    /// Compressed node key recovered from the signed invoice, for route estimates.
    pub payee: [u8; 33],
    pub payment_hash: Digest,
    pub expires_at: u64,
    pub invoice: String,
    /// The amount the invoice itself names, in millisatoshis, if any.
    pub amount_msat: Option<u64>,
    /// The SHA-256 of the description the invoice commits to by hash (`h`),
    /// if it commits to one that way: LNURL-pay's metadata hash.
    pub description_hash: Option<Digest>,
    /// The invoice's route hints (`r` fields), in invoice order: the private
    /// channels its payee is reached by, which the public graph does not know.
    pub route_hints: Vec<InvoiceRouteHint>,
}

/// One route hint of an invoice: a path of channels ending at the payee, which
/// a payer reaches the first hop's source node to take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceRouteHint {
    /// The hint's hops in order, from its entry node towards the payee.
    pub hops: Vec<InvoiceRouteHop>,
}

/// One hop of an [`InvoiceRouteHint`]: the node that forwards over the hop's
/// channel, towards the next hop's source or the payee, and what it charges
/// for the amount it forwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvoiceRouteHop {
    /// Compressed node key of the hop's source, the node that forwards.
    pub source: [u8; 33],
    /// Flat fee, in millisatoshis.
    pub base_msat: u32,
    /// Fee in millionths of the amount forwarded.
    pub proportional_millionths: u32,
}

/// The SHA-256 of LNURL-pay `metadata`, which an invoice made under it
/// commits to as its description hash (LUD-06).
pub fn lnurl_metadata_hash(metadata: &str) -> [u8; 32] {
    bitcoin::hashes::sha256::Hash::hash(metadata.as_bytes()).to_byte_array()
}

impl LightningInvoiceInfo {
    /// Check the Lightning node's success evidence against the signed invoice.
    pub fn verifies_preimage(&self, preimage: &Digest) -> bool {
        bitcoin::hashes::sha256::Hash::hash(preimage).to_byte_array() == self.payment_hash
    }

    /// Whether this invoice may be one made under LNURL-pay `metadata`: it
    /// commits to no description by hash, or to that metadata's SHA-256
    /// (LUD-06).
    pub fn commits_to_metadata(&self, metadata: &str) -> bool {
        self.description_hash
            .is_none_or(|hash| hash == lnurl_metadata_hash(metadata))
    }

    /// Whether `amount` is one this invoice can be paid with: positive, and
    /// the invoice's own amount if it names one. Returns it in millisatoshis.
    pub fn check_amount(&self, amount: Value) -> Result<u64, LightningInvoiceError> {
        check_invoice_amount(self.amount_msat, amount)
    }
}

/// Why an invoice or a caller-selected Lightning amount is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightningInvoiceError {
    Invalid,
    AmountMismatch,
    WrongNetwork,
    Expired,
    Overflow,
    InvalidAmount,
}

impl std::fmt::Display for LightningInvoiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "not a valid signed BOLT11 Lightning invoice",
            Self::AmountMismatch => "the Lightning invoice asks for a different amount",
            Self::WrongNetwork => "a Lightning invoice of another network",
            Self::Expired => "the Lightning invoice has expired",
            Self::Overflow => "the Lightning amount or invoice expiry overflows",
            Self::InvalidAmount => "the Lightning amount must be positive",
        })
    }
}

impl std::error::Error for LightningInvoiceError {}

fn signed_invoice(invoice: &str) -> Result<Bolt11Invoice, LightningInvoiceError> {
    if invoice.len() > MAX_INVOICE_BYTES {
        return Err(LightningInvoiceError::Invalid);
    }
    // Bolt11Invoice's FromStr checks the signature and required fields.
    invoice.parse().map_err(|_| LightningInvoiceError::Invalid)
}

fn check_invoice_amount(
    invoice_msat: Option<u64>,
    amount: Value,
) -> Result<u64, LightningInvoiceError> {
    let msat = validate_lightning_amount(amount)?;
    if invoice_msat.is_some_and(|invoice| invoice != msat) {
        return Err(LightningInvoiceError::AmountMismatch);
    }
    Ok(msat)
}

/// Validate a signed invoice against a configured Bitcoin network
/// and a caller-supplied Unix timestamp. No clock or network access is used.
/// BOLT11's signet prefix cannot distinguish custom signets such as Mutinynet;
/// routing and the connected Lightning node must enforce that distinction.
pub fn parse_lightning_invoice(
    invoice: &str,
    expected_network: Option<L1Network>,
    now: u64,
) -> Result<LightningInvoiceInfo, LightningInvoiceError> {
    let parsed = signed_invoice(invoice.trim())?;
    let expected_currency = expected_network.map(|network| match network {
        L1Network::Bitcoin => Currency::Bitcoin,
        L1Network::Testnet | L1Network::Testnet4 => Currency::BitcoinTestnet,
        L1Network::Signet => Currency::Signet,
        L1Network::Regtest => Currency::Regtest,
    });
    if expected_currency.is_some_and(|currency| parsed.currency() != currency) {
        return Err(LightningInvoiceError::WrongNetwork);
    }
    let expires_at = parsed
        .expires_at()
        .ok_or(LightningInvoiceError::Overflow)?
        .as_secs();
    if now >= expires_at {
        return Err(LightningInvoiceError::Expired);
    }
    Ok(LightningInvoiceInfo {
        payee: parsed.get_payee_pub_key().serialize(),
        payment_hash: parsed.payment_hash().to_byte_array(),
        expires_at,
        invoice: parsed.to_string(),
        amount_msat: parsed.amount_milli_satoshis(),
        description_hash: match parsed.description() {
            lightning_invoice::Bolt11InvoiceDescriptionRef::Hash(hash) => {
                Some(hash.0.to_byte_array())
            }
            lightning_invoice::Bolt11InvoiceDescriptionRef::Direct(_) => None,
        },
        route_hints: parsed
            .route_hints()
            .into_iter()
            .map(|hint| InvoiceRouteHint {
                hops: hint
                    .0
                    .iter()
                    .map(|hop| InvoiceRouteHop {
                        source: hop.src_node_id.serialize(),
                        base_msat: hop.fees.base_msat,
                        proportional_millionths: hop.fees.proportional_millionths,
                    })
                    .collect(),
            })
            .collect(),
    })
}

/// Return the selected amount in millisatoshis, rejecting zero and overflow
/// before a wallet spends its coin or a service calls a Lightning node.
pub fn validate_lightning_amount(amount: Value) -> Result<u64, LightningInvoiceError> {
    if amount.0 == 0 {
        return Err(LightningInvoiceError::InvalidAmount);
    }
    amount
        .0
        .checked_mul(1_000)
        .ok_or(LightningInvoiceError::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use secp256k1::{SECP256K1, SecretKey};

    fn invoice(currency: Currency, amount: Option<u64>, expiry: u64) -> String {
        let mut builder = lightning_invoice::InvoiceBuilder::new(currency)
            .description("Shielded CSV invoice fixture".to_owned())
            .payment_hash(bitcoin::hashes::sha256::Hash::hash(&[7u8; 32]))
            .payment_secret(lightning_invoice::PaymentSecret([8u8; 32]))
            .duration_since_epoch(std::time::Duration::from_secs(1_700_000_000))
            .expiry_time(std::time::Duration::from_secs(expiry))
            .min_final_cltv_expiry_delta(18);
        if let Some(amount) = amount {
            builder = builder.amount_milli_satoshis(amount);
        }
        builder
            .build_signed(|message| {
                SECP256K1
                    .sign_ecdsa_recoverable(message, &SecretKey::from_slice(&[9u8; 32]).unwrap())
            })
            .unwrap()
            .to_string()
    }

    #[test]
    fn invoices_validate_signature_network_expiry_amount_and_canonical_text() {
        let invoice = invoice(Currency::Signet, None, 3_600);
        let checked = parse_lightning_invoice(
            &invoice.to_uppercase(),
            Some(L1Network::Signet),
            1_700_000_001,
        )
        .unwrap();
        assert_eq!(checked.invoice, invoice);
        assert_eq!(checked.expires_at, 1_700_003_600);
        assert!(checked.verifies_preimage(&[7u8; 32]));
        assert!(!checked.verifies_preimage(&[6u8; 32]));
        assert_eq!(
            parse_lightning_invoice(&invoice, Some(L1Network::Bitcoin), 1_700_000_001),
            Err(LightningInvoiceError::WrongNetwork)
        );
        assert_eq!(
            parse_lightning_invoice(&invoice, None, 1_700_003_600),
            Err(LightningInvoiceError::Expired)
        );
        assert_eq!(
            parse_lightning_invoice("lnbad", None, 0),
            Err(LightningInvoiceError::Invalid)
        );
        assert_eq!(
            parse_lightning_invoice(&"x".repeat(MAX_INVOICE_BYTES + 1), None, 0),
            Err(LightningInvoiceError::Invalid)
        );
        let mut invalid = invoice.into_bytes();
        let last = invalid.len() - 1;
        invalid[last] = if invalid[last] == b'q' { b'p' } else { b'q' };
        assert_eq!(
            parse_lightning_invoice(std::str::from_utf8(&invalid).unwrap(), None, 0),
            Err(LightningInvoiceError::Invalid)
        );
        assert_eq!(checked.amount_msat, None);
        assert_eq!(checked.check_amount(Value(5)), Ok(5_000));
        let amounted = parse_lightning_invoice(
            &self::invoice(Currency::Signet, Some(21_000), 3_600),
            None,
            0,
        )
        .unwrap();
        assert_eq!(amounted.amount_msat, Some(21_000));
        assert_eq!(amounted.check_amount(Value(21)), Ok(21_000));
        assert_eq!(
            amounted.check_amount(Value(22)),
            Err(LightningInvoiceError::AmountMismatch)
        );
        assert_eq!(
            amounted.check_amount(Value(0)),
            Err(LightningInvoiceError::InvalidAmount)
        );
        assert_eq!(checked.description_hash, None);
        let hashed = lightning_invoice::InvoiceBuilder::new(Currency::Signet)
            .description_hash(bitcoin::hashes::sha256::Hash::hash(b"[]"))
            .payment_hash(bitcoin::hashes::sha256::Hash::hash(&[7u8; 32]))
            .payment_secret(lightning_invoice::PaymentSecret([8u8; 32]))
            .duration_since_epoch(std::time::Duration::from_secs(1_700_000_000))
            .min_final_cltv_expiry_delta(18)
            .build_signed(|message| {
                SECP256K1
                    .sign_ecdsa_recoverable(message, &SecretKey::from_slice(&[9u8; 32]).unwrap())
            })
            .unwrap()
            .to_string();
        let parsed = parse_lightning_invoice(&hashed, None, 0).unwrap();
        assert!(parsed.commits_to_metadata("[]"));
        assert!(!parsed.commits_to_metadata("[[]]"));
        assert!(
            checked.commits_to_metadata("anything"),
            "no description hash"
        );
        assert_eq!(
            parse_lightning_invoice(&hashed, None, 0)
                .unwrap()
                .description_hash,
            Some(bitcoin::hashes::sha256::Hash::hash(b"[]").to_byte_array())
        );
        assert_eq!(
            parse_lightning_invoice(
                &self::invoice(Currency::Simnet, None, 3_600),
                Some(L1Network::Regtest),
                0
            ),
            Err(LightningInvoiceError::WrongNetwork)
        );
        assert!(
            parse_lightning_invoice(
                &self::invoice(Currency::BitcoinTestnet, None, 3_600),
                Some(L1Network::Testnet4),
                0
            )
            .is_ok()
        );
        assert!(checked.route_hints.is_empty());
        assert_eq!(validate_lightning_amount(Value(1)), Ok(1_000));
        assert_eq!(
            validate_lightning_amount(Value(0)),
            Err(LightningInvoiceError::InvalidAmount)
        );
        assert_eq!(
            validate_lightning_amount(Value(u64::MAX)),
            Err(LightningInvoiceError::Overflow)
        );
    }

    #[test]
    fn invoices_carry_their_route_hints_in_order() {
        let key = |i: u8| {
            secp256k1::PublicKey::from_secret_key(
                SECP256K1,
                &SecretKey::from_slice(&[i; 32]).unwrap(),
            )
            .serialize()
        };
        let hop = |i, base_msat, proportional_millionths| InvoiceRouteHop {
            source: key(i),
            base_msat,
            proportional_millionths,
        };
        let hints = vec![
            InvoiceRouteHint {
                hops: vec![hop(1, 1_000, 100)],
            },
            InvoiceRouteHint {
                hops: vec![hop(2, 0, 2_500), hop(3, 7, 1)],
            },
        ];
        let invoice = crate::testing::lightning_invoice_routed(
            L1Network::Signet,
            [7; 32],
            1_700_000_000,
            3_600,
            Some(21_000),
            &hints,
        );
        let parsed = parse_lightning_invoice(&invoice, Some(L1Network::Signet), 0).unwrap();
        assert_eq!(parsed.route_hints, hints);
        assert_eq!(parsed.payee, key(9));
    }
}
