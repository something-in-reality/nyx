# A NixOS machine without the C++ Nix: `nix.package` is nyx.
{ self, pkgs }:
let
  expression = pkgs.writeText "default.nix" ''
    let
      build = name: derivation {
        inherit name;
        system = builtins.currentSystem;
        builder = "/bin/sh";
        args = [ "-c" "echo ''${name} > $out" ];
      };
    in
    {
      old = build "old";
      new = build "new";
      other = build "other";
    }
  '';
in
pkgs.testers.runNixOSTest {
  name = "nyx-system";
  nodes.machine =
    { lib, pkgs, ... }:
    {
      imports = [ self.nixosModules.default ];
      nix.package = self.packages.${pkgs.stdenv.hostPlatform.system}.nix;
      virtualisation.writableStore = true;
      virtualisation.useNixStoreImage = true;
      virtualisation.memorySize = 2048;
      # The manual is built with the C++ Nix, and these are written for it.
      documentation.nixos.enable = false;
      system.tools.nixos-rebuild.enable = false;
      system.tools.nixos-option.enable = false;
      nix.settings = {
        substituters = lib.mkForce [ ];
        trusted-users = [ "alice" ];
      };
      nix.gc = {
        automatic = true;
        options = "--delete-older-than 30d";
      };
      users.users.alice.isNormalUser = true;
      services.openssh.enable = true;
      environment.etc."expression.nix".source = expression;
      specialisation.other.configuration.environment.etc.other.text = "other";
    };
  testScript = builtins.readFile ./system.py;
}
