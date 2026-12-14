// The other process of a test: node test/child.mjs <action> <json>. Prints
// one JSON line, what the action returned or the error it threw.
import { _storage, ShieldedWallet } from "../dist/node.js";

const actions = {
  // Open or make a wallet and let go of it again.
  async open({ options }) {
    const { wallet } = await ShieldedWallet.initialize({ options });
    try {
      return { identity: await wallet.getIdentity() };
    } finally {
      await wallet.cleanup();
    }
  },
  // Save `count` keys one by one, from `start` on: which saves returned, and
  // how many were refused (after which the file is read again).
  async race({ file, prefix, count, start }) {
    while (Date.now() < start);
    let storage = _storage(file);
    const saved = [];
    let refused = 0;
    for (let i = 0; i < count; i++) {
      try {
        storage.setItem(`${prefix}${i}`, "x".repeat(2000));
        saved.push(`${prefix}${i}`);
      } catch (e) {
        if (!/another process changed/.test(e.message)) throw e;
        refused += 1;
        storage = _storage(file);
      }
    }
    return { saved, refused };
  },
  async save({ file, key, value }) {
    _storage(file).setItem(key, value);
    return {};
  },
};

const [action, args] = process.argv.slice(2);
try {
  console.log(JSON.stringify({ ok: true, ...(await actions[action](JSON.parse(args))) }));
} catch (e) {
  console.log(JSON.stringify({ ok: false, name: e.name, code: e.code, message: e.message }));
}
