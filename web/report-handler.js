// The wallet's Report an issue form (client/src/report.jsx) sends its report
// here, and the server files it as a GitHub issue under a GitHub App's
// installation token, so reporters need no GitHub account. Three routes:
//
// - `GET /report`: `{ enabled, contact }`, whether reports are taken and
//   whether a contact is kept (REPORT_CONTACTS_FILE);
// - `POST /report/challenge`: `{ challenge }`, a proof-of-work challenge
//   under a key of its own;
// - `POST /report`: `{ challenge, solution, report }` → `{ issue, contact }`,
//   or `503 { error: "unknown" }` while it cannot be told whether the
//   report's issue was created (a later send of its id looks again, by the
//   reference derived from it, the only one of the two the issue carries).
//
// Proof of work is a cost, not a gate: a script solves it as the app does.
// What bounds a determined spammer are the caps: per client (an address, or
// an IPv6 /64) so many an hour and a day, and the whole server so many a UTC
// day. Nothing a report says, its contact or the client's address is
// logged; a GitHub failure logs its HTTP status only.
//
// `createReportHandler` takes its boundaries (challenge making and checking,
// the GitHub call, the contacts file, the clock) as dependencies, as
// `createAdmissionHandler` (create-handler.js) does, so tests inject fakes.
import crypto from "node:crypto";
import fs from "node:fs";
import { busy, json } from "./create-handler.js";
import { CONTEXT_PATTERNS, ID_PATTERN, LIMITS, formatIssue, referenceOf, reportRef } from "./client/src/report-format.js";

const HOUR = 3_600_000;
const DAY = 24 * HOUR;
const MAX_BODY = 8192;
// Clients tracked at most; past it, after dropping those with nothing in
// the last day, new clients share one quota.
const MAX_CLIENTS = 100_000;
// Solved nonces kept until their challenge expires. A full store admits no
// more reports rather than forget a nonce that could still be replayed.
const MAX_SOLVED = 10_000;
// Submissions filed, or of unknown outcome, by the draft's id, kept a day,
// at most this many (the oldest dropped first), so a send of the id after a
// lost answer (the form's Check status) gets the issue already filed rather
// than a second one. In memory: a
// restart forgets them, and a send of a forgotten id is a new submission.
const MAX_FILED = 10_000;
// How far before a filing of unknown outcome GitHub's issues are searched
// for it, against clock skew between this host and GitHub.
const FIND_MARGIN = 10 * 60_000;
// Issues listed at most when looking for one: past them, the lookup fails.
const FIND_PAGES = 10;
export { ID_PATTERN };
// A filing whose outcome is unknown: answered `503 { error: "unknown" }`.
const UNKNOWN = "unknown";

const REPORT_KEYS = new Set(["id", "what", "steps", "contact", "context"]);
const BODY_KEYS = new Set(["challenge", "solution", "report"]);
const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const onlyKeys = (value, keys) => Object.keys(value).every((key) => keys.has(key));

// The report in `body`, or null when it breaks the schema: unknown keys,
// a missing or malformed id, a field of the wrong type or past its limit,
// an empty What happened. Context values failing their pattern are
// dropped, not refused.
export function parseReport(body) {
  if (!isObject(body) || !onlyKeys(body, BODY_KEYS)) return null;
  const report = body.report;
  if (!isObject(report) || !onlyKeys(report, REPORT_KEYS)) return null;
  const { id, what, steps = "", contact = "", context = {} } = report;
  if (typeof id !== "string" || !ID_PATTERN.test(id)) return null;
  if (typeof what !== "string" || !what.trim() || what.length > LIMITS.what) return null;
  if (typeof steps !== "string" || steps.length > LIMITS.steps) return null;
  if (typeof contact !== "string" || contact.length > LIMITS.contact) return null;
  if (!isObject(context) || !onlyKeys(context, new Set(Object.keys(CONTEXT_PATTERNS)))) return null;
  const clean = {};
  for (const [key, pattern] of Object.entries(CONTEXT_PATTERNS)) {
    if (typeof context[key] === "string" && pattern.test(context[key])) clean[key] = context[key];
  }
  return { id, what, steps, contact: contact.trim(), context: clean };
}

