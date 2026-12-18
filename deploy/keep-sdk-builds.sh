#!/bin/sh
# Keeps earlier builds of the wallet module across a deploy of the app.
#
#   keep-sdk-builds.sh release <tarball>                   the release's build, from its manifest
#   keep-sdk-builds.sh save <app> <kept> <list>            before the old app is removed
#   keep-sdk-builds.sh restore <app> <kept> <list> <build> after the new one is unpacked
#   keep-sdk-builds.sh record <list> <build>               once the new app is in service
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
#
# Which builds were published, and in what order, is read from <list>, not
# from the app: the app's service user owns dist/sdk, and could write a
# build of its own there, named by its own hash, with any age, and change
# the unpacked app before `restore` reads it. <list> is the deployment's, in
# a directory only root writes: one build name per line, oldest first, the
# six newest that deploys published. `release` reads the new build's name
# from the manifest inside the release tarball itself, which stays in the
# deploy's own stage, and the deploy passes it to `restore` and `record`.
# `save` takes only the builds <list> names, newest first; `restore` puts
# back the newest five of those kept that are not the new build, and leaves
# <list> as it is. `record`, called once the new app is in service (a
# staging upgrade that rolls back never calls it), moves the new build to
# the end of <list> and drops all but the six newest entries, writing <list>
# whole through a temporary file. Without a <list> (the first deploy that
# keeps one) nothing earlier is kept, and `record` starts it. An entry for a
# build the old app does not hold is passed over.
#
# What is kept is served again from the new app, so `save` carries over
# only what the build wrote and only what it can check: the regular files
# shielded_csv_wallet.js and shielded_csv_wallet_bg.wasm, copied (never a link, nor
# anything else the directory holds), when they hash to the directory's
# name as web/build.mjs names it: the first 16 hex digits of the SHA-256 of
# the two files' own SHA-256s in hex, glue then wasm, each followed by a
# newline. A build that fails the check is not kept. Its compressed copies
# are not carried over: the .gz of each file is made again here from the
# file checked, and there is no .br, there being no brotli tool on the
# host, so the server sends those files gzipped or as they are.
set -eu
usage() {
  echo "usage: $0 release <tarball> | save <app> <kept> <list> | restore <app> <kept> <list> <build> | record <list> <build>" >&2
  exit 2
}
mode=${1:-}
case $mode in
  release) [ $# -eq 2 ] || usage ;;
  save) [ $# -eq 4 ] || usage ;;
  restore) [ $# -eq 5 ] || usage ;;
  record) [ $# -eq 3 ] || usage ;;
  *) usage ;;
esac
# A build name: hex digits, as web/build.mjs writes them.
hex() {
  case $1 in
    '' | *[!0-9a-f]*) echo "not a build name: $1" >&2; exit 1 ;;
  esac
}
# The builds <list> names, newest first, each a name in hex digits.
published() {
  [ -f "$list" ] || return 0
  grep -E '^[0-9a-f]+$' "$list" | sed -n '1!G;h;$p' || true
}
# The SHA-256 of standard input, as a line of 64 hex digits: sha256sum on
# the host, shasum where coreutils is missing (macOS, for the tests).
sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | cut -c1-64
  else
    shasum -a 256 | cut -c1-64
  fi
}
# Copy the build named $1 into <kept> when it checks out. The files are
# checked as copied, so one changed or swapped for a link while they are
# read is caught by the check, not trusted for having passed it before.
keep() {
  from=$sdk/$1
  part=$kept/.part
  rm -rf "$part"
  mkdir "$part"
  for file in shielded_csv_wallet.js shielded_csv_wallet_bg.wasm; do
    if [ -f "$from/$file" ] && [ ! -L "$from/$file" ]; then
      # One that cannot be read whole fails the check below.
      cp -p "$from/$file" "$part/$file" || true
    fi
  done
  if [ -f "$part/shielded_csv_wallet.js" ] && [ -f "$part/shielded_csv_wallet_bg.wasm" ] &&
    [ "$({ sha256 <"$part/shielded_csv_wallet.js"; sha256 <"$part/shielded_csv_wallet_bg.wasm"; } | sha256 | cut -c1-16)" = "$1" ]; then
    for file in shielded_csv_wallet.js shielded_csv_wallet_bg.wasm; do
      if ! gzip -9 -n -c "$part/$file" >"$part/$file.gz"; then
        rm -f "$part/$file.gz"
      fi
    done
    mv "$part" "$kept/$1"
  else
    rm -rf "$part"
  fi
}
case $mode in
  release)
    # {"glue":"<build>/shielded_csv_wallet.js",...}, as web/build.mjs writes it.
    new=$(tar -xzOf "$2" dist/sdk/manifest.json |
      sed -n 's/.*"glue":"\([^"/]*\)\/shielded_csv_wallet\.js".*/\1/p')
    hex "$new"
    echo "$new"
    ;;
  save)
    sdk=$2/dist/sdk kept=$3 list=$4
    rm -rf "$kept"
    mkdir -p "$kept"
    [ -d "$sdk" ] || exit 0
    for build in $(published); do
      if [ -d "$sdk/$build" ] && [ ! -L "$sdk/$build" ] && [ ! -e "$kept/$build" ]; then
        keep "$build"
      fi
    done
    ;;
  restore)
    sdk=$2/dist/sdk kept=$3 list=$4 new=$5
    hex "$new"
    [ -d "$sdk/$new" ] || { echo "$sdk holds no build $new" >&2; exit 1; }
    if [ -d "$kept" ]; then
      back=0
      for build in $(published); do
        if [ "$build" != "$new" ] && [ -d "$kept/$build" ] && [ ! -e "$sdk/$build" ] && [ "$back" -lt 5 ]; then
          mv "$kept/$build" "$sdk"/
          back=$((back + 1))
        fi
      done
    fi
    rm -rf "$kept"
    ;;
  record)
    list=$2 new=$3
    hex "$new"
    mkdir -p "$(dirname "$list")"
    {
      if [ -f "$list" ]; then grep -E '^[0-9a-f]+$' "$list" | grep -vx "$new" || true; fi
      echo "$new"
    } | tail -n 6 >"$list.new"
    chmod 644 "$list.new"
    mv "$list.new" "$list"
    ;;
esac
