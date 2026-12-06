import assert from "node:assert/strict";
import test from "node:test";
import { createHash } from "node:crypto";
import { CONTEXT_PATTERNS, ID_PATTERN, LIMITS, REF_PATTERN, cleanContext, fenced, formatIssue, issueBody, issueLabels, issueTitle, referenceOf, referenceRow, reportRef, reportText } from "./report-format.js";

const context = { build: "65d3149", network: "staging", screen: "send", user_agent: "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)", language: "en-GB" };

test("the issue is the design's format: title, quoted text, steps and context table", () => {
  const issue = formatIssue({ ref: "AAAAAAAAAAAAAAAAAAAAAA", what: "I sent 1,000 sats and it stayed pending\nmore", steps: "1. Open Send", context });
  assert.equal(issue.title, "[report] I sent 1,000 sats and it stayed pending");
  assert.deepEqual(issue.labels, ["user-report", "network:staging"]);
  assert.equal(issue.body, [
    "_Filed from the web wallet's Report an issue form. Reporter text is quoted verbatim below and has not been checked._",
    "",
    "### What happened",
    "",
    "```text\nI sent 1,000 sats and it stayed pending\nmore\n```",
    "",
    "### Steps",
    "",
    "```text\n1. Open Send\n```",
    "",
    "### Context",
    "",
    "| | |\n| --- | --- |\n| Network | staging |\n| Build | 65d3149 |\n| Screen | send |\n| Browser | `Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)` |\n| Language | en-GB |\n| Reference | `AAAAAAAAAAAAAAAAAAAAAA` |",
    "",
    "🤖 Filed automatically by the wallet's report endpoint.",
    "",
  ].join("\n"));
});

