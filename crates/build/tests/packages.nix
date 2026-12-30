# Small packages of the pinned nixpkgs whose builds are reproducible.
{ system ? builtins.currentSystem }:
let
  lock = builtins.fromJSON (builtins.readFile ../../../flake.lock);
  pkgs = import (builtins.fetchTree lock.nodes.nixpkgs.locked) { inherit system; };
in
{
  inherit (pkgs)
    bc
    byacc
    bzip2
    cowsay
    cpio
    dash
    diffutils
    dos2unix
    ed
    expat
    figlet
    gnugrep
    gnused
    gzip
    hello
    less
    libyaml
    lz4
    mawk
    patch
    popt
    pv
    sl
    time
    tree
    units
    which
    zlib
    ;
}
