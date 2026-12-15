//! Fee rates for the DA layer's transactions.
//!
//! A publication pays one fee rate on every transaction it signs: the annex
//! transaction, or the commit and its reveal. [`FeePolicy::choose`] picks it
//! from what the backend says: on an RPC backend Bitcoin Core's
//! `estimatesmartfee` for [`FeePolicy::target_blocks`], raised to the
//! policy's floor and to the node's own mempool minimum, and lowered to its
//! cap. The mempool minimum is asked for apart from the estimate, so it
//! binds also under a [fixed](FeePolicy::fixed) policy, which asks for no
//! estimate. Esplora is asked for neither: a publication there pays the
//! floor, which on Mutinynet's one-sat blocks always confirms.
//!
//! Rates are kept in satoshis per 1000 virtual bytes, Bitcoin Core's own
//! unit, and a fee is the rate times the transaction's virtual size rounded
//! up, then rounded up itself: exactly what Core requires of a transaction
//! at that rate, so a fee computed here is never a satoshi short of it.

/// A fee rate, in satoshis per 1000 virtual bytes (sat/kvB).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FeeRate(u64);

impl FeeRate {
    /// 1 sat/vB: Bitcoin Core's long-standing minimum relay fee rate, and the
    /// least a publication pays.
    pub const MIN_RELAY: FeeRate = FeeRate(1_000);

    pub const fn from_sat_per_kvb(sat_per_kvb: u64) -> Self {
        Self(sat_per_kvb)
    }

    pub const fn sat_per_kvb(self) -> u64 {
        self.0
    }

    /// A rate given in sat/vB, as a config file writes it, to the nearest
    /// sat/kvB; `None` unless it is finite and positive.
    pub fn from_sat_per_vb(sat_per_vb: f64) -> Option<Self> {
        let sat_per_kvb = (sat_per_vb * 1000.0).round();
        (sat_per_vb.is_finite() && sat_per_kvb >= 1.0 && sat_per_kvb <= u64::MAX as f64)
            .then_some(Self(sat_per_kvb as u64))
    }

    /// A rate Bitcoin Core reports in BTC/kvB.
    pub fn from_btc_per_kvb(btc_per_kvb: f64) -> Option<Self> {
        let sats = (btc_per_kvb * 100_000_000.0).round();
        (btc_per_kvb.is_finite() && sats >= 0.0 && sats <= u64::MAX as f64)
            .then_some(Self(sats as u64))
    }

    /// The fee a transaction of `vsize` virtual bytes pays at this rate,
    /// rounded up.
    pub fn fee(self, vsize: u64) -> u64 {
        (u128::from(self.0) * u128::from(vsize))
            .div_ceil(1000)
            .try_into()
            .unwrap_or(u64::MAX)
    }

    /// The fee a transaction of `weight` weight units pays: by its virtual
    /// size, the weight divided by four and rounded up.
    pub fn fee_for_weight(self, weight: u64) -> u64 {
        self.fee(weight.div_ceil(4))
    }

    /// The rate `fee` pays for `vsize` virtual bytes, rounded down.
    pub fn of(fee: u64, vsize: u64) -> Self {
        match vsize {
            0 => Self(u64::MAX),
            _ => Self(
                (u128::from(fee) * 1000 / u128::from(vsize))
                    .try_into()
                    .unwrap_or(u64::MAX),
            ),
        }
    }
}

impl core::fmt::Display for FeeRate {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{:03} sat/vB", self.0 / 1000, self.0 % 1000)
    }
}

/// What a publisher pays: the `fee_*` settings of `[publisher]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeePolicy {
    /// The least rate a publication pays, and what it pays when the backend
    /// has no estimate. At least [`FeeRate::MIN_RELAY`].
    pub floor: FeeRate,
    /// The most rate a publication pays: a higher estimate is lowered to it,
    /// and a node whose mempool takes nothing below a higher rate gets no
    /// publication at all. At least `floor`.
    pub cap: FeeRate,
    /// The confirmation target, in blocks, `estimatesmartfee` is asked for.
    pub target_blocks: u16,
}

impl FeePolicy {
    /// The policy an [`AnnexDa`](super::annex::AnnexDa) has unless it is
    /// given another: 1 sat/vB always, and no estimate asked of the backend
    /// (nothing at all while its mempool minimum is above that).
    pub const FIXED_MIN_RELAY: FeePolicy = FeePolicy {
        floor: FeeRate::MIN_RELAY,
        cap: FeeRate::MIN_RELAY,
        target_blocks: DEFAULT_TARGET_BLOCKS,
    };

    /// Whether a publication always pays the floor, so the backend need not
    /// be asked for an estimate; its mempool minimum still binds.
    pub fn fixed(&self) -> bool {
        self.floor >= self.cap
    }

