// The wallet app's side of the private sign-in's prover: a hidden frame of
// /private/ (private-login/page), which is several megabytes and so loaded
// only for a sign-in. The frame proves the ID token and returns the proof;
// the token goes nowhere else.

// Prove `jwt`, which must carry `nonce`, under a key from the key list at
// `keys`: `{ proof, public_inputs }`. Fails with an error whose `reason` is
// `expired`, `key`, `error` or `timeout`.
export function proveSignIn({ jwt, nonce, keys, onStep = () => {}, timeout = 240_000, document = globalThis.document, window = globalThis.window }) {
  return new Promise((resolve, reject) => {
    const frame = document.createElement("iframe");
    frame.setAttribute("aria-hidden", "true");
    frame.tabIndex = -1;
    frame.style.cssText = "position:fixed;width:0;height:0;border:0;visibility:hidden";
    const end = (settle, value) => {
      clearTimeout(timer);
      window.removeEventListener("message", listen);
      frame.remove();
      settle(value);
    };
    const fail = (reason, message) => end(reject, Object.assign(new Error(message || reason), { reason }));
    const timer = setTimeout(() => fail("timeout"), timeout);
    const listen = (event) => {
      if (event.origin !== window.location.origin || event.source !== frame.contentWindow) return;
      const message = event.data;
      if (message?.type === "ready") frame.contentWindow.postMessage({ type: "prove", jwt, nonce, keys }, window.location.origin);
      else if (message?.type === "step") onStep(message.step);
      else if (message?.type === "proved") end(resolve, { proof: message.proof, public_inputs: message.public_inputs });
      else if (message?.type === "failed") fail(message.reason, message.message);
    };
    window.addEventListener("message", listen);
    frame.addEventListener("error", () => fail("error"));
    frame.src = "/private/";
    document.body.append(frame);
  });
}
