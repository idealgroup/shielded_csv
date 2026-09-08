# Deploying the node

Every push to `main` that passes CI builds a static `glass` and runs
`nix run .#deploy`, which renders the config with the node key, pushes
both to the host over SSH, and restarts `glass-node`. Caddy in front serves
`https://publisher.DOMAIN`, `https://vrpc.DOMAIN` and `https://archive.DOMAIN`.
Roll back by reverting on `main`, or deploy any binary by hand:
`NODE_SECRET=… nix run .#deploy -- HOST path/to/glass`.

1. DNS: `publisher.`, `vrpc.` and `archive.` (or `*`) under your domain
   pointing at the host. Firewall: 22, 80, 443.
2. `ssh-keygen -t ed25519 -N '' -f ci-deploy`
3. On the host, with Nix and a clone of this repository:
   `nix run . -- "$(cat ci-deploy.pub)" DOMAIN`
4. Repository secrets: `DEPLOY_HOST`, `DEPLOY_SSH_KEY` (contents of
   `ci-deploy`), `DEPLOY_KNOWN_HOSTS` (`ssh-keyscan HOST`), `NODE_SECRET`
   (`openssl rand -hex 32`; it is the funding, validator and publisher key).
5. Push to `main`. The node's log (`journalctl -u glass-node`) shows the
   publisher address to fund at <https://faucet.mutinynet.com/> and the
   validator pubkey wallets pin; wallets use `validator = …` and
   `publisher = "https://publisher.DOMAIN"` etc. in their `[wallet]` section.