    /// The rate a publication pays, given the backend's `estimate` (`None`
    /// when it has none) and the least rate its mempool takes now
    /// (`mempool_min`, `None` when it does not say): the estimate, or the
    /// floor without one, at least the floor and the mempool minimum, at
    /// most the cap. A mempool minimum above the cap is the error: no
    /// publication the policy allows would enter that mempool.
    pub fn choose(
        &self,
        estimate: Option<FeeRate>,
        mempool_min: Option<FeeRate>,
    ) -> Result<FeeRate, FeeRate> {
        let mempool_min = mempool_min.unwrap_or(FeeRate(0));
        if mempool_min > self.cap {
            return Err(mempool_min);
        }
        Ok(estimate
            .unwrap_or(self.floor)
            .max(self.floor)
            .max(mempool_min)
            .min(self.cap))
    }
}

/// `estimatesmartfee`'s confirmation target unless `[publisher]
/// fee_target_blocks` sets another: six blocks, about an hour on mainnet.
pub const DEFAULT_TARGET_BLOCKS: u16 = 6;

/// What the node's mempool takes now (see
/// [`BitcoinNetwork::mempool_fees`](super::network::BitcoinNetwork::mempool_fees)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MempoolFees {
    /// The least rate the node's mempool takes now (`mempoolminfee`).
    pub mempool_min: Option<FeeRate>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// At 1 sat/vB the fee is the virtual size, the weight divided by four
    /// and rounded up: what publications have always paid. At any other
    /// rate it is never less than Bitcoin Core asks of that virtual size.
    #[test]
    fn a_fee_is_the_rate_times_the_rounded_up_virtual_size() {
        for weight in [0, 1, 3, 4, 5, 401, 1_000, 399_999] {
            assert_eq!(
                FeeRate::MIN_RELAY.fee_for_weight(weight),
                weight.div_ceil(4)
            );
        }
        // 2.5 sat/vB over 401 WU: 101 vB, so 252.5 sats, rounded up. A rate
        // applied to the weight instead would pay 251, two short.
        let rate = FeeRate::from_sat_per_vb(2.5).unwrap();
        assert_eq!(rate.fee_for_weight(401), 253);
        assert_eq!(FeeRate::of(253, 101), FeeRate::from_sat_per_kvb(2_504));
        assert_eq!(FeeRate::of(1, 0), FeeRate::from_sat_per_kvb(u64::MAX));
        assert_eq!(rate.to_string(), "2.500 sat/vB");
    }

    #[test]
    fn rates_parse_from_the_units_they_are_written_in() {
        assert_eq!(FeeRate::from_sat_per_vb(1.0), Some(FeeRate::MIN_RELAY));
        assert_eq!(
            FeeRate::from_sat_per_vb(0.1),
            Some(FeeRate::from_sat_per_kvb(100))
        );
        for bad in [0.0, -1.0, 0.0004, f64::NAN, f64::INFINITY] {
            assert_eq!(FeeRate::from_sat_per_vb(bad), None, "{bad}");
        }
        assert_eq!(
            FeeRate::from_btc_per_kvb(0.00012345),
            Some(FeeRate::from_sat_per_kvb(12_345))
        );
        assert_eq!(FeeRate::from_btc_per_kvb(-0.1), None);
    }

    /// The estimate, kept between the floor and the cap and raised to the
    /// mempool's minimum; the floor without an estimate; no rate at all
    /// when the mempool takes nothing the cap allows.
    #[test]
    fn the_rate_chosen_stays_between_the_floor_and_the_cap() {
        let rate = |sat_per_vb: u64| FeeRate::from_sat_per_kvb(sat_per_vb * 1000);
        let policy = FeePolicy {
            floor: rate(2),
            cap: rate(50),
            target_blocks: 3,
        };
        assert!(!policy.fixed());
        assert_eq!(policy.choose(Some(rate(7)), None), Ok(rate(7)));
        assert_eq!(policy.choose(Some(rate(1)), None), Ok(rate(2)));
        assert_eq!(policy.choose(Some(rate(80)), None), Ok(rate(50)));
        assert_eq!(policy.choose(None, None), Ok(rate(2)));
        assert_eq!(policy.choose(None, Some(rate(5))), Ok(rate(5)));
        assert_eq!(policy.choose(Some(rate(7)), Some(rate(5))), Ok(rate(7)));
        assert_eq!(policy.choose(Some(rate(7)), Some(rate(50))), Ok(rate(50)));
        assert_eq!(policy.choose(Some(rate(7)), Some(rate(51))), Err(rate(51)));
        assert!(FeePolicy::FIXED_MIN_RELAY.fixed());
        assert_eq!(
            FeePolicy::FIXED_MIN_RELAY.choose(Some(rate(30)), None),
            Ok(FeeRate::MIN_RELAY)
        );
    }
}