// A JSON body of at most 8 KiB: `{ body }`, `{ tooLarge }` past it, or
// `{ body: undefined }` when it does not parse.
async function readBody(req) {
  const chunks = [];
  let bytes = 0;
  for await (const chunk of req) {
    bytes += chunk.length;
    if (bytes > MAX_BODY) return { tooLarge: true };
    chunks.push(Buffer.from(chunk));
  }
  try {
    return { body: JSON.parse(Buffer.concat(chunks).toString("utf8")) };
  } catch {
    return { body: undefined };
  }
}

// `enabled`: whether issues can be filed (a GitHub App configured).
// `contacts`: whether a contact is kept. `verify(payload)`: whether
// `{ challenge, solution }` solves an unexpired report challenge (the nonce
// is made single use here). `createChallenge()`: a new report challenge.
// `challengeWait(address, time)`: 0, or the seconds before the client may
// have another challenge. `overloaded()`: whether challenge making is
// backed up. `fileIssue({ title, body, labels })`: the new issue's number;
// throws on failure, with `unknown` set when the issue may have been filed
// all the same. `findIssue(ref, sinceMs)`, optional: the number of an issue
// the app opened since then whose generated Reference row holds `ref`, or
// null when none is listed; throws when GitHub cannot be asked.
// `saveContact({ issue, time, contact })`, once the issue exists. `hourly` and `daily` (per client) must be whole numbers of at
// least 1, `dailyTotal` (the server's) at least 0. `network`: the network this server serves (`main`, `staging`, or
// null), which replaces any the client names in the issue. `clientAddress(req)` and `clientKey(address)`: who is asking, and
// the quota it counts under.
export function createReportHandler({
  enabled,
  network = null,
  contacts = false,
  verify,
  createChallenge,
  challengeWait = () => 0,
  overloaded = () => false,
  fileIssue,
  findIssue = null,
  saveContact = async () => {},
  clientAddress,
  clientKey = (address) => address,
  hourly = 5,
  daily = 20,
  dailyTotal = 100,
  now = Date.now,
}) {
  for (const [name, value, least] of [["hourly", hourly, 1], ["daily", daily, 1], ["dailyTotal", dailyTotal, 0]]) {
    if (!Number.isInteger(value) || value < least) throw new RangeError(`${name} must be a whole number of at least ${least}`);
  }
  // Quotas by keyed hash of the client key (the key is made at start and
  // never stored), never the address: each the times of its reports in the
  // last day, oldest first.
  const quotaKey = crypto.randomBytes(32);
  const clients = new Map();
  let total = { day: "", count: 0 };
  const solved = new Map();
  // By the draft's id: `filed` holds `{ digest, issue, contact, at }` for a
  // filed submission, or `{ digest, unknown, at }` for one whose filing may
  // have reached GitHub without its answer reaching us (`unknown`: the
  // reference, the kept contact and the attempt's time, in memory only; its
  // quota place stays
  // taken); `filing` holds `{ digest, result }` for one being filed or
  // looked for now, so concurrent sends share one outcome.
  const filed = new Map();
  const filing = new Map();

  // What a submission's id stands for: the issue as filed and the contact.
  const digestOf = (issue, contact) => crypto.createHash("sha256")
    .update(JSON.stringify([issue.title, issue.body, issue.labels, contact])).digest("hex");

  function remembered(id, time) {
    for (const [old, entry] of filed) {
      if (time - entry.at < DAY) break;
      filed.delete(old);
    }
    return filed.get(id) ?? null;
  }
  function remember(id, entry) {
    filed.delete(id);
    if (filed.size >= MAX_FILED) filed.delete(filed.keys().next().value);
    filed.set(id, entry);
  }

  // Runs `work` as the one filing of `id` now: its result, `{ issue,
  // contact }`, UNKNOWN or null (unavailable), is every concurrent send's
  // answer.
  function run(id, digest, work) {
    const entry = { digest };
    filing.set(id, entry);
    entry.result = work().catch(() => null).finally(() => filing.delete(id));
    return entry.result;
  }

  // Files `held.issueText`: the only call that creates an issue, made only
  // for a fresh submission that passed the quotas just now. Filed: the
  // contact is saved and the id remembered. Refused (nothing filed): the
  // place `held` reserved is given back and the id forgotten, so a retry
  // files it. Outcome unknown (GitHub may have it): the id is kept as
  // unknown, with its place, and is never filed again; a retry only looks
  // for the issue.
  async function file(id, digest, held) {
    let issue;
    try {
      issue = await fileIssue(held.issueText);
    } catch (err) {
      if (err?.unknown) {
        remember(id, { digest, unknown: { ref: held.ref, keptContact: held.keptContact, time: held.time }, at: now() });
        return UNKNOWN;
      }
      const times = clients.get(held.name) ?? [];
      const at = times.indexOf(held.time);
      if (at >= 0) times.splice(at, 1);
      if (total.day === today(held.time)) total.count = Math.max(0, total.count - 1);
      filed.delete(id);
      return null;
    }
    return filedAs(id, digest, issue, held.keptContact);
  }

  async function filedAs(id, digest, issue, keptContact) {
    let contact = "none";
    if (keptContact) {
      try {
        await saveContact({ issue, time: new Date(now()).toISOString(), contact: keptContact });
        contact = "saved";
      } catch (err) {
        contact = "failed";
        console.error(`report: could not save the contact for issue #${issue} (${err?.code ?? "error"})`);
      }
    }
    remember(id, { digest, issue, contact, at: now() });
    return { issue, contact };
  }

  // An id whose filing's outcome is unknown: GitHub is asked whether the
  // issue exists. Found: filed (the contact saved now). Not listed, or
  // GitHub cannot be asked: still unknown. A miss is no proof the create
  // failed (GitHub may still be completing it, or its listing may lag), so
  // the id is never filed again: it keeps its place until it is forgotten
  // with the filed ids, after which a send of it is a new submission.
  function reconcile(id, entry) {
    return run(id, entry.digest, async () => {
      const { unknown } = entry;
      let issue = null;
      try {
        if (findIssue) issue = await findIssue(unknown.ref, unknown.time - FIND_MARGIN);
      } catch {
        issue = null;
      }
      if (Number.isInteger(issue)) return filedAs(id, entry.digest, issue, unknown.keptContact);
      return UNKNOWN;
    });
  }

  const answer = (res, result) => {
    if (result === UNKNOWN) return json(res, 503, { error: "unknown" });
    return result ? json(res, 200, result) : json(res, 503, { error: "unavailable" });
  };

  // Null for an id neither filed, unknown nor being filed; otherwise the
  // promise of its answer: the same issue for the same submission (an
  // unknown one reconciled first), `invalid` for another under the same id.
  // Decided with no await, so a caller can reserve right after a null.
  function earlier(id, digest, res) {
    const done = remembered(id, now());
    const pending = filing.get(id);
    const known = pending ?? done;
    if (!known) return null;
    if (known.digest !== digest) return Promise.resolve(json(res, 400, { error: "invalid" }));
    if (pending) return pending.result.then((result) => answer(res, result));
    if (done.unknown) return reconcile(id, done).then((result) => answer(res, result));
    return Promise.resolve(json(res, 200, { issue: done.issue, contact: done.contact }));
  }

  function clientOf(req, time) {
    let name = crypto.createHmac("sha256", quotaKey).update(String(clientKey(clientAddress(req)))).digest("base64");
    if (!clients.has(name) && clients.size >= MAX_CLIENTS) {
      for (const [key, times] of clients) if (!times.some((t) => time - t < DAY)) clients.delete(key);
      if (clients.size >= MAX_CLIENTS) name = "overflow";
    }
    return name;
  }

  // The seconds the client must wait before another report, or 0.
  function clientWait(name, time) {
    const times = (clients.get(name) ?? []).filter((t) => time - t < DAY);
    if (times.length) clients.set(name, times);
    else clients.delete(name);
    const lastHour = times.filter((t) => time - t < HOUR);
    let until = 0;
    if (lastHour.length >= hourly) until = Math.max(until, lastHour[lastHour.length - hourly] + HOUR);
    if (times.length >= daily) until = Math.max(until, times[times.length - daily] + DAY);
    return until ? Math.max(1, Math.ceil((until - time) / 1000)) : 0;
  }

  const today = (time) => new Date(time).toISOString().slice(0, 10);
  function totalLeft(time) {
    if (total.day !== today(time)) total = { day: today(time), count: 0 };
    return total.count < dailyTotal;
  }

  function useNonce(payload) {
    const { nonce, expiresAt } = payload.challenge?.parameters ?? {};
    if (typeof nonce !== "string" || !nonce) return false;
    const seconds = now() / 1000;
    for (const [old, expires] of solved) if (expires < seconds) solved.delete(old);
    if (solved.has(nonce) || solved.size >= MAX_SOLVED) return false;
    solved.set(nonce, typeof expiresAt === "number" ? expiresAt : seconds + 3600);
    return true;
  }

  async function status(req, res) {
    res.setHeader("Cache-Control", "no-store");
    return json(res, 200, { enabled, contact: enabled && contacts });
  }

  async function challenge(req, res) {
    res.setHeader("Cache-Control", "no-store");
    if (!enabled) return json(res, 503, { error: "unavailable" });
    if (overloaded()) return busy(res, 2);
    const wait = challengeWait(clientAddress(req), now());
    if (wait) return busy(res, wait);
    return json(res, 200, { challenge: await createChallenge() });
  }

  async function submit(req, res) {
    res.setHeader("Cache-Control", "no-store");
    // A JSON body needs a CORS preflight, which this server never grants, so
    // another site cannot file reports from its visitors' browsers.
    if (req.headers["content-type"] !== "application/json") return json(res, 415, {});
    if (!enabled) return json(res, 503, { error: "unavailable" });
    const { body, tooLarge } = await readBody(req);
    if (tooLarge) return json(res, 413, { error: "too_large" });
    const report = parseReport(body);
    if (!report) return json(res, 400, { error: "invalid" });
    // The issue as it would be filed: the network label and row are this
    // server's, whatever the client says, and the reference is derived here
    // from the id (which is never published).
    const { network: _claimed, ...context } = report.context;
    const ref = await reportRef(report.id);
    const issueText = formatIssue({ ref, what: report.what, steps: report.steps, context: network ? { ...context, network } : context });
    const keptContact = contacts ? report.contact : "";
    const digest = digestOf(issueText, keptContact);
    // A retry of a submission filed, being filed or of unknown outcome: its
    // answer again, with no quota, challenge or second issue.
    const replay = earlier(report.id, digest, res);
    if (replay) return replay;
    const name = clientOf(req, now());
    const wait = clientWait(name, now());
    if (wait) {
      res.setHeader("Retry-After", String(wait));
      return json(res, 429, { error: "rate_limited" });
    }
    if (!totalLeft(now())) return json(res, 503, { error: "unavailable" });
    if (!isObject(body.challenge) || !isObject(body.solution) || !(await verify(body).catch(() => false))) {
      return json(res, 400, { error: "challenge" });
    }
    // Verification yields: another send of this id may have begun or ended
    // meanwhile, and gets that one's answer before any quota is checked again.
    const meanwhile = earlier(report.id, digest, res);
    if (meanwhile) return meanwhile;
    // Then the quotas again, and the nonce and the report's place are
    // reserved, with no await between these checks and the reservation.
    const again = clientWait(name, now());
    if (again) {
      res.setHeader("Retry-After", String(again));
      return json(res, 429, { error: "rate_limited" });
    }
    if (!totalLeft(now())) return json(res, 503, { error: "unavailable" });
    if (!useNonce(body)) return json(res, 400, { error: "challenge" });
    const time = now();
    clients.set(name, [...(clients.get(name) ?? []), time]);
    total.count += 1;
    const held = { issueText, ref, keptContact, name, time };
    return answer(res, await run(report.id, digest, () => file(report.id, digest, held)));
  }

  return { status, challenge, submit };
}

