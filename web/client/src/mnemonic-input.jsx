// The 12 backup words as a numbered grid, the way most wallets take them:
// a paste anywhere fills the cells from there, space or Enter moves on (taking
// the completion when the letters typed name one word), Backspace in an empty
// cell steps back, and a cell left with a word outside the BIP39 list is
// marked. Each cell is interior's FloatingLabelInput; `readOnly` shows the
// words as a numbered list instead.

import { useRef, useState } from "react";
import { FloatingLabelInput } from "./components/interior/floating-label";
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

// `firstRef`: the first word's field, for whoever opens the grid to focus.
export function MnemonicInput({ words, onChange, readOnly = false, firstRef }) {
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

  // Shown, not entered: numbered words, compact enough for a small phone.
  if (readOnly)
    return (
      <ol className="grid grid-cols-3 gap-x-3 gap-y-2.5 py-1">
        {words.map((word, i) => (
          <li key={i} className="flex items-baseline gap-1.5 text-[15px]">
            <span className="w-5 shrink-0 text-right text-[12px] tabular-nums">{i + 1}</span>
            <span className="font-medium">{word}</span>
          </li>
        ))}
      </ol>
    );

  return (
    <div className="flex flex-col gap-2">
      <div className="grid grid-cols-3 gap-x-1.5 gap-y-1">
        {words.map((word, i) => {
          const invalid = word !== "" && focused !== i && !WORDS.has(word);
          return (
            <FloatingLabelInput
              key={i}
              label={`Word ${i + 1}`}
              hintRow={false}
              value={word}
              invalid={invalid}
              inputRef={(el) => {
                cells.current[i] = el;
                if (i === 0 && firstRef) firstRef.current = el;
              }}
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
              onChange={(raw) => {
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
            />
          );
        })}
      </div>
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
    </div>
  );
}
