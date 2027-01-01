# What `macos.sh` builds: a derivation for each script. The builder is bash, whose variable `EUID` is its user.
let
  build =
    name: attributes: text:
    derivation (
      {
        inherit name;
        system = builtins.currentSystem;
        builder = "/bin/sh";
        args = [
          "-c"
          text
        ];
      }
      // attributes
    );
  # Succeeds if the command fails because of the sandbox.
  denied =
    name: command:
    build "denied-${name}" { } ''
      if ( ${command} ) 2> error; then echo "allowed: ${name}"; exit 1; fi
      text=$(while read -r line; do echo "$line"; done < error)
      echo "$text"
      case $text in *"not permitted"*|*"ermission denied"*) echo > $out;; *) exit 1;; esac
    '';
in
rec {
  user = build "user" { } "echo $EUID > $out";
  needs = build "needs" { inherit user; } "read -r x < $user; echo $x $user > $out";
  directory = build "directory" { } "cd $TMPDIR; echo a > file; read -r x < file; echo $x > $out";
  tree = build "tree" { } ''
    /bin/mkdir $out $out/inner
    echo text > $out/inner/file
    echo '#!/bin/sh' > $out/program
    /bin/chmod 700 $out/program
    /bin/ln -s inner/file $out/link
    /bin/chmod 555 $out/inner $out
  '';
  several = build "several" {
    outputs = [
      "out"
      "dev"
    ];
  } "echo $out > $dev; echo > $out";
  fixed = build "fixed" {
    outputHashMode = "flat";
    outputHashAlgo = "sha256";
    outputHash = "87428fc522803d31065e7bce3cf03fe475096631e5e07bbd7a0fde60c4cf25c7";
  } "read -r x < /private/etc/hosts; echo a > $out";
  many = build "many" {
    inputs = map (number: build "one-${toString number}" { } "read -t 1 x <&2; echo > $out") [
      1
      2
      3
      4
    ];
  } "for it in $inputs; do read -r x < $it; done; echo > $out";
  failing = build "failing" { } "echo > $out; exit 1";
  leaves = build "leaves" { } "(while :; do read -t 9 x <&2; done) > /dev/null 2>&1 & echo > $out";
  slow = build "slow" { } "echo started; read -t 40 x <&2; echo > $out";
  brief = build "brief" { } "echo started; read -t 8 x <&2; echo > $out";
  large = build "large" { } ''
    x=0123456789abcdef; for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do x=$x$x; done
    while :; do echo $x || exit 1; done > $out
  '';
  rules = build "rules" {
    __sandboxProfile = "(allow file-read* (literal \"/private/etc/hosts\"))";
  } "read -r x < /private/etc/hosts; echo $x > $out";
  denied-passwords = denied "passwords" "read -r x < /private/etc/master.passwd";
  denied-hosts = denied "hosts" "read -r x < /private/etc/hosts";
  denied-users = denied "users" "read -r x < /Users/.localized";
  denied-program = denied "program" "/usr/bin/id";
  denied-tmp = denied "tmp" "echo > /private/tmp/nyx-test-denied";
  denied-store = denied "store" "echo > ${builtins.storeDir}/denied";
  denied-state = denied "state" "read -r x < ${builtins.storeDir}/../var/nix/db/schema";
  denied-flags = denied "flags" "echo > file; /usr/bin/chflags uchg file";
  denied-network = denied "network" "echo > /dev/tcp/192.0.2.1/9";
}