const base64url = (data) => Buffer.from(data).toString("base64url");

// A GitHub App's installation, filing issues in `repo`: a JWT signed with
// the app's private key (RS256) is exchanged for an installation token,
// kept until five minutes before it expires. `fetch` is injected for tests.
// `{ fileIssue, findIssue }`, as `createReportHandler` takes them. Both
// throw when GitHub refuses or cannot be reached; they log the HTTP status
// only.
export function createGitHubIssues({ appId, installationId, privateKey, repo, fetch = globalThis.fetch, now = Date.now, api = "https://api.github.com" }) {
  const key = typeof privateKey === "string" ? crypto.createPrivateKey(privateKey) : privateKey;
  let token = null;
  let pending = null;
  const headers = (auth) => ({
    Accept: "application/vnd.github+json",
    Authorization: `Bearer ${auth}`,
    "X-GitHub-Api-Version": "2022-11-28",
    "User-Agent": "shielded-csv-wallet-reports",
  });

  function jwt() {
    const seconds = Math.floor(now() / 1000);
    const head = base64url(JSON.stringify({ alg: "RS256", typ: "JWT" }));
    // A numeric app id goes as a number, a client id (`Iv…`) as a string.
    const iss = /^\d+$/.test(String(appId)) ? Number(appId) : String(appId);
    const claims = base64url(JSON.stringify({ iat: seconds - 60, exp: seconds + 540, iss }));
    const signature = crypto.sign("sha256", Buffer.from(`${head}.${claims}`), key).toString("base64url");
    return `${head}.${claims}.${signature}`;
  }

  // A POST with `body`, or a GET without. Throws `unreachable` (`sent`:
  // the request may have reached GitHub) or `refused` with the status.
  async function call(url, auth, body) {
    let res;
    try {
      const init = body === undefined ? { method: "GET", headers: headers(auth) }
        : { method: "POST", headers: { ...headers(auth), "Content-Type": "application/json" }, body: JSON.stringify(body) };
      res = await fetch(url, { ...init, signal: AbortSignal.timeout(10_000) });
    } catch {
      console.error("report: GitHub could not be reached");
      throw Object.assign(new Error("unreachable"), { sent: true });
    }
    const answer = await res.json().catch(() => null);
    if (!res.ok) {
      console.error(`report: GitHub answered ${res.status}`);
      throw Object.assign(new Error("refused"), { status: res.status });
    }
    return answer;
  }

  async function installationToken() {
    if (token && now() < token.until) return token.value;
    pending ??= (async () => {
      try {
        const answer = await call(`${api}/app/installations/${installationId}/access_tokens`, jwt(), {});
        const expires = Date.parse(answer?.expires_at);
        if (typeof answer?.token !== "string" || !Number.isFinite(expires)) {
          console.error("report: GitHub answered without a token");
          throw new Error("no token");
        }
        token = { value: answer.token, until: expires - 5 * 60_000 };
        return token.value;
      } finally {
        pending = null;
      }
    })();
    return pending;
  }

  // A token GitHub no longer takes (revoked, the app uninstalled) is
  // dropped, so the next call asks for a new one.
  const dropRefused = (err) => {
    if (err.status === 401) token = null;
    throw err;
  };

  // The new issue's number. A failure after the request may have reached
  // GitHub (no answer, a timeout, a 5xx, a success without a number) is
  // marked `unknown`: the issue may exist. A refused token or a 4xx is not.
  async function fileIssue({ title, body, labels }) {
    const auth = await installationToken();
    try {
      const answer = await call(`${api}/repos/${repo}/issues`, auth, { title, body, labels });
      if (!Number.isInteger(answer?.number)) throw Object.assign(new Error("no number"), { sent: true });
      return answer.number;
    } catch (err) {
      if (err.sent || err.status >= 500) err.unknown = true;
      return dropRefused(err);
    }
  }

  // The app's bot account, `<slug>[bot]`, which opens its issues: asked
  // once with the app's JWT (`GET /app`) and kept. Throws when GitHub does
  // not say.
  let botLogin = null;
  async function bot() {
    if (botLogin) return botLogin;
    const answer = await call(`${api}/app`, jwt());
    if (typeof answer?.slug !== "string" || !/^[A-Za-z0-9-]+$/.test(answer.slug)) {
      console.error("report: GitHub answered without the app's slug");
      throw new Error("no slug");
    }
    botLogin = `${answer.slug}[bot]`;
    return botLogin;
  }

  // The number of the issue the app opened, updated since `sinceMs`, whose
  // body's generated Reference row (`referenceOf`: outside reporter text's
  // fences, in the Context table) holds `ref`, or null when none is listed. Labels play no part (a maintainer may change them); pull
  // requests are skipped. Lists newest first, at most 1,000; past them, and
  // whenever GitHub cannot be asked, throws rather than say none.
  async function findIssue(ref, sinceMs) {
    const login = await bot();
    const auth = await installationToken();
    const since = new Date(sinceMs).toISOString();
    for (let page = 1; page <= FIND_PAGES; page++) {
      const query = new URLSearchParams({ creator: login, state: "all", since, sort: "created", direction: "desc", per_page: "100", page: String(page) });
      let issues;
      try {
        issues = await call(`${api}/repos/${repo}/issues?${query}`, auth);
      } catch (err) {
        return dropRefused(err);
      }
      if (!Array.isArray(issues)) throw new Error("not a list");
      const match = issues.find((issue) => !issue?.pull_request && issue?.user?.login === login
        && referenceOf(issue?.body) === ref);
      if (match) {
        if (!Number.isInteger(match.number)) throw new Error("no number");
        return match.number;
      }
      if (issues.length < 100) return null;
    }
    throw new Error("too many issues to search");
  }

  return { fileIssue, findIssue };
}

