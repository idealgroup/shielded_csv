//! Schnorr signing over secp256k1 with a caller-supplied nonce.
//!
//! This bypasses BIP340's own nonce derivation by calling libsecp256k1's
//! `secp256k1_schnorrsig_sign_custom` directly (via `secp256k1-sys`), instead
//! of the safe wrapper's `sign_schnorr` / `sign_schnorr_with_aux_rand`, which
//! always use the built-in BIP340 nonce function.
//!
//! The challenge hash (e = H(R || P || m)) is untouched, so the resulting
//! signature still verifies as an ordinary BIP340 signature. Only *how the
//! nonce k is derived* is under your control.
//!
//! Cargo.toml:
//! ```toml
//! [dependencies]
//! secp256k1 = "0.30"
//! secp256k1-sys = "0.11"   # must match the version `secp256k1` depends on
//! ```
//! (Run `cargo tree -i secp256k1-sys` after adding `secp256k1` to see which
//! `secp256k1-sys` version it actually pulls in, and pin to that.)

use rand::Rng;
use rand::rngs::StdRng;
use secp256k1::{Keypair, Message, SECP256K1, SecretKey, ffi, schnorr};
use secp256k1_sys::types::{c_int, c_uchar, c_void, size_t};
use secp256k1_sys::{CPtr, SchnorrSigExtraParams};
use std::ptr;

pub fn random_nonce(rng: &mut StdRng) -> SecretKey {
    // Sampled until `[k]G` has even Y: the Initialise relation uses `k` as
    // drawn in `k + e·x = s`, and BIP340 signs under the even-Y nonce point,
    // so a nonce whose point had odd Y would be negated at signing and the
    // relation would fail. Half of all draws pass.
    loop {
        let mut nonce = [0u8; 32];
        rng.fill_bytes(&mut nonce);
        if let Some(nonce) = crate::resource::id::even_y_scalar(&nonce) {
            return nonce;
        }
    }
}

/// Called by libsecp256k1 in place of its default BIP340 nonce function.
/// `data` is whatever pointer you pass in as `ndata` in `SchnorrSigExtraParams`.
///
/// Contract (per libsecp256k1): write exactly 32 bytes into `nonce32` and
/// return 1 to proceed with signing, or 0 to abort.
///
/// # Safety
/// Invoked across the FFI boundary by C code. All pointer arguments are
/// only valid for the duration of this single call. `data` must actually
/// point at a `[u8; 32]` for the lifetime of the call, since that's what we
/// cast it to below - the caller in `sign_with_custom_nonce` guarantees this.
unsafe extern "C" fn fixed_nonce_fn(
    nonce32: *mut c_uchar,
    _msg: *const c_uchar,
    _msg_len: size_t,
    _key32: *const c_uchar,
    _xonly_pk32: *const c_uchar,
    _algo: *const c_uchar,
    _algo_len: size_t,
    data: *mut c_void,
) -> c_int {
    unsafe {
        let nonce: &[u8; 32] = &*(data as *const [u8; 32]);
        ptr::copy_nonoverlapping(nonce.as_ptr(), nonce32, 32);
    }
    1
}

/// Sign `msg` (a 32-byte message hash) with `keypair`, forcing the nonce to
/// exactly `nonce`.
///
/// # Security
/// This is the sharp edge of the whole exercise:
/// - `nonce` must come from a cryptographically secure source.
/// - `nonce` must never repeat across two different messages signed with the
///   same key. Two signatures sharing a nonce let anyone who sees both
///   recover the private key directly (solve two linear equations in the
///   two unknowns, nonce and private key).
/// - `nonce` must never be exposed, logged, or derived predictably from
///   public data.
pub(crate) fn sign_with_custom_nonce(
    msg: &Message,
    keypair: &Keypair,
    nonce: &[u8; 32],
) -> schnorr::Signature {
    let mut sig = [0u8; 64];

    // `ndata` only needs to stay valid for the duration of the FFI call below.
    let extra_params =
        SchnorrSigExtraParams::new(Some(fixed_nonce_fn), nonce.as_ptr() as *const c_void);

    let ret = unsafe {
        ffi::secp256k1_schnorrsig_sign_custom(
            SECP256K1.ctx().as_ptr(),
            sig.as_mut_ptr(),
            msg.as_ref().as_ptr(),
            32,
            keypair.as_c_ptr(),
            &extra_params,
        )
    };
    assert_eq!(
        ret, 1,
        "signing failed (invalid keypair, or nonce fn returned 0)"
    );

    schnorr::Signature::from_slice(&sig).expect("libsecp256k1 always returns 64 bytes")
}

#[test]
fn test_schnorr_sig() {
    let secp = SECP256K1;
    let secret_key = SecretKey::from_slice(&[0xCD; 32]).expect("valid secret key");
    let keypair = Keypair::from_secret_key(secp, &secret_key);

    // In real use this is sha256(actual_message), never the raw message.
    let msg = Message::from_digest([0xAB; 32]);

    // Replace with a securely generated nonce, unique per (key, message).
    // Hardcoding it here is only to make the example deterministic/reproducible.
    let my_nonce = [0x11u8; 32];

    let sig = sign_with_custom_nonce(&msg, &keypair, &my_nonce);

    // Verification is completely standard - only nonce derivation changed.
    let (xonly, _parity) = keypair.x_only_public_key();
    assert!(secp.verify_schnorr(&sig, &msg, &xonly).is_ok());
}
