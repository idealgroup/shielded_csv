// How long ago a moment was, in the wallet's short wording. Shared by the
// wallet and the faucet page, so it imports nothing.

export function timeAgo(dateStr) {
  const seconds = Math.floor((Date.now() - new Date(dateStr).getTime()) / 1000);
  if (seconds < 60) return "just now";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} min ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} hr ago`;
  const days = Math.floor(hours / 24);
  if (days < 30) return `${days} ${days === 1 ? "day" : "days"} ago`;
  const months = Math.floor(days / 30);
  return `${months} ${months === 1 ? "month" : "months"} ago`;
}

// A Unix time in seconds as an ISO string, or null where it is none. A time
// a courier lists may be anything; one out of a Date's range would make
// toISOString throw and freeze whatever renders it.
export function isoTime(seconds) {
  const date = new Date(Number(seconds) * 1000);
  return Number.isNaN(date.getTime()) ? null : date.toISOString();
}

// How long ago Unix time `seconds` was, or null where it is no time.
export function timeAgoAt(seconds) {
  const iso = isoTime(seconds);
  return iso && timeAgo(iso);
}
