import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { build } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { formatIssue, reportText } from "../client/src/report-format.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
const tick = () => new Promise((resolve) => setImmediate(resolve));
// Long enough for a draft's reference (an asynchronous digest) to be derived.
const settle = () => new Promise((resolve) => setTimeout(resolve, 10));
// A submission's reference, derived independently of report-format.js.
const refOf = (id) => createHash("sha256").update(`shielded-csv report reference\n${id}`).digest("base64url").slice(0, 22);

// The real report page and formatter; the interior controls, the shell's ×,
// the captcha's workers and the browser history are stood in for.
const copied = [];
const solves = [];
globalThis.__reportTest = { copied, solves };
const stubs = {
  name: "stubs",
  setup(build) {
    build.onResolve({ filter: /(press-depth|copy-button|shell\.jsx|captcha\.js|screen-history\.js)$/ }, (args) => ({ path: args.path, namespace: "stub" }));
    build.onLoad({ filter: /.*/, namespace: "stub" }, (args) => ({
      loader: "js",
      contents: args.path.includes("press-depth") ? `const React = require("react"); exports.PressDepth = ({ children, onClick, disabled, ...props }) => React.createElement("button", { onClick, disabled, "aria-label": props["aria-label"] }, children);`
        : args.path.includes("copy-button") ? `exports.useCopyToClipboard = () => ({ status: "idle", copy: async (text) => { globalThis.__reportTest.copied.push(text); return true; } });`
        : args.path.includes("shell") ? `const React = require("react"); exports.FlatClose = ({ label, onClick }) => React.createElement("button", { "aria-label": label, onClick });`
        : args.path.includes("captcha") ? `exports.solve = async (challenge) => { globalThis.__reportTest.solves.push(challenge); return { challenge, solution: { number: 1 } }; };`
        : `exports.useBackSteps = () => {};`,
    }));
  },
};
const code = (await build({
  entryPoints: [fileURLToPath(new URL("../client/src/report.jsx", import.meta.url))], bundle: true, write: false, format: "cjs",
  jsx: "automatic", external: ["react", "react-dom", "react/jsx-runtime"], plugins: [stubs],
})).outputFiles[0].text;
// The module as a page with `network` (its network.json) loads it.
function load(network) {
  document.getElementById("network")?.remove();
  if (network) {
    const script = document.createElement("script");
    script.id = "network"; script.type = "application/json"; script.textContent = JSON.stringify(network);
    document.head.append(script);
  }
  const module = { exports: {} };
  new Function("require", "module", "exports", code)(require, module, module.exports);
  return module.exports;
}
const NETWORK = { report: "https://wallet.test/report", network: "staging", build: "65d3149" };
let { ReportPage, ReportScreen, REPORT } = load(NETWORK);

// The site's answer while the app server restarts (maintenance.js).
const RESTART_HEADERS = { "X-Maintenance": "restart", "Retry-After": "60" };
const RESTART_BODY = { maintenance: "restart", retry_after: 60 };

// The server: `GET /report` says whether reports are taken (`enabled`; the
// string "offline" fails the request) and whether a contact is kept;
// challenges and reports answer as `answers` says, one per POST /report
// ("offline": the request fails; `{ raw }`: a body that is not JSON).
// Each call loads the module afresh, as a new page load would, since the
// status is asked once a load.
// `challenge` may be changed meanwhile.
function server({ enabled = true, contact = true, answers = [{ status: 200, body: { issue: 41, contact: "saved" } }], challenge = { status: 200 } } = {}) {
  const posts = [];
  let challenges = 0;
  ({ ReportPage, ReportScreen } = load(NETWORK));
  globalThis.fetch = async (url, init = {}) => {
    if (url === "https://wallet.test/report" && !init.method) {
      if (enabled === "offline") throw new TypeError("Failed to fetch");
      return new Response(JSON.stringify({ enabled, contact }));
    }
    if (url === "https://wallet.test/report/challenge") {
      challenges++;
      if (challenge.status === "offline") throw new TypeError("Failed to fetch");
      if (challenge.status === "restarting") return new Response(JSON.stringify(RESTART_BODY), { status: 503, headers: RESTART_HEADERS });
      if (challenge.status !== 200) return new Response(JSON.stringify({ error: "busy" }), { status: challenge.status, headers: { "Retry-After": "600" } });
      return new Response(JSON.stringify({ challenge: { parameters: { nonce: `n${challenges}` } } }));
    }
    assert.equal(url, "https://wallet.test/report");
    posts.push(JSON.parse(init.body));
    const answer = answers[Math.min(posts.length - 1, answers.length - 1)];
    if (answer === "offline") throw new TypeError("Failed to fetch");
    if (answer.raw !== undefined) return new Response(answer.raw, { status: answer.status });
    return new Response(JSON.stringify(answer.body), { status: answer.status, headers: answer.headers ?? {} });
  };
  return { posts, challenges: () => challenges };
}

