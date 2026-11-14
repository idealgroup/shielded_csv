// The circuit's inputs for a Google ID token, and the layout of the public
// values a proof carries. Shared by the page (browser) and the tests (Node),
// so it uses nothing but the language.

// The circuit's limits (circuits/google_login/src/main.nr).
export const MAX_DATA = 1024;
export const MAX_AUD = 80;
export const MAX_NONCE = 44;
// A proof's public values, in order: the RSA modulus as 18 limbs of 120
// bits, least significant first; `aud` and `nonce`, each its bytes padded
// with zeros to the limit and then its length; the nullifier.
export const PUBLIC_INPUTS = 18 + (MAX_AUD + 1) + (MAX_NONCE + 1) + 1;

export const base64urlBytes = (text) =>
  Uint8Array.from(atob(text.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0));
const big = (bytes) => BigInt("0x" + (Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("") || "0"));
const limbs = (n) => Array.from({ length: 18 }, (_, i) => ((n >> BigInt(120 * i)) & ((1n << 120n) - 1n)).toString());
const vec = (text, max, what) => {
  const bytes = new TextEncoder().encode(text);
  if (bytes.length > max) throw new Error(`the token's ${what} is ${bytes.length} bytes, more than the ${max} the proof takes`);
  const storage = new Array(max).fill(0);
  bytes.forEach((byte, i) => { storage[i] = byte; });
  return { storage, len: bytes.length };
};

// What a proof says in public, read back from its public values: the RSA
// modulus in hex, the client and nonce as text, the nullifier as a field.
// `null` unless they are well formed. The faucet reads them the same way
// (crates/cli/src/faucet/private_google.rs).
export function readPublicInputs(fields) {
  if (!Array.isArray(fields) || fields.length !== PUBLIC_INPUTS || fields.some((f) => typeof f !== "string" || !/^0x[0-9a-f]{1,64}$/.test(f))) return null;
  const text = (from, max) => {
    const len = Number(BigInt(fields[from + max]));
    const bytes = fields.slice(from, from + max).map((f) => BigInt(f));
    if (len > max || bytes.some((b, i) => b > 255n || (i >= len && b !== 0n))) return null;
    return new TextDecoder().decode(Uint8Array.from(bytes.slice(0, len), Number));
  };
  const modulus = fields.slice(0, 18).reduce((n, limb, i) => n | (BigInt(limb) << BigInt(120 * i)), 0n);
  const aud = text(18, MAX_AUD), nonce = text(18 + MAX_AUD + 1, MAX_NONCE);
  if (aud === null || nonce === null) return null;
  return { modulus: modulus.toString(16), aud, nonce, nullifier: fields[PUBLIC_INPUTS - 1] };
}

// The token's header and payload, decoded. Nothing here is checked: the
// proof is what checks the token.
export function decodeToken(jwt) {
  const parts = String(jwt).split(".");
  if (parts.length !== 3) throw new Error("not a signed token");
  const json = (part) => JSON.parse(new TextDecoder().decode(base64urlBytes(part)));
  return { header: json(parts[0]), payload: json(parts[1]), parts };
}

// The inputs proving `jwt`, signed under the RSA key whose modulus is
// `modulus` (base64url, as in a JWK's `n`).
export function circuitInputs(jwt, modulus) {
  const { header, payload, parts: [head, body, signature] } = decodeToken(jwt);
  if (header.alg !== "RS256") throw new Error("the token is not signed with RS256");
  if (typeof payload.aud !== "string" || typeof payload.nonce !== "string") throw new Error("the token has no audience or nonce");
  const n = big(base64urlBytes(modulus));
  if (n.toString(2).length !== 2048) throw new Error("the token's key is not a 2048-bit RSA key");
  return {
    data: vec(`${head}.${body}`, MAX_DATA, "signed part"),
    base64_decode_offset: head.length + 1,
    pubkey_modulus_limbs: limbs(n),
    // The Barrett reduction parameter noir-bignum takes with the modulus.
    redc_params_limbs: limbs((1n << (2n * 2048n + 4n)) / n),
    signature_limbs: limbs(big(base64urlBytes(signature))),
    aud: vec(payload.aud, MAX_AUD, "audience"),
    nonce: vec(payload.nonce, MAX_NONCE, "nonce"),
  };
}
