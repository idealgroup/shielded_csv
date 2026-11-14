// A Google-shaped ID token signed by a local test key. Test data only:
// nothing here is a real account or one of Google's keys.
import crypto from "node:crypto";

const b64u = (value) => Buffer.from(value).toString("base64url");

export function testKey() {
  const { publicKey, privateKey } = crypto.generateKeyPairSync("rsa", { modulusLength: 2048, publicExponent: 65537 });
  return { privateKey, modulus: publicKey.export({ format: "jwk" }).n, kid: crypto.randomBytes(20).toString("hex") };
}

// A token as Google's implicit flow returns for scope `openid`: the fields
// and their order as observed in a real one.
export function testToken(key, { aud, nonce, sub = "110169484474386276334", iss = "https://accounts.google.com", extra = {} }) {
  const header = b64u(JSON.stringify({ alg: "RS256", kid: key.kid, typ: "JWT" }));
  const now = Math.floor(Date.now() / 1000);
  const payload = b64u(JSON.stringify({ iss, azp: aud, aud, sub, nonce, nbf: now - 300, iat: now, exp: now + 3600,
    jti: crypto.randomBytes(20).toString("hex"), ...extra }));
  const signed = `${header}.${payload}`;
  return `${signed}.${b64u(crypto.sign("sha256", Buffer.from(signed), key.privateKey))}`;
}
