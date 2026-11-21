// Discovery, receiving requests and buttons share the supported sign-ins.
export const FAUCET_PROVIDERS = Object.freeze({ github: "GitHub", x: "X" });
// Whether the faucet has an origin apart from the wallet's, as a deployment
// with social sign-in does. There its page also takes claims from visitors
// who paste an address, and shows a connected wallet's own.
export const faucetHasOwnOrigin = (network) => {
  try {
    return typeof network.faucet_wallet_origin === "string"
      && new URL(network.faucet).origin !== new URL(network.faucet_wallet_origin).origin;
  } catch { return false; }
};
export const isFaucetProvider = (provider) => typeof provider === "string" && Object.hasOwn(FAUCET_PROVIDERS, provider);
