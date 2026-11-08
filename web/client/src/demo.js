// Demo bootstrap: there is no bridge yet, so a new wallet starts funded with
// this much (unbacked demo issuance, see `mint`), unless the network has a
// faucet (network.json's `faucet`) to get coins from.
export const startingBalance = (network) => (network.faucet ? 0 : 5);

// The chat wallets' (docs/chat-wallet.md, docs/telegram-wallet.md) and
// their browser build's, which have no faucet: as many as before the web wallet's went down to 5, so a
// chat demo keeps its starting coins.
export const CHAT_STARTING_BALANCE = 100;
