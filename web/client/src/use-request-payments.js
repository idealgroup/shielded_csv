import { useCallback, useEffect, useRef, useState } from "react";
import { keepRequestHistory, withPayments } from "./request-history.js";

// Payment reconciliation is background work: a full or inaccessible store
// must not throw out of React's effect and unmount the wallet. Ask actions
// still wait for their durable history write to succeed before sending.
export function useRequestPayments(history, transfers, walletScope = history) {
  const [error, setError] = useState(null);
  const unsaved = useRef(new Map());
  const currentHistory = useRef(history);
  const currentScope = useRef(walletScope);
  // Recovering a storage binding can replace history without replacing the
  // wallet. Keep its unsaved receipts until the recovered binding saves them.
  if (currentScope.current !== walletScope) {
    unsaved.current.clear();
    currentScope.current = walletScope;
  }
  currentHistory.current = history;
  const latestTransfers = useRef(transfers);
  latestTransfers.current = transfers;
  const flush = useCallback(async () => {
    if (currentHistory.current !== history || currentScope.current !== walletScope) throw new Error("Wallet changed; retry with the current wallet");
    // Keep observed payments until saved, even if a later wallet refresh
    // no longer includes them in its latest twenty transfers.
    for (const transfer of latestTransfers.current) unsaved.current.set(transfer.id, transfer);
    const snapshot = new Map(unsaved.current);
    try {
      const observed = [...snapshot.values()];
      await history.update((list) => {
        // withPayments leaves faucet attempts to their separate receipt
        // matching; keepRequestHistory retains those unresolved rows too.
        const next = keepRequestHistory(list.map((entry) => withPayments(entry, observed)));
        return next.length === list.length && next.every((entry, i) => entry === list[i]) ? list : next;
      });
      if (currentHistory.current !== history || currentScope.current !== walletScope) return;
      // Another refresh can add receipts while this write awaits the lock.
      // Clear only the exact observations included in the successful write.
      for (const [id, transfer] of snapshot) {
        if (unsaved.current.get(id) === transfer) unsaved.current.delete(id);
      }
      setError(null);
    } catch (error) {
      if (currentHistory.current === history && currentScope.current === walletScope) setError(error);
      throw error;
    }
  }, [history, walletScope]);
  // Effects and the save button report the error without throwing through
  // React. An ask calls flush directly and must stop if it cannot reconcile.
  const retry = useCallback(() => flush().catch(() => {}), [flush]);
  useEffect(() => { retry(); }, [retry, transfers]);
  return { error, retry, flush };
}
