// A fake wallet bot for the dev shim: answers the mini-app's RPC
// (xdc/client-wallet-xdc.js) from a canned wallet, in the browser, through the
// shim's window.webxdc. Balance 100, two history rows, a pool of three
// any-amount requests; a payment is Pending for a few seconds, then
// Completed, with the balance and a push to match.
import { encodeRequest, parseRequest } from "../bech32m.mjs";

const HRP = "rscsv";
const REPLY = "https://i.delta.chat/#fake-bot-invite";
const REPLY_PAYER = "https://i.delta.chat/#payer-bot-invite";

function randomAddress() {
  return crypto.getRandomValues(new Uint8Array(32));
}

export function makeBot(send) {
  const minutes = (n) => new Date(Date.now() - n * 60000).toISOString();
  const state = {
    balance: 100,
    history: [
      {
        id: "2",
        direction: "OUTGOING",
        amount: 7,
        status: "COMPLETED",
        courier: REPLY_PAYER,
        counterparty: "aa".repeat(32),
        nullifier: "bb".repeat(32),
        type: "TRANSFER",
        created: minutes(12),
        memo: null,
        recipient: null,
      },
      {
        id: "1",
        direction: "INCOMING",
        amount: 7,
        status: "COMPLETED",
        courier: REPLY,
        counterparty: "cc".repeat(32),
        nullifier: null,
        type: "TRANSFER",
        created: minutes(40),
        memo: "Lunch",
        recipient: null,
      },
    ],
    pool: [],
    nextId: 3,
    contacts: [
      { id: "c-alice", name: "Alice" },
      { id: "c-carol", name: "Carol" },
    ],
    inbox: [],
  };
  const issue = ({ amount = null, memo = null } = {}) => encodeRequest(HRP, { address: randomAddress(), amount, memo, reply: REPLY });
  const topUp = () => {
    while (state.pool.length < 3) state.pool.push(issue());
  };
  topUp();
  // Bob asked for 3 before the app opened.
  state.inbox.push({ id: "r-1", from: "Bob", amount: 3, memo: "Lunch", request: issue({ amount: 3, memo: "Lunch" }) });

  const push = () =>
    send({ push: { balance: state.balance, history: state.history, pool: state.pool, contacts: state.contacts, inbox: state.inbox, invite: REPLY } });
  const event = (e) => send({ event: e });

  const calls = {
    topUp() {
      topUp();
      push();
      return null;
    },
    createRequest(amount, memo) {
      return issue({ amount, memo });
    },
    createLightningInvoice(amount) {
      return issue({ amount });
    },
    parseRequest(request) {
      return parseRequest(request, HRP);
    },
    payLightningInvoice({ invoice, amount_sats }) {
      const to = parseRequest(invoice, HRP);
      if (state.history.some((t) => t.direction === "OUTGOING" && t.status === "PENDING")) throw new Error("the last payment is not in the ledger yet");
      if (amount_sats > state.balance) throw new Error("insufficient balance");
      const id = String(state.nextId++);
      state.balance -= amount_sats;
      state.history.unshift({
        id,
        direction: "OUTGOING",
        amount: amount_sats,
        status: "PENDING",
        courier: to.reply ?? REPLY_PAYER,
        counterparty: to.address,
        nullifier: null,
        type: "TRANSFER",
        created: new Date().toISOString(),
        memo: null,
        recipient: null,
      });
      state.pool = state.pool.filter((r) => parseRequest(r, HRP).address !== to.address);
      state.inbox = state.inbox.filter((e) => e.request !== invoice);
      setTimeout(() => {
        const row = state.history.find((t) => t.id === id);
        row.status = "COMPLETED";
        row.nullifier = "dd".repeat(32);
        push();
        event({ type: "payment_confirmed", transfer_id: id });
      }, 4000);
      setTimeout(push, 0);
      return id;
    },
    payMany(recipients) {
      return recipients.map((r) => calls.payLightningInvoice({ invoice: r.to, amount_sats: r.amount }));
    },
    transferCount() {
      return state.history.filter((t) => t.direction === "OUTGOING").length;
    },
    coinProof(id) {
      return `fake proof of payment ${id}`;
    },
    receive(text) {
      if (!text.startsWith("fake proof")) throw new Error("not a coin proof");
      state.balance += 1;
      setTimeout(push, 0);
      return { amount: 1 };
    },
    importProof(text) {
      return calls.receive(text);
    },
    mint(amount) {
      state.balance += amount;
      setTimeout(push, 0);
      return state.balance;
    },
    address() {
      return "ee".repeat(32);
    },
    // Alice answers after a moment; Carol's wallet never does.
    async payTo(contactId, amount, memo) {
      const contact = state.contacts.find((c) => c.id === contactId);
      if (!contact) throw new Error("no such contact");
      await new Promise((r) => setTimeout(r, 2500));
      if (contact.name === "Carol") throw new Error("Carol's wallet did not answer");
      return calls.payLightningInvoice({ invoice: issue({ amount, memo }), amount_sats: amount });
    },
    requestFrom(contactId, amount, memo) {
      const contact = state.contacts.find((c) => c.id === contactId);
      if (!contact) throw new Error("no such contact");
      console.log(`fake bot: asked ${contact.name} for ${amount ?? "any amount"}${memo ? ` (${memo})` : ""}`);
      return issue({ amount, memo });
    },
    declineRequest(id) {
      state.inbox = state.inbox.filter((e) => e.id !== id);
      setTimeout(push, 0);
      return null;
    },
  };

  return {
    // A payment came in (window.fakeBot.received(n)): a new history row.
    received(amount = 2) {
      state.balance += amount;
      state.history.unshift({ id: String(state.nextId++), direction: "INCOMING", amount, status: "COMPLETED", courier: REPLY, counterparty: "ab".repeat(32), nullifier: null, type: "TRANSFER", created: new Date().toISOString(), memo: null, recipient: null });
      push();
    },
    // Unpair everyone (window.fakeBot.noContacts()), to see Ask with none.
    noContacts() {
      state.contacts = [];
      push();
    },
    // Another bot sent a request (window.fakeBot.incoming()).
    incoming({ amount = 4, memo = "Coffee", from = "Carol" } = {}) {
      state.inbox.push({ id: `r-${state.nextId++}`, from, amount, memo, request: issue({ amount, memo }) });
      push();
    },
    // An update from the app: answer it, as the bot would, a moment later.
    onUpdate(payload) {
      if (!payload || typeof payload.req === "undefined") return;
      const fn = calls[payload.call];
      setTimeout(async () => {
        try {
          if (!fn) throw new Error(`unknown call ${payload.call}`);
          send({ res: payload.req, ok: (await fn(...(payload.args ?? []))) ?? null });
        } catch (e) {
          send({ res: payload.req, err: String(e.message ?? e) });
        }
      }, 150);
    },
    start() {
      setTimeout(push, 300);
    },
  };
}
