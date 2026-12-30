{
  inputs.lib.url = "path:../other";
  inputs.data = {
    url = "path:./data";
    flake = false;
  };
  outputs =
    { lib, data, ... }:
    {
      value = [
        lib.value
        (builtins.readFile "${data}/file")
      ];
    };
}
