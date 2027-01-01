# The tests for a Mac: `macos.sh` with a build of nyx for a store of its own.
#
# With `isRoot` it is a program that root runs. Otherwise it is a derivation with the tests that need neither root nor
# other users. Nix runs its builder in a sandbox, in which macOS makes no other one, so the builders of nyx have none,
# and only the syntax of their profiles is checked.
{
  self,
  pkgs,
  isRoot,
}:
let
  prefix = if isRoot then "/private/nyx-test" else "/private/tmp/nyx-check";
  nyx = self.packages.${pkgs.stdenv.hostPlatform.system}.default.overrideAttrs {
    NYX_PREFIX = prefix;
    postPatch = pkgs.lib.optionalString (!isRoot) ''
      substituteInPlace crates/build/src/sandbox/macos.rs --replace-fail /usr/bin/sandbox-exec ${noSandbox}
    '';
  };
  # Executes the program after the option with the profile, if that is a valid one: the system reads it first, and then
  # ends with this status because it does not apply it.
  noSandbox = pkgs.writeShellScript "no-sandbox" ''
    message=$(/usr/bin/sandbox-exec "$1" "$2" /usr/bin/true 2>&1)
    if [ $? != 71 ]; then echo "$message"; exit 1; fi
    shift 2
    exec "$@"
  '';
  program = pkgs.writeShellApplication {
    name = "nyx-test-macos";
    # The programs of macOS are those that the script expects.
    text = ''
      NYX=${nyx}
      PREFIX=${prefix}
      IS_ROOT=${if isRoot then "1" else ""}
      TESTS=${./macos-derivations.nix}
      ${builtins.readFile ./macos.sh}
    '';
  };
in
if isRoot then
  program
else
  pkgs.runCommand "nyx-check-macos" { } ''
    ${program}/bin/nyx-test-macos
    touch $out
  ''
