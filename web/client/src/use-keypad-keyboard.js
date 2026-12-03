import { useEffect } from "react";

// A physical keyboard drives the visible pad just like its buttons. Check
// the pad's ancestors on each event: exiting panes stay mounted for motion,
// and a modal makes the wallet behind it inert.
export function useKeypadKeyboard(ref, onPress, allowDecimal) {
  useEffect(() => {
    const pad = ref.current;
    if (!pad) return;
    const document = pad.ownerDocument;
    const keydown = (event) => {
      if (event.defaultPrevented || event.isComposing || event.ctrlKey || event.metaKey || event.altKey || event.shiftKey) return;
      if (!pad.isConnected || pad.closest('[inert], [aria-hidden="true"]')) return;
      if (document.querySelector('[aria-modal="true"], dialog[open]')) return;
      if (event.target.closest?.('input, textarea, select, [contenteditable]:not([contenteditable="false"]), [role="textbox"], [role="combobox"], [role="dialog"], [role="menu"]')) return;
      // A comma is the decimal point too, as many keyboards type it.
      const key = /^[0-9.]$/.test(event.key) ? event.key : event.key === "," ? "." : event.key === "Backspace" || event.key === "Delete" ? "del" : null;
      if (key === null || (key === "." && !allowDecimal)) return;
      event.preventDefault();
      onPress(key);
    };
    document.addEventListener("keydown", keydown);
    return () => document.removeEventListener("keydown", keydown);
  }, [ref, onPress, allowDecimal]);
}