// Reporting is on only when the app id, installation id and key are all set
// and the key parses (REPORT_GITHUB_PRIVATE_KEY_B64: the PEM, base64 on one
// line): `{ fileIssue, findIssue }` then, null otherwise; a key that does
// not parse is logged as such.
// REPORT_GITHUB_API replaces https://api.github.com (the tests' stand-in).
export function gitHubFromEnv(env, { fetch, now } = {}) {
  const repo = env.REPORT_GITHUB_REPO || "idealgroup/shielded_csv";
  const api = (env.REPORT_GITHUB_API || "https://api.github.com").replace(/\/+$/, "");
  const appId = env.REPORT_GITHUB_APP_ID;
  const installationId = env.REPORT_GITHUB_INSTALLATION_ID;
  const encoded = env.REPORT_GITHUB_PRIVATE_KEY_B64;
  if (!appId || !installationId || !encoded) return null;
  if (!/^[A-Za-z0-9]+$/.test(appId) || !/^\d+$/.test(installationId) || !/^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/.test(repo)) {
    console.error("report: REPORT_GITHUB_APP_ID, REPORT_GITHUB_INSTALLATION_ID or REPORT_GITHUB_REPO is malformed; reports are off");
    return null;
  }
  let privateKey;
  try {
    privateKey = crypto.createPrivateKey(Buffer.from(encoded, "base64").toString("utf8"));
  } catch {
    console.error("report: REPORT_GITHUB_PRIVATE_KEY_B64 is not a private key; reports are off");
    return null;
  }
  return createGitHubIssues({ appId, installationId, privateKey, repo, fetch, now, api });
}

// The contacts file: one JSON line per report that gave a contact, mode
// 0600, appended only once its issue exists. Lines older than 90 days are
// dropped when the store opens (the server's start); a line that does not
// parse is kept for a maintainer to read.
export function createContactStore(file, { now = Date.now } = {}) {
  const KEEP = 90 * DAY;
  let text = null;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch (err) {
    if (err.code !== "ENOENT") throw err;
  }
  if (text !== null) {
    const kept = text.split("\n").filter((line) => {
      if (!line.trim()) return false;
      try {
        const time = Date.parse(JSON.parse(line).time);
        return !Number.isFinite(time) || now() - time <= KEEP;
      } catch {
        return true;
      }
    });
    const next = kept.length ? kept.join("\n") + "\n" : "";
    if (next !== text) {
      fs.writeFileSync(file + ".tmp", next, { mode: 0o600 });
      fs.renameSync(file + ".tmp", file);
    }
    fs.chmodSync(file, 0o600);
  }
  let writing = Promise.resolve();
  return function saveContact({ issue, time, contact }) {
    const line = JSON.stringify({ issue, time, contact }) + "\n";
    writing = writing.catch(() => {}).then(() => fs.promises.appendFile(file, line, { mode: 0o600 }));
    return writing;
  };
}
