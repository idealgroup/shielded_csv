// The faucet's proof verifier for the private Google sign-in: a loopback
// HTTP service over Barretenberg's UltraHonk verifier (bb.js).
//
//   POST /verify { proof, public_inputs }   200 { ok: true | false }
//   POST /nullifier { sub }                 200 { nullifier }
//   GET  /health                            200 OK
//
// `proof` is the proof in base64 and `public_inputs` its public values as
// hex field elements. This says only whether the proof verifies for those
// values under the circuit in circuits/google_login. What the values mean
// (whose key, which client, which nonce, which account) is the faucet's to
// check: crates/cli/src/faucet/private_google.rs.
//
// `/nullifier` gives the nullifier the circuit computes for the account id
// `sub`, for the faucet's ordinary Google login, which knows the id: both
// Google sign-ins then name one account alike, and it cannot claim through
// each. Nothing is kept or logged.
import fs from "node:fs";
import http from "node:http";
import { Barretenberg, UltraHonkBackend, UltraHonkVerifierBackend } from "@aztec/bb.js";
import { PUBLIC_INPUTS } from "./inputs.mjs";

export const CIRCUIT = new URL("../circuits/google_login/google_login.json", import.meta.url);
const MAX_BODY = 256 * 1024;

// A verifier of proofs of `circuit` (its compiled JSON). The verification
// key is derived from the circuit once, here.
export async function createVerifier({ circuit = JSON.parse(fs.readFileSync(CIRCUIT)), threads = 2 } = {}) {
  const api = await Barretenberg.new({ threads });
  const verificationKey = await new UltraHonkBackend(circuit.bytecode, api).getVerificationKey();
  const backend = new UltraHonkVerifierBackend(api);
  // A field element as the 32 bytes Barretenberg takes.
  const field = (n) => Buffer.from(n.toString(16).padStart(64, "0"), "hex");
  return {
    destroy: () => api.destroy(),
    // pedersen(sub[0..16], sub[16..32], len(sub), "glass"), as the circuit's
    // last lines: the id zero-padded to 32 bytes, packed big-endian in two
    // fields. `null` for an id the circuit does not take.
    async nullifier(sub) {
      const bytes = typeof sub === "string" ? Buffer.from(sub) : null;
      if (!bytes || bytes.length === 0 || bytes.length > 32) return null;
      const padded = Buffer.alloc(32);
      bytes.copy(padded);
      const half = (from) => BigInt("0x" + padded.subarray(from, from + 16).toString("hex"));
      const { hash } = await api.pedersenHash({ inputs: [field(half(0)), field(half(16)), field(BigInt(bytes.length)), field(0x676c617373n)], hashIndex: 0 });
      return "0x" + Buffer.from(hash).toString("hex");
    },
    async verify(proof, publicInputs) {
      if (typeof proof !== "string" || !/^[A-Za-z0-9+/]{1,60000}={0,2}$/.test(proof)) return false;
      if (!Array.isArray(publicInputs) || publicInputs.length !== PUBLIC_INPUTS
        || publicInputs.some((field) => typeof field !== "string" || !/^0x[0-9a-f]{1,64}$/.test(field))) return false;
      try {
        return await backend.verifyProof({ proof: Buffer.from(proof, "base64"), publicInputs, verificationKey });
      } catch {
        // Barretenberg throws on a proof it cannot parse.
        return false;
      }
    },
  };
}

export function serve(verifier, port, host = "127.0.0.1") {
  const send = (res, status, body) => {
    res.writeHead(status, { "Content-Type": "application/json", "Cache-Control": "no-store" });
    res.end(JSON.stringify(body));
  };
  const server = http.createServer(async (req, res) => {
    try {
      const { pathname } = new URL(req.url, "http://localhost");
      if (req.method === "GET" && pathname === "/health") return send(res, 200, "OK");
      if (req.method !== "POST" || (pathname !== "/verify" && pathname !== "/nullifier")) return send(res, 404, { error: "not found" });
      let body = "";
      for await (const chunk of req) {
        body += chunk;
        if (body.length > MAX_BODY) return send(res, 413, { error: "too large" });
      }
      const { proof, public_inputs, sub } = JSON.parse(body);
      if (pathname === "/nullifier") {
        const nullifier = await verifier.nullifier(sub);
        return nullifier ? send(res, 200, { nullifier }) : send(res, 400, { error: "bad request" });
      }
      send(res, 200, { ok: await verifier.verify(proof, public_inputs) });
    } catch {
      if (!res.headersSent) send(res, 400, { error: "bad request" });
    }
  });
  return new Promise((resolve) => server.listen(port, host, () => resolve(server)));
}

if (process.argv[1] && import.meta.url === new URL(`file://${process.argv[1]}`).href) {
  const port = Number(process.env.PORT ?? 8142);
  const host = process.env.HOST ?? "127.0.0.1";
  await serve(await createVerifier({ threads: Number(process.env.THREADS ?? 2) }), port, host);
  console.log(`proof verifier on http://${host}:${port}`);
}
