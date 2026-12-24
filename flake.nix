{
  description = "Synchronized mpv playback over WebSocket";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      forAllSystems = f:
        nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ]
          (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: rec {
        mpvsync = pkgs.callPackage ./package.nix { };
        default = mpvsync;
      });

      overlays.default = final: prev: {
        mpvScripts = prev.mpvScripts // {
          mpvsync = final.callPackage ./package.nix { };
        };
      };

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc clippy rustfmt rust-analyzer cargo-watch pkg-config ];
        };
      });
    };
}
