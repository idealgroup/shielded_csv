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
# directories of earlier builds stay: `save` moves them out of the app that is
# about to be removed, into <kept>, and `restore` puts the newest five of
# them back beside the new build's and drops the rest with <kept>. A deploy of
# an unchanged module has the same directory, and keeps nothing more.
set -eu
mode=$1
sdk=$2/dist/sdk
kept=$3
case $mode in
  save)
    mkdir -p "$kept"
    [ -d "$sdk" ] || exit 0
    for build in "$sdk"/*/; do
      if [ -d "$build" ]; then mv "$build" "$kept"/; fi
    done
    ;;
  restore)
    [ -d "$kept" ] || exit 0
    if [ -d "$sdk" ]; then
      back=0
      # Newest first, by the time each was built. Their names are hex.
      for build in $(ls -1t "$kept"); do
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
