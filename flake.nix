{
  description = "Synchronized mpv playback over WebSocket";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

        rust = pkgs.rust-bin.stable.latest.default;
        rustTarget = pkgs.stdenv.hostPlatform.rust.cargoShortTarget;

        mpvsync = pkgs.rustPlatform.buildRustPackage {
          pname = "mpvsync";
          version = "0.1.0";

          src = pkgs.lib.cleanSourceWith {
            src = ./mpvsync;
            filter = path: type:
              let
                base = baseNameOf path;
              in
                !(base == "target" || base == ".git");
          };

          cargoLock = {
            lockFile = ./mpvsync/Cargo.lock;
          };

          nativeBuildInputs = with pkgs; [
            pkg-config
          ];

          # C plugin linking is handled by mpv at load time.
          postInstall = ''
            install -Dm755 "target/${rustTarget}/release/libmpvsync.so" \
              "$out/lib/libmpvsync.so"
          '';

          meta = with pkgs.lib; {
            description = "mpv C plugin for synchronized watch-along rooms";
            homepage = "https://github.com/ontake/mpvsync";
            license = licenses.mit;
            platforms = platforms.linux;
          };
        };
      in
      {
        packages = {
          default = mpvsync;
          mpvsync = mpvsync;
        };

        devShells.default = pkgs.mkShell {
          packages = [
            rust
            pkgs.cargo-watch
            pkgs.rust-analyzer
          ];
        };

        formatter = pkgs.nixpkgs-fmt;
      });
}