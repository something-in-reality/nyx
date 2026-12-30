# The function `derivation`. It returns the set of the first output, which has a set for each output. The derivation is
# created when a path is needed.
arguments@{
  outputs ? [ "out" ],
  ...
}:
let
  paths = derivationStrict arguments;

  common =
    arguments
    // sets
    // {
      all = map (outputName: sets.${outputName}) outputs;
      drvAttrs = arguments;
    };

  output = outputName: {
    name = outputName;
    value = common // {
      inherit outputName;
      inherit (paths) drvPath;
      outPath = paths.${outputName};
      type = "derivation";
    };
  };

  sets = builtins.listToAttrs (map output outputs);
in
sets.${builtins.head outputs}
