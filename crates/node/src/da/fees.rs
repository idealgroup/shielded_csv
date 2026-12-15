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
//! A commit-reveal publication still unconfirmed [`FeePolicy::bump_after`]
//! blocks after its reveal entered the mempool gets its fee raised by a
//! replacement reveal (see [`bump`]); one the mempool refuses for its fee
//! is signed again at the current rate, whatever `bump_after` says (see
//! [`reissue`]).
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
    /// How many blocks a publication may wait in an RPC backend's mempool
    /// before its fee is raised (see [`bump`]); 0 never raises it.
    pub bump_after: u32,
}

impl FeePolicy {
    /// The policy an [`AnnexDa`](super::annex::AnnexDa) has unless it is
    /// given another: 1 sat/vB always, and no estimate asked of the backend
    /// (nothing at all while its mempool minimum is above that).
    pub const FIXED_MIN_RELAY: FeePolicy = FeePolicy {
        floor: FeeRate::MIN_RELAY,
        cap: FeeRate::MIN_RELAY,
        target_blocks: DEFAULT_TARGET_BLOCKS,
        bump_after: 0,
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

/// Fees and virtual size of a set of pending transactions together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Package {
    pub fees: u64,
    pub vsize: u64,
}

/// A fee bump, as [`bump`] plans it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bump {
    /// What the replacement pays.
    pub fee: u64,
    /// The rate the replacement and its ancestors reach together.
    pub rate: FeeRate,
}

/// How a pending reveal's fee is raised: by a replacement of
/// `replacement_vsize` virtual bytes in place of `replaced`, the reveal
/// pending now, which has no descendants. Both spend the same output of
/// `ancestors`, the unconfirmed transactions the reveal depends on (its
/// commit, and any commit whose change that one spends), so the replacement
/// lifts them too: a miner takes them for its fee (child pays for parent).
///
/// It aims for `target`, the rate a new publication would pay now, and at
/// least half again the rate the reveal and its ancestors pay together
/// (and at least the `incremental` relay rate more); at least the floor
/// over its own size, at most the cap: the package pays no more than the
/// cap's fee over its size, rounded down. It also follows BIP 125 as Bitcoin
/// Core applies it to a replacement: it pays more than `replaced` by at
/// least the `incremental` rate over its own size, at a higher rate of its
/// own. `None` when the cap leaves no room for that: the package already
/// pays the cap, or BIP 125 would take it past it.
pub fn bump(
    policy: &FeePolicy,
    target: FeeRate,
    incremental: FeeRate,
    ancestors: Package,
    replaced: Package,
    replacement_vsize: u64,
) -> Option<Bump> {
    let current = FeeRate::of(
        ancestors.fees + replaced.fees,
        ancestors.vsize + replaced.vsize,
    );
    let raised = FeeRate(current.0.saturating_mul(3).div_ceil(2))
        .max(FeeRate(current.0.saturating_add(incremental.0)));
    let aim = target.max(policy.floor).max(raised).min(policy.cap);
    if aim <= current {
        return None;
    }
    let vsize = ancestors.vsize + replacement_vsize;
    // The most the package may pay in whole satoshis: the cap's fee rounded
    // down, as the aim's rounded up can pass a fractional cap by a fraction
    // of a satoshi.
    let budget = (u128::from(policy.cap.0) * u128::from(vsize) / 1000)
        .try_into()
        .unwrap_or(u64::MAX);
    let fee = (aim.fee(vsize).min(budget).saturating_sub(ancestors.fees))
        .max(policy.floor.fee(replacement_vsize))
        .max(replaced.fees + incremental.fee(replacement_vsize))
        .max(FeeRate(FeeRate::of(replaced.fees, replaced.vsize).0 + 1).fee(replacement_vsize));
    (ancestors.fees + fee <= budget).then(|| Bump {
        fee,
        rate: FeeRate::of(ancestors.fees + fee, vsize),
    })
}

