//! **Every relation through keygen and a proof under the one `S₂`-shaped
//! key, through `morps` alone**: the key keygen'd and kept under the target
//! directory, its validating prover and its verifier, and every step of
//! `morps_scsv_s2::testing::history` judged and proved over its children's
//! proof files, then decided at its state and refused at another; the
//! proof files' one length and the directory's are pinned. Each proof's
//! size and time are printed (`morps-scsv-bench` sets them beside the
//! family's).
//!
//! ```text
//! cargo test --profile check-release -p morps-scsv-s2 --test end_to_end -- --nocapture
//! ```

use std::path::Path;

use expect_test::expect;
use morps::{Error, KeyDir, Pads, Prover, ProverSeed, Verifier};
use morps_scsv::Params;
use morps_scsv::testing::network;
use morps_scsv_s2::testing::history;
use morps_scsv_s2::{LABEL, S, family, rows};

fn seed(n: u64) -> ProverSeed {
    ProverSeed::pinned(0x5c5f).child("scsv", n)
}

/// **The key directory**, keygen'd once and kept under the target
/// directory: a kept one is taken when [`morps::Family::check`] accepts it.
fn keys(p: &Params) -> KeyDir {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("morps-scsv-s2.keys");
    let t0 = std::time::Instant::now();
    let kept = std::fs::read(&path).ok().and_then(|b| KeyDir::decode(&b).ok());
    if let Some(keys) = kept
        && family(p).check(&keys) == Ok(true)
    {
        eprintln!("S₂ with Shielded CSV: the kept directory, checked in {:.1} s", t0.elapsed().as_secs_f64());
        return keys;
    }
    let keys = family(p).keygen().expect("the key keygens");
    eprintln!("S₂ with Shielded CSV: keygen, {:.1} s", t0.elapsed().as_secs_f64());
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, keys.encode()).and_then(|()| std::fs::rename(&tmp, &path)).expect("the directory is kept");
    keys
}

/// **The history is proved and every proof decided**: each step judged and
/// proved over its children's files, accepted at its state and refused at
/// another. Every proof file is one length, whichever transition it runs.
#[test]
fn the_history_is_proved_and_verified() {
    let net = network();
    let (p, cases) = history(&net);
    let keys = keys(&p);
    let prover = Prover::<2, Pads>::checked(&keys, S, LABEL, &net.params()).expect("the validating prover");
    assert!(prover.proves(&rows(&p)), "the key proves its rows");
    let verifier = Verifier::new(&keys.for_verifier(), LABEL, &net.params()).expect("the verifier");
    let mut files: Vec<Vec<u8>> = Vec::with_capacity(cases.len());
    for (n, c) in cases.iter().enumerate() {
        let slots = c.children.map(|i| i.map(|i| &files[i][..]));
        prover.check(slots, &c.filled.step).unwrap_or_else(|e| panic!("{}: {e}", c.name));
        let t0 = std::time::Instant::now();
        let proof = prover.prove(slots, &c.filled.step, seed(n as u64)).unwrap_or_else(|e| panic!("{}: {e}", c.name));
        eprintln!("{}: proof {} B; prove {:.3} s", c.name, proof.len(), t0.elapsed().as_secs_f64());
        verifier.verify(&proof, S, &c.filled.step.state).unwrap_or_else(|e| panic!("{}: {e}", c.name));
        assert!(matches!(verifier.verify(&proof, S, &[7; 32]), Err(Error::Header(_))), "{}: another state", c.name);
        files.push(proof);
    }
    let lengths: std::collections::BTreeSet<usize> = files.iter().map(Vec::len).collect();
    expect!["{108245, 109237}"].assert_eq(&format!("{lengths:?}"));
    expect!["4805954"].assert_eq(&keys.encode().len().to_string());
}
