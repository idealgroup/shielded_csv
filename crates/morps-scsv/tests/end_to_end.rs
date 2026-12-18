//! **Every relation through keygen and a proof, on the family `{A, P}`,
//! through `morps` alone** (`docs/shielded-csv-relations.md` §6,
//! `MORPS docs/public-api.md` §3.4): the worked history of
//! `morps_scsv::testing::history`, from a deposit's receipt through a send,
//! two Prepares and a ratchet to a second account's two receipts, each
//! proof judged and made by its role's prover over its children's files and
//! decided by the family's verifier at its role and state; then the lies of
//! a coin, an account and a Prepare, by files through `Prover::check` and
//! forged through `Prover::forge`; the history under a second network
//! from the one key directory, each network's proofs refused at the
//! other's; and the family's key, rows and proof sizes pinned. The proof-system tests that used this family as a workload
//! are `morps-snark`'s, on a synthetic family of its shape (D361).
//!
//! ```text
//! cargo test --profile check-release -p morps-scsv --test end_to_end -- --nocapture
//! ```

use morps::app::Step;
use morps::testing::{Forged, fill_selector};
use morps::{Error, RoleId};
use morps_scsv::testing::Witness;
use morps_scsv::{A, ACCOUNT_CLASS, P, account_rows, prepare_rows};

#[allow(dead_code, reason = "shared by path with `coin.rs`")]
mod history;

use expect_test::expect;
use history::{OTHER_WINDOW, at, contested, fixture, other, seed};

/// A forged proof's refusal: its opening's terminal relation.
const OPENING: Error = Error::Rejected { at: "opening" };

/// **Every proof is decided at its role**: each proof of the history is
/// accepted at its role and state, and refused as the other role and at
/// another state; a forged state through `A`'s header's slot is refused by
/// the judge and, forged over two empty slots, by the verifier.
#[test]
fn every_proof_is_decided_at_its_role() {
    let f = fixture();
    for (n, c) in f.cases.iter().enumerate() {
        let (role, state, file) = (f.role(n), &c.filled.step.state, &f.files[n]);
        f.verifier.verify(file, role, state).unwrap_or_else(|e| panic!("{}: {e}", c.name));
        let other = RoleId(1 - role.0);
        assert_eq!(f.verifier.verify(file, other, state), Err(Error::Role { expected: other, found: role }), "{}: the other role", c.name);
        assert!(matches!(f.verifier.verify(file, role, &[7; 32]), Err(Error::Header(_))), "{}: another state", c.name);
    }

    let mut payloads = vec![[0u8; 128]; ACCOUNT_CLASS.hashes as usize];
    fill_selector(&mut payloads[ACCOUNT_CLASS.hashes as usize - 1], 7, ACCOUNT_CLASS.lg_t);
    let forged = Step { state: [0x41; 32], payloads };
    assert!(matches!(f.a.check([None, None], &forged), Err(Error::Step(_))), "the header's slot: the judge passed it");
    let proof = f.a.forge([Forged::Empty, Forged::Empty], &forged, seed(92)).expect("the forged proof");
    assert_eq!(f.verifier.verify(&proof, A, &forged.state), Err(OPENING), "the header's slot");
}

/// **The contested history is proved** (`docs/shielded-csv-sigil-mac.md`
/// §7): Disprove over 112 entries in three blocks and 58 in the sigil's
/// own, the `within` statement they lead to taken by a receipt and a
/// ratchet, and an exclusion past a list that left the window, each proof
/// made over its children's files and accepted at its role and state.
#[test]
fn the_contested_history_is_proved_and_verified() {
    let f = contested();
    assert_eq!(f.cases.len(), 18);
    for (n, c) in f.cases.iter().enumerate() {
        f.verifier.verify(&f.files[n], f.role(n), &c.filled.step.state).unwrap_or_else(|e| panic!("{}: {e}", c.name));
    }
}

