#!/bin/sh
# Keeps earlier builds of the wallet module across a deploy of the app.
#
#   keep-sdk-builds.sh save <app> <kept>      before the old app is removed
#   keep-sdk-builds.sh restore <app> <kept>   after the new one is unpacked
#
# The app publishes the module for other sites under dist/sdk/<hash>/, a
# directory named by the module's content, beside dist/sdk/manifest.json,
# which names the current one (web/build.mjs). A page or server that read the
# manifest before a deploy still asks for the directory it named, so the
# directories of earlier builds stay: `save` copies them out of the app that
# is about to be replaced, into <kept>, and `restore` puts the newest five of
# them beside the new build's and drops the rest with <kept>. The old app
# keeps its own: a deploy that swaps directories falls back on it whole
# (deploy/staging/upgrade.sh). A deploy of an unchanged module has the same
# directory, and keeps nothing more.
set -eu
mode=$1
sdk=$2/dist/sdk
kept=$3
# The builds in a directory, newest first by the time each was built. A
# build is a directory named in hex digits. The app's service user owns
# dist/sdk, so whatever else is found there (a link, a name of another kind)
# is not taken for one, and is left behind with the old app.
builds() {
  for build in $(ls -1t "$1" | grep -E '^[0-9a-f]+$' || true); do
    if [ -d "$1/$build" ] && [ ! -L "$1/$build" ]; then echo "$build"; fi
  done
}
case $mode in
  save)
    mkdir -p "$kept"
    [ -d "$sdk" ] || exit 0
    for build in $(builds "$sdk"); do
      cp -a "$sdk/$build" "$kept"/
    done
    ;;
  restore)
    [ -d "$kept" ] || exit 0
    if [ -d "$sdk" ]; then
      back=0
      for build in $(builds "$kept"); do
        if [ ! -e "$sdk/$build" ] && [ "$back" -lt 5 ]; then
          mv "$kept/$build" "$sdk"/
          back=$((back + 1))
        fi
      done
    fi
    rm -rf "$kept"
    ;;
  *)
    echo "usage: $0 save|restore <app> <kept>" >&2
    exit 2
    ;;
esac
