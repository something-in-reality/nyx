{
  description = "Nix in Rust";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      rust-overlay,
    }:
    let
      inherit (nixpkgs) lib;
      each =
        f:
        lib.genAttrs [ "aarch64-linux" "x86_64-linux" "aarch64-darwin" ] (
          platform: f nixpkgs.legacyPackages.${platform}
        );
      toolchain =
        pkgs: (rust-overlay.lib.mkRustBin { } pkgs).fromRustupToolchainFile ./rust-toolchain.toml;
    in
    {
      packages = each (
        pkgs:
        {
          default = pkgs.callPackage ./nix/package.nix {
            craneLib = (crane.mkLib pkgs).overrideToolchain toolchain;
          };
          nix = pkgs.callPackage ./nix/nix.nix {
            nyx = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          };
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
          # `sudo ./result/bin/nyx-test-macos` runs it, and changes the Mac while it runs.
          test-macos = import ./nix/tests/macos.nix {
            inherit self pkgs;
            isRoot = true;
          };
        }
      );
      nixosModules.default = import ./nix/nixos.nix self;
      checks = each (
        pkgs:
        {
          package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          daemon = import ./nix/tests/daemon.nix { inherit self pkgs; };
          functional = import ./nix/tests/functional.nix { inherit self pkgs; };
          system = import ./nix/tests/system.nix { inherit self pkgs; };
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
          macos = import ./nix/tests/macos.nix {
            inherit self pkgs;
            isRoot = false;
          };
        }
      );
      devShells = each (pkgs: {
        default = pkgs.mkShell {
          packages = [ (toolchain pkgs) ];
          # As in the package.
          env = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            NYX_SANDBOX_SHELL = "${pkgs.busybox-sandbox-shell}/bin/busybox";
          };
        };
        # For the tests that compare with the C++ Nix.
        comparisons = self.devShells.${pkgs.stdenv.hostPlatform.system}.default.overrideAttrs {
          CPP_NIX = "${pkgs.nix}/bin";
        };
      });
      formatter = each (pkgs: pkgs.nixfmt-tree);
    };
}
