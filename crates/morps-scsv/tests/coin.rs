//! **A coin received from its file** (`MORPS docs/public-api.md` §4.1,
//! `docs/shielded-csv-family.md` §1.4), through `morps` alone: on the
//! worked history of `history.rs` (the family's kept `KeyDir`, every step
//! proved by its role), a coin of each kind made from a real output and its
//! `P` proof, written, read back and checked by the receiver; its checked
//! witness proves the Receive the history took, and every lie of the file
//! is refused by name, a coin of another network among them.
//!
//! ```text
//! cargo test --profile check-release -p morps-scsv --test coin -- --nocapture
//! ```

use std::time::Instant;

use morps::Error;
use morps_scsv::coin::{Coin, CoinError, Publication, Statement};
use morps_scsv::object::{gap, keys, prep};
use morps_scsv::testing::Witness;
use morps_scsv::transition::{Delivered, Receive};
use morps_scsv::{A, NetworkError, receive_step};

#[allow(dead_code, reason = "shared by path with `end_to_end.rs`")]
mod history;

use history::{Fixture, at, fixture, seed};

/// The Receive of case `name`, and the coin its sender hands over: the
/// statement of its child 1 and that child's proof; with the publication
/// the receiver fetches at `PREP`.
fn coin(f: &'static Fixture, name: &str) -> (&'static Receive, Coin, Option<Publication>) {
    let c = &f.cases[at(name)];
    let Witness::Receive(w) = &c.witness else { panic!("{name} is not a Receive") };
    let (statement, publication) = match &w.delivered {
        Delivered::Finalised { fin } => (Statement::Finalised { fin: *fin }, None),
        Delivered::Prepared(d) => (
            Statement::Prepared { prep: d.prep, xi: d.xi, auth: d.auth, excl: d.excl },
            Some(Publication { landing: d.landing.clone(), history: d.history.clone() }),
        ),
    };
    let proof = f.files[c.children[1].expect("a sent proof")].clone();
    let coin = Coin { family: f.verifier.key(), statement, index: w.coin.index, leaf: w.coin.coin, path: w.coin.path, proof };
    (w, coin, publication)
}

/// `coin`'s check for the payee of `w`.
fn check(f: &Fixture, w: &Receive, coin: &Coin, publication: Option<Publication>) -> Result<morps_scsv::coin::Checked, CoinError> {
    let id: [u8; 32] = w.credit.account.keys.digest_at(keys::ID);
    coin.check(&f.verifier, &id, &w.credit.address_r, publication)
}

/// **A coin is received from its file**, at each kind: `bob.receive`'s
/// from `alice.prepare` (`PREP`, its publication fetched) and
/// `bob.receive2`'s from `alice.final` (`FIN`). The file reads back, the
/// receiver's check accepts it, and the checked coin's witness with the
/// payee's credit is the history's step, proved by `A` over the payee's
/// account and the sent proof and verified at its state.
#[test]
fn a_coin_is_received_from_its_file() {
    let f = fixture();
    for (name, beyond) in [("bob.receive", 1_454), ("bob.receive2", 1_070)] {
        let (w, coin, publication) = coin(f, name);
        let bytes = coin.encode();
        eprintln!("{name}: coin file {} B, {} B beyond the proof", bytes.len(), bytes.len() - coin.proof.len());
        assert_eq!(bytes.len() - coin.proof.len(), beyond, "{name}: the bytes beyond the proof");
        let read = Coin::decode(&bytes).expect("the file reads");
        assert_eq!(read, coin, "{name}: a round trip");
        let checked = check(f, w, &read, publication).unwrap_or_else(|e| panic!("{name}: {e}"));
        let (id, low) = (checked.id(), &w.credit.insert.low);
        assert!(low.get(gap::KEY) < &id[..] && &id[..] < low.get(gap::NEXT), "{name}: the coin's ID is the key the payee inserts");
        let c = &f.cases[at(name)];
        let receive = checked.receive(w.credit.clone());
        let filled = receive_step(&f.p, &f.net, &receive, c.states.clone().try_into().expect("two children")).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(filled.step, c.filled.step, "{name}: the checked coin's step is the history's");
        let file = |slot: usize| c.children[slot].map(|i| &f.files[i][..]);
        let t = Instant::now();
        let proof = f.a.prove([file(0), file(1)], &filled.step, seed(100 + at(name) as u64)).unwrap_or_else(|e| panic!("{name}: {e}"));
        eprintln!("{name}: proved in {:.3} s, {} B", t.elapsed().as_secs_f64(), proof.len());
        f.verifier.verify(&proof, A, &filled.step.state).unwrap_or_else(|e| panic!("{name}: the Receive's proof: {e}"));
    }
}

