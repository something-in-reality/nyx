{
  inputs.input = {
    url = "path:./input";
    flake = false;
  };
  outputs =
    { self, input }:
    let
      derive =
        system: name: outputs: script:
        derivation {
          inherit name outputs system;
          builder = "/bin/sh";
          args = [ "-c" script ];
        };
      systems = [
        "aarch64-linux"
        "x86_64-linux"
      ];
      packages = system: rec {
        default = derive system "default" [ "out" "dev" ] "echo log; echo ${input} > $out; echo $out > $dev";
        selected = default // {
          meta.outputsToInstall = [
            "dev"
            "out"
          ];
        };
        imported = derive system "imported" [ "out" ] "echo ${import (expression system)} > $out";
        failing = derive system "failing" [ "out" ] "echo reason; exit 3";
        program = derive system "program-1.0" [ "out" ] ''
          PATH=/run/current-system/sw/bin
          mkdir -p $out/bin
          { echo "#!/bin/sh"; echo 'echo "''${0##*/}" "$@"'; } > $out/bin/program
          chmod +x $out/bin/program
          # The C++ Nix kills what has closed its output, as `chmod` does just before it ends.
          :
        '';
      };
      app = system: {
        type = "app";
        program = "${(packages system).program}/bin/program";
      };
      shell =
        system:
        derivation {
          inherit system;
          name = "shell";
          outputs = [ "out" ];
          builder = "/run/current-system/sw/bin/bash";
          variable = "it's a \n variable: café €";
          shellHook = "export function=$variable$name";
        };
      expression = system: derive system "expression" [ "out" ] ''echo '"value"' > $out'';
    in
    {
      packages = builtins.listToAttrs (map (name: { inherit name; value = packages name; }) systems);
      devShells = builtins.listToAttrs (map (name: { inherit name; value.shell = shell name; }) systems);
      apps = builtins.listToAttrs (map (name: { inherit name; value.app = app name; }) systems);
      formatter = builtins.listToAttrs (map (name: { inherit name; value = (packages name).program; }) systems);
      checks = builtins.listToAttrs (map (name: { inherit name; value.check = (packages name).default; }) systems);
      overlays.default = final: prev: { };
      nixosModules.default = { };
      value.text = "text";
      value."a.b" = [ 1 null ];
      source = self.outPath;
      file = ./input/file;
      function = value: value;
    };
}
