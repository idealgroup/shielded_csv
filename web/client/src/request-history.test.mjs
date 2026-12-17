import assert from "node:assert/strict";
import test from "node:test";
import fs from "node:fs";
import vm from "node:vm";
import { createRequestActions, createRequestHistory, keepRequestHistory, retiredOpen } from "./request-history.js";
import { createWalletMetadata } from "./wallet-metadata.js";

const key = "requests";
// `paid`: the requests the wallet says were paid (`request_status`), asked
// in the turn that writes the history, as the SDK's transaction gives it;
// `unread`, those whose status it cannot read.
function harness(entries = [], paid = new Set(), unread = new Set()) {
  const data = new Map([[key, JSON.stringify(entries)]]);
  const turns = [];
  const storage = {
    getItem: (key) => data.get(key) ?? null, setItem: (key, value) => data.set(key, value),
    transact(change, view) {
      turns.push(view);
      const requestStatus = (request) => (unread.has(request) ? null : { status: paid.has(request) ? "paid" : "open", pending: 0 });
      return Promise.resolve().then(() => change(storage, view ? { requestStatus } : undefined));
    },
  };
  const history = createRequestHistory({ storage, key });
  let issued = 0;
  const wallet = {
    createRequest: async () => `new-${++issued}`,
    parseRequest: async (request) => ({ address: request, courier: "https://courier.test" }),
    courier: () => ({ current: "https://courier.test" }),
  };
  const actions = () => createRequestActions({ wallet, ready: Promise.resolve(), history, view: "view" });
  return { storage, history, wallet, actions, rows: history.read, turns, paid };
}
const fullHistory = () => Array.from({ length: 50 }, (_, i) => ({ request: `kept-${i}` }));

test("rolling history retains unresolved faucet asks in their existing order", () => {
  // The newest, which Request may yet retire, waits to be counted.
  const ordinary = [{ request: "newest" }, ...fullHistory(), { request: "oldest-ordinary" }];
  for (const state of ["asked", "queued", "recovering", "interrupted", "failed", "acknowledged"]) {
    const faucet = { request: "faucet", faucet: true, state, amount: 5, payment_coins: ["missing-proof"] };
    const entries = [...ordinary, faucet];
    const kept = keepRequestHistory(entries);
    assert.deepEqual(kept, [...ordinary.slice(0, 51), faucet]);
    assert.equal(kept.at(-1), faucet, `${state} faucet metadata stays intact`);
    assert.equal(kept.length, 52);
  }
});

test("editing the oldest paid request preserves its row and the history limit, and keeps no paid sum", async () => {
  const original = { request: "paid-alice", address: "alice-owed", amount: 5 };
  const state = harness([...fullHistory().slice(0, 49), original], new Set([original.request]));
  const edited = await state.actions().create(7, "edited", original.request);
  assert.deepEqual(state.rows().slice(0, 2).map((row) => row.request), [edited.request, original.request]);
  // Fifty counted, beside the edited one, newest, which waits to be.
  assert.equal(state.rows().length, 51);
  assert.equal(state.rows().at(-1).request, "kept-48");
  assert.equal(state.rows()[0].memo, "edited");
  // How each stands is the wallet's to say: the browser keeps no sum.
  assert.ok(state.rows().every((row) => !("paid" in row) && !("payments" in row)));
});

test("ordinary unpaid QR edits replace the old row but requests the wallet calls paid remain", async () => {
  for (const paid of [false, true]) {
    const state = harness([{ request: "old" }], new Set(paid ? ["old"] : []));
    await state.actions().create(7, "new", "old");
    assert.equal(state.rows().some((row) => row.request === "old"), paid);
  }
});

test("whether an edited request stays is read in the wallet turn that writes the history", async () => {
  // Paid after any snapshot the screen holds, before the write: it stays.
  const late = harness([{ request: "old" }]);
  const creating = late.actions().create(7, "new", "old");
  late.paid.add("old");
  await creating;
  assert.equal(late.rows().some((row) => row.request === "old"), true);
  assert.deepEqual(late.turns, ["view"], "written in the turn of the Request screen's wallet");
  // A status the wallet cannot read keeps the original: never dropped for
  // want of an answer.
  const unread = harness([{ request: "old" }], new Set(), new Set(["old"]));
  await unread.actions().create(7, "new", "old");
  assert.equal(unread.rows().some((row) => row.request === "old"), true);
});

