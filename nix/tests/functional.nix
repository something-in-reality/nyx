# The functional tests of Nix, whose client uses the store that nyx serves. They run as root, as a trusted user and as
# another user, each in a machine of its own, as in Nix: they leave things such as the channels of root. Tests that need
# another store than `/nix/store` skip themselves.
{ self, pkgs }:
let
  inherit (pkgs) lib;
  # What fails here and succeeds with the daemon of Nix, with the reason.
  excluded = {
    # Channels need the builder `builtin:unpack-channel`.
    "nix-channel" = "unpack-channel";
  };
  # It sets `extra-sandbox-paths`, which only a trusted user may. Without them two builders fail in place of one, and
  # nyx names the one that fails first, while Nix starts one after the other.
  excludedUntrusted.build = "extra-sandbox-paths";
  source = pkgs.nix.src;
  suites = [
    "ca"
    "flakes"
    "git"
    "main"
  ];
in
pkgs.testers.runNixOSTest {
  name = "nyx-functional";
  # An emulated machine takes half an hour for each user.
  globalTimeout = 4 * 60 * 60;
  nodes = lib.genAttrs [ "root" "alice" "bob" ] (
    _:
    { lib, pkgs, ... }:
    {
      imports = [ self.nixosModules.default ];
      virtualisation = {
        writableStore = true;
        useNixStoreImage = true;
        memorySize = 3072;
        diskSize = 4096;
        additionalPaths = [ pkgs.stdenv.shell ];
      };
      nix.settings = {
        substituters = lib.mkForce [ ];
        trusted-users = [ "alice" ];
      };
      users.users.alice.isNormalUser = true;
      users.users.bob.isNormalUser = true;
      environment.systemPackages = [
        pkgs.git
        pkgs.jq
        (pkgs.writeShellApplication {
          name = "run-suites";
          runtimeInputs = [
            pkgs.bash
            pkgs.coreutils
            pkgs.meson
            pkgs.ninja
          ];
          text = ''
            cd "$(mktemp -d)"
            cp -r ${source} nix
            chmod -R +w nix
            # Its value is empty, with which root would use the store itself.
            sed -i "/'NIX_REMOTE' :/s/:.*/: 'daemon',/" nix/tests/functional/meson.build
            grep -qF "'NIX_REMOTE' : 'daemon'," nix/tests/functional/meson.build
            export isTestOnNixOS=1 NIX_STORE=${builtins.storeDir}
            meson setup nix/tests/functional build > /dev/null
            cd build
            meson test --no-rebuild --num-processes 1 --timeout-multiplier 10 ${
              lib.concatMapStringsSep " " (it: "--suite ${it}") suites
            } > /dev/null || true
            jq --raw-output '[.name, .result] | join(" ")' meson-logs/testlog.json
            jq --raw-output 'select(.result == "FAIL" or .result == "TIMEOUT" or .result == "ERROR") | .stdout, .stderr' \
              meson-logs/testlog.json >&2
          '';
        })
      ];
    }
  );
  testScript = ''
    excluded = ${builtins.toJSON (lib.attrNames excluded)}
    names = {it.split("/")[-1] for it in excluded}
    untrusted = ${builtins.toJSON (lib.attrNames excludedUntrusted)}
    wrong = {}
    for user, machine in [("root", root), ("alice", alice), ("bob", bob)]:
        with subtest(f"as {user}"):
            machine.wait_for_unit("multi-user.target")
            machine.fail("systemctl is-active nix-daemon.service")
            trusted = "TEST_TRUSTED_USER=1 " if user != "bob" else ""
            lines = machine.succeed(f"su - {user} -c '{trusted}run-suites'", timeout=5000).splitlines()
            results = [line.rsplit(" ", 1) for line in lines]
            count = lambda wanted: sum(result == wanted for _, result in results)
            failures = [name for name, result in results if result not in ("OK", "SKIP")]
            print(f"{user}: {count('OK')} succeed, {count('SKIP')} skip themselves, {failures} fail")
            # The first client of nyx has started it.
            machine.succeed("systemctl is-active nix-daemon.service")
            allowed = names | (set(untrusted) if user == "bob" else set())
            others = [it for it in failures if it.split(" / ")[-1].split(":")[-1] not in allowed]
            if others or count("OK") <= 50:
                wrong[user] = others
            machine.shutdown()
    assert not wrong, wrong
  '';
}