async function page(element) {
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  await act(async () => { root.render(element); await tick(); });
  const button = (text) => [...host.querySelectorAll("button")].find((b) => b.textContent === text || b.getAttribute("aria-label") === text);
  return {
    host, button,
    field: (label) => host.querySelector(`[aria-label="${label}"]`),
    text: () => host.textContent,
    async click(text) { const b = button(text); assert.ok(b, `button ${text}`); await act(async () => { b.click(); await tick(); await tick(); }); },
    async fill(label, value) {
      const input = host.querySelector(`[aria-label="${label}"]`); assert.ok(input, `field ${label}`);
      await act(async () => {
        Object.getOwnPropertyDescriptor(input.tagName === "TEXTAREA" ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await settle();
      });
    },
    async close() { await act(async () => root.unmount()); host.remove(); },
  };
}

const draft = async (app, { contact = "me@example.org" } = {}) => {
  await app.fill("What happened?", "It stayed pending @someone");
  await app.fill("Steps to make it happen again", "1. Open Send");
  if (contact) await app.fill("Contact (email, X or Nostr)", contact);
};
const expected = (screen) => {
  const context = { build: "65d3149", network: "staging", screen, user_agent: navigator.userAgent, language: navigator.language };
  return { what: "It stayed pending @someone", steps: "1. Open Send", context };
};

test("report page: no REPORT, no entry: without `report` in network.json the module says so", () => {
  assert.equal(REPORT, "https://wallet.test/report");
  assert.equal(load({ network: "staging" }).REPORT, null);
  assert.equal(load(null).REPORT, null);
  load(NETWORK);
});

test("report page: Review waits for What happened, and the contact field waits for the server", async () => {
  server({ contact: false });
  const hidden = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    assert.match(hidden.text(), /The repository will become public/);
    assert.equal(hidden.field("Contact (email, X or Nostr)"), null, "no contact field where none is kept");
    assert.equal(hidden.button("Review").disabled, true);
    await hidden.fill("What happened?", "   ");
    assert.equal(hidden.button("Review").disabled, true, "blank is not text");
    await hidden.fill("What happened?", "Broke");
    assert.equal(hidden.button("Review").disabled, false);
    assert.equal(hidden.field("What happened?").maxLength, 2000);
  } finally { await hidden.close(); }
  server({ contact: true });
  const shown = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    assert.ok(shown.field("Contact (email, X or Nostr)"));
    assert.equal(shown.field("Contact (email, X or Nostr)").maxLength, 200);
    assert.match(shown.text(), /Not published\. Only the maintainers can see it\./);
  } finally { await shown.close(); }
});

