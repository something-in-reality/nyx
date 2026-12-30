# Derivations that Nix and this crate build in the same way: with equal logs and outputs, or not at
# all.
{ system ? builtins.currentSystem }:
let
  lock = builtins.fromJSON (builtins.readFile ../../../flake.lock);
  nixpkgs = builtins.fetchTree lock.nodes.nixpkgs.locked;
  pkgs = import nixpkgs { inherit system; };
  inherit (builtins) toFile;

  shell =
    script: attributes:
    derivation (
      {
        name = "test";
        inherit system;
        builder = "/bin/sh";
        PATH = "${pkgs.busybox}/bin";
        args = [
          "-c"
          script
        ];
      }
      // attributes
    );

  # Creates `out`, which refers to `b`, to itself and to `dev`, if there is one.
  structured =
    script: attributes:
    derivation (
      {
        name = "structured";
        inherit system;
        __structuredAttrs = true;
        builder = "${pkgs.bash}/bin/bash";
        PATH = "${pkgs.busybox}/bin";
        args = [
          "-c"
          "source .attrs.sh; out=\${outputs[out]}; dev=\${outputs[dev]}; export PATH; ${script}"
        ];
      }
      // attributes
    );
  refers = structured "echo ${b} $dev $out > $out; if [ $dev ]; then echo > $dev; fi";

  # The path of a fixed output follows from its name and hash.
  fixed =
    name: outputHashMode: contents:
    {
      inherit name outputHashMode;
      outputHashAlgo = "sha256";
      outputHash = builtins.hashString "sha256" contents;
    };

  hashPart = path: builtins.unsafeDiscardStringContext (builtins.substring 11 32 "${path}");

  a = toFile "a" "a";
  b = toFile "b" "b ${a}";
  two = {
    outputs = [
      "out"
      "dev"
    ];
  };
  chained = shell "echo ${b} $dev > $out; echo > $dev" (two // { name = "chained"; });
in
{
  # The environment.
  environment = shell ''
    env | sort > $out
    echo "$0" "$@" >> $out
    tr '\0' '\n' < /proc/1/cmdline >> $out
    cat .attr* >> $out
  '' {
    passAsFile = [ "big" ];
    big = "in a file: ${placeholder "out"}";
    placeholder = placeholder "out";
    list = [ 1 "b" true null ];
  };
  overridden = shell "env | sort > $out" {
    HOME = "mine";
    NIX_BUILD_CORES = "mine";
    NIX_BUILD_TOP = "mine";
    NIX_LOG_FD = "mine";
    NIX_STORE = "mine";
    PWD = "mine";
    TEMP = "mine";
    TERM = "mine";
    TMPDIR = "mine";
  };
  process = shell ''
    exec > $out
    id
    umask
    pwd
    ulimit -a
    cat /proc/self/personality /proc/self/*id_map /proc/self/setgroups
    grep -E '^(Cap|NoNewPrivs|Seccomp|NStgid|NSsid|Sig[BI])' /proc/1/status
    uname -nm
    cat /proc/sys/kernel/domainname
    ps | wc -l
    for i in 0 1 2; do test -t $i; echo $?; done
    stty -a <&2
  '' { };
  descriptors = shell "ls /proc/1/fd > $out; readlink /proc/1/fd/0 >> $out" { };
  files = shell ''
    exec > $out
    ls / /build /dev /dev/pts /dev/shm /etc /nix /tmp
    stat -c '%A %N' /dev/*
    stat -c '%A %U %G %n' /build /etc/* /tmp /dev/shm /dev/pts/ptmx
    cat /etc/passwd /etc/group /etc/hosts
    # In a store in another directory, Nix also shows the directory of `/bin/sh`.
    ls /nix/store | grep -v -e $(basename $out) -e busybox
    grep -E ' /(proc|dev/shm|dev/pts) ' /proc/mounts | cut -d ' ' -f 2,3
    echo a > /dev/shm/a && echo a > /tmp/a && echo a > /build/a && echo a > /dev/null && echo written
    head -c 9 /dev/zero | wc -c
    head -c 9 /dev/urandom | wc -c
    ifconfig -a | grep -E 'inet|encap|UP'
  '' { };
  graph = shell "cat first second > $out" {
    exportReferencesGraph = [
      "first"
      chained
      "second"
      chained.drvPath
    ];
  };
  graphOfOther = shell "echo > $out" {
    exportReferencesGraph = [
      "file"
      (builtins.unsafeDiscardStringContext "${b}")
    ];
  };
  graphInDirectory = shell "echo > $out" {
    exportReferencesGraph = [
      "../file"
      b
    ];
  };
  structured = structured ''
    env | sort > $out
    cat .attrs.json .attrs.sh >> $out
    echo > $dev
  '' (
    two
    // {
      "1digit" = "";
      "é" = "é";
      "a-dash" = "";
      __underscore = "";
      array = [
        "a"
        "b c"
        1
        true
        false
        null
      ];
      attributes = {
        "a-key" = "it's";
        b = true;
        c = null;
        d = -3;
      };
      emptyArray = [ ];
      emptyAttributes = { };
      exportReferencesGraph = {
        first = [ chained ];
        second = [
          a
          pkgs.busybox
        ];
      };
      false = false;
      float = 1.5;
      integer = 12345678901;
      large = 1.0e30;
      mixed = [
        1
        1.5
      ];
      nested = [ [ "a" ] ];
      null = null;
      path = a;
      placeholder = placeholder "dev";
      string = "quote ' \" dollar $x back \\ line\n tab \t end";
      whole = 2.0;
    }
  );
  log = shell ''
    printf 'a\rb\r\nlast'
    echo error >&2
    echo '@nix { "action": "setPhase", "phase": "a" }' >&$NIX_LOG_FD
    echo > $out
  '' { };
  features = shell "echo > $out" { requiredSystemFeatures = [ "big-parallel" ]; };
  missingFeature = shell "echo > $out" { requiredSystemFeatures = [ "missing" ]; };
  otherSystem = shell "echo > $out" { system = "other-system"; };

  # Builders and how they end.
  fails = shell "echo > $out; exit 3" { };
  missingBuilder = derivation {
    name = "test";
    inherit system;
    builder = "/missing";
  };
  relativeBuilder = derivation {
    name = "test";
    inherit system;
    builder = "sh";
    args = [
      "-c"
      "echo > $out"
    ];
  };
  dataAsBuilder = derivation {
    name = "test";
    inherit system;
    builder = a;
  };
  immortal = shell "sh -c 'kill -9 1'; kill -TERM $$; echo > $out" { };
  closesOutput = shell "echo > $out; exec > /dev/null 2>&1; sleep 5" { };
  leavesProcess = shell "echo > $out; sleep 100 &" { };
  noOutput = shell "true" { };

  # Metadata.
  modes = shell ''
    mkdir -p $out/closed/inner $out/open
    echo > $out/closed/inner/file
    echo > $out/program
    chmod 100 $out/program
    chmod 0 $out/closed/inner/file $out/closed/inner $out/closed
    chmod 1777 $out/open
    ln -s /missing $out/link
    ln $out/program $out/hard-link
  '' { };
  outputIsLink = shell "ln -s ${b} $out" { };
  outputIsMissingLink = shell "ln -s /missing $out" { };
  writableDirectory = shell "mkdir $out; chmod 777 $out" { };
  writableForGroup = shell "mkdir $out; chmod 775 $out" { };
  writableFile = shell "echo > $out; chmod 666 $out" { };
  pipe = shell "mkdir $out; mkfifo $out/pipe" { };

  # References.
  reference = shell "echo ${b} $out > $out" { };
  otherReference = shell "echo x${hashPart a}y > $out" { inherit b; };
  noReference = shell "echo ${builtins.substring 1 31 (hashPart b)} > $out" { inherit b; };
  referenceInName = shell "mkdir $out; echo > $out/${baseNameOf b}" { };
  outputs = chained;
  cycle = shell "echo $dev > $out; echo $out > $dev" two;
  allowed = shell "echo ${b} $out > $out" {
    allowedReferences = [
      b
      "out"
    ];
  };
  notAllowed = shell "echo ${b} > $out" { allowedReferences = [ a ]; };
  itselfNotAllowed = shell "echo $out > $out" { allowedReferences = [ ]; };
  unknownAllowed = shell "echo > $out" { allowedReferences = [ "missing" ]; };
  allowedRequisites = shell "echo ${b} $out > $out" {
    allowedRequisites = [
      a
      b
    ];
  };
  requisiteNotAllowed = shell "echo ${b} > $out" { allowedRequisites = [ b ]; };
  outputAllowed = shell "echo $dev > $out; echo > $dev" (two // { allowedRequisites = [ "dev" ]; });
  outputNotAllowed = shell "echo $dev > $out; echo > $dev" (two // { allowedRequisites = [ ]; });
  disallowed = shell "echo ${b} > $out" { disallowedReferences = [ b ]; };
  notDisallowed = shell "echo ${b} > $out" { disallowedReferences = [ a ]; };
  itselfDisallowed = shell "echo $out > $out" { disallowedReferences = [ "out" ]; };
  disallowedRequisite = shell "echo ${b} > $out" { disallowedRequisites = [ a ]; };
  itselfDisallowedRequisite = shell "echo $out > $out" { disallowedRequisites = [ "out" ]; };
  checkedSize = refers { outputChecks.out.maxSize = 10; };
  checkedSizeHolds = refers { outputChecks.out.maxSize = 1000; };
  checkedClosure = refers { outputChecks.out.maxClosureSize = 400; };
  checkedClosureHolds = refers { outputChecks.out.maxClosureSize = 1000; };
  checkedReferences = refers { outputChecks.out.allowedReferences = [ b ]; };
  checkedRequisites = refers {
    outputChecks.out.allowedRequisites = [
      a
      b
    ];
  };
  checkedRequisitesHold = refers {
    outputChecks.out.allowedRequisites = [
      a
      b
      "out"
    ];
  };
  checkedOther = refers (two // { outputChecks.dev.allowedReferences = [ ]; });
  uncheckedAttribute = refers { allowedReferences = [ ]; };
  discarded = refers { unsafeDiscardReferences.out = true; };
  notDiscarded = refers { unsafeDiscardReferences.out = false; };

  # Fixed outputs.
  fixed = shell ''
    env | sort
    ls /etc
    cat /etc/nsswitch.conf
    ls /proc/sys/net/ipv4/conf
    uname -n
    printf fixed > $out
  '' (
    fixed "fixed" "flat" "fixed"
    // {
      impureEnvVars = [
        "CARGO_PKG_NAME"
        "MISSING"
      ];
    }
  );
  fixedStructured = structured "env | sort; printf fixed > $out" (
    fixed "fixed-structured" "flat" "fixed" // { impureEnvVars = [ "CARGO_PKG_NAME" ]; }
  );
  fixedTree = shell "mkdir $out; echo > $out/a; chmod +x $out/a" {
    name = "fixed-tree";
    outputHashMode = "recursive";
    outputHashAlgo = "sha1";
    outputHash = "ia4ibw70i6fzbdzmapidd0pp7rcxzd0j";
  };
  fixedMismatch = shell "echo other > $out" (fixed "fixed-mismatch" "flat" "fixed");
  fixedProgram = shell "printf fixed > $out; chmod +x $out" (fixed "fixed-program" "flat" "fixed");
  fixedDirectory = shell "mkdir $out" (fixed "fixed-directory" "flat" "fixed");
  fixedReference = shell "printf ${b} > $out" (
    fixed "fixed-reference" "flat" (builtins.unsafeDiscardStringContext "${b}")
  );

  # What the sandbox denies.
  denied = shell "exec python3 ${./denied.py} > $out" {
    PATH = "${pkgs.python3Minimal}/bin:${pkgs.busybox}/bin";
    input = a;
  };
}
