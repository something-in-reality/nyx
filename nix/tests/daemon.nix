# A NixOS machine whose store nyx serves, and the client of the C++ Nix.
#
# The specialisation `nix` has the daemon of Nix, to which and from which the machine switches.
{ self, pkgs }:
let
  shell = "${pkgs.busybox-sandbox-shell}/bin/busybox";
  # The builders use the shell of the sandbox only.
  derivations = pkgs.writeText "default.nix" ''
    let
      build = name: script: derivation {
        inherit name;
        system = builtins.currentSystem;
        builder = "/bin/sh";
        args = [ "-c" script ];
      };
      chain = number:
        if number == 0 then build "chain-0" "echo > $out"
        else build "chain-''${toString number}" "echo ''${chain (number - 1)} > $out; i=0; while [ $i -lt 20000 ]; do echo $i; i=$((i+1)); done >> $out";
    in
    {
      user = build "user" "read uid _ < /proc/self/uid_map; echo $uid; while read -r line; do case $line in Uid*) echo $line;; esac; done < /proc/self/status; echo > $out";
    }
    // builtins.listToAttrs (map (seconds: rec {
      name = "slow-''${toString seconds}";
      value = build name "echo started; read -t ''${toString seconds} x <&2; echo > $out";
    }) [ 20 31 32 33 ])
    // {
      chain = chain 200;
      chain-3 = chain 3;
    }
  '';
in
pkgs.testers.runNixOSTest {
  name = "nyx-daemon";
  nodes.machine =
    { lib, pkgs, ... }:
    {
      imports = [ self.nixosModules.default ];
      virtualisation.writableStore = true;
      # In memory, it would not be there after a crash.
      virtualisation.writableStoreUseTmpfs = false;
      virtualisation.diskSize = 4096;
      virtualisation.useNixStoreImage = true;
      virtualisation.memorySize = 2048;
      nix.settings = {
        substituters = lib.mkForce [ ];
        experimental-features = [
          "nix-command"
          "flakes"
        ];
        trusted-users = [ "@wheel" ];
        max-jobs = 2;
      };
      nix.gc = {
        automatic = true;
        options = "--delete-older-than 30d";
      };
      users.users.alice = {
        isNormalUser = true;
        extraGroups = [ "wheel" ];
      };
      users.users.bob.isNormalUser = true;
      environment.etc."derivations.nix".source = derivations;
      environment.systemPackages = [ pkgs.python3 ];
      # The client of Nix would open the store itself as root.
      environment.variables.NIX_REMOTE = "daemon";
      systemd.services.nix-gc.environment.NIX_REMOTE = "daemon";
      specialisation.nix.configuration.nix.daemon.enable = true;
      specialisation.wrong.configuration.nix.extraOptions = "colour = blue";
      specialisation.wrong.configuration.nix.checkConfig = false;
    };
  testScript = builtins.readFile ./daemon.py;
}