test("report page: Review shows what is published and what is kept private, then sends and thanks", async () => {
  const net = server();
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    const published = app.host.querySelector('[aria-label="Published on GitHub"]');
    const [title, body] = ["title", "body"].map((part) => published.querySelector(`[data-report-${part}]`).textContent);
    assert.ok(!published.textContent.includes("me@example.org"));
    assert.equal(app.host.querySelector('[aria-label="Kept private"] [data-report-contact]').textContent, "me@example.org");
    await app.click("Send report");
    assert.equal(net.posts.length, 1);
    const { id } = net.posts[0].report;
    const issue = formatIssue({ ...expected("send"), ref: refOf(id) });
    assert.equal(title, issue.title);
    assert.equal(body, issue.body, "the preview is the issue, the reference the server derives from the sent id included");
    assert.match(body, new RegExp(`\\| Reference \\| \`${refOf(id)}\` \\|`));
    assert.ok(!app.host.textContent.includes(id) && !published.textContent.includes(id), "the id is never shown");
    assert.match(net.posts[0].report.id, /^[A-Za-z0-9_-]{22}$/, "128 random bits, base64url");
    assert.deepEqual(net.posts[0].report, { ...expected("send"), contact: "me@example.org", id: net.posts[0].report.id });
    assert.deepEqual(net.posts[0].challenge, { parameters: { nonce: "n1" } });
    assert.match(app.text(), /Thanks, report #41 sent\./);
    assert.match(app.text(), /We may follow up at the contact you gave\./);
  } finally { await app.close(); }
});

