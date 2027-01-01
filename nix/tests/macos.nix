# The tests for a Mac: `macos.sh` with a build of nyx for a store of its own.
#
# With `isRoot` it is a program that root runs. Otherwise it is a derivation with the tests that need neither root nor
# other users. Nix runs its builder in a sandbox, in which macOS applies no other one, so the builders of nyx have none,
# and only the syntax of their profiles is checked: the system reads a profile before it refuses to apply it.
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
      substituteInPlace crates/build/src/sandbox/macos.rs --replace-fail \
        'apply(&confinement.profile)' \
        'apply(&confinement.profile).or_else(|error| if error.to_string() == "Operation not permitted" { Ok(()) } else { Err(error) })'
    '';
  };
  tests = pkgs.writeText "nyx-test-macos.nix" ''
    import ${./macos-derivations.nix} { python = "${pkgs.python3}/bin/python3"; }
  '';
  closure = pkgs.closureInfo { rootPaths = [ pkgs.python3 ]; };
  program = pkgs.writeShellApplication {
    name = "nyx-test-macos";
    # The programs of macOS are those that the script expects.
    text = ''
      NYX=${nyx}
      PREFIX=${prefix}
      IS_ROOT=${if isRoot then "1" else ""}
      TESTS=${tests}
      INPUTS=${closure}/store-paths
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
