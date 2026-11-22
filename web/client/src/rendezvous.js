// Rendezvous over the courier: a payment link passes a message
// each way between two browsers through this network's courier, so the app
// needs no server of its own. A link carries a random secret, after the `#`
// so it never reaches a server. The secret names one courier mailbox per
// direction, SHA-256("glass rendezvous <direction>" ‖ secret), and keys the
// messages with AES-GCM under SHA-256("glass rendezvous key" ‖ secret): the
// courier holds only opaque bytes, and only whoever has the link can read or
// write them. Messages wait in the courier for its proof lifetime (a week),
// so neither side has to be online when the other writes.
//
// Directions: "payer", what the payer reads (the payee's request); "payee",
// what the payee reads.

const network = JSON.parse(document.getElementById("network").textContent);
const POLL_MS = 1500;
const encoder = new TextEncoder();

async function hash(tag, secret) {
  return new Uint8Array(await crypto.subtle.digest("SHA-256", encoder.encode(`glass rendezvous ${tag}${secret}`)));
}

function hex(bytes) {
  return [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function key(secret) {
  return hash("key", secret).then((raw) => crypto.subtle.importKey("raw", raw, "AES-GCM", false, ["encrypt", "decrypt"]));
}

async function mailbox(direction, secret) {
  if (!network.courier) throw new Error("This network has no courier to meet through");
  return `${network.courier}/${hex(await hash(direction, secret))}`;
}

// Post `message` (JSON) for the side reading `direction`. An optional
// `dispatch` callback controls when the prepared fetch starts.
export async function post(secret, direction, message, { signal, dispatch } = {}) {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const sealed = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, await key(secret), encoder.encode(JSON.stringify(message)));
  const body = new Uint8Array(12 + sealed.byteLength);
  body.set(iv);
  body.set(new Uint8Array(sealed), 12);
  const url = await mailbox(direction, secret);
  const send = () => fetch(url, {
    method: "POST",
    headers: { "Content-Type": "application/octet-stream" },
    body,
    signal,
  });
  const res = await (dispatch ? dispatch(send) : send());
  // `status`: the courier answered, so whether it kept the message is known
  // from it (a 4xx kept nothing).
  if (!res.ok) throw Object.assign(new Error(`The courier refused the message (${res.status})`), { status: res.status });
}

// Call `onMessage` with each message for `direction`, those already waiting
// first, until `signal` aborts. A message that does not decrypt (not from
// this link) is skipped; `onError` hears of a courier it cannot reach.
export function watch(secret, direction, onMessage, signal, onError = () => {}) {
  const seen = new Set();
  (async () => {
    const url = await mailbox(direction, secret);
    const cipher = await key(secret);
    while (!signal.aborted) {
      try {
        const res = await fetch(url, { signal });
        const { entries = [] } = res.ok ? await res.json() : {};
        for (const { id } of entries) {
          if (seen.has(id) || signal.aborted) continue;
          const entry = await fetch(`${url}/${id}`, { signal });
          // A failed fetch is tried again on the next poll.
          if (!entry.ok) continue;
          const bytes = new Uint8Array(await entry.arrayBuffer());
          seen.add(id);
          try {
            const plain = await crypto.subtle.decrypt({ name: "AES-GCM", iv: bytes.slice(0, 12) }, cipher, bytes.slice(12));
            onMessage(JSON.parse(new TextDecoder().decode(plain)));
          } catch {}
        }
      } catch (e) {
        if (signal.aborted) return;
        onError(e);
      }
      await new Promise((resolve) => setTimeout(resolve, POLL_MS));
    }
  })().catch((e) => onError(e));
}
