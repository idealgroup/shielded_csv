// The first screen without a stored wallet. index.html carries it prerendered
// (build.mjs), so a first visit shows it before any script has run.

import { useEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { PressDepth } from "./components/interior/press-depth";
import { MnemonicInput, WORD_COUNT, isMnemonicComplete } from "./mnemonic-input.jsx";
import { Swap } from "./motion.jsx";
import { pickFile } from "./shell.jsx";

// `onCreate(solved)` makes the wallet, or answers with a challenge when the
// wallet server asks for a captcha first (captcha.js): Create then reads
// Verify you're human, and its tap has `onSolve` solve the challenge for
// `onCreate` to try again. `createNow`: Create was tapped before the app
// took over. `onReport(screen)`: where the wallet server takes reports
// (report.jsx), the quiet Report an issue link at the foot opens them, with
// `login` or `restore` for the view it was tapped in; the prerendered login
// has none, and the link appears once the app has loaded.
export function Login({ mainnet = false, error: openError = "", errorKey = 0, restoring: initialRestoring = false, createNow = false, onCreate, onSolve, onRestore, onRestoreFile, onReport }) {
  const [restoring, setRestoring] = useState(initialRestoring);
  const [words, setWords] = useState(() => Array(WORD_COUNT).fill(""));
  const [error, setError] = useState(openError);
  // Opening can fail before the login has finished fading out. In that
  // case the same Login instance receives the error when the app returns,
  // even when a repeated attempt fails with the same message before Login
  // observes an empty error prop.
  useEffect(() => setError(openError), [openError, errorKey]);
  const [challenge, setChallenge] = useState(null);
  // A tap waiting on the wallet server (or the solving, with a challenge):
  // another tap meanwhile does nothing.
  const [busy, setBusy] = useState(false);
  // The first word's field, focused in the tap that opens the grid, keyboard
  // and all (iOS raises the keyboard only for a focus within the tap).
  const firstWord = useRef(null);
  const openRestore = () => {
    flushSync(() => setRestoring(true));
    firstWord.current?.focus();
  };

  const create = async () => {
    if (busy) return;
    setError("");
    setBusy(true);
    try {
      // A challenge that could not be solved (it expired, or a worker
      // failed) is dropped, so the next tap asks the server for a fresh one.
      const solved = challenge && (await onSolve(challenge).catch((e) => {
        setChallenge(null);
        throw e;
      }));
      setChallenge((await onCreate(solved)) ?? null);
    } catch (e) {
      setError(e.message);
    }
    setBusy(false);
  };
  useEffect(() => {
    if (createNow) create();
  }, []);

  const restore = async () => {
    try {
      await onRestore(words.join(" "));
    } catch (e) {
      setError(e.message);
    }
  };
  const restoreFile = async () => {
    const file = await pickFile();
    if (!file) return;
    try {
      await onRestoreFile(file);
    } catch (e) {
      setError(e.message);
    }
  };

  return (
    <main className="mx-auto flex min-h-dvh max-w-[400px] flex-col justify-center gap-3 px-6">
      <h1 className="mb-3 text-center text-[22px] font-semibold tracking-tight">Shielded CSV wallet</h1>
      {mainnet && !restoring && (
        <p className="mb-2 text-center text-[13px] leading-5">
          Experimental, unaudited wallet. Use test funds only. Demo coins have no BTC backing.
          Withdrawals depend on the operator’s remaining funds.
        </p>
      )}
      {/* I already have a wallet puts the 12 words in place of the two buttons. */}
      {restoring ? (
        <section aria-label="Enter your 12 words" className="flex flex-col gap-2">
          <h2 className="text-[15px] font-semibold">Enter your 12 words</h2>
          {/* Above the words, where a small phone shows it without scrolling. */}
          {error && <p role="alert" className="text-[12.5px] text-red-600 dark:text-red-400">{error}</p>}
          <MnemonicInput
            firstRef={firstWord}
            words={words}
            onChange={(next) => {
              setWords(next);
              setError("");
            }}
          />
          <div className="flex justify-end gap-2 pt-2">
            <PressDepth onClick={restoreFile}>From file</PressDepth>
            <PressDepth onClick={() => setRestoring(false)}>Cancel</PressDepth>
            <PressDepth onClick={restore} disabled={!isMnemonicComplete(words)}>
              Restore
            </PressDepth>
          </div>
        </section>
      ) : (
        <>
          <PressDepth onClick={create} className="h-11! w-full text-[15px]!">
            <Swap id={busy && challenge ? "verifying" : challenge ? "verify" : "create"}>
              {busy && challenge ? "Verifying…" : challenge ? "Verify you're human" : "Create new wallet"}
            </Swap>
          </PressDepth>
          <PressDepth onClick={openRestore} className="h-11! w-full text-[15px]!">
            I already have a wallet
          </PressDepth>
          {error && <p role="alert" className="text-center text-[12.5px] text-red-600 dark:text-red-400">{error}</p>}
        </>
      )}
      {/* Last in both views, below any error: plain text, as quiet as the
          Appearance value in Settings. */}
      {onReport && (
        <button type="button" onClick={() => onReport(restoring ? "restore" : "login")}
          className="mt-3 cursor-pointer self-center text-[12px] underline underline-offset-2 opacity-60 hover:opacity-100 focus-visible:opacity-100">
          Report an issue
        </button>
      )}
    </main>
  );
}
