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
        (lib.fileset.fileFilter (file: file.hasExt "nix" || file.hasExt "sql") ../crates)
      ];
    };
    strictDeps = true;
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
