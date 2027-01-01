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
  # The attributes of an output with the contents `a`.
  isFixed = {
    outputHashMode = "flat";
    outputHashAlgo = "sha256";
    outputHash = "87428fc522803d31065e7bce3cf03fe475096631e5e07bbd7a0fde60c4cf25c7";
  };
  # Succeeds if the command fails because of the sandbox.
  denied = name: command: deniedWith { } name command;
  deniedWith =
    attributes: name: command:
    build "denied-${name}" attributes ''
      if ( ${command} ) 2> error; then echo "allowed: ${name}"; exit 1; fi
      text=$(while read -r line; do echo "$line"; done < error)
      echo "$text"
      case $text in *"not permitted"*|*"ermission denied"*|*"not known"*) echo a > $out;; *) exit 1;; esac
    '';
  # Connects to the daemon, which `nc` does not explain if it fails.
  toDaemon = "/usr/bin/nc -U ${dirOf builtins.storeDir}/var/nix/daemon-socket/socket < /dev/null || { echo not permitted >&2; false; }";
  # This needs the service for names, and then the network.
  toName = "echo > /dev/tcp/cache.nixos.org/443";
  # Waits for a listener.
  send = command: ''
    for i in 1 2 3 4 5 6 7 8 9 10; do
      if (${command}) 2> /dev/null; then break; fi
      read -t 1 x <&2
    done
    wait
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
  fixed = build "fixed" isFixed "read -r x < /private/etc/hosts; echo a > $out";
  many = build "many" {
    inputs = map (number: build "one-${toString number}" { } "read -t 1 x <&2; echo > $out") [
      1
      2
      3
      4
    ];
  } "for it in $inputs; do read -r x < $it; done; echo > $out";
  inputs = build "inputs" {
    inputs = builtins.genList (number: builtins.toFile "input-${toString number}" "text") 3000;
    passAsFile = [ "inputs" ];
  } "read -r first rest < $inputsPath; read -r x < $first; echo $x > $out";
  failing = build "failing" { } "echo > $out; exit 1";
  leaves = build "leaves" { } "(while :; do read -t 9 x <&2; done) > /dev/null 2>&1 & echo > $out";
  slow = build "slow" { } "echo started; read -t 40 x <&2; echo > $out";
  brief = build "brief" { } "echo started; read -t 8 x <&2; echo > $out";
  # A program that writes other sizes than whole blocks may wait forever on a full disk with APFS, also without nyx.
  large = build "large" { } "/bin/dd if=/dev/zero of=$out bs=1m";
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

  # The network. 192.0.2.1 is the address of no machine.
  fetched = build "fetched" isFixed "${toName} && echo a > $out";
  local = build "local" { __darwinAllowLocalNetworking = true; } ''
    /usr/bin/nc -l 127.0.0.1 30600 > received &
    ${send "echo text > /dev/tcp/127.0.0.1/30600"}
    read -r x < received; echo $x > $out
  '';
  sockets = build "sockets" { } ''
    /usr/bin/nc -l -U socket > received &
    ${send "echo text | /usr/bin/nc -U socket"}
    read -r x < received; echo $x > $out
  '';
  denied-tcp = denied "tcp" "echo > /dev/tcp/192.0.2.1/9";
  denied-udp = denied "udp" "echo > /dev/udp/192.0.2.1/9";
  denied-localhost = denied "localhost" "echo > /dev/tcp/127.0.0.1/9";
  denied-name = denied "name" toName;
  denied-daemon = denied "daemon" toDaemon;
  denied-tcp-with-localhost = deniedWith {
    __darwinAllowLocalNetworking = true;
  } "tcp-with-localhost" "echo > /dev/tcp/192.0.2.1/9";
  denied-daemon-with-network = deniedWith isFixed "daemon-with-network" toDaemon;
}
