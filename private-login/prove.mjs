// Prove a token with the circuit: witness, then an UltraHonk proof. Runs in
// the browser (the page) and in Node (the tests). The caller has loaded the
// Noir wasm modules where the platform needs that (the browser does).
import { Noir } from "@noir-lang/noir_js";
import { Barretenberg, UltraHonkBackend } from "@aztec/bb.js";

// `{ proof, public_inputs }` as the faucet takes them: the proof in base64
// and its public values as hex field elements.
export async function prove(circuit, inputs, { threads = 1, onStep = () => {} } = {}) {
  onStep("witness");
  const { witness } = await new Noir(circuit).execute(inputs);
  onStep("prover");
  const api = await Barretenberg.new({ threads });
  try {
    onStep("proof");
    const { proof, publicInputs } = await new UltraHonkBackend(circuit.bytecode, api).generateProof(witness);
    let binary = "";
    for (const byte of proof) binary += String.fromCharCode(byte);
    return { proof: btoa(binary), public_inputs: publicInputs };
  } finally {
    await api.destroy();
  }
}
