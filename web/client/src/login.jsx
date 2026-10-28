// The first screen without a stored wallet. index.html carries it prerendered
// (build.mjs), so a first visit shows it before any script has run.

import { useRef, useState } from "react";
import { Modal } from "./components/interior/modal";
import { PressDepth } from "./components/interior/press-depth";
import { MnemonicInput, WORD_COUNT, isMnemonicComplete } from "./mnemonic-input.jsx";

export function Login({ error: initialError = "", restoring: initialRestoring = false, onCreate, onRestore, onRestoreFile }) {
  const [restoring, setRestoring] = useState(initialRestoring);
  const fileInput = useRef(null);
  const [words, setWords] = useState(() => Array(WORD_COUNT).fill(""));
  const [error, setError] = useState(initialError);

  const restore = async () => {
    try {
      await onRestore(words.join(" "));
    } catch (e) {
      setError(e.message);
    }
  };
  const restoreFile = async (event) => {
    const file = event.target.files[0];
    event.target.value = "";
    if (!file) return;
    try {
      await onRestoreFile(file);
    } catch (e) {
      setError(e.message);
    }
  };

  return (
    <main className="mx-auto flex min-h-dvh max-w-[400px] flex-col justify-center gap-3 px-6">
      <h1 className="mb-3 text-center text-[22px] font-semibold tracking-tight">Shielded CSV</h1>
      <PressDepth onClick={onCreate} className="h-11! w-full text-[15px]!">
        Create new wallet
      </PressDepth>
      <PressDepth onClick={() => setRestoring(true)} className="h-11! w-full text-[15px]!">
        I already have a wallet
      </PressDepth>
      {error && !restoring && <p className="text-center text-[12.5px] text-red-600 dark:text-red-400">{error}</p>}
      <Modal
        open={restoring}
        onClose={() => setRestoring(false)}
        title="Enter your 12 words"
        description="Paste them all at once, or type each word; matching words show up to tap. Or open the wallet file you saved."
        footer={
          <>
            <input ref={fileInput} type="file" onChange={restoreFile} hidden />
            <PressDepth onClick={() => fileInput.current.click()}>From file</PressDepth>
            <PressDepth onClick={() => setRestoring(false)}>Cancel</PressDepth>
            <PressDepth onClick={restore} disabled={!isMnemonicComplete(words)}>
              Restore
            </PressDepth>
          </>
        }
      >
        <MnemonicInput
          words={words}
          onChange={(next) => {
            setWords(next);
            setError("");
          }}
        />
        {error && <p className="mt-1 text-[12.5px] text-red-600 dark:text-red-400">{error}</p>}
      </Modal>
    </main>
  );
}
