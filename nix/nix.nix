# The programs of Nix, for `nix.package`: links to `nyx`, which goes by its name.
{
  lib,
  runCommand,
  nyx,
}:
let
  # That of the language and of the commands, which modules compare.
  version = "2.35.6";
in
runCommand "nix-nyx-${version}"
  {
    pname = "nix-nyx";
    inherit version;
    meta.mainProgram = "nix";
  }
  ''
    mkdir -p $out/bin
    for name in nix nix-store nix-env nix-collect-garbage nix-daemon; do
      ln -s ${lib.getExe nyx} $out/bin/$name
    done
    $out/bin/nix --version | grep -F ${version}
  ''
