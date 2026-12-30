# The outputs of a flake.
#
# `nodes` has the flake and its inputs by the names in the lock file, `root` is the name of the flake itself and
# `source` its source. The source of a node is either at `locked`, or it is that of the node `owner`.
{
  nodes,
  root,
  source,
}:
let
  flakes = builtins.mapAttrs (
    name: node:
    let
      sourceInfo =
        if name == root then
          source
        else if node ? owner then
          flakes.${node.owner}.sourceInfo
        else
          builtins.fetchTree node.locked;
      outPath = sourceInfo.outPath + node.directory;
      inputs = builtins.mapAttrs (_: name: flakes.${name}.result) node.inputs;
      outputs = (import (outPath + "/flake.nix")).outputs (inputs // { self = result; });
      result =
        if node.isFlake then
          outputs
          // sourceInfo
          // {
            inherit
              inputs
              outPath
              outputs
              sourceInfo
              ;
            _type = "flake";
          }
        else
          sourceInfo // { inherit outPath sourceInfo; };
    in
    {
      inherit result sourceInfo;
    }
  ) nodes;
in
flakes.${root}.result
