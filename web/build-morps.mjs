// Produce the public directory for the network in client/network.json. A mainnet
// release checks its keys with the very same native CLI that goes in release.tar.
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

export function prepareMorpsKeys(morpsKey) {
  const keys = "client/morps-keys.bin";
  const selected = process.env.GLASS_BUILD_CLI;
  const command = selected ? path.resolve(selected) : "cargo";
  const prefix = selected ? [] : ["run", "--quiet", "--release", "--locked", "-p", "glass-cli", "--bin", "glass", "--"];
  const morps = (action) => execFileSync(command, [...prefix, "morps", action, path.join("web", keys)],
    { cwd: "..", encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] }).trim();

  const held = fs.existsSync(keys) ? morps("key") : null;
  const built = held === morpsKey ? held : morps("keygen");
  if (built !== morpsKey) {
    throw new Error(`this build's MORPS key ${built} is not the network's morps_key ${morpsKey}`);
  }
  return keys;
}
