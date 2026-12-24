// Anonymous onboarding metrics: a bare `POST <metrics>/<milestone>`, with no
// body, the first time this browser's wallet reaches each milestone
// (`wallet_created`, `first_coin_received`, `first_payment_sent`,
// `backup_restored`), to the wallet server that `metrics` in network.json
// names; without it nothing is sent. A flag in localStorage keeps each to
// once. A post the server refuses for now (429, its request budget) was not
// counted, so its flag is removed and the milestone is sent the next time the
// wallet reaches it. Any other failure is ignored and not retried: the wallet
// never waits on this.

const network = JSON.parse(document.getElementById("network").textContent);

export function milestone(name) {
  if (!network.metrics) return;
  const key = `glass_metric_${name}`;
  try {
    if (localStorage.getItem(key)) return;
    localStorage.setItem(key, "1");
  } catch {
    return;
  }
  // The flag is set before the post, so calls made meanwhile send no second.
  fetch(`${network.metrics}/${name}`, { method: "POST" }).then((response) => {
    if (response.status === 429) localStorage.removeItem(key);
  }).catch(() => {});
}
