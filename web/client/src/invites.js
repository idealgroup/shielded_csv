const INVITE_ID = /^[a-f0-9]{32}$/;
const HOST_SECRET = /^[a-f0-9]{64}$/;
const SIGN_IN_KEY = "glass_x_invite_sign_in";

const hex = (bytes) => Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");

export function randomHex(bytes) {
  return hex(crypto.getRandomValues(new Uint8Array(bytes)));
}

export async function inviteCredentials() {
  const secret = randomHex(32);
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(secret));
  return { id: hex(new Uint8Array(digest, 0, 16)), secret };
}

export function inviteLink(location, id) {
  const url = new URL(location);
  url.search = "";
  url.hash = new URLSearchParams({ invite: id });
  return url.href;
}

export function readInviteLink(hash, storage) {
  const params = new URLSearchParams(hash.slice(1));
  const id = params.get("invite");
  if (!id || !INVITE_ID.test(id)) return null;
  const outcome = params.get("signup");
  let code = null;
  try {
    if (outcome === "verified" && storage.getItem(SIGN_IN_KEY) === id) code = params.get("join_code");
    if (outcome) storage.removeItem(SIGN_IN_KEY);
  } catch {
    // The invitation can still be opened without session storage.
  }
  return { id, outcome, code };
}

export function rememberInviteSignIn(storage, id) {
  storage.setItem(SIGN_IN_KEY, id);
}

export function readHostedInvite(raw) {
  if (raw === null) return null;
  const saved = JSON.parse(raw);
  if (!INVITE_ID.test(saved?.id ?? "") || !HOST_SECRET.test(saved?.secret ?? "") ||
      !Number.isSafeInteger(saved.requestedAt) || typeof saved.created !== "boolean" ||
      !(saved.install === null || typeof saved.install === "string")) {
    throw new Error("Saved invitation could not be read");
  }
  return saved;
}

export function inviteApi(names) {
  const base = names?.replace(/\/+$/, "");
  const url = (path = "") => `${base}/invites${path}`;
  const request = async (path, data) => {
    if (!base) throw new Error("Listener signups are unavailable on this network.");
    const response = await fetch(url(path), {
      signal: AbortSignal.timeout(15_000),
      cache: "no-store",
      ...(data && { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(data) }),
    });
    const result = await response.json().catch(() => null);
    if (!response.ok || !result) {
      const code = result?.error;
      const messages = {
        invite: "This invitation is no longer available.",
        closed: "Signups are closed.",
        full: "There is no more room for signups.",
        sign_in: "Your sign-in expired. Sign in with X again.",
      };
      throw Object.assign(new Error(messages[code] ?? "The signup service is unavailable. Try again."), { code });
    }
    return result;
  };
  return {
    available: () => base ? request("").then((r) => r.enabled === true, () => false) : Promise.resolve(false),
    status: (id) => request(`/${id}`),
    login: (id) => url(`/${id}/login`),
    host: ({ id, secret }, action) => request("/host", { id, secret, action }),
    join: (id, code) => request("/join", { id, code }),
  };
}