test("report page: with no contact, Kept private says Nothing and Done says to note the number", async () => {
  server({ answers: [{ status: 200, body: { issue: 41, contact: "none" } }] });
  const app = await page(React.createElement(ReportPage, { screen: "login" }));
  try {
    await draft(app, { contact: "" });
    await app.click("Review");
    assert.equal(app.host.querySelector("[data-report-contact]").textContent, "Nothing");
    await app.click("Send report");
    assert.match(app.text(), /Note the number #41 if you want to ask about it later\./);
  } finally { await app.close(); }
});

// Each failure keeps the draft: Edit brings back the form as it was.
async function keepsDraft(app) {
  await app.click("Edit");
  assert.equal(app.field("What happened?").value, "It stayed pending @someone");
  assert.equal(app.field("Steps to make it happen again").value, "1. Open Send");
  assert.equal(app.field("Contact (email, X or Nostr)").value, "me@example.org");
}

const UNKNOWN = { status: 503, body: { error: "unknown" } };
const unknownText = /We couldn't confirm whether your report was filed\. Check status to look again, or copy it to send another way\./;
const noRecord = /The server has no record of this report\. Send report files it again, under a new reference; check the issue tracker first if you can\./;

test("report page: a challenge that cannot be fetched is a network error: Try again, and the draft kept", async () => {
  const challenge = { status: "offline" };
  const net = server({ answers: [{ status: 200, body: { issue: 7 } }], challenge });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    assert.match(app.text(), /Couldn't reach the server\. Check your connection and try again\./);
    assert.equal(net.posts.length, 0, "nothing was posted");
    assert.equal(app.button("Check status"), undefined);
    challenge.status = 200;
    await app.click("Try again");
    assert.match(app.text(), /Thanks, report #7 sent\./);
    assert.equal(net.posts.length, 1);
    assert.deepEqual(net.posts[0].challenge, { parameters: { nonce: "n2" } });
  } finally { await app.close(); }
  server({ challenge: { status: "offline" } });
  const again = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(again);
    await again.click("Review");
    await again.click("Send report");
    await keepsDraft(again);
  } finally { await again.close(); }
});

test("report page: the site's restart answer says back in a minute: Try again before a proofed post, Check status after one", async () => {
  const challenge = { status: "restarting" };
  const net = server({ answers: [{ status: 503, body: RESTART_BODY, headers: RESTART_HEADERS }, { status: 200, body: { issue: 8 } }], challenge });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    assert.match(app.text(), /The service is restarting\. Back in a minute\./);
    assert.equal(net.posts.length, 0, "nothing was posted");
    challenge.status = 200;
    // A proofed post the site answered for may still have been filed: it
    // is unconfirmed, as any lost answer.
    await app.click("Try again");
    assert.equal(net.posts.length, 1);
    assert.ok(app.button("Check status"));
    assert.equal(app.button("Send report"), undefined);
    await app.click("Check status");
    assert.match(app.text(), /Thanks, report #8 sent\./);
  } finally { await app.close(); }
});

test("report page: a send whose answer is lost is unconfirmed: Check status and Copy report, never a second send", async () => {
  for (const lostAnswer of ["offline", { status: 502, raw: "<html>Bad Gateway</html>" }]) {
    const challenge = { status: 200 };
    const net = server({ answers: [lostAnswer, { status: 200, body: { issue: 23, contact: "saved" } }], challenge });
    const app = await page(React.createElement(ReportPage, { screen: "send" }));
    try {
      await draft(app);
      await app.click("Review");
      await app.click("Send report");
      assert.match(app.text(), unknownText, JSON.stringify(lostAnswer));
      assert.ok(app.button("Check status"));
      assert.ok(app.button("Copy report"));
      assert.equal(app.button("Send report"), undefined);
      assert.equal(app.button("Try again"), undefined);
      challenge.status = 429;
      await app.click("Check status");
      assert.match(app.text(), /Thanks, report #23 sent\./);
      assert.equal(net.challenges(), 1, "no challenge fetched by Check status");
      assert.deepEqual(Object.keys(net.posts[1]), ["report"], "posted without proof");
      assert.equal(net.posts[1].report.id, net.posts[0].report.id);
    } finally { await app.close(); }
  }
});

test("report page: after a proofed send, an answer the server does not give is unconfirmed: Check status, never a second send", async () => {
  for (const odd of [{ status: 200, body: {} }, { status: 502, body: { error: "bad gateway" } }, { status: 500, raw: "Internal Server Error" },
    { status: 500, body: { error: "unavailable" } }, { status: 503, body: { error: "overloaded" } }, { status: 400, raw: "Bad Request" }]) {
    const net = server({ answers: [odd, { status: 200, body: { issue: 25, contact: "saved" } }] });
    const app = await page(React.createElement(ReportPage, { screen: "send" }));
    try {
      await draft(app);
      await app.click("Review");
      await app.click("Send report");
      const what = JSON.stringify(odd);
      assert.match(app.text(), unknownText, what);
      assert.ok(app.button("Check status"), what);
      assert.ok(app.button("Copy report"), what);
      assert.equal(app.button("Send report"), undefined, what);
      assert.equal(app.button("Try again"), undefined, what);
      // Edit and back, unchanged: still Check status.
      await keepsDraft(app);
      await app.click("Review");
      assert.ok(app.button("Check status"), what);
      assert.equal(app.button("Send report"), undefined, what);
      await app.click("Check status");
      assert.match(app.text(), /Thanks, report #25 sent\./, what);
      assert.equal(net.challenges(), 1, "no challenge fetched by Check status");
      assert.equal(net.posts[1].report.id, net.posts[0].report.id);
    } finally { await app.close(); }
  }
});

test("report page: Send report after no record files under a new id and reference; Check status then asks after it", async () => {
  const net = server({ answers: [UNKNOWN, { status: 400, body: { error: "challenge" } }, "offline", { status: 200, body: { issue: 26, contact: "saved" } }] });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    const reference = (id) => new RegExp(`\\| Reference \\| \`${refOf(id)}\` \\|`);
    const firstBody = app.host.querySelector("[data-report-body]").textContent;
    await app.click("Send report");
    const first = net.posts[0].report.id;
    assert.match(firstBody, reference(first));
    await app.click("Check status");
    assert.match(app.text(), noRecord);
    await act(settle);
    const renewedBody = app.host.querySelector("[data-report-body]").textContent;
    assert.ok(!reference(first).test(renewedBody), "the preview no longer carries the forgotten reference");
    // The forgotten reference stays on show, to look for in the tracker, with
    // a Copy of its own; Copy report copies the preview, under the new one.
    const earlier = [...app.host.querySelectorAll("[data-report-earlier]")];
    assert.equal(earlier.length, 1);
    assert.equal(earlier[0].querySelector("p").textContent, `Earlier reference: ${refOf(first)}`);
    assert.ok(!app.text().includes(first), "the forgotten id is never shown");
    copied.length = 0;
    await app.click(`Copy earlier reference ${refOf(first)}`);
    assert.deepEqual(copied, [refOf(first)], "exactly the earlier reference");
    assert.ok(app.button("Copy report") && !app.button("Copy report").disabled);
    await app.click("Copy report");
    assert.equal(copied.length, 2);
    assert.ok(!copied[1].includes(refOf(first)), "Copy report carries the new reference, not the earlier one");
    assert.ok(copied.every((text) => !text.includes(first)), "the forgotten id is never copied");
    assert.ok(app.button("Send report") && !app.button("Send report").disabled);
    await app.click("Send report");
    const second = net.posts[2].report.id;
    assert.equal(copied[1], reportText({ ...expected("send"), ref: refOf(second) }), "Copy report copied what Send report published");
    assert.ok(!copied[1].includes(second), "nor the new id");
    // Still unconfirmed: the earlier reference stays until a send files.
    assert.match(app.host.querySelector("[data-report-earlier]").textContent, new RegExp(refOf(first)));
    assert.notEqual(second, first, "a new id");
    assert.notEqual(refOf(second), refOf(first));
    assert.match(renewedBody, reference(second), "the review showed the new reference before it was sent");
    assert.deepEqual(net.posts[2].challenge, { parameters: { nonce: "n2" } }, "with a fresh challenge");
    // Its answer lost: Check status asks after the new id, never the forgotten one.
    assert.match(app.text(), unknownText);
    assert.equal(app.button("Send report"), undefined);
    await app.click("Check status");
    assert.deepEqual(Object.keys(net.posts[3]), ["report"]);
    assert.equal(net.posts[3].report.id, second);
    assert.match(app.text(), /Thanks, report #26 sent\./);
    assert.ok(net.posts.every((p, i) => i < 2 ? p.report.id === first : p.report.id === second));
  } finally { await app.close(); }
});

test("report page: the earlier reference goes when the text changes, and is never the id", async () => {
  const net = server({ answers: [UNKNOWN, { status: 400, body: { error: "challenge" } }] });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    await app.click("Check status");
    await act(settle);
    assert.equal(app.host.querySelectorAll("[data-report-earlier]").length, 1);
    // Edit and back, unchanged: still shown.
    await keepsDraft(app);
    await app.click("Review");
    assert.equal(app.host.querySelectorAll("[data-report-earlier]").length, 1);
    assert.ok(!app.text().includes(net.posts[0].report.id));
    // Another text is another report: gone.
    await app.click("Edit");
    await app.fill("Steps to make it happen again", "1. Open Receive");
    await app.click("Review");
    assert.equal(app.host.querySelectorAll("[data-report-earlier]").length, 0);
  } finally { await app.close(); }
});

test("report page: Check status after a restart says there is no record; only then Send report files it once, with a new challenge", async () => {
  const net = server({ answers: ["offline", { status: 400, body: { error: "challenge" } }, { status: 200, body: { issue: 24, contact: "saved" } }] });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    await app.click("Check status");
    assert.match(app.text(), noRecord);
    assert.equal(net.challenges(), 1, "Check status fetched no challenge");
    assert.equal(net.posts.length, 2);
    assert.equal(app.button("Check status"), undefined);
    await act(settle); // the renewed id's reference
    await app.click("Send report");
    assert.match(app.text(), /Thanks, report #24 sent\./);
    assert.equal(net.posts.length, 3, "filed once");
    assert.deepEqual(net.posts[2].challenge, { parameters: { nonce: "n2" } }, "with a fresh challenge, solved");
    assert.equal(net.posts[1].report.id, net.posts[0].report.id, "Check status asked after the sent id");
    assert.notEqual(net.posts[2].report.id, net.posts[0].report.id, "the resend is a new submission, under a new id");
  } finally { await app.close(); }
  // Any other answer to Check status is shown as it would be, still unconfirmed.
  const limited = server({ answers: ["offline", { status: 429, body: { error: "rate_limited" }, headers: { "Retry-After": "120" } }] });
  const again = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(again);
    await again.click("Review");
    await again.click("Send report");
    await again.click("Check status");
    assert.match(again.text(), /Try again in 2 minutes\./);
    assert.ok(again.button("Check status"));
    assert.equal(again.button("Send report"), undefined);
    assert.equal(limited.challenges(), 1);
  } finally { await again.close(); }
});

test("report page: rate limited says how many minutes, and keeps the draft", async () => {
  server({ answers: [{ status: 429, body: { error: "rate_limited" }, headers: { "Retry-After": "1500" } }] });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    assert.match(app.text(), /Too many reports from your network\. Try again in 25 minutes\./);
    assert.equal(app.button("Send report"), undefined);
    await keepsDraft(app);
  } finally { await app.close(); }
});

