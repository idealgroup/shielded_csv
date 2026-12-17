// Run only in the isolated wallet bundle, on the private rehearsal loopback. No signing.
import { readFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";
import { rehearsalHost, rehearsalServer } from "../mainnet/payouts.mjs";

const sdk = pathToFileURL(process.cwd() + "/dist/sdk/");
const { glue, wasm, network } = JSON.parse(await readFile(new URL("manifest.json", sdk), "utf8"));
if (!/^[a-f0-9]{16}\/glass_wallet\.js$/.test(glue) || wasm !== glue.replace(/\.js$/, "_bg.wasm")) {
  throw new Error("Unexpected SDK manifest");
}
const module = await import(new URL(glue, sdk));
await module.default({ module_or_path: await readFile(new URL(wasm, sdk)) });
const policy = JSON.parse(await readFile(process.argv[2], "utf8"));
rehearsalServer(module.GlassWallet, network, policy).listen(9561, rehearsalHost);
