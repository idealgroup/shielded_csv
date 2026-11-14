// Find out more, for the private Google sign-in: what the wallet is doing
// while it says Proving your sign-in…, in plain words, and, once there is a
// proof, what it shows, a check of it in this browser, and a copy to keep.
import { useState } from "react";
import { readPublicInputs } from "../../../private-login/inputs.mjs";
import { Modal } from "./components/interior/modal";
import { PressDepth } from "./components/interior/press-depth";

// The proof as a file: what `node verify-file.mjs` in private-login/ reads.
export function proofFile({ proof, public_inputs }) {
  return JSON.stringify({ circuit: "google_login", proof, public_inputs }, null, 1) + "\n";
}

function download(proved) {
  const url = URL.createObjectURL(new Blob([proofFile(proved)], { type: "application/json" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = "glass-sign-in-proof.json";
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

const short = (text) => (text.length > 22 ? `${text.slice(0, 10)}…${text.slice(-8)}` : text);

// The four things a proof shows, as the faucet reads them.
export function ProofValues({ proved }) {
  const shown = readPublicInputs(proved.public_inputs);
  if (!shown) return null;
  const rows = [
    ["Signed by Google's key", short(shown.modulus)],
    ["For this faucet's app", short(shown.aud)],
    ["One-time number", short(shown.nonce)],
    ["Account tag", short(shown.nullifier)],
  ];
  return (
    <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-[12.5px]">
      {rows.map(([label, value]) => (
        <div key={label} className="contents">
          <dt className="opacity-70">{label}</dt>
          <dd className="truncate font-mono">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

// `proved` is the sign-in's proof once made (`{ proof, public_inputs }`),
// and `verify` checks one in this browser (private-prover.js).
export function PrivateSignInInfo({ open, onClose, proved, verify }) {
  // null, "checking", true or false: the last check of this proof.
  const [checked, setChecked] = useState(null);
  const check = async () => {
    setChecked("checking");
    try { setChecked(await verify(proved)); } catch { setChecked(false); }
  };
  return (
    <Modal open={open} onClose={onClose} title="Private sign-in"
      description="How this wallet gets coins without the faucet learning which Google account you used."
      footer={<PressDepth onClick={onClose}>Done</PressDepth>}>
      <div className="flex flex-col gap-3 text-[13px] leading-snug">
        <p><strong>Proved on your device.</strong> Google gave this browser a signed note saying which account signed in. The note stays here. Your browser turns it into a zero-knowledge proof: a small piece of data showing that Google signed such a note for this faucet, without showing the note or the account. That takes a few seconds on a laptop and longer on a phone.</p>
        <p><strong>What the faucet is sent.</strong> The proof, and four values with it: which of Google's keys signed the note, that the note was for this faucet, a one-time number the faucet issued, and a tag made from the account, so that one account cannot sign in twice within thirty days. This is the idea behind zkLogin and similar sign-ins on some blockchains. Google still sees that you signed in to this faucet.</p>
        <p><strong>Coins without signing in again.</strong> In return the faucet signs thirty tokens for this wallet, one for each day, without seeing them (Privacy Pass). A day's claim hands one back. The faucet can tell a token is its own and has not been used, and cannot tell which sign-in it came from.</p>
        <p className="opacity-70">This is experimental and has not been audited. The coins are for testing and are worth nothing.</p>
        {proved ? (
          <div className="flex flex-col gap-2 border-t border-black/15 pt-3 dark:border-white/20">
            <p><strong>Your proof.</strong> This is what the faucet was sent.</p>
            <ProofValues proved={proved} />
            <div className="flex flex-wrap items-center gap-2">
              <PressDepth onClick={check} disabled={checked === "checking"}>{checked === "checking" ? "Checking…" : "Check the proof"}</PressDepth>
              <PressDepth onClick={() => download(proved)}>Download</PressDepth>
              {checked === true && <span role="status">The proof checks out.</span>}
              {checked === false && <span role="status" className="text-red-600 dark:text-red-400">The proof did not check out.</span>}
            </div>
            <p className="opacity-70">The account tag is the same every time this account signs in, and someone who already knows the account's Google number can work it out. Keep the file to yourself unless you mean to show which account this was.</p>
          </div>
        ) : (
          <p className="border-t border-black/15 pt-3 opacity-70 dark:border-white/20">Once the proof is made you can check it here and download a copy.</p>
        )}
      </div>
    </Modal>
  );
}
