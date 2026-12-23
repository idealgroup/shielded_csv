// Report an issue: a short report the wallet server (report-handler.js)
// files as a GitHub issue, so the reporter needs no GitHub account. Opened
// from Settings, from the link at the foot of the login screen, or by the
// `/#report` link (main.jsx). Shown only where network.json names the
// server's `report` URL, which the deploys write.
//
// The entries (the Settings row, the login link) show only once the server
// says it takes reports (`GET /report`, asked once a page load). The draft
// lives in this component's state only: nothing is stored, and
// leaving the page discards it. What is attached is the safe context below
// (build, network, screen, browser, language), each shown in the review;
// this module imports nothing of the wallet, its SDK or its storage, so it
// cannot attach anything else (a test checks the imports).

import { useEffect, useId, useRef, useState } from "react";
import { PressDepth } from "./components/interior/press-depth";
import { useCopyToClipboard } from "./components/interior/copy-button";
import { FlatClose } from "./shell.jsx";
import { solve } from "./captcha.js";
import { RESTARTING, isRestarting } from "./maintenance.js";
import { useBackSteps } from "./screen-history.js";
import { LIMITS, cleanContext, formatIssue, reportRef, reportText } from "./report-format.js";

const network = (() => {
  try {
    return JSON.parse(globalThis.document?.getElementById("network")?.textContent ?? "{}") ?? {};
  } catch {
    return {};
  }
})();
// The server's `/report`, or null: no entry is shown without it.
export const REPORT = typeof network.report === "string" && network.report ? network.report : null;
const CHALLENGE = REPORT && `${REPORT.replace(/\/+$/, "")}/challenge`;

// The server's `{ enabled, contact }`, asked once a page load and shared by
// every entry and page: `{ enabled: false }` when it cannot be read.
let statusAsked = null;
function askStatus() {
  statusAsked ??= fetch(REPORT, { cache: "no-store" })
    .then((res) => res.json())
    .then((answer) => ({ enabled: answer?.enabled === true, contact: answer?.enabled === true && answer.contact === true }))
    .catch(() => ({ enabled: false, contact: false }));
  return statusAsked;
}
// That answer, null until it comes (and without `report` in network.json).
export function useReportStatus() {
  const [status, setStatus] = useState(null);
  useEffect(() => {
    if (!REPORT) return;
    let live = true;
    askStatus().then((answer) => live && setStatus(answer));
    return () => void (live = false);
  }, []);
  return status;
}

