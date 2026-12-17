//! The history's rows under this key, held by the reference evaluator, and
//! what they and the fills refuse: a moved bit, another child's state, and a
//! child of the wrong kind in a slot.

use crate::testing::{Case, history};
use crate::{exclude_step, prepare_step, ratchet_step, receive_step, rows};
use morps_scsv::Params;
use morps_scsv::testing::{self, WINDOW, Witness, network};

/// The history, and the family's for its witnesses.
fn fixture() -> (Params, Vec<Case>, Vec<testing::Case>) {
    let (p, cases) = history(&network());
    (p, cases, testing::history(&network()).1)
}

/// **Every case's rows hold** at its step and its children's states, and
/// not with a payload bit moved, nor at its children's states exchanged
/// where they differ.
#[test]
fn every_case_holds_and_a_moved_one_does_not() {
    let (p, cases, _) = fixture();
    let rows = rows(&p);
    for c in &cases {
        assert!(morps::testing::holds(&rows, c.index, &c.filled.step, &c.states, &[WINDOW]), "{}", c.name);
        let mut moved = c.filled.step.clone();
        moved.payloads[0][0] ^= 1;
        assert!(!morps::testing::holds(&rows, c.index, &moved, &c.states, &[WINDOW]), "{}: a moved bit", c.name);
        if c.states[0] != c.states[1] {
            assert!(!morps::testing::holds(&rows, c.index, &c.filled.step, &[c.states[1], c.states[0]], &[WINDOW]), "{}: the states exchanged", c.name);
        }
    }
}

/// **A child of the wrong kind is refused** where its slot is opened: with
/// no roles under this key, a slot that opens an account commitment refuses
/// a statement's digest, and one that opens a statement refuses an account
/// commitment (D370).
#[test]
fn a_child_of_the_wrong_kind_is_refused() {
    let (p, cases, family) = fixture();
    let net = &network();
    let at = |name: &str| cases.iter().position(|c| c.name == name).unwrap_or_else(|| panic!("no case {name}"));
    // An account commitment and a prepared statement's digest, both real.
    let (account, statement) = (cases[at("alice.exclude")].filled.step.state, cases[at("alice.prepare")].filled.step.state);
    let rule = |r: Result<morps::app::Filled, morps::app::Refused>| r.expect_err("a child of the wrong kind was opened").rule;

    let n = at("alice.ratchet");
    let Witness::Ratchet(w) = &family[n].witness else { panic!("a ratchet") };
    assert_eq!(rule(ratchet_step(&p, net, w, [[0; 32], account])), "ratchet.open", "an account in a statement's slot");
    let held = |states: &[[u8; 32]]| morps::testing::holds(&rows(&p), cases[n].index, &cases[n].filled.step, states, &[WINDOW]);
    assert!(held(&cases[n].states) && !held(&[[0; 32], account]), "the rows hold the statement's slot to the statement");

    let n = at("bob.receive");
    let Witness::Receive(w) = &family[n].witness else { panic!("a receive") };
    assert_eq!(rule(receive_step(&p, net, w, [cases[n].states[0], account])), "receive.coin", "an account in a statement's slot");
    assert_eq!(rule(receive_step(&p, net, w, [statement, cases[n].states[1]])), "receive.open", "a statement in an account's slot");

    let n = at("alice.exclude");
    let Witness::Exclude(w) = &family[n].witness else { panic!("an exclude") };
    assert_eq!(rule(exclude_step(&p, net, w, [statement, [0; 32]])), "exclude.open", "a statement in an account's slot");

    let n = at("alice.prepare");
    let Witness::Prepare(w) = &family[n].witness else { panic!("a prepare") };
    assert_eq!(rule(prepare_step(&p, net, w, [statement, [0; 32]])), "prepare.open", "a statement in an account's slot");
}