/// **`Receive` verifies the `P` it credits.** Every lie below has the
/// account's real proof in slot 0, so only slot 1 can be at fault. Each is
/// refused by the judge over the files (a wrong role's file by its parse,
/// at its slot), and, forged regardless, by the verifier.
#[test]
fn a_false_coin_proof_is_refused() {
    let f = fixture();
    let c = &f.cases[at("bob.receive")];
    let account = &f.files[c.children[0].expect("a real account")][..];
    f.a.check([Some(account), Some(f.file("alice.prepare"))], &c.filled.step).expect("the honest receipt");

    let r2 = &f.cases[at("bob.receive2")];
    let r2_account = &f.files[r2.children[0].expect("a real account")][..];
    for (what, slots, step) in [
        ("a dummy coin", [Some(account), None], &c.filled.step),
        ("a P of another batch", [Some(account), Some(f.file("alice.prepare2"))], &c.filled.step),
        ("a FIN coin presented as PREP", [Some(account), Some(f.file("alice.final"))], &c.filled.step),
        ("a PREP coin presented as FIN", [Some(r2_account), Some(f.file("alice.prepare"))], &r2.filled.step),
    ] {
        assert!(matches!(f.a.check(slots, step), Err(Error::Step(_))), "{what}: the judge passed it");
    }
    let wrong = f.a.check([Some(account), Some(f.file("alice.exclude"))], &c.filled.step);
    assert!(matches!(wrong, Err(Error::Child { slot: 1, .. })), "an A in the P slot: {wrong:?}");

    let (on, off) = (f.pr.unproved(c.states[1], true, seed(201)), f.pr.unproved(c.states[1], false, seed(203)));
    for (what, coin, n) in [
        ("an unproved coin, flag on", Forged::Unproved(&on), 202),
        ("an unproved coin, flag off", Forged::Unproved(&off), 204),
        ("a dummy coin", Forged::Empty, 207),
        ("a P of another batch", Forged::File(f.file("alice.prepare2")), 208),
        ("a FIN coin presented as PREP", Forged::File(f.file("alice.final")), 209),
    ] {
        let proof = f.a.forge([Forged::File(account), coin], &c.filled.step, seed(n)).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(f.verifier.verify(&proof, A, &c.filled.step.state), Err(OPENING), "{what}");
    }
    let proof = f.a.forge([Forged::File(r2_account), Forged::File(f.file("alice.prepare"))], &r2.filled.step, seed(210)).expect("the forged proof");
    assert_eq!(f.verifier.verify(&proof, A, &r2.filled.step.state), Err(OPENING), "a PREP coin presented as FIN");
}

/// **`Receive` verifies the account's own proof too**: over an unproved
/// `A` claiming the account's state, flag on, the verifier refuses it.
#[test]
fn a_false_account_proof_is_refused() {
    let f = fixture();
    let c = &f.cases[at("bob.receive")];
    let lie = f.a.unproved(c.states[0], true, seed(300));
    let coin = &f.files[c.children[1].expect("a real coin")];
    let proof = f.a.forge([Forged::Unproved(&lie), Forged::File(coin)], &c.filled.step, seed(301)).expect("the forged proof");
    assert_eq!(f.verifier.verify(&proof, A, &c.filled.step.state), Err(OPENING), "an unproved account");
}

/// **`Prepare` verifies the account it prepares**: over an unproved `A`
/// claiming the account's state, flag on, the verifier refuses it.
#[test]
fn a_false_prepared_account_is_refused() {
    let f = fixture();
    let c = &f.cases[at("alice.prepare")];
    let lie = f.a.unproved(c.states[0], true, seed(400));
    let proof = f.pr.forge([Forged::Unproved(&lie)], &c.filled.step, seed(401)).expect("the forged proof");
    assert_eq!(f.verifier.verify(&proof, P, &c.filled.step.state), Err(OPENING), "Prepare over an unproved account");
}

/// A proof file's network parameter, the window: the public item's bytes
/// after the key's 32 (`MORPS docs/proof-format.md` §3.1).
const WINDOW_AT: std::ops::Range<usize> = 76..92;