test("an unchanged update hydrates saved rows without taking the wallet lock, and a failed read retries through it", async () => {
  const saved = [{ request: "owed", address: "owed-address", amount: 5 }];
  let blocked = false;
  let locks = 0;
  let writes = 0;
  let shown = null;
  const storage = {
    getItem() { if (blocked) throw new Error("Read unavailable"); return JSON.stringify(saved); },
    setItem() { writes++; },
    transact(change) { locks++; return Promise.resolve().then(() => change(storage)); },
  };
  const history = createRequestHistory({ storage, key: "requests", changed: (rows) => { shown = rows; } });
  await history.update((list) => list);
  assert.equal(JSON.stringify(shown), JSON.stringify(saved), "the saved rows are shown");
  assert.equal(locks, 0, "healthy no-op reads must not wait for the wallet lock");
  blocked = true;
  await assert.rejects(history.update((list) => list), /Read unavailable/);
  assert.equal(locks, 1, "a failed preflight retries through the SDK activation path");
  blocked = false;
  shown = null;
  await history.update((list) => list);
  assert.equal(JSON.stringify(shown), JSON.stringify(saved), "recovered no-op reads restore hydration");
  assert.equal(locks, 1, "and return to skipping the lock");
  assert.equal(writes, 0);
});

test("history changes re-read under the wallet lock and reject a replaced binding", async () => {
  const initial = [{ request: "owed", address: "owed-address", amount: 5 }];
  for (const replace of [false, true]) {
    const values = new Map();
    const storage = {
      getItem: key => values.get(key) ?? null,
      setItem: (key, value) => values.set(key, value),
      removeItem: key => values.delete(key),
    };
    let release;
    let locks = 0;
    const metadata = createWalletMetadata({ storage, scope: "history-test", transact: change => {
      locks++;
      return new Promise((resolve, reject) => {
        release = () => { try { resolve(change()); } catch (error) { reject(error); } };
      });
    } });
    const other = createWalletMetadata({ storage, scope: "history-test" });
    metadata.activate("old"); other.activate("old");
    other.setItem("shielded_csv_requests", JSON.stringify(initial));
    const history = createRequestHistory({ storage: metadata.bind(), key: "shielded_csv_requests" });
    const added = { request: "new-request" };
    const pending = history.update(list => [...list, added]);
    assert.equal(locks, 1);
    assert.equal(JSON.stringify(history.read()), JSON.stringify(initial), "the unlocked preview cannot write");
    if (replace) other.activate("replacement");
    const concurrent = { request: "saved-in-other-tab" };
    other.setItem("shielded_csv_requests", JSON.stringify([concurrent]));
    release();
    if (replace) {
      await assert.rejects(pending, /metadata changed/);
      assert.equal(other.getItem("shielded_csv_requests"), JSON.stringify([concurrent]));
    } else {
      await pending;
      assert.equal(JSON.stringify(history.read()), JSON.stringify([concurrent, added]), "the committed list must merge the latest saved rows");
    }
  }
});

// App's Retry loading (main.jsx `retryData`), as written there: the
// history's update answers at once where the binding reads again with
// nothing to save, and as a promise where it goes through the wallet's
// lock. Both clear the banner, and a failure says why.
test("Retry loading clears its banner whether the update answers at once or later", async () => {
  const main = fs.readFileSync(new URL("./main.jsx", import.meta.url), "utf8");
  const start = main.indexOf("  const retryData = async () => {");
  assert.ok(start >= 0, "retryData is where this test reads it");
  const end = main.indexOf("\n  };", start) + "\n  };".length;
  for (const [answer, expected] of [
    [() => [], null],
    [async () => [], null],
    [async () => { throw new Error("read blocked"); }, "read blocked"],
  ]) {
    const shown = [];
    const context = vm.createContext({
      requestHistory: { update: answer },
      setDataFailure: (failure) => shown.push(failure),
      readable: () => false,
      uiError: (e) => e.message,
    });
    vm.runInContext(`${main.slice(start, end)}\nglobalThis.retryData = retryData;`, context);
    await context.retryData();
    assert.deepEqual(shown, [expected]);
  }
});

