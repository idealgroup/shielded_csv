// The answer the public site gives while a service behind it restarts
// (deploy/mainnet/README.md, Restarts): Caddy answers in the service's place
// `503` with `X-Maintenance: restart`, `Retry-After` and, to anything but a
// page load, the JSON `{"maintenance":"restart","retry_after":60}`. A `503`
// a service gives itself carries no marker and stays that service's answer.
// The app says the service is restarting instead of showing a failure. A
// request that met the answer mostly did not reach the service, but one in
// flight when the service stopped may have been handled, so nothing is sent
// again on that account, and what retries on its own retries as before.

export const MAINTENANCE_HEADER = "X-Maintenance";
export const RESTARTING = "The service is restarting. Back in a minute.";

// Whether `response` (a fetch Response, or anything with `status` and
// `headers.get`) is that answer. `body`, its JSON where the caller read it,
// stands in for a header the caller could not read.
export function isRestarting(response, body) {
  if (response?.status !== 503) return false;
  let marker = null;
  try {
    marker = response.headers?.get?.(MAINTENANCE_HEADER) ?? null;
  } catch {}
  return marker === "restart" || (body !== null && typeof body === "object" && body.maintenance === "restart");
}

// The error a call that met the answer fails with: `restarting` set, the
// message the app shows.
export function restartingError(cause) {
  const error = new Error(RESTARTING, cause === undefined ? undefined : { cause });
  error.restarting = true;
  return error;
}

// Whether `error` failed on that answer.
export const restarted = (error) => error?.restarting === true;

// The answers seen through each watched global's `fetch` (`watchRestarts`).
let seen = 0;
const watched = new WeakSet();

// Count the restart answers `scope.fetch` gets, leaving every request and
// response as it is. Calls that make their requests inside the wallet module
// cannot read the answer themselves: `restartsSeen` before such a call and
// `duringRestart` after its failure tell whether a `503` it failed on may
// have been one. Watching the same global twice counts once.
export function watchRestarts(scope) {
  if (!scope || typeof scope.fetch !== "function" || watched.has(scope)) return;
  watched.add(scope);
  const fetch = scope.fetch;
  scope.fetch = function (...args) {
    return fetch.apply(this, args).then((response) => {
      if (isRestarting(response)) seen++;
      return response;
    });
  };
}

export const restartsSeen = () => seen;

// `error` as the app shows it when the module says a service's `503`
// caused it (`serviceUnavailable`) and a restart answer arrived since
// `since` (`restartsSeen`): a copy that is `restarting`, with the message
// to show and everything else `error` carried (`paymentOutcome`, codes),
// the original as its `cause`. The count is the worker's, shared with the
// calls that ran meanwhile, so it cannot tell which `503` was this call's;
// a failure with another cause (no funds, a refusal, a local check) keeps
// its own words. Any other error is returned as it is.
export function duringRestart(error, since) {
  if (seen === since || error?.serviceUnavailable !== true || restarted(error)) return error;
  const failure = restartingError(error);
  if (error !== null && (typeof error === "object" || typeof error === "function")) {
    failure.name = error.name ?? "Error";
    for (const key of Reflect.ownKeys(error)) {
      if (key === "message" || key === "stack" || key === "cause" || key === "restarting") continue;
      const descriptor = Object.getOwnPropertyDescriptor(error, key);
      if (descriptor) Object.defineProperty(failure, key, descriptor);
    }
  }
  return failure;
}
