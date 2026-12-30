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
      };
      expression = system: derive system "expression" [ "out" ] ''echo '"value"' > $out'';
    in
    {
      packages = builtins.listToAttrs (map (name: { inherit name; value = packages name; }) systems);
      value.text = "text";
      value."a.b" = [ 1 null ];
      source = self.outPath;
      file = ./input/file;
      function = value: value;
    };
}
