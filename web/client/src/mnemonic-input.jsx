// The 12 backup words as a numbered grid, the way most wallets take them:
// a paste anywhere fills the cells from there, space or Enter moves on (taking
// the completion when the letters typed name one word), Backspace in an empty
// cell steps back, and a cell left with a word outside the BIP39 list is
// marked. Styled after the interior.dev fields; `readOnly` shows the words.

import { useRef, useState } from "react";
import { PressDepth } from "./components/interior/press-depth";
import WORDLIST from "./bip39-english.js";

export const WORD_COUNT = 12;
const WORDS = new Set(WORDLIST);

function completions(prefix) {
  if (!prefix) return [];
  const found = [];
  for (const word of WORDLIST) {
    if (word.startsWith(prefix)) found.push(word);
    if (found.length === 4) break;
  }
  return found;
}

function splitWords(text) {
  return text.toLowerCase().split(/[^a-z]+/).filter(Boolean);
}

export function isMnemonicComplete(words) {
  return words.length === WORD_COUNT && words.every((w) => WORDS.has(w));
}

export function MnemonicInput({ words, onChange, readOnly = false }) {
  const cells = useRef([]);
  const [focused, setFocused] = useState(-1);
  // The cell last typed in: its completions stay up while a tap on one takes focus.
  const [active, setActive] = useState(-1);
  const current = active >= 0 ? words[active] : "";
  const options = active >= 0 && !WORDS.has(current) ? completions(current) : [];

  const focusAt = (i) => cells.current[Math.min(WORD_COUNT - 1, Math.max(0, i))]?.focus();

  const fillFrom = (index, incoming) => {
    const next = [...words];
    let cursor = index;
    for (const word of incoming) {
      if (cursor >= WORD_COUNT) break;
      next[cursor++] = word;
    }
    onChange(next);
    focusAt(cursor);
  };

  const accept = (index) => {
    const word = words[index];
    const only = WORDS.has(word) ? word : completions(word).length === 1 ? completions(word)[0] : null;
    if (!only) return;
    const next = [...words];
    next[index] = only;
    onChange(next);
    focusAt(index + 1);
  };

  return (
    <div className="flex flex-col gap-2">
      <div className="grid grid-cols-2 gap-1.5 min-[420px]:grid-cols-3">
        {words.map((word, i) => {
          const invalid = !readOnly && word !== "" && focused !== i && !WORDS.has(word);
          return (
            <label
              key={i}
              className={`flex h-9 items-center gap-1.5 rounded-[9px] border-2 px-2 transition-[background-color,border-color] duration-150 ${
                invalid
                  ? "border-red-500 bg-white dark:border-red-400 dark:bg-black"
                  : focused === i
                    ? "border-black bg-white dark:border-white dark:bg-black"
                    : "border-black bg-white shadow-[inset_0_1px_2px_rgba(28,25,23,0.07)] dark:border-white dark:bg-black dark:shadow-[inset_0_1px_2px_rgba(0,0,0,0.45)]"
              }`}
            >
              <span className="w-4 shrink-0 text-right font-mono text-[10.5px] tabular-nums text-black dark:text-white">
                {i + 1}
              </span>
              <input
                ref={(el) => (cells.current[i] = el)}
                value={word}
                readOnly={readOnly}
                aria-label={`Word ${i + 1}`}
                aria-invalid={invalid || undefined}
                type="text"
                inputMode="text"
                autoComplete="off"
                autoCorrect="off"
                autoCapitalize="off"
                spellCheck={false}
                onFocus={() => {
                  setFocused(i);
                  setActive(i);
                }}
                onBlur={() => setFocused((f) => (f === i ? -1 : f))}
                onChange={(e) => {
                  const raw = e.currentTarget.value;
                  const incoming = splitWords(raw);
                  if (incoming.length > 1 || /\s$/.test(raw)) {
                    if (incoming.length > 1) return fillFrom(i, incoming);
                    const next = [...words];
                    next[i] = incoming[0] ?? "";
                    onChange(next);
                    return accept(i);
                  }
                  const next = [...words];
                  next[i] = incoming[0] ?? "";
                  onChange(next);
                }}
                onPaste={(e) => {
                  const incoming = splitWords(e.clipboardData.getData("text"));
                  if (incoming.length < 2) return;
                  e.preventDefault();
                  fillFrom(i, incoming);
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter" || e.key === "Tab" && !e.shiftKey && options.length === 1) {
                    if (e.key === "Enter" || !WORDS.has(word)) e.preventDefault();
                    accept(i);
                  } else if (e.key === "Backspace" && word === "" && i > 0) {
                    e.preventDefault();
                    focusAt(i - 1);
                  }
                }}
                className="min-w-0 flex-1 bg-transparent text-[13px] text-black outline-none dark:text-white"
              />
            </label>
          );
        })}
      </div>
      {!readOnly && (
        <div className="flex h-8 gap-1.5" aria-live="polite">
          {options.map((option) => (
            <PressDepth
              key={option}
              onClick={() => {
                const next = [...words];
                next[active] = option;
                onChange(next);
                focusAt(active + 1);
              }}
              className="h-8!"
            >
              {option}
            </PressDepth>
          ))}
        </div>
      )}
    </div>
  );
}
