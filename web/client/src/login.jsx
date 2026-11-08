// The first screen without a stored wallet. index.html carries it prerendered
// (build.mjs), so a first visit shows it before any script has run.

import { useEffect, useState } from "react";
import { Modal } from "./components/interior/modal";
import { PressDepth } from "./components/interior/press-depth";
import { MnemonicInput, WORD_COUNT, isMnemonicComplete } from "./mnemonic-input.jsx";
import { Swap } from "./motion.jsx";
import { pickFile } from "./shell.jsx";

// The chat wallet builds (docs/chat-wallet.md, docs/telegram-wallet.md):
// build-time defines, false in the web wallet's build.
const CHAT = typeof BRIDGE !== "undefined" && BRIDGE;
const TG = typeof TELEGRAM !== "undefined" && TELEGRAM;

// `onCreate(solved)` makes the wallet, or answers with a challenge when the
// wallet server asks for a captcha first (captcha.js): Create then reads
// Verify you're human, and its tap has `onSolve` solve the challenge for
// `onCreate` to try again. `createNow`: Create was tapped before the app
// took over.
// The chat wallets: `synced`, this chat's wallet has a copy in the chat
// (or Telegram's cloud) that the 12 words open here (`onUnlockSynced`);
// `elsewhere`, a wallet of this chat's at work on another device, with why
// none is made here. `invitedBy`: the page came with someone's contact link
// (null: none; "" when it names nobody): once the wallet is made, it asks
// to add them. `inTelegram`: that link's Telegram wallet link, when it
// names the bot.
export function Login({
  error: initialError = "",
  restoring: initialRestoring = false,
  createNow = false,
  elsewhere = "",
  synced = false,
  invitedBy = null,
  inTelegram = null,
  onCreate,
  onSolve,
  onRestore,
  onRestoreFile,
  onUnlockSynced,
}) {
  const [restoring, setRestoring] = useState(initialRestoring);
  const [words, setWords] = useState(() => Array(WORD_COUNT).fill(""));
  const [error, setError] = useState(initialError);
  const [challenge, setChallenge] = useState(null);
  // A tap waiting on the wallet server (or the solving, with a challenge):
  // another tap meanwhile does nothing.
  const [busy, setBusy] = useState(false);

  const create = async () => {
    if (busy) return;
    setError("");
    setBusy(true);
    try {
      setChallenge((await onCreate(challenge && onSolve && (await onSolve(challenge)))) ?? null);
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
      // This chat's wallet, from its copy in the chat; else a backup.
      await (synced ? onUnlockSynced : onRestore)(words.join(" "));
    } catch (e) {
      setError(e.message);
    }
  };
  // Inside a chat the host picks the file (a file input has no picker
  // there); the words go with it, since a chat backup opens only with them.
  const restoreFile = async () => {
    const file = globalThis.webxdc?.importFiles ? (await globalThis.webxdc.importFiles({ multiple: false }))[0] : await pickFile();
    if (!file) return;
    try {
      await onRestoreFile(file, words.join(" "));
    } catch (e) {
      setError(e.message);
    }
  };

  return (
    <main className="mx-auto flex min-h-dvh max-w-[400px] flex-col justify-center gap-3 px-6">
      <h1 className="mb-3 text-center text-[22px] font-semibold tracking-tight">Shielded CSV</h1>
      {/* This chat's wallet is in the chat: the words open it here. */}
      {synced ? (
        <p className="mb-1 text-center text-[12.5px]">
          {TG ? "Your wallet is in Telegram's cloud. Enter its 12 words to open it on this device." : "This chat's wallet is on your other device. Enter its 12 words to open it here too."}
        </p>
      ) : /* A wallet of this chat's at work on another device: none made here. */ elsewhere ? (
        <p className="mb-1 text-center text-[12.5px]">{elsewhere}</p>
      ) : (
        <>
          {invitedBy !== null && (
            <p className="mb-1 text-center text-[13.5px]">
              {`${invitedBy || "Someone"} invited you. Create a wallet (test coins only) and they become your contact, to pay and ask each other.`}
            </p>
          )}
          <PressDepth onClick={create} className="h-11! w-full text-[15px]!">
            <Swap id={busy && challenge ? "verifying" : challenge ? "verify" : "create"}>
              {busy && challenge ? "Verifying…" : challenge ? "Verify you're human" : "Create new wallet"}
            </Swap>
          </PressDepth>
          {inTelegram && (
            <PressDepth onClick={() => location.assign(inTelegram)} className="h-11! w-full text-[15px]!">
              I use the Telegram wallet
            </PressDepth>
          )}
        </>
      )}
      <PressDepth onClick={() => setRestoring(true)} className="h-11! w-full text-[15px]!">
        {synced ? "Enter the 12 words" : "I already have a wallet"}
      </PressDepth>
      {error && !restoring && <p className="text-center text-[12.5px] text-red-600 dark:text-red-400">{error}</p>}
      <Modal
        open={restoring}
        onClose={() => setRestoring(false)}
        title="Enter your 12 words"
        description={
          synced
            ? TG
              ? "They open your wallet on this device. It works on whichever device you last opened it on."
              : "They open this chat's wallet on this device. It works on whichever device you last opened it on."
            : TG
              ? "They open your wallet's copy in Telegram's cloud."
              : CHAT
                ? "Then Restore asks for the backup file. First save it out of your Saved Messages (open the file there and save it), so the picker can find it."
                : undefined
        }
        footer={
          <>
            {CHAT ? null : <PressDepth onClick={restoreFile}>From file</PressDepth>}
            <PressDepth onClick={() => setRestoring(false)}>Cancel</PressDepth>
            <PressDepth onClick={restore} disabled={!isMnemonicComplete(words)}>
              {synced ? "Open" : "Restore"}
            </PressDepth>
          </>
        }
      >
        {/* Above the words, where a small phone shows it without scrolling. */}
        {error && <p className="mb-2 text-[12.5px] text-red-600 dark:text-red-400">{error}</p>}
        <MnemonicInput
          words={words}
          onChange={(next) => {
            setWords(next);
            setError("");
          }}
        />
      </Modal>
    </main>
  );
}
