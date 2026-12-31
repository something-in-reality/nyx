# The programs `nyx` and `nyx-sandbox`.
{
  lib,
  stdenv,
  craneLib,
  busybox-sandbox-shell,
}:
let
  arguments = {
    pname = "nyx";
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        (craneLib.fileset.commonCargoSources ../.)
        # The files that the sources include.
        (lib.fileset.fileFilter (file: lib.any file.hasExt [ "nix" "sh" "sql" ]) ../crates)
      ];
    };
    strictDeps = true;
    # With its hash, the evaluation does not fetch it, and the store can have it already.
    outputHashes."git+https://github.com/nix-community/harmonia?rev=e39f0d0fb469abbf3f45ff867e62dd283d1ba8aa#e39f0d0fb469abbf3f45ff867e62dd283d1ba8aa" =
      "sha256-VDbvPVVifzPe3ol1knzSQllu6msWIKcNyhM2DHAz+xk=";
    cargoExtraArgs = "--locked --package nyx --package build --bins";
    # The tests need user namespaces, or run in `cargo test`.
    doCheck = false;
  };
in
craneLib.buildPackage (
  arguments
  // {
    cargoArtifacts = craneLib.buildDepsOnly arguments;
    # `/bin/sh` of builders, unless the settings say otherwise.
    env = lib.optionalAttrs stdenv.hostPlatform.isLinux {
      NYX_SANDBOX_SHELL = "${busybox-sandbox-shell}/bin/busybox";
    };
    meta.mainProgram = "nyx";
  }
)
