// Demo bootstrap: there is no bridge yet, so a new wallet starts funded with
// this much (unbacked demo issuance, see `mint`), unless the network has a
// faucet (network.json's `faucet`) to get coins from.
export const startingBalance = (network) => (network.faucet ? 0 : 100);
