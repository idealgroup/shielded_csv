import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const moduleUrl = new URL("../build-morps.mjs", import.meta.url).href;
const build = `import { prepareMorpsKeys } from ${JSON.stringify(moduleUrl)}; prepareMorpsKeys("family");`;

test("MORPS packaging uses the selected release CLI and leaves ordinary builds on locked Cargo", (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "web-morps-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const web = path.join(root, "web");
  fs.mkdirSync(path.join(web, "client"), { recursive: true });
  const selected = path.join(root, "selected glass");
  fs.writeFileSync(selected, `#!/bin/sh
set -eu
[ "$1" = morps ]
echo "$2" >> "$CALLS"
case "$2" in
  keygen) echo family > "$3" ;;
  key) test -f "$3" ;;
  *) exit 1 ;;
esac
cat "$3"
`, { mode: 0o755 });
  fs.writeFileSync(path.join(root, "cargo"), `#!/bin/sh
set -eu
echo "$*" >> "$CALLS"
while [ "$1" != "--" ]; do shift; done
shift
exec "$MOCK_CLI" "$@"
`, { mode: 0o755 });
  const calls = path.join(root, "calls");
  const env = { ...process.env, CALLS: calls, MOCK_CLI: selected, PATH: root + path.delimiter + process.env.PATH };
  const run = (env) => execFileSync(process.execPath, ["--input-type=module", "-e", build], { cwd: web, env });
  run({ ...env, GLASS_BUILD_CLI: selected });
  run({ ...env, GLASS_BUILD_CLI: selected });
  assert.equal(fs.readFileSync(calls, "utf8"), "keygen\nkey\n");

  fs.truncateSync(calls);
  delete env.GLASS_BUILD_CLI;
  run(env);
  assert.equal(fs.readFileSync(calls, "utf8"),
    "run --quiet --release --locked -p glass-cli --bin glass -- morps key web/client/morps-keys.bin\nkey\n");
});