// A draft's submission id: 128 random bits, base64url. Every send of one
// draft carries the same id, so the server answers a Check status whose
// send's answer was lost with the issue already filed rather than filing
// another. A change to the text makes a new one, and so does Check status
// finding no record of it, so a send after that is a new submission, under a
// new reference, rather than the forgotten one again. The id is the draft's
// receipt credential and is never shown or published: the issue carries its
// reference (`reportRef`), which the review shows.
function newId() {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return btoa(String.fromCharCode(...bytes)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

// The server keeps the body under 8 KiB; the challenge and solution take
// well under 1.5 KiB of it. Text past this many bytes (UTF-8: a character
// can take up to four) is asked to be shortened rather than refused.
const MAX_REPORT_BYTES = 6500;

const FAILURES = {
  network: "Couldn't reach the server. Check your connection and try again.",
  invalid: "Something's wrong with this report.",
  unavailable: "Reports aren't being accepted right now.",
  restarting: RESTARTING,
  unknown: "We couldn't confirm whether your report was filed. Check status to look again, or copy it to send another way.",
  forgotten: "The server has no record of this report. Send report files it again, under a new reference; check the issue tracker first if you can.",
};
function failureText({ kind, retryAfter }) {
  if (kind !== "rate_limited") return FAILURES[kind];
  const minutes = Math.max(1, Math.ceil(retryAfter / 60));
  return `Too many reports from your network. Try again in ${minutes} minute${minutes === 1 ? "" : "s"}.`;
}

const failure = (kind, retryAfter) => Object.assign(new Error(kind), { kind, retryAfter });
const retryAfter = (res) => Number(res.headers?.get?.("Retry-After")) || 60;

// The context attached to every report: nothing else from the browser.
function reportContext(screen) {
  return cleanContext({
    build: network.build,
    network: network.network,
    screen,
    user_agent: globalThis.navigator?.userAgent,
    language: globalThis.navigator?.language,
  });
}

async function newChallenge() {
  let res;
  try {
    res = await fetch(CHALLENGE, { method: "POST", signal: AbortSignal.timeout(15_000) });
  } catch {
    throw failure("network");
  }
  const answer = await res.json().catch(() => null);
  if (isRestarting(res, answer)) throw failure("restarting");
  if (res.status === 429) throw failure("rate_limited", retryAfter(res));
  if (!res.ok || !answer?.challenge) throw failure("unavailable");
  return answer.challenge;
}

// Posts `body`: `{ receipt }` for the server's `{ issue, contact }`,
// `{ challenge: true }` when it refused the challenge (or wanted one), and
// throws the failure otherwise. Only the answers report-handler.js gives
// read as said: `429` rate limited, `400 invalid` or `413` invalid, `415`
// and `503 unavailable` unavailable (all filing nothing), and `503 unknown`
// unknown, the server unable to tell whether the issue was created. The
// site's restart answer (maintenance.js) is `restarting` for a post without
// proof, which files nothing either way, and `lost` like any other after a
// proofed one. Anything else (no answer, one that does not parse, a 2xx
// without an integer `issue`, a gateway's or crashed server's answer of any
// other status or shape) is `lost`: after a proofed post the report may have
// been filed all the same, so it is `unknown` there; a post without proof
// files nothing, so it is `network`.
async function post(body, lost) {
  let res;
  try {
    res = await fetch(REPORT, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(20_000),
    });
  } catch {
    throw failure(lost);
  }
  const answer = await res.json().catch(() => null);
  const error = answer?.error;
  if (res.ok && Number.isInteger(answer?.issue)) return { receipt: { issue: answer.issue, contact: answer.contact ?? "none" } };
  if (res.status === 400 && error === "challenge") return { challenge: true };
  if (res.status === 429) throw failure("rate_limited", retryAfter(res));
  if ((res.status === 400 && error === "invalid") || res.status === 413) throw failure("invalid");
  if (res.status === 415 || (res.status === 503 && error === "unavailable")) throw failure("unavailable");
  if (res.status === 503 && error === "unknown") throw failure("unknown");
  if (lost === "network" && isRestarting(res, answer)) throw failure("restarting");
  throw failure(lost);
}

// `{ issue, contact }` once the server has filed `report`: the issue's
// number, and whether the contact was kept (`saved`, `failed`, `none`). A
// challenge the server refuses (it expired while solving, say) is replaced
// once. Every post carries a solved challenge: whenever one may have landed
// without its answer reaching the page, the failure is `unknown`, and the
// page offers Check status (`checkReport`), never a second send, so one
// recovery path serves a lost answer, a server's unknown and a restart.
// `network` only when nothing was posted (the challenge could not be fetched).
export async function sendReport(report) {
  for (let attempt = 0; ; attempt++) {
    const solved = await solve(await newChallenge()).catch((e) => {
      throw e.kind ? e : failure("unavailable");
    });
    const { receipt } = await post({ ...solved, report }, "unknown");
    if (receipt) return receipt;
    if (attempt > 0) throw failure("unavailable");
  }
}

// Check status, after an `unknown` failure: `report` is posted without a
// challenge only, so it can file nothing, and the server looks for its
// issue again. The receipt when it finds it; `unknown` while it still cannot
// tell, `network` when no answer comes; `forgotten` when it has no record of
// the id (the lost send never reached it, a restart, a day gone by), which
// never goes on to a challenge: filing it again is the reporter's choice,
// with Send report, under a new id (ReportPage renews it).
export async function checkReport(report) {
  const { receipt } = await post({ report }, "network");
  if (receipt) return receipt;
  throw failure("forgotten");
}

const FIELD = "w-full resize-none rounded-[9px] border border-black bg-transparent p-3 text-[14px] dark:border-white";
const LABEL = "text-[12px] font-semibold";

function Field({ label, value, onChange, limit, placeholder, rows, note }) {
  const id = useId();
  const Tag = rows ? "textarea" : "input";
  return (
    <div className="flex flex-col gap-1">
      <label htmlFor={id} className={LABEL}>{label}</label>
      <Tag id={id} aria-label={label} value={value} maxLength={limit} placeholder={placeholder} rows={rows}
        autoComplete="off" onChange={(event) => onChange(event.target.value)} className={rows ? FIELD : `${FIELD} h-10 py-0`} />
      {note && <p className="text-[12px] leading-snug opacity-75">{note}</p>}
    </div>
  );
}

// The page itself: the form, its review, and the answer. `screen`: where
// it was opened from, attached as context. `onDone`: Done after sending.
export function ReportPage({ screen, onDone }) {
  const [what, setWhat] = useState("");
  const [steps, setSteps] = useState("");
  const [contact, setContact] = useState("");
  const [id, setId] = useState(newId);
  // The id's reference, derived asynchronously: `{ id, ref }`, current only
  // while its id is the draft's, so the review never shows a stale one.
  const [derived, setDerived] = useState(null);
  useEffect(() => {
    let live = true;
    reportRef(id).then((ref) => live && setDerived({ id, ref }));
    return () => void (live = false);
  }, [id]);
  const ref = derived?.id === id ? derived.ref : null;
  // A changed draft is another submission.
  const changed = (set) => (value) => {
    set(value);
    setId(newId());
    setEarlier([]);
  };
  // Whether the server takes reports and keeps a contact (`GET /report`):
  // the contact field is hidden until it says so.
  const status = useReportStatus();
  const contactKept = status?.contact === true;
  const [step, setStep] = useState("form");
  const [sending, setSending] = useState(false);
  const [problem, setProblem] = useState(null);
  const [sent, setSent] = useState(null);
  // The id whose filing could not be confirmed (the server's `unknown`, or a
  // proofed send's answer lost): Check status, not Send, until the server
  // says what became of it.
  const [unconfirmed, setUnconfirmed] = useState(null);
  const checking = unconfirmed === id;
  // The references of ids Check status found no record of, oldest first:
  // their issues may exist all the same, so the review keeps showing them,
  // each with its own Copy, to look for in the issue tracker. Only the
  // public reference is kept, never the retired id. Cleared when the text
  // changes, since the review then shows another report; leaving the page
  // or a send that files discards them with the draft.
  const [earlier, setEarlier] = useState([]);
  const copier = useCopyToClipboard();
  const earlierCopier = useCopyToClipboard();
  const [earlierCopied, setEarlierCopied] = useState(null);

  const report = { id, what, steps, contact: contactKept ? contact.trim() : "", context: reportContext(screen) };
  // What is published: the reference in place of the id, no contact.
  const published = { ref, what, steps, context: report.context };
  const issueText = formatIssue(published);
  const tooLong = new TextEncoder().encode(JSON.stringify({ report })).length > MAX_REPORT_BYTES;

  const send = async () => {
    if (sending || !ref) return;
    setSending(true);
    setProblem(null);
    try {
      setSent(await sendReport(report));
      setStep("done");
    } catch (e) {
      if (e.kind === "unknown") setUnconfirmed(report.id);
      setProblem({ kind: e.kind ?? "network", retryAfter: e.retryAfter });
    }
    setSending(false);
  };
  const check = async () => {
    if (sending) return;
    setSending(true);
    setProblem(null);
    try {
      setSent(await checkReport(report));
      setStep("done");
    } catch (e) {
      // No record: the id is retired, and a send files a new submission
      // under a new one (and reference, shown once derived).
      if (e.kind === "forgotten") {
        const forgotten = ref;
        if (forgotten) setEarlier((refs) => (refs.includes(forgotten) ? refs : [...refs, forgotten]));
        setUnconfirmed(null);
        setId(newId());
      }
      setProblem({ kind: e.kind ?? "network", retryAfter: e.retryAfter });
    }
    setSending(false);
  };
  const edit = () => {
    setProblem(null);
    setStep("form");
  };

  // Status unknown yet: nothing to show. Reports off, or the status
  // unreadable: said so in place of the form (the `/#report` link opens the
  // page whatever the status).
  if (status === null && step === "form") return <section aria-label="Report an issue" aria-busy="true" />;
  if (status?.enabled === false && step === "form") {
    return (
      <section aria-label="Report an issue" className="flex flex-col gap-3">
        <h2 className="text-[17px] font-semibold">Report an issue</h2>
        <p className="text-[14px] leading-snug">{FAILURES.unavailable}</p>
      </section>
    );
  }

  if (step === "done") {
    const { issue } = sent;
    return (
      <section aria-label="Report sent" className="flex flex-col gap-3">
        <h2 className="text-[17px] font-semibold">{`Thanks, report #${issue} sent.`}</h2>
        <p className="text-[14px] leading-snug">
          {sent.contact === "saved"
            ? "We may follow up at the contact you gave."
            : report.contact
              ? `Report #${issue} was filed, but your contact couldn't be kept. Note the number #${issue} if you want to ask about it later.`
              : `Note the number #${issue} if you want to ask about it later.`}
        </p>
        {onDone && <div className="flex justify-end pt-2"><PressDepth onClick={onDone}>Done</PressDepth></div>}
      </section>
    );
  }

  if (step === "review") {
    return (
      <section aria-label="Review your report" className="flex flex-col gap-3">
        <h2 className="text-[17px] font-semibold">Review</h2>
        <p className="text-[12px] leading-snug">This is exactly what will be sent.</p>
        <div aria-label="Published on GitHub" role="group" className="rounded-[9px] border border-black dark:border-white">
          <p className="border-b border-black px-3 py-2 text-[12px] font-semibold dark:border-white">Published on GitHub</p>
          <div className="flex flex-col gap-2 px-3 py-2">
            <p data-report-title="" className="break-words text-[14px] font-semibold">{issueText.title}</p>
            <pre data-report-body="" className="whitespace-pre-wrap break-words font-mono text-[12px] leading-snug">{issueText.body}</pre>
          </div>
        </div>
        <div aria-label="Kept private" role="group" className="rounded-[9px] border border-black dark:border-white">
          <p className="border-b border-black px-3 py-2 text-[12px] font-semibold dark:border-white">Kept private</p>
          <p data-report-contact="" className="break-words px-3 py-2 text-[14px]">{report.contact || "Nothing"}</p>
        </div>
        {problem && (
          <p role="alert" className="text-[12.5px] text-red-600 dark:text-red-400">{failureText(problem)}</p>
        )}
        {earlier.map((earlierRef) => (
          <div key={earlierRef} data-report-earlier="" className="flex items-center justify-between gap-2">
            <p className="min-w-0 break-all text-[12px] leading-snug">
              Earlier reference: <code className="font-mono">{earlierRef}</code>
            </p>
            <PressDepth aria-label={`Copy earlier reference ${earlierRef}`}
              onClick={() => { setEarlierCopied(earlierRef); earlierCopier.copy(earlierRef); }}>
              {earlierCopied !== earlierRef ? "Copy" : earlierCopier.status === "copied" ? "Copied" : earlierCopier.status === "error" ? "Could not copy" : "Copy"}
            </PressDepth>
          </div>
        ))}
        <div className="flex flex-wrap justify-end gap-2 pt-1">
          {(checking || problem?.kind === "unavailable" || problem?.kind === "forgotten") && (
            <PressDepth onClick={() => copier.copy(reportText(published))} disabled={!ref}>
              {copier.status === "copied" ? "Copied" : copier.status === "error" ? "Could not copy" : "Copy report"}
            </PressDepth>
          )}
          <PressDepth onClick={edit} disabled={sending}>Edit</PressDepth>
          {checking ? (
            <PressDepth onClick={check} disabled={sending}>{sending ? "Checking…" : "Check status"}</PressDepth>
          ) : (!problem || problem.kind === "network" || problem.kind === "restarting" || problem.kind === "forgotten") && (
            <PressDepth onClick={send} disabled={sending || !ref}>
              {sending ? "Sending…" : problem?.kind === "network" || problem?.kind === "restarting" ? "Try again" : "Send report"}
            </PressDepth>
          )}
        </div>
      </section>
    );
  }

  return (
    <section aria-label="Report an issue" className="flex flex-col gap-3">
      <h2 className="text-[17px] font-semibold">Report an issue</h2>
      <p className="text-[12px] leading-snug">
        Reports are filed as issues on the shielded CSV project's GitHub.{" "}
        <strong>The repository will become public, so anyone may read what you write here.</strong>{" "}
        Don't include backup words, keys, addresses or anything private.
      </p>
      <Field label="What happened?" value={what} onChange={changed(setWhat)} limit={LIMITS.what} rows={4}
        placeholder="I sent 1,000 sats and it stayed pending" />
      <Field label="Steps to make it happen again" value={steps} onChange={changed(setSteps)} limit={LIMITS.steps} rows={3}
        placeholder="1. Open Send 2. …" />
      {contactKept && (
        <Field label="Contact (email, X or Nostr)" value={contact} onChange={changed(setContact)} limit={LIMITS.contact}
          placeholder="Only if you'd like a reply" note="Not published. Only the maintainers can see it." />
      )}
      {tooLong && <p className="text-[12.5px] text-red-600 dark:text-red-400">This report is too long to send. Shorten it a little.</p>}
      <div className="flex justify-end pt-1">
        <PressDepth onClick={() => setStep("review")} disabled={!what.trim() || tooLong || !ref}>Review</PressDepth>
      </div>
    </section>
  );
}

// The page full screen, over the login screen or the wallet (its link
// `/#report`): × (Escape, the browser's back) goes back to what is under it.
export function ReportScreen({ screen, onClose }) {
  useBackSteps(1);
  const close = useRef(onClose);
  close.current = onClose;
  useEffect(() => {
    const onKey = (event) => {
      if (event.key !== "Escape" || event.defaultPrevented || event.isComposing) return;
      event.preventDefault();
      close.current();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);
  // What is under it takes no input meanwhile.
  useEffect(() => {
    const under = document.querySelector("main");
    if (!under) return;
    under.inert = true;
    return () => { under.inert = false; };
  }, []);
  return (
    <div role="dialog" aria-modal="true" aria-label="Report an issue"
      className="fixed inset-0 z-50 overflow-y-auto bg-white px-6 pb-[max(16px,env(safe-area-inset-bottom))] pt-[max(48px,calc(env(safe-area-inset-top)+36px))] dark:bg-black">
      <div className="fixed right-4 top-[max(12px,env(safe-area-inset-top))]">
        <FlatClose label="Close report an issue" onClick={onClose} />
      </div>
      <div className="mx-auto w-full max-w-[400px]">
        <ReportPage screen={screen} onDone={onClose} />
      </div>
    </div>
  );
}
