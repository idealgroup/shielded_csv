// What a payment that arrives while the wallet is open does to the screen.
// Only a payment to the request on Request's code ends what the user was
// doing there, so only that one switches to Activity; every other arrival
// (another address, the faucet, a contact) leaves the tab as it is and shows
// a notice, which opens Activity when tapped.

const sats = (n) => "₿ " + Number(n).toLocaleString("en-US").replace(/,/g, " ");

// `fresh`: the incoming transfers not seen before. `request`: where the user
// is, `{ tab, view, mode, address }`; `address` is that of the request on
// show. `nameOf(tx)`: the name of whom a payment came from, if known (the
// contact that told this wallet it paid, or the one the address it paid was
// given to). Returns `{ activity, notice }`: whether to switch, and the
// notice's title, if any.
export function routeReceived(fresh, { tab, view, mode, address }, nameOf = () => undefined) {
  if (!fresh.length) return { activity: false, notice: null };
  const shown = tab === "request" && view === "show" && mode === "qr" && !!address && fresh.some((tx) => tx.counterparty === address);
  if (shown || tab === "activity") return { activity: shown, notice: null };
  const total = fresh.reduce((sum, tx) => sum + Number(tx.amount), 0);
  const who = fresh.length === 1 ? nameOf(fresh[0]) : undefined;
  return {
    activity: false,
    notice: fresh.length === 1 ? `Received ${sats(total)}${who ? ` from ${who}` : ""}` : `Received ${sats(total)} in ${fresh.length} payments`,
  };
}
