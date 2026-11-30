import assert from "node:assert/strict";
import { act } from "react";

// Press `key` on the number pad: digits (several at once, as "12"), or
// "Delete". A pad that shows no keys (a request that names its amount, or
// one still being read) takes nothing.
export async function typeAmount(host, key) {
  const pad = host.querySelector('button[aria-label="Delete"]')?.parentElement;
  if (!pad) return;
  for (const character of /^\d+$/.test(key) ? [...key] : [key]) {
    const button = [...pad.querySelectorAll("button")].find(b => b.getAttribute("aria-label") === character);
    assert.ok(button, `key ${character}`);
    await act(async () => button.click());
  }
}
