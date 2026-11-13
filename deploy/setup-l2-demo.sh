#!/usr/bin/env bash
# Set up and deploy the validator-sequenced demo on the main VPS, next to the
# first network, from your own machine. Idempotent: rerun it after a failure
# and it picks up where it left off (keys already made are kept).
#
#   deploy/setup-l2-demo.sh [--host HOST] [--scan-start-height HEIGHT] [--no-deploy]
#
# It makes the network's keys locally (validator, publisher and the DA
# funding key, kept under ~/.glass-l2-demo, mode 600, never printed), makes
# a dedicated ssh key for the deploy and installs it in root's
# authorized_keys on the host over your own ssh access, opens 8443 in ufw
# there if ufw is on, creates the `l2-demo` GitHub Environment with every
# variable and secret the workflow in .github/workflows/deploy-l2.yml reads,
# runs that workflow on the validator-demo branch and watches it, then
# prints the DA address to fund and checks the first network is untouched.
#
# Needs: gh (logged in: `gh auth login`, scopes repo + workflow), openssl,
# ssh with root access and a verified host identity in known_hosts. The runner's
# host pin is read through authenticated SSH. HOST defaults to main's
# DEPLOY_HOST variable. Nothing here touches main, its deploy settings,
# or chat-demo.
set -euo pipefail

host=""
deploy=1
scan_start_height=""
while [ $# -gt 0 ]; do
  case "$1" in
    --host) host="$2"; shift 2 ;;
    --scan-start-height) scan_start_height="$2"; shift 2 ;;
    --no-deploy) deploy=0; shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 64 ;;
  esac
done

dir="${L2_DEMO_DIR:-$HOME/.glass-l2-demo}"
env_name="l2-demo"
branch="validator-demo"
say() { printf '\n==> %s\n' "$*"; }
die() { echo "error: $*" >&2; exit 1; }

for tool in gh openssl ssh ssh-keygen curl; do
  command -v "$tool" >/dev/null || die "$tool is not installed"
done
gh auth status >/dev/null 2>&1 || die "gh is not logged in; run: gh auth login   (scopes: repo, workflow)"
repo=$(gh repo view --json nameWithOwner -q .nameWithOwner)
say "Repository: $repo"

# ---------------------------------------------------------------- host ----
# Main's deploy reads the repository-level DEPLOY_* variables (an Environment
# named web, if one is ever made, takes precedence).
main_var() { gh variable get "$1" --env web 2>/dev/null || gh variable get "$1" 2>/dev/null || true; }
if [ -z "$host" ]; then
  host=$(main_var DEPLOY_HOST)
  [ -n "$host" ] || die "pass --host HOST (no DEPLOY_HOST variable is readable here)"
fi
# This read-only check allows correction of an unused first attempt, including
# its startup caches. The installer repeats it with the node stopped before reset.
can_correct_first_config() {
  ssh -o StrictHostKeyChecking=yes "root@$host" python3 - /etc/glasscoins /var/lib/glasscoins/node-l2 < "$(dirname "$0")/check-l2-uncommitted.py"
}
saved_origin=$(gh variable get L2_SCAN_START_HEIGHT --env "$env_name" 2>/dev/null || true)
if [ -z "$scan_start_height" ]; then scan_start_height=$saved_origin; fi
[[ "$scan_start_height" =~ ^(0|[1-9][0-9]*)$ ]] && [ "$scan_start_height" -le 4294967295 ] || die "pass --scan-start-height HEIGHT: use a verified origin"
if [ -n "$saved_origin" ] && [ "$saved_origin" != "$scan_start_height" ]; then
  can_correct_first_config || die "refusing to change the existing network scan origin"
fi
saved_validator=$(gh variable get L2_VALIDATOR_PUBKEY --env "$env_name" 2>/dev/null || true)
saved_publisher=$(gh variable get L2_PUBLISHER_PUBKEY --env "$env_name" 2>/dev/null || true)
if [ -n "$saved_validator$saved_publisher" ]; then
  for name in validator publisher da; do
    [ -s "$dir/$name.secret" ] && [ -s "$dir/$name.pub" ] || die "existing network: restore its original local key files; refusing to generate replacement keys"
  done
  if [ "$(cat "$dir/validator.pub")" != "$saved_validator" ] || [ "$(cat "$dir/publisher.pub")" != "$saved_publisher" ]; then
    can_correct_first_config || die "local keys do not match the existing network"
  fi
