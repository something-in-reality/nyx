# The test for a Mac, which needs root: `macos.sh` with a build of nyx for a store of its own.
{ self, pkgs }:
let
  prefix = "/private/nyx-test";
  nyx = self.packages.${pkgs.stdenv.hostPlatform.system}.default.overrideAttrs {
    NYX_PREFIX = prefix;
  };
in
pkgs.writeShellApplication {
  name = "nyx-test-macos";
  # The programs of macOS are those that the script expects.
  text = ''
    NYX=${nyx}
    PREFIX=${prefix}
    ${builtins.readFile ./macos.sh}
  '';
}
