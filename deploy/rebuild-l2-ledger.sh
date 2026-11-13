#!/usr/bin/env bash
# Run only while glasscoins-node-l2 is stopped. Keep the publisher queue and
# signed-block log IN PLACE: even an interrupted reset must never hide them
# from the next startup. The shared ledger and publisher use archive/.
set -euo pipefail
ledger_dir=$1
backup_dir=$2
mkdir -p "$backup_dir"
shopt -s dotglob nullglob
for entry in "$ledger_dir"/*; do
  case "${entry##*/}" in
    queue.bin|bundles.jsonl) continue ;;
  esac
  mv "$entry" "$backup_dir/"
done
