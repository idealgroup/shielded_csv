// The faucet's private Google sign-in (docs/wallet.md, Faucet): a proof that
// the prover holds an ID token Google signed for this faucet's OAuth client
// and nonce, showing a nullifier of the account and nothing else of the
// token.
//
// Public: the RSA modulus the signature verifies under (the faucet checks it
// is one of Google's published keys), the token's `aud` (the faucet's client
// id) and `nonce` (issued by the faucet for one sign-in), and the returned
// nullifier. Private: the signed token and its signature.
use jwt::JWT;

// The longest signed part (`header.payload`) accepted. A token asked for
// with scope `openid` alone is about 614 bytes.
global MAX_DATA: u32 = 1024;
global MAX_AUD: u32 = 80;
global MAX_SUB: u32 = 32;
global MAX_NONCE: u32 = 44;

fn main(
    data: BoundedVec<u8, MAX_DATA>,
    base64_decode_offset: u32,
    pubkey_modulus_limbs: pub [u128; 18],
    redc_params_limbs: [u128; 18],
    signature_limbs: [u128; 18],
    aud: pub BoundedVec<u8, MAX_AUD>,
    nonce: pub BoundedVec<u8, MAX_NONCE>,
) -> pub Field {
    // The payload is decoded from base64_decode_offset, which the prover
    // supplies and noir-jwt does not constrain. Pin it: the signed data is
    // `header.payload`, with exactly one dot, and decoding starts at the byte
    // after it. Otherwise a shifted start reads the same signed bytes as
    // different text.
    let mut dots: u32 = 0;
    for i in 0..MAX_DATA {
        if (i < data.len()) & (data.get_unchecked(i) == 46) {
            dots += 1;
        }
    }
    assert(dots == 1, "signed data must hold exactly one dot");
    assert(base64_decode_offset >= 1, "payload must start after the dot");
    assert(data.get(base64_decode_offset - 1) == 46, "payload must start after the dot");

    let jwt = JWT::init(
        data,
        base64_decode_offset,
        pubkey_modulus_limbs,
        redc_params_limbs,
        signature_limbs,
    );
    jwt.verify();

    // noir-jwt finds a claim by searching the payload for its key, not by
    // parsing it. That is sound here only because the faucet asks Google for
    // scope `openid` alone, so no claim's value is text the user chooses, and
    // issues the nonce itself.
    let iss: BoundedVec<u8, 27> = BoundedVec::from_array("https://accounts.google.com".as_bytes());
    jwt.assert_claim_string("iss".as_bytes(), iss);
    jwt.assert_claim_string("aud".as_bytes(), aud);
    jwt.assert_claim_string("nonce".as_bytes(), nonce);

    // nullifier = pedersen(sub[0..16], sub[16..32], len(sub), "glass"), the
    // account id zero-padded to 32 bytes and packed big-endian in two fields.
    // Google's ids are public numbers, so this hides the account only from
    // someone who cannot guess it; the faucet keys it again before storing.
    let sub: BoundedVec<u8, MAX_SUB> = jwt.get_claim_string("sub".as_bytes());
    let mut lo: Field = 0;
    let mut hi: Field = 0;
    for i in 0..16 {
        lo = lo * 256 + sub.get_unchecked(i) as Field;
        hi = hi * 256 + sub.get_unchecked(16 + i) as Field;
    }
    std::hash::pedersen_hash([lo, hi, sub.len() as Field, 0x676c617373])
}
