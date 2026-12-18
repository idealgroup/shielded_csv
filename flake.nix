{
  description = "Shielded CSV: native, browser wallet and web app toolchain";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { nixpkgs, rust-overlay, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system:
        f (import nixpkgs { inherit system; overlays = [ rust-overlay.overlays.default ]; }));
    in
    {
      devShells = forAllSystems (pkgs:
        let
          # The version, components and wasm32 target rustup users and CI get.
          # flake.lock's rust-overlay must already know that version.
          rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          # The C dependencies (secp256k1-sys, blake2b) need a clang that
          # targets wasm32 and libc headers.
          clang = pkgs.llvmPackages.clang-unwrapped;
          wasiHeaders = pkgs.pkgsCross.wasi32.wasilibc.dev;
          nodejs = pkgs.nodejs_22;
          # The web app's npm packages, from web/package-lock.json.
          webModules = pkgs.importNpmLock.buildNodeModules {
            npmRoot = ./web;
            inherit nodejs;
          };
        in
        rec {
          default = pkgs.mkShell {
            packages = [
              rust
              clang
              pkgs.binaryen
              # Must match the wasm-bindgen version in Cargo.lock;
              # scripts/build-wasm.sh installs the right one when it does not.
              pkgs.wasm-bindgen-cli_0_2_127
              nodejs
              # Builds sdk/ (`npm run build` there); sdk/package-lock.json
              # pins the same version for a build outside this shell.
              pkgs.typescript
              pkgs.python3
              pkgs.importNpmLock.hooks.linkNodeModulesHook
              # The load scripts in load/, and the proxy the attack suite
              # puts in front of the node.
              pkgs.k6
              pkgs.caddy
            ];
            npmDeps = webModules;
            # Links web/node_modules to the packages above, wherever in the
            # repository the shell is entered.
            shellHook = ''
              npmRoot="$(git rev-parse --show-toplevel 2>/dev/null || pwd)/web"
              linkNodeModulesHook
            '';
            CC_wasm32_unknown_unknown = "${clang}/bin/clang";
            CFLAGS_wasm32_unknown_unknown = "-isystem ${wasiHeaders}/include/wasm32-wasip1";
            # Tells scripts/build-wasm.sh the toolchain is already here.
            SHIELDED_CSV_WASM_ENV = "1";
          };
          # The default shell plus what scripts/record-demo.sh needs
          # (`nix develop .#record`), kept apart because vhs brings a
          # browser: vhs films scripts/demo.sh, which lays its panes out in
          # tmux; ffmpeg and gifsicle trim and squeeze the capture into
          # docs/demo.gif. vhs types into the first `bash` on PATH and waits
          # for its prompt, which the stdenv's bash, built without readline,
          # prints garbled.
          record = default.overrideAttrs (old: {
            nativeBuildInputs = old.nativeBuildInputs ++ [
              pkgs.bashInteractive
              pkgs.vhs
              pkgs.ffmpeg
              pkgs.tmux
              pkgs.gifsicle
            ];
          });
        });
    };
}