test("a request asked of a contact instead stays in the history, marked retired", async () => {
  const state = harness([{ request: "code", amount: 5 }, { request: "other" }]);
  await state.actions().retire("code");
  assert.deepEqual(state.rows(), [{ request: "code", amount: 5, retired: true }, { request: "other" }], "its code may have been scanned");
  assert.deepEqual(state.turns, ["view"], "written in the turn of the Request screen's wallet");
});

test("Activity leaves out a retired request only while it is open and unanswered", () => {
  const open = { status: "open", pending: 0 };
  assert.equal(retiredOpen({ request: "code" }, open), false, "one not retired shows");
  assert.equal(retiredOpen({ request: "code", retired: true }, open), true);
  assert.equal(retiredOpen({ request: "code", retired: true }, undefined), true, "nor before the wallet says");
  assert.equal(retiredOpen({ request: "code", retired: true }, null), true);
  assert.equal(retiredOpen({ request: "code", retired: true }, { status: "open", pending: "3" }), false, "a payment on its way shows it");
  assert.equal(retiredOpen({ request: "code", retired: true }, { status: "partly_paid", received: "2", pending: 0 }), false);
  assert.equal(retiredOpen({ request: "code", retired: true }, { status: "paid", pending: 0 }), false);
});

test("retired requests keep a rolling history of their own and never push out the rest", async () => {
  // Fifty contact asks after an outstanding request: each makes the QR's
  // request and retires it.
  const state = harness([{ request: "outstanding", amount: 5 }]);
  for (let i = 0; i < 50; i++) {
    const { request } = await state.actions().create(1, `ask ${i}`);
    await state.actions().retire(request);
  }
  assert.equal(state.rows().length, 51);
  assert.equal(state.rows().at(-1).request, "outstanding", "the request Activity shows stays");
  assert.equal(state.rows().filter((row) => row.retired).length, 50);

  // Each kind keeps its newest fifty, in order: a retired one, which shows
  // once paid, goes only for newer retired ones, never ahead of an older
  // request.
  const retired = Array.from({ length: 51 }, (_, i) => ({ request: `retired-${i}`, retired: true }));
  const entries = [...retired.slice(0, 25), ...fullHistory(), ...retired.slice(25), { request: "oldest" }];
  const kept = keepRequestHistory(entries);
  assert.deepEqual(kept, [...retired.slice(0, 25), ...fullHistory(), ...retired.slice(25, 50)]);
});

test("asking a contact evicts no request: the newest counts only once it is retired or another is made", async () => {
  // Fifty requests Activity shows; Request makes one for its code and Ask
  // <name> retires it.
  const state = harness(fullHistory());
  const { request } = await state.actions().create(1, "");
  assert.equal(state.rows().length, 51, "made for the code, it waits to be counted");
  await state.actions().retire(request);
  assert.deepEqual(state.rows().filter((row) => !row.retired), fullHistory(), "all fifty stay");
  assert.deepEqual(state.rows().filter((row) => row.retired).map((row) => row.request), [request]);

  // One left on show, never asked of a contact, counts once the next is
  // made: the oldest then goes, and only it.
  const shown = harness(fullHistory());
  const first = await shown.actions().create(1, "");
  const second = await shown.actions().create(2, "");
  assert.deepEqual(shown.rows().map((row) => row.request), [second.request, first.request, ...fullHistory().slice(0, 49).map((row) => row.request)]);

  // The app-data merge and the faucet history trim by the same rule, so
  // neither drops what Request's own write keeps.
  assert.deepEqual(keepRequestHistory(state.rows()), state.rows());
  assert.deepEqual(keepRequestHistory(shown.rows()), shown.rows());
});
