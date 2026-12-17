//! **The worked history, proved on the family `{A, P}` through `morps`**
//! (`docs/shielded-csv-relations.md` §6, `MORPS docs/public-api.md` §3): the
//! library's family keygen'd ([`keys`], the harness's cache),
//! each role's validating prover and the family's verifier from its
//! directory, and every step of `morps_scsv::testing::history` judged and
//! proved by its role's prover over its children's proof files, `None` for
//! an empty slot: at the history's network ([`fixture`]) and, from the same
//! directory, at a second ([`other`]). Shared by path by `end_to_end.rs`
//! and `coin.rs`.

use std::path::Path;
use std::sync::OnceLock;

use morps::{Clear, KeyDir, Pads, Prover, ProverSeed, RoleId, Verifier};
use morps_scsv::testing::{self, Case, Role, history, network};
use morps_scsv::{A, LABEL, P};
use morps_scsv::{Network, Params, account_rows, family, prepare_rows};

/// The second network's window.
pub const OTHER_WINDOW: u64 = 12_000;

pub fn seed(n: u64) -> ProverSeed {
    ProverSeed::pinned(0x5c5f).child("scsv", n)
}

/// **The family's key directory**, keygen'd once and kept under the target
/// directory: a kept one is taken when [`Family::check`] accepts it. It
/// takes no network.
pub fn keys(p: &Params) -> KeyDir {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("morps-scsv.keys");
    let t0 = std::time::Instant::now();
    let kept = std::fs::read(&path).ok().and_then(|b| KeyDir::decode(&b).ok());
    if let Some(keys) = kept
        && family(p).check(&keys) == Ok(true)
    {
        eprintln!("{{A, P}} with Shielded CSV: the kept directory, checked in {:.1} s", t0.elapsed().as_secs_f64());
        return keys;
    }
    let keys = family(p).keygen().expect("{A, P} keygens");
    eprintln!("{{A, P}} with Shielded CSV: keygen, {:.1} s", t0.elapsed().as_secs_f64());
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, keys.encode()).and_then(|()| std::fs::rename(&tmp, &path)).expect("the directory is kept");
    keys
}

pub struct Fixture {
    pub net: Network,
    pub p: Params,
    pub cases: Vec<Case>,
    pub keys: KeyDir,
    pub a: Prover<2, Clear>,
    pub pr: Prover<1, Pads>,
    pub verifier: Verifier,
    /// Each case's proof file.
    pub files: Vec<Vec<u8>>,
}

impl Fixture {
    /// Case `n`'s role.
    pub fn role(&self, n: usize) -> RoleId {
        match self.cases[n].witness.role() {
            Role::Account => A,
            Role::Prepare => P,
        }
    }

    /// The proof file of the case named `name`.
    pub fn file(&self, name: &str) -> &[u8] {
        &self.files[at(name)]
    }
}

/// The worked history at its network, every step judged and proved over
/// its children's files.
pub fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| proved(network(), None, history(&network())))
}

/// The worked history at a window of [`OTHER_WINDOW`], under
/// [`fixture`]'s key directory.
pub fn other() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    let net = Network::new(OTHER_WINDOW).expect("a network's window");
    F.get_or_init(|| proved(net, Some(fixture().keys.clone()), history(&net)))
}

/// The contested history (`morps_scsv::testing::contested`) at its
/// network, under [`fixture`]'s key directory.
pub fn contested() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let (net, p, cases, _) = testing::contested();
        proved(net, Some(fixture().keys.clone()), (p, cases))
    })
}

/// The history `cases`, filled under `net`, proved under it from `keys` or
/// the kept directory.
fn proved(net: Network, keys: Option<KeyDir>, (p, cases): (Params, Vec<Case>)) -> Fixture {
    let keys = keys.unwrap_or_else(|| self::keys(&p));
    let a = Prover::<2, Clear>::checked(&keys, A, LABEL, &net.params()).expect("A's validating prover");
    let pr = Prover::<1, Pads>::checked(&keys, P, LABEL, &net.params()).expect("P's validating prover");
    assert!(a.proves(&account_rows(&p)) && pr.proves(&prepare_rows(&p)), "each role's key proves its rows");
    let verifier = Verifier::new(&keys.for_verifier(), LABEL, &net.params()).expect("the family's verifier");
    let mut files: Vec<Vec<u8>> = Vec::new();
    for (n, c) in cases.iter().enumerate() {
        let t0 = std::time::Instant::now();
        let file = |slot: usize| c.children[slot].map(|i| &files[i][..]);
        let proof = match c.witness.role() {
            Role::Account => a.check([file(0), file(1)], &c.filled.step).and_then(|()| a.prove([file(0), file(1)], &c.filled.step, seed(n as u64))),
            Role::Prepare => pr.check([file(0)], &c.filled.step).and_then(|()| pr.prove([file(0)], &c.filled.step, seed(n as u64))),
        };
        let proof = proof.unwrap_or_else(|e| panic!("{}: {e}", c.name));
        eprintln!("B = {}, {}: proof {} B; prove {:.3} s", net.window(), c.name, proof.len(), t0.elapsed().as_secs_f64());
        files.push(proof);
    }
    Fixture { net, p, cases, keys, a, pr, verifier, files }
}

/// The index of the case named `name`.
pub fn at(name: &str) -> usize {
    fixture().cases.iter().position(|c| c.name == name).unwrap_or_else(|| panic!("no case {name}"))
}