test("the reference is the Context table's Reference row, as inline code, and only a well-formed one", () => {
  const ref = "a-_9".repeat(5) + "zz";
  assert.equal(referenceRow(ref), `| Reference | \`${ref}\` |`);
  assert.ok(issueBody({ ref, what: "x" }).split("\n").includes(referenceRow(ref)), "a whole line of the body");
  assert.match(issueBody({ ref, what: "x" }), /### Context\n\n\| \| \|\n\| --- \| --- \|\n\| Reference \|/, "a table even with no other context");
  for (const bad of ["short", "x".repeat(23), "has space aaaaaaaaaaaaa", "tick`aaaaaaaaaaaaaaaaa", 12345]) {
    assert.ok(!issueBody({ ref: bad, what: "x" }).includes("Reference"), String(bad));
  }
  assert.doesNotMatch(issueBody({ what: "x" }), /### Context/, "no reference, no context: no table");
  assert.equal(ID_PATTERN.test("A".repeat(22)), true);
  assert.ok(reportText({ ref, what: "x" }).includes(referenceRow(ref)), "Copy report carries it too, as the issue does");
});

test("the reference is base64url(SHA-256(domain + id)) cut to 22, as node:crypto derives it", async () => {
  const id = "Zm9vYmFyYmF6cXV4MTIzNA";
  const expected = createHash("sha256").update(`shielded-csv report reference\n${id}`).digest("base64url").slice(0, 22);
  assert.equal(await reportRef(id), expected);
  // A fixed vector, so a change to the derivation shows here.
  assert.equal(expected, "aFPCDKJNFCXAMpiuqKpomw");
  assert.match(await reportRef(id), REF_PATTERN);
  assert.notEqual(await reportRef(`${id}x`), await reportRef(id));
});

test("the id is never published: neither the issue nor the copied text carries it, even when passed along", async () => {
  const id = "secretIdSecretIdSecret";
  const ref = await reportRef(id);
  const report = { id, ref, what: "x", steps: "y", context };
  assert.ok(!JSON.stringify(formatIssue(report)).includes(id));
  assert.ok(!reportText(report).includes(id));
  assert.ok(reportText(report).includes(referenceRow(ref)));
});

test("referenceOf reads the generated Reference row only, never one quoted in reporter text", async () => {
  const ref = await reportRef("ownIdOwnIdOwnIdOwnId00");
  const other = await reportRef("otherIdOtherIdOtherId0");
  const genuine = issueBody({ ref, what: "x", context });
  assert.equal(referenceOf(genuine), ref);
  assert.equal(referenceOf(genuine.replace(/\n/g, "\r\n")), ref, "CRLF line ends");
  assert.equal(referenceOf(formatIssue({ ref, what: "x" }).body), ref, "a table with the Reference row only");
  // A report quoting another's whole Context section, backtick runs and all.
  const quoted = ["### Context", "", "| | |", "| --- | --- |", referenceRow(other), "``", "```", "````text"].join("\n");
  const forged = issueBody({ what: quoted, steps: `see\n${referenceRow(other)}\n\`\`\`\`\`\`` });
  assert.equal(referenceOf(forged), null, "a quoted heading, table and row are inside fences");
  assert.equal(referenceOf(forged.replace(/\n/g, "\r\n")), null);
  const both = issueBody({ ref, what: quoted, steps: referenceRow(other), context });
  assert.equal(referenceOf(both), ref, "the genuine row, not the quoted one");
  // Outside a fence but not in the Context table: not generated metadata.
  assert.equal(referenceOf(`${referenceRow(other)}\n`), null);
  assert.equal(referenceOf(`### Steps\n\n| | |\n| --- | --- |\n${referenceRow(other)}\n`), null);
  assert.equal(referenceOf(`### Context\n\ntext\n| | |\n| --- | --- |\n${referenceRow(other)}\n`), null, "a table right under the heading only");
  assert.equal(referenceOf(`\`\`\`text\n### Context\n\n| | |\n| --- | --- |\n${referenceRow(other)}\n`), null, "an unclosed fence hides the rest");
  assert.equal(referenceOf(undefined), null);
});

test("the title is the first non-empty line, cut to 80 characters", () => {
  assert.equal(issueTitle("\n\n  first line  \nsecond"), "[report] first line");
  const long = "é".repeat(100);
  const title = issueTitle(long);
  assert.equal([...title.slice("[report] ".length)].length, 80);
  assert.ok(title.endsWith("…"));
  // Whole code points: an emoji is never split.
  assert.doesNotMatch(issueTitle("😀".repeat(90)), /[\ud800-\udbff](?![\udc00-\udfff])/);
});

test("@mentions and #references in the title are inert, after the cut", () => {
  const zw = "\u200b";
  assert.equal(issueTitle("ping @octocat about #1"), `[report] ping @${zw}octocat about #${zw}1`);
  assert.equal(issueTitle("see GH-1"), "[report] see GH-1", "GH-1 stays as is");
  assert.equal(issueTitle("plain words"), "[report] plain words");
  // The cut counts the reporter's characters, not the spaces added.
  const title = issueTitle("@".repeat(100));
  assert.equal([...title.slice("[report] ".length).replaceAll(zw, "")].length, 80);
  assert.ok(title.startsWith(`[report] @${zw}@${zw}`));
});

test("a fence is longer than any backtick run inside, so reporter text cannot close it", () => {
  assert.equal(fenced("plain"), "```text\nplain\n```");
  assert.equal(fenced("a ``` b"), "````text\na ``` b\n````");
  assert.equal(fenced("`````"), "``````text\n`````\n``````");
  const body = issueBody({ what: "```\n@everyone #1 ![x](http://tracker.test/p.png) [link](http://evil.test)\n```" });
  const block = body.split("### What happened\n\n")[1].split("\n\n### Steps")[0];
  const fence = block.match(/^`+/)[0];
  assert.equal(fence.length, 4);
  assert.ok(block.endsWith(`\n${fence}`));
  // Every reporter character is inside the block, none outside it.
  const outside = body.replace(block, "");
  for (const text of ["@everyone", "#1", "![x]", "http://"]) assert.ok(!outside.includes(text), text);
});

test("steps left empty say so, outside any fence", () => {
  assert.match(issueBody({ what: "x" }), /### Steps\n\n_None given\._\n/);
  assert.match(issueBody({ what: "x", steps: "  \n " }), /### Steps\n\n_None given\._\n/);
});

test("context values that fail their patterns are dropped, and | is escaped", () => {
  assert.deepEqual(cleanContext({ build: "XYZ", network: "mainnet", screen: "Send!", user_agent: "a\nb", language: "en GB" }), {});
  assert.deepEqual(cleanContext(null), {});
  assert.deepEqual(cleanContext({ ...context, extra: "x" }), context);
  const body = issueBody({ what: "x", context: { user_agent: "Agent | with pipe" } });
  assert.match(body, /\| Browser \| `Agent \\\| with pipe` \|/);
  assert.doesNotMatch(issueBody({ what: "x", context: { user_agent: "has `tick`" } }), /Browser/);
  assert.equal(CONTEXT_PATTERNS.build.test("a".repeat(41)), false);
});

test("labels name the network only for main and staging", () => {
  assert.deepEqual(issueLabels({ network: "main" }), ["user-report", "network:main"]);
  assert.deepEqual(issueLabels({ network: "local" }), ["user-report"]);
  assert.deepEqual(issueLabels({}), ["user-report"]);
});

test("the contact is never part of the issue or the copied text", () => {
  const report = { what: "x", steps: "y", contact: "me@example.org", context };
  const issue = formatIssue(report);
  assert.ok(!JSON.stringify(issue).includes("me@example.org"));
  assert.ok(!reportText(report).includes("me@example.org"));
  assert.equal(reportText(report), `${issue.title}\n\n${issue.body}`);
});

test("the limits are the design's", () => {
  assert.deepEqual(LIMITS, { what: 2000, steps: 2000, contact: 200 });
});