test("report page: 413 and 400 invalid say something is wrong, and keep the draft", async () => {
  for (const answer of [{ status: 413, body: { error: "too_large" } }, { status: 400, body: { error: "invalid" } }]) {
    server({ answers: [answer] });
    const app = await page(React.createElement(ReportPage, { screen: "send" }));
    try {
      await draft(app);
      await app.click("Review");
      await app.click("Send report");
      assert.match(app.text(), /Something's wrong with this report\./);
      await keepsDraft(app);
    } finally { await app.close(); }
  }
});

test("report page: a refused challenge is retried once with a new one, then reads as unavailable", async () => {
  const once = server({ answers: [{ status: 400, body: { error: "challenge" } }, { status: 200, body: { issue: 9 } }] });
  let app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    assert.match(app.text(), /Thanks, report #9 sent\./);
    assert.equal(once.challenges(), 2, "a second challenge, solved without a tap");
    assert.deepEqual(once.posts[1].challenge, { parameters: { nonce: "n2" } });
    assert.equal(once.posts[1].report.id, once.posts[0].report.id, "the retry is the same submission");
  } finally { await app.close(); }
  const twice = server({ answers: [{ status: 400, body: { error: "challenge" } }] });
  app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    assert.equal(twice.posts.length, 2, "retried once only");
    assert.match(app.text(), /Reports aren't being accepted right now\./);
    assert.ok(app.button("Copy report"));
  } finally { await app.close(); }
});

test("report page: unavailable offers Copy report, which copies the public text only, and keeps the draft", async () => {
  // The server's own refusals: reports off, a cap, GitHub refused; and 415.
  for (const refusal of [{ status: 503, body: { error: "unavailable" } }, { status: 415, body: {} }]) {
    const net = server({ answers: [refusal] });
    const app = await page(React.createElement(ReportPage, { screen: "send" }));
    try {
      await draft(app);
      await app.click("Review");
      await app.click("Send report");
      assert.match(app.text(), /Reports aren't being accepted right now\./);
      assert.equal(app.button("Check status"), undefined, "nothing was filed: nothing to check");
      copied.length = 0;
      await app.click("Copy report");
      assert.equal(copied.length, 1);
      assert.equal(copied[0], reportText({ ...expected("send"), ref: refOf(net.posts[0].report.id) }), "the issue's text, its Reference included");
      assert.ok(!copied[0].includes("me@example.org"), "the contact is never copied");
      assert.ok(!copied[0].includes(net.posts[0].report.id), "nor the id");
      await keepsDraft(app);
    } finally { await app.close(); }
  }
  // A server that hands out no challenge reads the same way.
  server({ challenge: { status: 503 } });
  const none = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(none);
    await none.click("Review");
    await none.click("Send report");
    assert.match(none.text(), /Reports aren't being accepted right now\./);
  } finally { await none.close(); }
});

test("report page: an unknown outcome says so and offers Check status and Copy report, not Send", async () => {
  const net = server({ answers: [UNKNOWN] });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    assert.match(app.text(), unknownText);
    assert.ok(app.button("Check status"));
    assert.ok(app.button("Copy report"));
    assert.equal(app.button("Send report"), undefined);
    assert.equal(app.button("Try again"), undefined);
    copied.length = 0;
    await app.click("Copy report");
    assert.equal(copied[0], reportText({ ...expected("send"), ref: refOf(net.posts[0].report.id) }));
    assert.ok(!copied[0].includes(net.posts[0].report.id), "the id is never copied");
    // Edit and back, unchanged: still Check status.
    await keepsDraft(app);
    await app.click("Review");
    assert.ok(app.button("Check status"));
    assert.equal(app.button("Send report"), undefined);
    // A changed draft is a new submission: Send again.
    await app.click("Edit");
    await app.fill("Steps to make it happen again", "1. Open Receive");
    await app.click("Review");
    assert.equal(app.button("Check status"), undefined);
    assert.ok(app.button("Send report"));
  } finally { await app.close(); }
});

test("report page: Check status recovers the receipt without asking for a challenge", async () => {
  const challenge = { status: 200 };
  const net = server({ answers: [UNKNOWN, UNKNOWN, { status: 200, body: { issue: 33, contact: "saved" } }], challenge });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    challenge.status = 429;
    await app.click("Check status");
    assert.match(app.text(), unknownText, "still unknown: the message stays");
    assert.ok(app.button("Check status"));
    assert.ok(app.button("Copy report"));
    await app.click("Check status");
    assert.match(app.text(), /Thanks, report #33 sent\./);
    assert.equal(net.challenges(), 1, "only the first send's");
    assert.deepEqual(net.posts.slice(1).map((p) => Object.keys(p)), [["report"], ["report"]], "posted without proof");
    assert.equal(new Set(net.posts.map((p) => p.report.id)).size, 1);
  } finally { await app.close(); }
});

test("report page: Check status on a report the server no longer knows says so and offers Send report", async () => {
  const net = server({ answers: [UNKNOWN, { status: 400, body: { error: "challenge" } }, { status: 200, body: { issue: 34, contact: "saved" } }] });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    await app.click("Check status");
    assert.match(app.text(), noRecord);
    assert.equal(net.challenges(), 1, "no challenge fetched by Check status");
    assert.equal(net.posts.length, 2);
    assert.equal(app.button("Check status"), undefined);
    await act(settle); // the renewed id's reference
    await app.click("Send report");
    assert.match(app.text(), /Thanks, report #34 sent\./);
  } finally { await app.close(); }
  // A network error during Check status offers Check status again, never a send.
  server({ answers: [UNKNOWN, "offline", { status: 200, body: { issue: 35 } }] });
  const flaky = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(flaky);
    await flaky.click("Review");
    await flaky.click("Send report");
    await flaky.click("Check status");
    assert.match(flaky.text(), /Couldn't reach the server/);
    assert.equal(flaky.button("Try again"), undefined);
    await flaky.click("Check status");
    assert.match(flaky.text(), /Thanks, report #35 sent\./);
  } finally { await flaky.close(); }
});

test("report page: full screen, × and Escape go back to what is under it", async () => {
  server();
  let closed = 0;
  const app = await page(React.createElement(ReportScreen, { screen: "login", onClose: () => closed++ }));
  try {
    assert.ok(app.host.querySelector('[role="dialog"][aria-label="Report an issue"]'));
    await app.click("Close report an issue");
    assert.equal(closed, 1);
    await act(async () => { window.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape" })); await tick(); });
    assert.equal(closed, 2);
    await draft(app);
    await app.click("Review");
    assert.match(app.host.querySelector("[data-report-body]").textContent, /\| Screen \| login \|/);
  } finally { await app.close(); }
});

test("report page: an edited draft is a new submission; Edit alone is not", async () => {
  const net = server({ answers: ["offline", UNKNOWN, { status: 200, body: { issue: 50 } }] });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    await app.click("Edit");
    await app.click("Review");
    await app.click("Check status");
    assert.equal(net.posts[1].report.id, net.posts[0].report.id, "unchanged text, same id, still unconfirmed");
    await app.click("Edit");
    await app.fill("Contact (email, X or Nostr)", "other@example.org");
    await app.click("Review");
    assert.equal(app.button("Check status"), undefined);
    await app.click("Send report");
    assert.notEqual(net.posts[2].report.id, net.posts[1].report.id, "changed text, new id");
    assert.match(app.text(), /Thanks, report #50 sent\./);
  } finally { await app.close(); }
});

test("report page: Review waits for the draft's reference, and shows the one derived from the id it sends", async () => {
  const net = server();
  const subtle = globalThis.crypto.subtle;
  let hold = true;
  const waiting = [];
  subtle.digest = (...args) => hold ? new Promise((resolve) => waiting.push(() => resolve(Object.getPrototypeOf(subtle).digest.apply(subtle, args))))
    : Object.getPrototypeOf(subtle).digest.apply(subtle, args);
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app, { contact: "" });
    assert.equal(app.button("Review").disabled, true, "no reference yet: no review");
    hold = false;
    await act(async () => { for (const release of waiting.splice(0)) release(); await settle(); });
    assert.equal(app.button("Review").disabled, false);
    await app.click("Review");
    const body = app.host.querySelector("[data-report-body]").textContent;
    await app.click("Send report");
    const { id } = net.posts[0].report;
    assert.ok(!("ref" in net.posts[0].report), "the client never sends a reference");
    assert.equal(body, formatIssue({ ...expected("send"), ref: refOf(id) }).body, "the reference node:crypto derives from the sent id");
    assert.ok(!body.includes(id));
    assert.match(app.text(), /Thanks, report #41 sent\./);
  } finally { delete subtle.digest; await app.close(); }
});

test("report page: a contact the server couldn't keep is said so on Done, with the number", async () => {
  server({ answers: [{ status: 200, body: { issue: 12, contact: "failed" } }] });
  const app = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(app);
    await app.click("Review");
    await app.click("Send report");
    assert.match(app.text(), /Report #12 was filed, but your contact couldn't be kept\. Note the number #12 if you want to ask about it later\./);
    assert.ok(!app.text().includes("We may follow up"));
  } finally { await app.close(); }
  server({ answers: [{ status: 200, body: { issue: 13, contact: "saved" } }] });
  const saved = await page(React.createElement(ReportPage, { screen: "send" }));
  try {
    await draft(saved);
    await saved.click("Review");
    await saved.click("Send report");
    assert.match(saved.text(), /We may follow up at the contact you gave\./);
  } finally { await saved.close(); }
  // A contact given but not kept (`none`, or no word of it) promises nothing.
  for (const body of [{ issue: 14, contact: "none" }, { issue: 14 }]) {
    server({ answers: [{ status: 200, body }] });
    const dropped = await page(React.createElement(ReportPage, { screen: "send" }));
    try {
      await draft(dropped);
      await dropped.click("Review");
      await dropped.click("Send report");
      assert.match(dropped.text(), /Report #14 was filed, but your contact couldn't be kept\. Note the number #14/);
      assert.ok(!dropped.text().includes("We may follow up"));
    } finally { await dropped.close(); }
  }
});

test("report page: reports off, or the status unreadable, say so in place of the form, with ×", async () => {
  for (const enabled of [false, "offline"]) {
    const net = server({ enabled });
    let closed = 0;
    const app = await page(React.createElement(ReportScreen, { screen: "login", onClose: () => closed++ }));
    try {
      assert.match(app.text(), /Reports aren't being accepted right now\./);
      assert.equal(app.field("What happened?"), null, "no form");
      assert.equal(app.button("Review"), undefined);
      await app.click("Close report an issue");
      assert.equal(closed, 1);
      assert.equal(net.posts.length, 0);
    } finally { await app.close(); }
  }
});

test("report page: the status is asked once a page load and shared", async () => {
  server();
  let asked = 0;
  const fetch = globalThis.fetch;
  globalThis.fetch = (url, init = {}) => { if (!init.method) asked++; return fetch(url, init); };
  const { useReportStatus } = load(NETWORK);
  const seen = [];
  const Probe = () => { seen.push(useReportStatus()); return null; };
  const app = await page(React.createElement(React.Fragment, null, React.createElement(Probe), React.createElement(Probe)));
  try {
    assert.equal(asked, 1);
    assert.deepEqual(seen.slice(0, 2), [null, null], "null until answered");
    assert.deepEqual(seen.at(-1), { enabled: true, contact: true });
  } finally { await app.close(); }
  globalThis.fetch = async () => { throw new TypeError("Failed to fetch"); };
  const failed = load(NETWORK);
  const last = [];
  const Failed = () => { last.push(failed.useReportStatus()); return null; };
  const off = await page(React.createElement(Failed));
  try { assert.deepEqual(last.at(-1), { enabled: false, contact: false }, "a failed fetch reads as off"); } finally { await off.close(); }
});