/// What a reveal signed again pays when no mempool has the one before it
/// (see [`AnnexDa::reissue`](super::annex::AnnexDa::reissue)): `target`,
/// the rate a new publication pays now, over its own `vsize`, and enough
/// more to lift `ancestors`, its commit and what that chains on while they
/// are pending, to `target` with it. Nothing is replaced, so BIP 125 does
/// not apply; `target` is already between the policy's floor and cap.
pub fn reissue(target: FeeRate, ancestors: Package, vsize: u64) -> Bump {
    let fee = (target
        .fee(ancestors.vsize + vsize)
        .saturating_sub(ancestors.fees))
    .max(target.fee(vsize));
    Bump {
        fee,
        rate: FeeRate::of(ancestors.fees + fee, ancestors.vsize + vsize),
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
    /// The node's incremental relay fee rate (`incrementalrelayfee`): what
    /// a replacement pays on top of what it replaces, per virtual byte of
    /// its own.
    pub incremental: Option<FeeRate>,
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
            bump_after: 3,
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

    fn policy() -> FeePolicy {
        FeePolicy {
            floor: FeeRate::from_sat_per_kvb(2_000),
            cap: FeeRate::from_sat_per_kvb(50_000),
            target_blocks: 3,
            bump_after: 3,
        }
    }

    /// A replacement lifts the reveal and its ancestors to the target, or
    /// to half again what they paid when the target is no higher; never
    /// past the cap, and not at all once they pay it.
    #[test]
    fn a_replacement_lifts_the_package_to_the_rate_aimed_for() {
        let policy = policy();
        let rate = FeeRate::from_sat_per_kvb;
        let incremental = FeeRate::from_sat_per_kvb(100);
        // A commit of 200 vB and a reveal of 800 vB, both at 2 sat/vB; the
        // replacement adds an input, 858 vB.
        let ancestors = Package {
            fees: 400,
            vsize: 200,
        };
        let replaced = Package {
            fees: 1_600,
            vsize: 800,
        };
        let raised = bump(&policy, rate(10_000), incremental, ancestors, replaced, 858).unwrap();
        // 10 sat/vB over 1058 vB, less the 400 the commit pays.
        assert_eq!((raised.fee, raised.rate), (10_180, rate(10_000)));

        // A target no higher: half again, 3 sat/vB.
        for target in [rate(1_000), rate(2_000), rate(2_500)] {
            let raised = bump(&policy, target, incremental, ancestors, replaced, 858).unwrap();
            assert_eq!((raised.fee, raised.rate), (2_774, rate(3_000)));
        }
        // A target past the cap stops at it.
        let capped = bump(&policy, rate(80_000), incremental, ancestors, replaced, 858).unwrap();
        assert_eq!((capped.fee, capped.rate), (52_500, rate(50_000)));
        // At the cap already: nothing.
        let full = Package {
            fees: 40_000,
            vsize: 800,
        };
        let rich = Package {
            fees: 10_000,
            vsize: 200,
        };
        assert_eq!(
            bump(&policy, rate(80_000), incremental, rich, full, 858),
            None
        );
    }

    /// Whatever the ancestors pay, the replacement pays more than the reveal
    /// by the incremental rate over its own size, at a higher rate of its
    /// own (BIP 125 as Bitcoin Core applies it), and at least the floor;
    /// when the cap leaves no room for that, there is none.
    #[test]
    fn a_replacement_follows_bip_125() {
        let policy = policy();
        let rate = FeeRate::from_sat_per_kvb;
        // A confirmed commit: no ancestors.
        let none = Package { fees: 0, vsize: 0 };
        let replaced = Package {
            fees: 1_600,
            vsize: 800,
        };
        for incremental in [rate(100), rate(1_000), rate(20_000)] {
            for target in [rate(1_000), rate(5_000), rate(30_000)] {
                let Some(raised) = bump(&policy, target, incremental, none, replaced, 858) else {
                    continue;
                };
                assert!(
                    raised.fee >= replaced.fees + incremental.fee(858),
                    "{raised:?}"
                );
                assert!(FeeRate::of(raised.fee, 858) > FeeRate::of(1_600, 800));
                assert!(raised.fee >= policy.floor.fee(858));
                assert!(raised.rate <= policy.cap);
            }
        }
        // A large incremental relay rate sets how far the package rises:
        // 2 + 20 sat/vB over 1058 vB, less the 400 the commit pays.
        let ancestors = Package {
            fees: 400,
            vsize: 200,
        };
        let steep = bump(&policy, rate(1_000), rate(20_000), ancestors, replaced, 858).unwrap();
        assert_eq!((steep.fee, steep.rate), (22_876, rate(22_000)));
        // A cap the replacement's least fee would pass: none is made.
        let tight = FeePolicy {
            cap: rate(3_200),
            ..policy
        };
        assert_eq!(
            bump(&tight, rate(1_000), rate(5_000), ancestors, replaced, 858),
            None
        );
    }

    /// A reveal signed again pays the target over its own size, and lifts
    /// a pending commit that pays less to it, but never pays less than the
    /// target itself for one that pays more.
    #[test]
    fn a_reveal_signed_again_pays_the_target() {
        let rate = FeeRate::from_sat_per_kvb;
        let none = Package { fees: 0, vsize: 0 };
        assert_eq!(
            reissue(rate(5_000), none, 300),
            Bump {
                fee: 1_500,
                rate: rate(5_000)
            }
        );
        let cheap = Package {
            fees: 200,
            vsize: 200,
        };
        assert_eq!(
            reissue(rate(5_000), cheap, 300),
            Bump {
                fee: 2_300,
                rate: rate(5_000)
            }
        );
        let rich = Package {
            fees: 4_000,
            vsize: 200,
        };
        assert_eq!(
            reissue(rate(5_000), rich, 300),
            Bump {
                fee: 1_500,
                rate: rate(11_000)
            }
        );
    }

    /// A fractional cap bounds the package by its fee rounded down: at
    /// 2.5 sat/vB over 411 vB, 1,027 sats, which still pays BIP 125's
    /// minimums, and not 1,028, which rounding the cap's fee up would aim
    /// for and the cap would then refuse.
    #[test]
    fn a_fractional_cap_bounds_the_package_in_whole_satoshis() {
        let rate = FeeRate::from_sat_per_kvb;
        let policy = FeePolicy {
            floor: rate(1_000),
            cap: rate(2_500),
            target_blocks: 3,
            bump_after: 3,
        };
        // A commit of 150 vB and a reveal of 200 vB at 1 sat/vB; the
        // replacement adds an input, 261 vB: 411 vB with the commit.
        let ancestors = Package {
            fees: 150,
            vsize: 150,
        };
        let replaced = Package {
            fees: 200,
            vsize: 200,
        };
        let raised = bump(&policy, rate(10_000), rate(1_000), ancestors, replaced, 261).unwrap();
        assert_eq!(raised.fee + ancestors.fees, 1_027);
        assert!(raised.fee >= replaced.fees + rate(1_000).fee(261));
        assert!(raised.rate <= policy.cap);
    }
}