/// **One key directory serves two networks** (`MORPS docs/network-parameters.md`
/// §4.4, §4.5): the history proved at `B = 10,000` and at `B = 12,000` from
/// one directory, every prover and verifier of both holding its key; each
/// step's `σ` is both networks', its payloads not; each proof is decided
/// at its own network's verifier, refused at the other's by its header and,
/// with its header rewritten to the other's window, by the run. A step's
/// payloads are its network's exactly where it reads the window: Exclude,
/// Ratchet and Receive.
#[test]
fn one_key_serves_two_networks() {
    let (f, g) = (fixture(), other());
    assert_eq!((f.net.window(), g.net.window()), (10_000, OTHER_WINDOW));
    let key = f.keys.family_key().expect("the family key");
    assert_eq!(f.keys.encode(), g.keys.encode(), "one directory");
    for x in [f, g] {
        assert_eq!([x.a.key(), x.pr.key(), x.verifier.key()], [key; 3], "B = {}: one key", x.net.window());
        assert_eq!(x.verifier.params(), &x.net.params());
    }
    assert_eq!(f.cases.len(), g.cases.len(), "one history");
    for (n, c) in f.cases.iter().enumerate() {
        let d = &g.cases[n];
        assert_eq!(c.filled.step.state, d.filled.step.state, "{}: σ is every network's", c.name);
        let reads = matches!(c.witness, Witness::Exclude(_) | Witness::Ratchet(_) | Witness::Receive(_));
        assert_eq!(c.filled.step.payloads != d.filled.step.payloads, reads, "{}: the step reads its network", c.name);
        for (own, foreign) in [(f, g), (g, f)] {
            let (file, role, state) = (&own.files[n], own.role(n), &c.filled.step.state);
            let what = format!("{}, B = {}", c.name, own.net.window());
            assert_eq!(own.verifier.verify(file, role, state), Ok(()), "{what}: at its own network");
            assert!(matches!(foreign.verifier.verify(file, role, state), Err(Error::Header(_))), "{what}: at the other network");
            assert_eq!(&file[WINDOW_AT], &u128::from(own.net.window()).to_le_bytes(), "{what}: the header names its window");
            let mut rewritten = file.clone();
            rewritten[WINDOW_AT].copy_from_slice(&u128::from(foreign.net.window()).to_le_bytes());
            let verdict = foreign.verifier.verify(&rewritten, role, state);
            assert!(matches!(verdict, Err(Error::Rejected { .. })), "{what}: rewritten to the other window, {verdict:?}");
        }
    }
}

/// **A Receive over a `P` of another network is refused**
/// (`MORPS docs/network-parameters.md` §4.5): `bob.receive` at `B = 10,000` over
/// the account's own proof and `alice.prepare` proved at `B = 12,000`, the
/// coin's `σ` the honest child's. The child's header names another public
/// item, so the judge, the prover and a forge each refuse it by its slot
/// before placing it; the parent's tie row that refuses such a child placed
/// by hand is `morps-snark`'s test (D368).
#[test]
fn a_receive_over_another_networks_coin_is_refused() {
    let (f, g) = (fixture(), other());
    let c = &f.cases[at("bob.receive")];
    let account = &f.files[c.children[0].expect("a real account")][..];
    let coin = g.file("alice.prepare");
    assert_eq!(c.states[1], g.cases[at("alice.prepare")].filled.step.state, "the coin's σ is the honest child's");
    let refused = || Err(Error::Child { slot: 1, why: "its proof file: its header names another artifact, label or public item".into() });
    assert_eq!(f.a.check([Some(account), Some(coin)], &c.filled.step), refused(), "the judge");
    assert_eq!(f.a.prove([Some(account), Some(coin)], &c.filled.step, seed(500)).map(drop), refused(), "the prover");
    assert_eq!(f.a.forge([Forged::File(account), Forged::File(coin)], &c.filled.step, seed(501)).map(drop), refused(), "a forge");
}

/// **The family's key, its rows and its proofs' sizes are pinned**
/// (`MORPS docs/public-api.md` §5.3): the family key, each role's rows' shape and
/// digest, and the file length of `bob.receive` (`A`) and `alice.prepare`
/// (`P`). A MORPS change that moves the application moves one of these.
#[test]
fn the_key_is_pinned() {
    let f = fixture();
    let hex = |b: [u8; 32]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let key = f.keys.family_key().expect("the family key");
    assert_eq!((f.a.key(), f.pr.key(), f.verifier.key()), (key, key, key), "every key is the directory's");
    let (a, p) = (account_rows(&f.p), prepare_rows(&f.p));
    let pinned = format!(
        "key {}\nA {:?} {}\nP {:?} {}\nfiles: bob.receive {} B, alice.prepare {} B",
        hex(key),
        a.shape(),
        hex(a.digest()),
        p.shape(),
        hex(p.digest()),
        f.file("bob.receive").len(),
        f.file("alice.prepare").len()
    );
    expect![[r#"
        key 8cf066dc284abbbe149b4f1a00bea26a35bcda6430a8a3d35d84ff09084d6adb
        A RowsShape { lg_rows: 12, lg_t: 3, hashes: 256 } 2095635744a9f94d5ebad4b0893a2842c67a190e0d0ce916b11c18bbd8b9cb6c
        P RowsShape { lg_rows: 9, lg_t: 0, hashes: 32 } dfcffc6063932609e0f036daf0ece0a45d97b42295a62adcf568e431b22b7861
        files: bob.receive 107746 B, alice.prepare 95586 B"#]]
    .assert_eq(&pinned);
}
