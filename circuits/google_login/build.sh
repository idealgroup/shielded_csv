#!/bin/sh
# Compile the circuit and write google_login.json beside this script: the
# compiled program without its debug symbols and source map, which the page
# and the verifier do not read (and which name the build machine's paths).
# Needs nargo 1.0.0-beta.16 (`noirup -v 1.0.0-beta.16`) and Node.
set -eu
cd "$(dirname "$0")"
want="1.0.0-beta.16"
have="$(nargo --version | sed -n 's/^nargo version = //p')"
if [ "$have" != "$want" ]; then
  echo "nargo $want is required, found ${have:-none}" >&2
  exit 1
fi
nargo compile
node -e '
const fs = require("fs");
const { noir_version, hash, abi, bytecode } = JSON.parse(fs.readFileSync("target/google_login.json"));
fs.writeFileSync("google_login.json", JSON.stringify({ noir_version, hash, abi, bytecode }) + "\n");
'
