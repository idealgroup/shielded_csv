//! **Shielded CSV's bench workloads** ([`WORKLOADS`]): its worked history
//! (`morps_scsv::testing::history`) under `morps-bench`'s harness
//! (README.md, "Bench"), on the family `{A, P}` (`scsv`) and under the one
//! `S₂`-shaped key of `morps-scsv-s2` (`scsv-s2`). Each reports every step,
//! so each relation; its `-turn` twin a wallet's turn, the steps of
//! [`TURN`], the rest proved once for their files. The command is this
//! crate's binary; the browser page (`morps-bench/wasm`) lists them too.

#![allow(clippy::disallowed_methods, reason = "a bench crate: the truncating zip is allowed (clippy.toml), the lengths asserted")]

use morps::{Clear, Pads};
use morps_bench::{Case, Plan, Role, Workload};
use morps_scsv::testing::{self, history, network};
use morps_scsv::{A, P};

/// A wallet's turn in the history: Bob's Receive, Exclude, Send and Prepare.
const TURN: [&str; 4] = ["bob.receive2", "bob.exclude2", "bob.send", "bob.prepare"];

/// Whether a case of this name is reported.
type Timed = fn(&str) -> bool;

/// The workloads, by name.
pub const WORKLOADS: [Workload; 4] = [
    Workload { name: "scsv", about: "Shielded CSV on {A, P}: every step of the worked history, each relation", plan: || family(|_| true) },
    Workload { name: "scsv-turn", about: "Shielded CSV on {A, P}: a wallet's turn, Receive, Exclude, Send, Prepare", plan: || family(in_turn) },
    Workload { name: "scsv-s2", about: "Shielded CSV under one S2-shaped key: every step of the worked history", plan: || single(|_| true) },
    Workload { name: "scsv-s2-turn", about: "Shielded CSV under one S2-shaped key: a wallet's turn", plan: || single(in_turn) },
];

/// Whether `name` is a step of [`TURN`].
fn in_turn(name: &str) -> bool {
    TURN.contains(&name)
}

/// A case's name in the report: its transition, then its name in the history.
fn named(w: &testing::Witness, name: &str) -> String {
    let transition = match w {
        testing::Witness::Genesis(_) => "Genesis",
        testing::Witness::Exclude(_) => "Exclude",
        testing::Witness::Send(_) => "Send",
        testing::Witness::Ratchet(_) => "Ratchet",
        testing::Witness::Receive(_) => "Receive",
        testing::Witness::ReceiveDeposit(_) => "ReceiveDeposit",
        testing::Witness::Disprove(_) => "Disprove",
        testing::Witness::Prepare(_) => "Prepare",
    };
    format!("{transition} {name}")
}

/// The worked history on the family `{A, P}`, at its network.
fn family(timed: Timed) -> Plan {
    let (p, cases) = history(&network());
    let case = |c: &testing::Case| Case {
        name: named(&c.witness, c.name),
        role: match c.witness.role() {
            testing::Role::Account => 0,
            testing::Role::Prepare => 1,
        },
        step: c.filled.step.clone(),
        children: c.children.clone(),
        timed: timed(c.name),
    };
    Plan {
        label: morps_scsv::LABEL.to_vec(),
        params: network().params(),
        cases: cases.iter().map(case).collect(),
        family: Box::new(move || morps_scsv::family(&p)),
        roles: vec![Role::new::<2, Clear>(A, "A"), Role::new::<1, Pads>(P, "P")],
    }
}

/// The worked history under the one key of `morps-scsv-s2`, its cases the
/// family's, re-filled, at its network.
fn single(timed: Timed) -> Plan {
    let (p, cases) = morps_scsv_s2::testing::history(&network());
    let witnesses = history(&network()).1;
    assert_eq!(cases.len(), witnesses.len(), "the key's history is the family's, re-filled");
    let case = |(c, w): (&morps_scsv_s2::testing::Case, &testing::Case)| Case {
        name: named(&w.witness, c.name),
        role: 0,
        step: c.filled.step.clone(),
        children: c.children.to_vec(),
        timed: timed(c.name),
    };
    Plan {
        label: morps_scsv_s2::LABEL.to_vec(),
        params: network().params(),
        cases: cases.iter().zip(&witnesses).map(case).collect(),
        family: Box::new(move || morps_scsv_s2::family(&p)),
        roles: vec![Role::new::<2, Pads>(morps_scsv_s2::S, "S2")],
    }
}
