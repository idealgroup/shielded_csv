// Discovery, receiving requests and buttons share the supported sign-ins.
export const FAUCET_PROVIDERS = Object.freeze({ github: "GitHub", google: "Google", x: "X" });
export const isFaucetProvider = (provider) => typeof provider === "string" && Object.hasOwn(FAUCET_PROVIDERS, provider);
