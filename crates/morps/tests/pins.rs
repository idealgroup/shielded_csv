//! shielded-csv-core's record bytes against morps-scsv's worked history
//! (`morps_scsv::testing::records`, `docs/shielded-csv-sigil-mac.md` §3,
//! §4): each record's digest rebuilt by shielded-csv-core's own function from the
//! payload's fields, and a changed input byte changing it.
//!
//! `coins` has no shielded-csv-core function of its own (it is hashed inside the
//! core, from the record's frontiers), so it is pinned through `core`; the
//! core and the account commitment are rebuilt only where the account's
//! pending tree and history are empty, the one case a frontier is built
//! from a root and count.

use morps_scsv::{
    object::{
        Payload, account, auth, coins, core, ent, excl, fin, gap, id, key_commit as kc,
        key_slot as ks, keys, occ, prep, publ, tag as tg, xi,
    },
    testing::{self, Record, Witness},
};
use shielded_csv_core::{
    account::{AccountRecord, ExcludedPoint, Finalisation, Mode},
    claim::{
        coin::{PendingRoot, ReceivedCoinsRoot},
        sigil::{
            AccountStateCommitment, PublisherId,
            list::{Entry, Tag, key_commit, key_slot, link, tag},
            published_leaf, sigil_digest,
        },
    },
    hash::Digest,
    ledger::{LedgerRef, tree::gap_leaf},
    relations::prepare::{Form, PrepareStatement},
    resource::{
        id::{ID, IDSeed, identity},
        value::Value,
    },
};

fn ledger(p: &Payload, root: morps::app::Field, n: morps::app::Field) -> LedgerRef {
    LedgerRef {
        root: p.digest_at(root),
        n: p.u64(n),
    }
}

/// `f` of `inputs`, and of each input with one byte changed: the digest,
/// which no changed input keeps.
fn sensitive<const N: usize>(inputs: [Digest; N], f: impl Fn(&[Digest; N]) -> Digest) -> Digest {
    let digest = f(&inputs);
    for i in 0..N {
        let mut changed = inputs;
        changed[i][0] ^= 1;
        assert_ne!(f(&changed), digest, "input {i} is not bound");
    }
    digest
}

/// [`sensitive`] for a record that also takes the tag `t`: `f` of `t`, and
/// of `t` with one byte changed, which changes the digest.
fn tag_sensitive(t: Tag, f: impl Fn(&Tag) -> Digest) -> Digest {
    let digest = f(&t);
    let mut changed = t;
    changed[0] ^= 1;
    assert_ne!(f(&changed), digest, "the tag is not bound");
    digest
}

/// A record over the keys `(identity, (nf, c), next)` and nothing else.
fn record_of(identity: Digest, nf: Digest, c: Digest, next: Digest) -> AccountRecord {
    let id = ID {
        randomness: IDSeed([0; 32]),
        ledger: LedgerRef::genesis(),
    };
    AccountRecord {
        identity,
        nf_cur: nf,
        c_cur: c,
        next_slot: next,
        ..AccountRecord::genesis(&id)
    }
}

/// The `KEY_SLOT` record among `slots` whose digest is `cur`.
fn slot_of<'a>(slots: &[&'a Payload], cur: &Digest) -> Option<&'a Payload> {
    slots.iter().copied().find(|s| s.digest() == *cur)
}

/// The core record `co` rebuilt as an account record's: its keys from
/// `keys` and the slot it names among `slots`, its coins from `coins`,
/// where the pending tree and history are empty. `None` otherwise.
fn core_record(
    co: &Payload,
    keys_: &Payload,
    slots: &[&Payload],
    coins_: &Payload,
) -> Option<(AccountRecord, u128)> {
    if keys_.digest() != co.digest_at(core::KEYS) || coins_.digest() != co.digest_at(core::COINS) {
        return None;
    }
    let slot = slot_of(slots, &keys_.digest_at(keys::CUR))?;
    let mut record = record_of(
        keys_.digest_at(keys::ID),
        slot.digest_at(ks::NF),
        slot.digest_at(ks::C),
        keys_.digest_at(keys::NEXT),
    );
    let empty = (record.pending_root(), record.finalisations.reference());
    let pending = PendingRoot {
        root: coins_.digest_at(coins::PENDING_ROOT),
        n: coins_.u64(coins::PENDING_N),
    };
    let history = (co.digest_at(core::HISTORY_ROOT), co.u64(core::HISTORY_N));
    if (pending, history) != empty {
        return None;
    }
    record.received = ReceivedCoinsRoot {
        root: coins_.digest_at(coins::RECV_ROOT),
        n: coins_.u64(coins::RECV_N),
    };
    record.balance = Value(coins_.u64(coins::BALANCE));
    let blind = u128::from_le_bytes(co.get(core::R).try_into().unwrap());
    Some((record, blind))
}

