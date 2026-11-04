// The courier contact formats alone (client/src/courier-inbox.js): contact
// links, the Telegram wallet's link for them, inbox and link mailboxes.
import assert from "node:assert/strict";
import { test } from "node:test";
import { contactLink, inboxMailbox, linkFromStart, linkMailbox, newSecret, openIntro, readContactLink, sealIntro, telegramLink } from "../client/src/courier-inbox.js";

const KEY = "ab".repeat(32);

test("a contact link reads back, name, courier and bot included", () => {
  const secret = newSecret();
  const link = contactLink("https://wallet.test/app/#old", { secret, key: KEY, name: "Mo.ssy Ü", courier: "https://c.test/courier/", bot: "test_wallet_bot" });
  assert.ok(link.startsWith("https://wallet.test/app/#contact="));
  assert.deepEqual(readContactLink(link), { secret, key: KEY, name: "Mo.ssy Ü", courier: "https://c.test/courier", bot: "test_wallet_bot" });
  assert.equal(readContactLink("https://wallet.test/#contact=short.key"), null);
  assert.equal(readContactLink(contactLink("https://w.test/", { secret, key: KEY, name: "" })).bot, null, "no bot, no Telegram link");
});

test("Telegram opens a contact link through its start parameter, the courier left out", () => {
  const secret = newSecret();
  const read = readContactLink(contactLink("https://w.test/", { secret, key: KEY, name: "Mossy", courier: "https://c.test", bot: "test_wallet_bot" }));
  const url = new URL(telegramLink(read));
  assert.equal(url.origin + url.pathname, "https://t.me/test_wallet_bot");
  const start = url.searchParams.get("startapp");
  assert.match(start, /^[A-Za-z0-9_-]{1,512}$/, "Telegram's startapp alphabet and length");
  assert.deepEqual(readContactLink(linkFromStart(start)), { secret, key: KEY, name: "Mossy", courier: null, bot: null });
  assert.equal(linkFromStart("i101_x_y"), null, "a bot invite is not a contact link");
  assert.equal(telegramLink({ ...read, bot: null }), null);
});

test("mailboxes: an hour of an inbox, a link's, and the link's seal", async () => {
  const secret = newSecret();
  assert.match(await inboxMailbox(secret, 7), /^[0-9a-f]{64}$/);
  assert.notEqual(await inboxMailbox(secret, 7), await inboxMailbox(secret, 8), "one mailbox an hour");
  assert.notEqual(await linkMailbox(secret), await inboxMailbox(secret, 7));
  assert.deepEqual(await openIntro(secret, await sealIntro(secret, { v: 1, a: "b" })), { v: 1, a: "b" });
  await assert.rejects(openIntro(newSecret(), await sealIntro(secret, { v: 1 })));
});
