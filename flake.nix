{
  description = "Glass Coins: private payments on Bitcoin";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { nixpkgs, ... }:
    {
      apps = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          app =
            name: description: runtimeInputs: text: {
              type = "app";
              program = nixpkgs.lib.getExe (pkgs.writeShellApplication { inherit name runtimeInputs text; });
              meta = { inherit description; };
            };

          unit = pkgs.writeText "glass-node.service" ''
            [Unit]
            Description=Glass Coins node
            ConditionPathExists=/opt/glass/bin/glass

            [Service]
            User=glass
            ExecStart=/opt/glass/bin/glass node --config /etc/glass/glass_coins.toml
            Restart=always
            RestartSec=5s

            [Install]
            WantedBy=multi-user.target
          '';

          caddyfile = pkgs.writeText "Caddyfile" ''
            publisher.@DOMAIN@ {
              reverse_proxy 127.0.0.1:8080
            }
            vrpc.@DOMAIN@ {
              reverse_proxy 127.0.0.1:8090
            }
            archive.@DOMAIN@ {
              reverse_proxy 127.0.0.1:8100
            }
          '';
        in
        {
          # Prepares an Ubuntu host: `nix run . -- '<CI deploy public key>' <domain>`
          default = app "glass-install" "Set up this host to run the Glass Coins node" [ pkgs.coreutils pkgs.gnused ] ''
            [ "$(id -u)" = 0 ] || exec sudo "$0" "$@"
            [ $# = 2 ] || { echo "usage: nix run . -- '<CI deploy public key>' <domain>" >&2; exit 1; }

            id -u glass >/dev/null 2>&1 \
              || useradd --system --home-dir /var/lib/glass --shell /usr/sbin/nologin glass
            id -u deploy >/dev/null 2>&1 \
              || useradd --system --create-home --home-dir /home/deploy --shell /bin/sh deploy

            install -d -m 0700 -o deploy -g deploy /home/deploy/.ssh
            printf '%s\n' "$1" > /home/deploy/.ssh/authorized_keys
            chown deploy:deploy /home/deploy/.ssh/authorized_keys
            chmod 0600 /home/deploy/.ssh/authorized_keys
            echo 'deploy ALL=(root) NOPASSWD: /usr/bin/systemctl restart glass-node' > /etc/sudoers.d/glass-deploy
            chmod 0440 /etc/sudoers.d/glass-deploy
            visudo -cf /etc/sudoers.d/glass-deploy >/dev/null

            # deploy writes binary and config, glass reads them (setgid keeps the config in its group).
            install -d -m 0755 -o deploy -g deploy /opt/glass/bin
            install -d -m 2750 -o deploy -g glass /etc/glass
            install -d -m 0750 -o glass -g glass /var/lib/glass
            install -m 0644 ${unit} /etc/systemd/system/glass-node.service
            systemctl daemon-reload
            systemctl enable glass-node.service >/dev/null

            apt-get update -qq
            apt-get install -y -qq --no-install-recommends caddy
            sed "s/@DOMAIN@/$2/g" ${caddyfile} > /etc/caddy/Caddyfile
            systemctl reload-or-restart caddy.service
          '';

          # Puts a binary and the rendered config on the host and restarts the node:
          # `NODE_SECRET=… nix run .#deploy -- <host> <glass binary>` (CI does this on every green push to main).
          deploy = app "glass-deploy" "Deploy a glass binary to the node host" [ pkgs.coreutils pkgs.gnused pkgs.openssh ] ''
            [ $# = 2 ] || { echo "usage: NODE_SECRET=… nix run .#deploy -- <host> <glass binary>" >&2; exit 1; }
            config=$(mktemp)
            trap 'rm -f "$config"' EXIT
            sed "s/@NODE_SECRET@/''${NODE_SECRET:?}/g" ${./deploy/glass_coins.toml} > "$config"

            # A running binary cannot be overwritten in place: copy beside it and rename.
            scp "$2" "deploy@$1:/opt/glass/bin/glass.new"
            scp "$config" "deploy@$1:/etc/glass/glass_coins.toml.new"
            ssh "deploy@$1" '
              chmod 755 /opt/glass/bin/glass.new && mv -f /opt/glass/bin/glass.new /opt/glass/bin/glass &&
              chmod 640 /etc/glass/glass_coins.toml.new && mv -f /etc/glass/glass_coins.toml.new /etc/glass/glass_coins.toml &&
              sudo systemctl restart glass-node && sleep 5 && systemctl is-active --quiet glass-node'
          '';
        }
      );
    };
}
