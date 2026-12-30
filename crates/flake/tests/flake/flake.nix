{
  inputs = {
    lib.url = "path:./lib";
    app = {
      url = ./app;
      inputs.lib.follows = "lib";
    };
    data = {
      url = "path:./app/data";
      flake = false;
    };
  };
  outputs =
    { self, app, ... }@inputs:
    {
      names = builtins.attrNames self;
      value = app.value;
      data = builtins.readFile (inputs.data + "/file");
    };
}
