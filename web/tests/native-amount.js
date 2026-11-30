import assert from "node:assert/strict";
import { act } from "react";

// Press `key` (digits, "Delete", "Decimal point") on the wallet's number pad:
// every amount is typed there, never into a field. A payee whose request
// fixes its amount has no pad, and a key does nothing.
export async function typeAmount(host, key) {
  const pad = host.querySelector('[aria-label="Number pad"]');
  if (!pad) {
    assert.ok(host.querySelector('output[data-current-amount]'), "number pad");
    return;
  }
  for (const character of /^\d+$/.test(key) ? [...key] : [key]) {
    const button = pad.querySelector(`button[aria-label="${character}"]`);
    assert.ok(button, character);
    await act(async () => button.click());
  }
}