/// Each record's digest is shielded-csv-core's over its fields, and every input
/// is bound.
#[test]
fn shielded_csv_core_rebuilds_every_record_of_the_worked_history() {
    let (_, cases) = testing::history(&testing::network());
    let records = testing::records(&cases);
    let mut checked: Vec<&str> = Vec::new();
    for case in &cases {
        let of = |kind: &str| -> Vec<&Record> {
            records
                .iter()
                .filter(|r| r.case == case.name && r.kind == kind)
                .collect()
        };
        for r in records.iter().filter(|r| r.case == case.name) {
            let p = &r.payload;
            let rebuilt = match r.kind {
                "excl" => Some(sensitive(
                    [
                        p.digest_at(excl::Q),
                        p.digest_at(excl::ANCHOR_ROOT),
                        p.digest_at(excl::X),
                    ],
                    |[q, root, x]| {
                        let anchor = LedgerRef {
                            root: *root,
                            n: p.u64(excl::ANCHOR_N),
                        };
                        ExcludedPoint {
                            q: *q,
                            anchor,
                            x: *x,
                        }
                        .digest()
                    },
                )),
                "key_slot" => Some(sensitive(
                    [p.digest_at(ks::NF), p.digest_at(ks::C)],
                    |[nf, c]| key_slot(nf, c),
                )),
                "key_commit" => Some(sensitive([p.digest_at(kc::K)], |[k]| key_commit(k))),
                "id" => Some(sensitive(
                    [
                        p.digest_at(id::ROOT),
                        p.digest_at(id::NF),
                        p.digest_at(id::C),
                    ],
                    |[root, nf, c]| {
                        identity(
                            &LedgerRef {
                                root: *root,
                                n: p.u64(id::N),
                            },
                            nf,
                            c,
                        )
                    },
                )),
                "xi" => Some(sensitive(
                    [
                        p.digest_at(xi::NF),
                        p.digest_at(xi::CORE),
                        p.digest_at(xi::ANCHOR_ROOT),
                    ],
                    |[nf, co, root]| {
                        sigil_digest(
                            nf,
                            &AccountStateCommitment(*co),
                            &LedgerRef {
                                root: *root,
                                n: p.u64(xi::ANCHOR_N),
                            },
                        )
                    },
                )),
                // The tag is the record digest's first 16 bytes.
                "tag" => Some(sensitive(
                    [p.digest_at(tg::D), p.digest_at(tg::K)],
                    |[d, k]| {
                        let mut digest = r.digest;
                        digest[..16].copy_from_slice(&tag(d, k));
                        digest
                    },
                )),
                "auth" => Some(tag_sensitive(p.tag_at(auth::T), |t| {
                    sensitive([p.digest_at(auth::D)], |[d]| Entry { d: *d, t: *t }.auth())
                })),
                "ent" => Some(tag_sensitive(p.tag_at(ent::T), |t| {
                    sensitive(
                        [p.digest_at(ent::D), p.digest_at(ent::REST)],
                        |[d, rest]| Entry { d: *d, t: *t }.over(rest),
                    )
                })),
                "occ" => Some(sensitive(
                    [p.digest_at(occ::PREV), p.digest_at(occ::SEGMENT)],
                    |[prev, s]| link(prev, s, p.u64(occ::N)),
                )),
                "publ" => Some(sensitive(
                    [
                        p.digest_at(publ::AUTH),
                        p.digest_at(publ::PUBLISHER),
                        p.digest_at(publ::HEAD),
                    ],
                    |[auth, publisher, head]| published_leaf(auth, &PublisherId(*publisher), head),
                )),
                "gap" => Some(sensitive(
                    [
                        p.digest_at(gap::KEY),
                        p.digest_at(gap::NEXT),
                        p.digest_at(gap::HEAD),
                    ],
                    |[k, n, h]| gap_leaf(k, n, h),
                )),
                "fin" => Some(sensitive(
                    [p.digest_at(fin::R), p.digest_at(fin::PUB_ROOT)],
                    |[r, root]| {
                        Finalisation {
                            pending: PendingRoot {
                                root: *r,
                                n: p.u64(fin::N),
                            },
                            published: LedgerRef {
                                root: *root,
                                n: p.u64(fin::PUB_N),
                            },
                        }
                        .leaf()
                    },
                )),
                "keys" => {
                    let slots: Vec<&Payload> = of("key_slot").iter().map(|s| &s.payload).collect();
                    slot_of(&slots, &p.digest_at(keys::CUR)).map(|slot| {
                        let inputs = [
                            p.digest_at(keys::ID),
                            slot.digest_at(ks::NF),
                            slot.digest_at(ks::C),
                            p.digest_at(keys::NEXT),
                        ];
                        sensitive(inputs, |[identity, nf, c, next]| {
                            record_of(*identity, *nf, *c, *next).keys()
                        })
                    })
                }
                "core" => {
                    let slots: Vec<&Payload> = of("key_slot").iter().map(|s| &s.payload).collect();
                    let (k, c) = (of("keys"), of("coins"));
                    let found = (k.first().zip(c.first()))
                        .and_then(|(k, c)| core_record(p, &k.payload, &slots, &c.payload));
                    found.map(|(record, blind)| {
                        let digest = record.core(blind);
                        assert_ne!(record.core(blind ^ 1), digest, "the blind is not bound");
                        digest
                    })
                }
                "account" => {
                    let slots: Vec<&Payload> = of("key_slot").iter().map(|s| &s.payload).collect();
                    let (co, k, c, e) = (of("core"), of("keys"), of("coins"), of("excl"));
                    let opened = co
                        .first()
                        .filter(|co| co.digest == p.digest_at(account::CORE));
                    let point = e.first().filter(|e| e.digest == p.digest_at(account::EXCL));
                    let found = (opened.zip(k.first()).zip(c.first()))
                        .and_then(|((co, k), c)| {
                            core_record(&co.payload, &k.payload, &slots, &c.payload)
                        })
                        .zip(point);
                    found.map(|((mut record, blind), e)| {
                        let e = &e.payload;
                        record.q = e.digest_at(excl::Q);
                        record.anchor = ledger(e, excl::ANCHOR_ROOT, excl::ANCHOR_N);
                        record.x = e.digest_at(excl::X);
                        record.ledger_state = ledger(p, account::STATE_ROOT, account::STATE_N);
                        record.mode = [Mode::None, Mode::Partial, Mode::Own]
                            [usize::from(p.get(account::MODE)[0])];
                        let digest = record.commit(blind).0;
                        let mut other = record.clone();
                        other.ledger_state.root[0] ^= 1;
                        assert_ne!(
                            other.commit(blind).0,
                            digest,
                            "the ledger state is not bound"
                        );
                        digest
                    })
                }
                // Pinned through `core`, which hashes it.
                "coins" => None,
                "prep" => {
                    let prepared = match &case.witness {
                        Witness::Ratchet(w) => &w.prepared,
                        Witness::Receive(w) => match &w.delivered {
                            morps_scsv::transition::Delivered::Prepared(p) => p,
                            morps_scsv::transition::Delivered::Finalised { .. } => {
                                unreachable!("a FIN is no prep")
                            }
                        },
                        _ => unreachable!("a prep is opened by a Ratchet or a Receive"),
                    };
                    let (a, e, x) = (&prepared.auth, &prepared.excl, &prepared.xi);
                    let inputs = [
                        a.digest_at(auth::D),
                        p.digest_at(prep::R),
                        e.digest_at(excl::Q),
                        e.digest_at(excl::X),
                    ];
                    Some(tag_sensitive(a.tag_at(auth::T), |t| {
                        sensitive(inputs, |[d, r, q, xs]| {
                            PrepareStatement::Sigil {
                                entry: Entry { d: *d, t: *t },
                                nf: x.digest_at(xi::NF),
                                core: x.digest_at(xi::CORE),
                                sigil_anchor: ledger(x, xi::ANCHOR_ROOT, xi::ANCHOR_N),
                                excluded: ExcludedPoint {
                                    q: *q,
                                    anchor: ledger(e, excl::ANCHOR_ROOT, excl::ANCHOR_N),
                                    x: *xs,
                                },
                                pending: PendingRoot {
                                    root: *r,
                                    n: p.u64(prep::N),
                                },
                                form: [Form::First, Form::Within]
                                    [usize::from(p.get(prep::FORM)[0])],
                            }
                            .digest()
                        })
                    }))
                }
                kind => panic!("a record kind this test does not know: {kind}"),
            };
            if let Some(digest) = rebuilt {
                assert_eq!(digest, r.digest, "{}: {} differs", case.name, r.kind);
                checked.push(r.kind);
            }
        }
    }
    for kind in [
        "account",
        "core",
        "excl",
        "keys",
        "key_slot",
        "key_commit",
        "id",
        "xi",
        "tag",
        "auth",
        "fin",
        "gap",
        "occ",
        "ent",
        "publ",
        "prep",
    ] {
        assert!(checked.contains(&kind), "{kind} never rebuilt");
    }
}
