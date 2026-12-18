// Anonymous onboarding metrics: a bare `POST <metrics>/<milestone>`, with no
// body, the first time this browser's wallet reaches each milestone
// (`wallet_created`, `first_coin_received`, `first_payment_sent`,
// `backup_restored`), to the wallet server that `metrics` in network.json
// names; without it nothing is sent. A flag in localStorage keeps each to
// once. Failures are ignored: the wallet never waits on this.

const network = JSON.parse(document.getElementById("network").textContent);

export function milestone(name) {
  if (!network.metrics) return;
  const key = `shielded_csv_metric_${name}`;
  try {
    if (localStorage.getItem(key)) return;
    localStorage.setItem(key, "1");
  } catch {
    return;
  }
  fetch(`${network.metrics}/${name}`, { method: "POST" }).catch(() => {});
}