else
  # Missing Environment variables do not authorize replacing a deployed node.
  remote_state=$(ssh -o StrictHostKeyChecking=yes "root@$host" 'if test -f /etc/glasscoins/glass_coins_l2.toml; then echo exists; else echo absent; fi') || die "could not inspect deployed network over SSH"
  [ "$remote_state" = absent ] || die "deployed network exists: restore its Environment and keys before setup"
fi
say "Host: $host"

mkdir -p "$dir" && chmod 700 "$dir"

# --------------------------------------------------- network's keys ----
# A secp256k1 key as the node reads it: the secret as 32 bytes of hex, the
# public key as its 32-byte x coordinate (what Taproot and the node's config
# use). openssl prints the private scalar with a leading 00 when its top bit
# is set and drops leading zero bytes, so it is normalised to 64 hex digits.
make_key() { # name -> writes $dir/name.secret and $dir/name.pub
  local name="$1" txt priv pub
  if [ -s "$dir/$name.secret" ] && [ -s "$dir/$name.pub" ]; then
    echo "  $name key: kept"
    return
  fi
  txt=$(openssl ecparam -name secp256k1 -genkey -noout | openssl ec -text -noout 2>/dev/null)
  priv=$(printf '%s\n' "$txt" | sed -n '/^priv:/,/^pub:/p' | grep -Ev '^(priv|pub):' | tr -d ' :\n')
  pub=$(printf '%s\n' "$txt" | sed -n '/^pub:/,/^ASN1 OID/p' | grep -Ev '^(pub:|ASN1)' | tr -d ' :\n')
  priv=${priv#00}
  while [ ${#priv} -lt 64 ]; do priv="0$priv"; done
  [ ${#priv} -eq 64 ] || die "unexpected private key length for $name"
  [ "${pub:0:2}" = 04 ] && [ ${#pub} -eq 130 ] || die "unexpected public key encoding for $name"
  (umask 077; printf '%s\n' "$priv" > "$dir/$name.secret")
  printf '%s\n' "${pub:2:64}" > "$dir/$name.pub"
  echo "  $name key: made"
}
say "Network keys in $dir"
make_key validator
make_key publisher
make_key da

# ------------------------------------------------------ deploy ssh key ----
say "Deploy ssh key"
if [ ! -s "$dir/deploy_key" ]; then
  ssh-keygen -q -t ed25519 -N "" -C "glasscoins l2-demo deploy" -f "$dir/deploy_key"
  echo "  made $dir/deploy_key"
fi
pubkey=$(cat "$dir/deploy_key.pub")
if ssh -o StrictHostKeyChecking=yes -o BatchMode=yes -o ConnectTimeout=10 -i "$dir/deploy_key" -o IdentitiesOnly=yes "root@$host" true 2>/dev/null; then
  echo "  already accepted by root@$host"
else
  echo "  installing it in root@$host's authorized_keys with your own ssh access"
  ssh -o StrictHostKeyChecking=yes "root@$host" "mkdir -p -m 700 ~/.ssh && grep -qxF '$pubkey' ~/.ssh/authorized_keys 2>/dev/null || echo '$pubkey' >> ~/.ssh/authorized_keys"
fi

# ------------------------------------------------------ host firewall ----
say "Port 8443 on the host"
ssh -o StrictHostKeyChecking=yes "root@$host" '
  if command -v ufw >/dev/null && ufw status | grep -q "^Status: active"; then
    ufw allow 8443/tcp >/dev/null && echo "  ufw: 8443/tcp allowed"
  else
    echo "  ufw not active; nothing to do on the host"
  fi
  systemctl is-active --quiet caddy && echo "  caddy: running" || echo "  WARNING: caddy is not running; the main deploy must have run first"
'
cat <<EOF
  If the server has a Hetzner Cloud Firewall attached, 8443 must be opened
  there as well (Cloud Console -> Firewalls -> its firewall -> Add rule:
  inbound, TCP, port 8443, any IPv4 + IPv6), or with the hcloud CLI:
    hcloud firewall add-rule FIREWALL --direction in --protocol tcp --port 8443 --source-ips 0.0.0.0/0 --source-ips ::/0
  The deploy's final health check fails with a timeout if it is closed.
EOF

# --------------------------------------------------- GitHub Environment ----
# The operator's SSH access above established this host's identity. Read its
# public key through that authenticated channel, with host checking required;
# a fresh unauthenticated scan must never replace the runner's trust anchor.
server_key=$(ssh -o StrictHostKeyChecking=yes "root@$host" 'cat /etc/ssh/ssh_host_ed25519_key.pub') || die "could not read the authenticated SSH host key"
[[ "$server_key" != *$'\n'* ]] || die "malformed authenticated SSH host key: expected one key"
read -r key_type key_data key_comment <<< "$server_key"
[ "$key_type" = ssh-ed25519 ] && [ -n "$key_data" ] || die "malformed authenticated SSH host key: expected ed25519"
printf '%s %s\n' "$key_type" "$key_data" | ssh-keygen -lf - >/dev/null 2>&1 || die "malformed authenticated SSH host key"
host_key="$host $key_type $key_data"
say "GitHub Environment $env_name"
# Never PUT an existing Environment: omitted protection fields are reset.
if ! gh api "repos/$repo/environments/$env_name" >/dev/null; then
  environments=$(gh api --paginate "repos/$repo/environments" --jq '.environments[].name') || die "cannot inspect Environments"
  if printf '%s\n' "$environments" | grep -qxF "$env_name"; then
    die "cannot read existing Environment; refusing to overwrite protections"
  fi
  gh api -X PUT "repos/$repo/environments/$env_name" >/dev/null
fi
echo "  DEPLOY_HOST_KEY from authenticated SSH"
gh variable set L2_SCAN_START_HEIGHT --env "$env_name" --body "$scan_start_height"
gh variable set DEPLOY_HOST --env "$env_name" --body "$host"
gh variable set DEPLOY_HOST_KEY --env "$env_name" --body "$host_key"
gh variable set L2_VALIDATOR_PUBKEY --env "$env_name" --body "$(cat "$dir/validator.pub")"
gh variable set L2_PUBLISHER_PUBKEY --env "$env_name" --body "$(cat "$dir/publisher.pub")"
gh secret set DEPLOY_SSH_KEY --env "$env_name" < "$dir/deploy_key"
gh secret set GLASS_L2_VALIDATOR_SECRET --env "$env_name" < "$dir/validator.secret"
gh secret set GLASS_L2_PUBLISHER_SECRET --env "$env_name" < "$dir/publisher.secret"
gh secret set GLASS_L2_DA_SECRET --env "$env_name" < "$dir/da.secret"
echo "  5 variables and 4 secrets set"

[ "$deploy" -eq 1 ] || { say "Done (--no-deploy). Run the workflow: gh workflow run deploy-l2.yml --ref $branch"; exit 0; }

# -------------------------------------------------------------- deploy ----
say "Deploying from $branch"
before=$(curl -fsS "https://$host/network.json") || die "main network is unreachable before deployment"
# Modern gh returns the dispatched URL. Never guess from the newest run.
dispatch=$(gh workflow run deploy-l2.yml --ref "$branch") || die "dispatch failed"
run_id=$(printf '%s\n' "$dispatch" | sed -n "s#.*https://github.com/$repo/actions/runs/\([0-9][0-9]*\).*#\1#p")
[[ "$run_id" =~ ^[0-9]+$ ]] || die "workflow dispatched, but gh returned no exact run URL; inspect Actions manually or upgrade gh"
echo "  run $run_id: https://github.com/$repo/actions/runs/$run_id"
if ! gh run watch "$run_id" --exit-status; then
  gh run view "$run_id" --log-failed | tail -60
  die "the deploy failed; the failed step's log is above"
fi

# -------------------------------------------------------------- verify ----
say "Checks"
after=$(curl -fsS "https://$host/network.json") || die "main network is unreachable after deployment"
if [ -n "$before" ] && [ "$before" = "$after" ]; then
  echo "  first network: https://$host/network.json unchanged"
else
  echo "  WARNING: https://$host/network.json changed or was unreachable ($before -> $after)"
fi
curl -fsS -o /dev/null "https://$host:8443/network.json" && echo "  L2 wallet:   https://$host:8443/"
curl -fsS -o /dev/null "https://$host:8443/explorer-api/status" && echo "  L2 explorer: https://$host:8443/explorer"
ssh -o StrictHostKeyChecking=yes "root@$host" 'systemctl is-active glasscoins-node glasscoins-app glasscoins-node-l2 glasscoins-app-l2 | paste -sd" " | sed "s/^/  units (node app node-l2 app-l2): /"'

say "Fund the L2 network's DA key"
addr=$(ssh -o StrictHostKeyChecking=yes "root@$host" "journalctl -u glasscoins-node-l2 --no-pager -o cat | grep -m1 'publisher address' | sed 's/.*publisher address: *//'" || true)
if [ -n "$addr" ]; then
  echo "  send MutinyNet sats to: $addr"
  echo "  faucet: https://faucet.mutinynet.com"
  echo "  Until then payments work end to end but batches stay unposted (the node retries)."
else
  echo "  the node has not printed its address yet; later run:"
  echo "    ssh root@$host journalctl -u glasscoins-node-l2 | grep 'publisher address'"
fi