/// **Every lie of a coin file is refused by name**: a flipped proof byte,
/// another proof's statement, another family's key, the payload of another
/// batch, a wrong path sibling, an index at or past the batch's size, a
/// leaf addressed to another account, a publication missing, unexpected or
/// of another sigil, `FIN` bytes under the `PREP` kind and the reverse, a
/// truncated file, a coin proved under another network, and a verifier of
/// no network.
#[test]
fn a_coin_file_that_lies_is_refused() {
    let f = fixture();
    let (wp, prepared, publication) = coin(f, "bob.receive");
    let (wf, finalised, _) = coin(f, "bob.receive2");
    let publication = || publication.clone();
    let lie = |edit: &dyn Fn(&mut Coin)| {
        let mut c = prepared.clone();
        edit(&mut c);
        check(f, wp, &c, publication()).map(drop)
    };

    let mid = prepared.proof.len() / 2;
    assert!(matches!(lie(&|c| c.proof[mid] ^= 1), Err(CoinError::Proof(_))), "a flipped proof byte");
    let mut other = finalised.clone();
    other.proof.clone_from(&prepared.proof);
    assert!(matches!(check(f, wf, &other, None), Err(CoinError::Proof(Error::Header(_)))), "another statement's proof");
    assert_eq!(lie(&|c| c.family[0] ^= 1), Err(CoinError::Family), "another family's key");

    let Witness::ReceiveDeposit(d) = &f.cases[at("alice.deposit")].witness else { panic!("a deposit") };
    let another = d.deposit.deposits;
    let rebatched = |c: &mut Coin| {
        if let Statement::Prepared { prep: st, .. } = &mut c.statement {
            *st = st.with(prep::R, &another.root).with(prep::N, &another.n.to_le_bytes());
        }
    };
    assert_eq!(lie(&rebatched), Err(CoinError::Path), "the payload of another batch");
    assert_eq!(lie(&|c| c.path[0][1][0] ^= 1), Err(CoinError::Path), "a wrong path sibling");
    let Statement::Prepared { prep: st, .. } = prepared.statement else { panic!("a PREP coin") };
    let size = st.u64(prep::N);
    assert_eq!(lie(&|c| c.index = size), Err(CoinError::Index), "an index at the batch's size");
    assert_eq!(lie(&|c| c.index = u64::MAX), Err(CoinError::Index), "an index past it");

    let alice: [u8; 32] = d.credit.account.keys.digest_at(keys::ID);
    assert_eq!(prepared.check(&f.verifier, &alice, &d.credit.address_r, publication()).map(drop), Err(CoinError::Recipient), "another account");
    assert!(matches!(check(f, wp, &prepared, None), Err(CoinError::Publication(_))), "a PREP coin's publication missing");
    assert!(matches!(check(f, wf, &finalised, publication()), Err(CoinError::Publication(_))), "a FIN coin's publication given");
    let mut elsewhere = publication().expect("a publication");
    elsewhere.landing.rest = [7; 32];
    assert!(matches!(check(f, wp, &prepared, Some(elsewhere)), Err(CoinError::Publication(_))), "another segment after the sigil");

    let (Statement::Finalised { fin: fin_payload }, Statement::Prepared { prep: prep_payload, xi, auth, excl }) = (finalised.statement, prepared.statement)
    else {
        panic!("a FIN and a PREP coin")
    };
    let fin_as_prep = Coin { statement: Statement::Prepared { prep: fin_payload, xi, auth, excl }, ..finalised.clone() };
    assert_eq!(check(f, wf, &fin_as_prep, publication()).map(drop), Err(CoinError::KindWord { field: "PREP" }), "FIN under PREP");
    let prep_as_fin = Coin { statement: Statement::Finalised { fin: prep_payload }, ..prepared.clone() };
    assert_eq!(check(f, wp, &prep_as_fin, None).map(drop), Err(CoinError::KindWord { field: "FIN" }), "PREP under FIN");
    for (c, field) in [(&finalised, "PREP"), (&prepared, "FIN")] {
        let mut b = c.encode();
        b[1] ^= 1;
        assert_eq!(Coin::decode(&b).map(drop), Err(CoinError::KindWord { field }), "{field}'s kind over the other's bytes");
    }

    let g = history::other();
    let foreign = Coin { proof: g.file("alice.prepare").to_vec(), ..prepared.clone() };
    assert!(matches!(check(f, wp, &foreign, publication()), Err(CoinError::Proof(Error::Header(_)))), "a coin of another network");
    assert!(check(g, wp, &foreign, publication()).is_ok(), "the same coin at its own network");
    let zero = morps::Verifier::new(&f.keys.for_verifier(), morps_scsv::LABEL, &morps::Params::new([0])).expect("a verifier at a window of zero");
    let at_zero = prepared.check(&zero, &wp.credit.account.keys.digest_at(keys::ID), &wp.credit.address_r, publication());
    assert_eq!(at_zero.map(drop), Err(CoinError::Network(NetworkError::Window(0))), "a verifier of no network");

    let b = prepared.encode();
    assert!(matches!(Coin::decode(&b[..b.len() - 1]), Err(CoinError::Length { .. })), "a truncated proof");
    assert_eq!(Coin::decode(&b[..100]), Err(CoinError::Truncated), "a truncated file");
}
