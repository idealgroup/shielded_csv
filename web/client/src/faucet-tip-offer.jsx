import { faucetTipOffer, linkPrivacy, walletLinkUrl } from "./tips.js";

// The faucet's opt-in, after a claim whose X sign-in a wallet launched
// (web/README.md, Faucet): the faucet's return carried a names sign-in for
// the account (`signIn`, `{ code, handle, id }`), which this page hands to
// the wallet app by a link (Yes) carrying it in the fragment, as a names
// sign-in returns. The wallet asks again before it links anything, with
// its own signature; No, or leaving it, links nothing.
export function FaucetTipOffer({ signIn, walletApp, onDismiss }) {
  return (
    <div role="group" aria-label="Tips to your X handle" className="flex flex-col gap-2 rounded-lg border border-current p-3 text-sm">
      <p className="font-semibold">{faucetTipOffer(signIn.handle)}</p>
      <p className="text-[13px]">{linkPrivacy(signIn.handle)}</p>
      <div className="flex gap-2">
        <a className="rounded-lg border border-current px-3 py-2" href={walletLinkUrl(walletApp, signIn)} target="_blank" rel="noopener noreferrer" onClick={onDismiss}>Yes</a>
        <button type="button" className="rounded-lg border border-current px-3 py-2" onClick={onDismiss}>No</button>
      </div>
    </div>
  );
}
