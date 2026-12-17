// Run from web/ after building WASM, before packaging or opening SSH.
import { readFile } from "node:fs/promises";
import init, { ShieldedCsvWallet } from "../../web/client/pkg/shielded_csv_wallet.js";

const network = JSON.parse(await readFile("client/network.json", "utf8"));
const candidate = (await readFile(process.argv[2], "utf8")).trim();
await init({ module_or_path: await readFile("client/pkg/shielded_csv_wallet_bg.wasm") });
// Chain and public service URLs are outside the consensus identity.
if (network.chain !== "main" || network.network !== "main" ||
    network.sequencing !== "validator" || network.publisher_key != null ||
    network.courier !== `https://${process.env.MAINNET_WALLET_HOST}/courier` ||
    network.names !== `https://${process.env.MAINNET_FAUCET_HOST}/faucet/names` ||
    typeof ShieldedCsvWallet.usable_lightning_request !== "function" ||
    ShieldedCsvWallet.network_id(network) !== candidate) {
  throw new Error("The packaged wallet and native mainnet services disagree");
}
