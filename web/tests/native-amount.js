import assert from "node:assert/strict";
import { act } from "react";

// Type into the active receiver, or the entry field before a receiver is picked.
export async function typeAmount(host, key) {
  const pad = host.querySelector('[aria-label="Number pad"]');
  if (pad) {
    for (const character of /^\d+$/.test(key) ? [...key] : [key]) {
      const button = pad.querySelector(`button[aria-label="${character}"]`);
      assert.ok(button, character);
      await act(async () => button.click());
    }
    return;
  }
  if (host.querySelector('output[aria-label^="Amount for"]')) return;
  const input = host.querySelector('input[aria-label="Amount"], input[data-current-amount]');
  assert.ok(input, "native amount field");
  if (input.readOnly) return;
  const value = key === "Delete" ? input.value.slice(0, -1) : input.value + (key === "Decimal point" ? "." : key);
  const win = input.ownerDocument.defaultView;
  await act(async () => {
    Object.getOwnPropertyDescriptor(win.HTMLInputElement.prototype, "value").set.call(input, value);
    input.dispatchEvent(new win.Event("input", { bubbles: true }));
  });
}
