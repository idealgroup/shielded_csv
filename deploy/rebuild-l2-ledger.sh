#!/usr/bin/env bash
# Run only while the node is stopped. Keep the publisher queue, the
# signed-block log and the DA publication records IN PLACE: even an
# interrupted reset must never hide them from the next startup. The records
# name the output each outstanding publication is anchored on; without them
# a retry would fund a second landing while the first may still confirm.
# The shared ledger and publisher use archive/.
#
# With `new-network` as a third argument the log, the queue and the records
# go to the backup as well. That is for one case only: the node exited with status 66,
# its own word that the log is of another consensus version, whose network
# this binary cannot continue. Nothing else justifies it.
set -euo pipefail
ledger_dir=$1
backup_dir=$2
mode=${3:-}
[ -z "$mode" ] || [ "$mode" = new-network ] || { echo "unknown mode: $mode" >&2; exit 1; }
mkdir -p "$backup_dir"
shopt -s dotglob nullglob
for entry in "$ledger_dir"/*; do
  if [ -z "$mode" ]; then
    case "${entry##*/}" in
      queue.bin|bundles.jsonl|da-publications.json) continue ;;
    esac
  fi
  mv "$entry" "$backup_dir/"
done
