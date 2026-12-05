// The issue a report from the wallet's Report an issue form becomes, built
// the same way by the wallet server (report-handler.js), which files it, and
// by the form's review step (report.jsx), which shows it before it is sent:
// so what the reporter reviews is exactly what is published. Pure: no wallet,
// storage or network imports, so the server loads it as is.
//
// Reporter text goes into fenced `text` blocks whose fence is longer than any
// run of backticks in it, so nothing in it renders: no @mention notifies
// anyone, no #123 links an issue, no link or image (a tracking pixel) loads.
// The context values are checked against narrow patterns, and any that fails
// is dropped rather than published.

// Field limits, in UTF-16 code units (what a textarea's maxLength counts).
export const LIMITS = { what: 2000, steps: 2000, contact: 200 };

// A submission id: the form draws 128 random bits per draft, base64url.
// It is the draft's receipt credential (a send of it is answered with its
// issue), so it is never published: the issue carries its reference.
export const ID_PATTERN = /^[A-Za-z0-9_-]{22,64}$/;

// A submission's reference, the only correlation value published:
// base64url(SHA-256("shielded-csv report reference\n" + id)) cut to 22
// characters (132 bits), one way from the id, so reading an issue gives no
// way to send as its reporter. The server derives it from the id it is sent
// (a client never sends one) and the form from its draft's id, both here.
export const REF_PATTERN = /^[A-Za-z0-9_-]{22}$/;
const REF_DOMAIN = "shielded-csv report reference\n";
export async function reportRef(id) {
  const digest = await globalThis.crypto.subtle.digest("SHA-256", new TextEncoder().encode(REF_DOMAIN + id));
  const base64 = btoa(String.fromCharCode(...new Uint8Array(digest)));
  return base64.replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "").slice(0, 22);
}

// The context the wallet attaches, each value's pattern.
export const CONTEXT_PATTERNS = {
  build: /^[0-9a-f]{1,40}$/,
  network: /^(?:main|staging|local)$/,
  screen: /^[a-z-]{1,40}$/,
  // Printable, no backtick (the value is shown as inline code), no line break.
  user_agent: /^[^\x00-\x1f\x7f`]{1,300}$/u,
  language: /^[A-Za-z0-9-]{1,35}$/,
};

const CONTEXT_ROWS = [
  ["network", "Network"],
  ["build", "Build"],
  ["screen", "Screen"],
  ["user_agent", "Browser"],
  ["language", "Language"],
];

export const TITLE_PREFIX = "[report] ";
export const TITLE_LIMIT = 80;
export const LABEL = "user-report";

// The context values that pass their patterns; anything else is left out.
export function cleanContext(context) {
  const clean = {};
  if (!context || typeof context !== "object" || Array.isArray(context)) return clean;
  for (const [key, pattern] of Object.entries(CONTEXT_PATTERNS)) {
    const value = context[key];
    if (typeof value === "string" && pattern.test(value)) clean[key] = value;
  }
  return clean;
}

const lines = (text) => String(text ?? "").replace(/\r\n?/g, "\n");

// `[report] ` and the first non-empty line of What happened, cut to 80
// characters (whole code points). A title is not fenced, so a zero-width
// space (U+200B) follows every `@` and `#` in it, after the cut: `@name`
// mentions no one and `#123` links no issue.
export function issueTitle(what) {
  const first = (lines(what).split("\n").map((line) => line.trim()).find(Boolean) ?? "").replace(/\s+/g, " ");
  const points = [...first];
  const cut = points.length > TITLE_LIMIT ? `${points.slice(0, TITLE_LIMIT - 1).join("")}…` : first;
  return TITLE_PREFIX + cut.replace(/[@#]/g, "$&\u200b");
}

// A fenced `text` block around `text`, its fence one backtick longer than
// the longest run of backticks inside (and at least three).
export function fenced(text) {
  const body = lines(text).replace(/\n+$/, "");
  const longest = Math.max(0, ...(body.match(/`+/g) ?? []).map((run) => run.length));
  const fence = "`".repeat(Math.max(3, longest + 1));
  return `${fence}text\n${body}\n${fence}`;
}

// A table cell: `|` escaped, so it cannot end the cell.
const cell = (value) => value.replace(/\|/g, "\\|");

// The Context row naming the submission's reference, as inline code.
export const referenceRow = (ref) => `| Reference | \`${ref}\` |`;

// The reference in a body this module wrote, from its generated metadata
// only, or null: the Reference row of the table right under the `### Context`
// heading, outside every fenced block. Reporter text is always inside a
// fence (an opening line of N >= 3 backticks then `text`, closed by a line of
// exactly N backticks, N longer than any backtick run inside), so a row,
// heading or table quoted in it is never read. CRLF line ends are taken.
export function referenceOf(body) {
  let fence = null;
  let context = null; // null: outside Context; "heading", "header", "rule", "rows"
  for (const line of String(body ?? "").split(/\r?\n/)) {
    if (fence) {
      if (line === fence) fence = null;
      continue;
    }
    const open = /^(`{3,})text$/.exec(line);
    if (open) {
      fence = open[1];
      context = null;
      continue;
    }
    if (line === "### Context") {
      context = "heading";
      continue;
    }
    if (context === "heading" && line === "") continue;
    if (context === "heading" && line === "| | |") context = "header";
    else if (context === "header" && line === "| --- | --- |") context = "rows";
    else if (context === "rows" && line.startsWith("| ")) {
      const row = /^\| Reference \| `([A-Za-z0-9_-]{22})` \|$/.exec(line);
      if (row) return row[1];
    } else context = null;
  }
  return null;
}

// The issue's body, in GitHub Markdown. `ref`, the submission's reference
// (`reportRef`), is the Context table's last row (left out when it is not
// one). The submission id is never part of it.
export function issueBody({ ref, what, steps = "", context = {} }) {
  const clean = cleanContext(context);
  const parts = [
    "_Filed from the web wallet's Report an issue form. Reporter text is quoted verbatim below and has not been checked._",
    "### What happened",
    fenced(what),
    "### Steps",
    lines(steps).trim() ? fenced(steps) : "_None given._",
  ];
  const rows = CONTEXT_ROWS.filter(([key]) => key in clean).map(([key, label]) => {
    // The browser string is free text within its pattern: shown as inline
    // code, so nothing in it renders.
    const value = key === "user_agent" ? `\`${clean[key]}\`` : clean[key];
    return `| ${label} | ${cell(value)} |`;
  });
  if (typeof ref === "string" && REF_PATTERN.test(ref)) rows.push(referenceRow(ref));
  if (rows.length) parts.push("### Context", ["| | |", "| --- | --- |", ...rows].join("\n"));
  parts.push("🤖 Filed automatically by the wallet's report endpoint.");
  return parts.join("\n\n") + "\n";
}

// The labels: `user-report`, and the network's where it names one. The
// labels exist in the repository already; the server never creates any.
export function issueLabels(context = {}) {
  const { network } = cleanContext(context);
  return network === "main" || network === "staging" ? [LABEL, `network:${network}`] : [LABEL];
}

// Everything the issue carries: what is published, the reference included.
// Neither the submission id nor the contact is ever part of it.
export function formatIssue(report) {
  return { title: issueTitle(report.what), body: issueBody(report), labels: issueLabels(report.context) };
}

// The text Copy report puts on the clipboard: the issue as it would be
// published, without the contact.
export function reportText(report) {
  const { title, body } = formatIssue(report);
  return `${title}\n\n${body}`;
}
