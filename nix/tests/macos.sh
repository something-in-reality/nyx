# Tests nyx as root on a Mac: users, permissions, the sandbox, launchd, connections, and collections.
#
# `NYX` is a package of nyx that was built for the prefix `PREFIX`. Its store is in a disk image that is mounted there,
# with a group of its own. At the end, all of this is removed, also after a failure. A thing that exists already is not
# touched, and an error.
#
# The builders run as users that exist already, since macOS lets a program delete users only if it has full access to the
# disk. The tests neither make nor change them. Without them, they print how to make them.
set -euo pipefail

group=_nyxtest
id=30600 # of the group; its users have those after it
label=nyx-test
name=nyx-test-$$
socket=$PREFIX/var/nix/daemon-socket/socket
users=("${group}1" "${group}2" "${group}3")

fail() {
  echo "FAILED: $*" >&2
  exit 1
}

# The programs of macOS, also if the caller has others of the same names.
nix=$(command -v nix || true)
PATH=/usr/bin:/bin:/usr/sbin:/sbin
# Another user may not be able to enter the directory of the caller.
cd /
[ "$(uname)" = Darwin ] || fail "this is not a Mac"
[ "$(id -u)" = 0 ] || fail "this needs root"
for program in nyx nyx-sandbox; do
  grep -qF "$PREFIX/store" "$NYX/bin/$program" || fail "$program was built for another store than that in $PREFIX"
done
[ ! -e "$PREFIX" ] || fail "$PREFIX exists"
! launchctl print "system/$label" > /dev/null 2>&1 || fail "the job $label exists"
[ -z "$(dscl . -search /Groups PrimaryGroupID $id)" ] || fail "the group $id exists"
for i in "${!users[@]}"; do
  user=${users[i]}
  expected="$user $((id + i + 1))"
  # Each user that has the name or the id.
  found=$(dscl . -list /Users UniqueID | awk -v name="$user" -v id=$((id + i + 1)) '$1 == name || $2 == id { print $1, $2 }')
  if [ -z "$found" ]; then
    cat >&2 << EOF
There is no user $user. These commands make it:
  sudo dscl . -create /Users/$user
  sudo dscl . -create /Users/$user UniqueID $((id + i + 1))
  sudo dscl . -create /Users/$user PrimaryGroupID $id
  sudo dscl . -create /Users/$user UserShell /usr/bin/false
  sudo dscl . -create /Users/$user NFSHomeDirectory /var/empty
  sudo dscl . -create /Users/$user IsHidden 1
EOF
    missing=1
  elif [ "$found" != "$expected" ]; then
    fail "there is another user than '$expected': $found"
  fi
done
[ -z "${missing:-}" ] || fail "there are users missing"
! dscl . -read "/Groups/$group" > /dev/null 2>&1 || fail "the group $group exists"

work=$(mktemp -d /private/tmp/nyx-test.XXXXXX)
chmod 755 "$work"
# What the tests make, in order. They write it down before they make it.
: > "$work/made"

made() { echo "$1" >> "$work/made"; }

# Removes what is there of it.
clean() {
  local i things
  mapfile -t things < "$work/made"
  for ((i = ${#things[@]} - 1; i >= 0; i--)); do
    local thing=${things[i]}
    case $thing in
      job)
        ! launchctl print "system/$label" > /dev/null 2>&1 || launchctl bootout "system/$label"
        # The processes for clients go on without the job.
        pkill -KILL -f "$NYX/bin/"
        pkill -KILL -u "$(IFS=,; echo "${users[*]}")"
        ;;
      group) dscl . -delete "/Groups/$group" ;;
      image) hdiutil detach -quiet -force "$PREFIX" ;;
      directory) rmdir "$PREFIX" || echo "cannot remove $PREFIX" >&2 ;;
    esac
  done
}

# The tests are a process of their own, so that this one cleans up however they end. It does nothing for a signal but
# go on, and they get those for the whole group.
set +e
trap : HUP INT TERM PIPE
(
set -e

echo "== setting up $PREFIX"
made directory
mkdir "$PREFIX"
hdiutil create -quiet -size 300m -fs APFS -volname "$name" "$work/image.dmg"
made image
hdiutil attach -quiet -nobrowse -owners on -mountpoint "$PREFIX" "$work/image.dmg"
made group
dscl . -create "/Groups/$group" PrimaryGroupID $id
for user in "${users[@]}"; do dscl . -append "/Groups/$group" GroupMembership "$user"; done
mkdir "$PREFIX/store"
chown "root:$group" "$PREFIX/store"
chmod 1775 "$PREFIX/store"
mkdir "$work/conf"
cat > "$work/conf/nix.conf" << EOF
build-users-group = $group
substitute = false
max-jobs = 2
EOF
cat > "$work/job.plist" << EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>$NYX/bin/nyx</string><string>daemon</string></array>
  <key>EnvironmentVariables</key><dict><key>NIX_CONF_DIR</key><string>$work/conf</string></dict>
  <key>KeepAlive</key><true/>
  <key>AbandonProcessGroup</key><true/>
  <key>StandardErrorPath</key><string>$work/daemon.log</string>
</dict></plist>
EOF
chown root:wheel "$work/job.plist"
chmod 644 "$work/job.plist"

# A derivation for each script. The builder is bash, whose variable `EUID` is its user.
cat > "$work/tests.nix" << 'EOF'
let
  build = name: attributes: text: derivation ({
    inherit name;
    system = builtins.currentSystem;
    builder = "/bin/sh";
    args = [ "-c" text ];
  } // attributes);
  # Succeeds if the command fails because of the sandbox.
  denied = name: command: build name { } ''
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
  leaves = build "leaves" { } "(while :; do read -t 9 x <&2; done) > /dev/null 2>&1 & echo > $out";
  slow = build "slow" { } "echo started; read -t 40 x <&2; echo > $out";
  brief = build "brief" { } "echo started; read -t 8 x <&2; echo > $out";
  large = build "large" { } ''
    x=0123456789abcdef; for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do x=$x$x; done
    while echo $x; do :; done > $out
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
  denied-network = denied "network" "echo > /dev/tcp/192.0.2.1/9";
}
EOF
chmod 644 "$work/tests.nix"

made job
launchctl bootstrap system "$work/job.plist"
for _ in $(seq 100); do [ ! -S "$socket" ] || break; sleep 0.1; done
[ -S "$socket" ] || fail "the daemon does not listen"

# A user who is not trusted. The one for builders would be ended.
client() { sudo -u nobody env HOME="$work/home" NIX_CONF_DIR="$work/conf" NIX_REMOTE=daemon "$NYX/bin/nyx" "$@"; }
# A user who is.
as_root() { env XDG_CACHE_HOME="$work/cache" NIX_CONF_DIR="$work/conf" NIX_REMOTE=daemon "$NYX/bin/nyx" "$@"; }
mkdir "$work/home"
chown nobody "$work/home"
build() { client build -L --no-link --print-out-paths -f "$work/tests.nix" "$@"; }
builders() { pgrep -l -u "$(IFS=,; echo "${users[*]}")"; }
wait_for() {
  local text=$1
  shift
  for _ in $(seq 100); do ! "$@" > /dev/null 2>&1 || return 0; sleep 0.1; done
  fail "$text"
}
# shellcheck disable=SC2329 # `wait_for` calls it.
no_builders() { ! builders; }

echo "== a build runs as a user of the group, and its output belongs to root"
path=$(build needs)
read -r uid input < "$path"
[ "$uid" -gt $id ] && [ "$uid" -le $((id + ${#users[@]})) ] || fail "the builder was the user $uid"
[ "$(stat -f '%u %Lp' "$path")" = "0 444" ] || fail "$(ls -l "$path")"
client path-info -r "$path" | grep -qxF "$input" || fail "the reference is not registered"
build directory > /dev/null

echo "== the sandbox denies what a builder does not need"
for test in passwords hosts users program tmp store state network; do
  build "denied-$test" > /dev/null || fail "the sandbox allows: $test"
done
[ ! -e /private/tmp/nyx-test-denied ] || fail "a builder has written to /private/tmp"

echo "== only a trusted user adds rules to the sandbox"
! build rules > /dev/null 2> "$work/rules.log" || fail "any user may add rules"
grep -q __sandboxProfile "$work/rules.log" || fail "$(cat "$work/rules.log")"
as_root build --no-link -f "$work/tests.nix" rules

echo "== nothing of a build runs on"
build leaves > /dev/null
wait_for "a process of a builder runs on: $(builders || true)" no_builders

echo "== a builder ends with its client, and after its time"
client build -L --no-link -f "$work/tests.nix" slow > "$work/slow.log" 2>&1 &
wait_for "the builder does not start" grep -q started "$work/slow.log"
pkill -KILL -f "$NYX/bin/nyx build -L --no-link -f $work/tests.nix slow" || fail "there is no client"
wait_for "the builder runs on without its client" no_builders
! client build --option timeout 2 --no-link -f "$work/tests.nix" slow 2> "$work/time.log" || fail "there was no limit"
grep -q "timed out after 2 seconds" "$work/time.log" || fail "$(cat "$work/time.log")"

echo "== the daemon is replaced while something is built"
client build -L --no-link -f "$work/tests.nix" brief > "$work/brief.log" 2>&1 &
building=$!
wait_for "the builder does not start" grep -q started "$work/brief.log"
before=$(launchctl print "system/$label" | awk '$1 == "pid" { print $3 }')
launchctl kickstart -k "system/$label"
wait_for "the new daemon does not answer" client path-info "$path"
after=$(launchctl print "system/$label" | awk '$1 == "pid" { print $3 }')
[ "$before" != "$after" ] || fail "the daemon was not replaced"
kill -0 $building || fail "the build has ended with the old daemon"
wait $building || fail "$(cat "$work/brief.log")"

echo "== a full disk"
! build large > /dev/null 2> "$work/large.log" || fail "the disk is not full"
grep -qi "no space left" "$work/large.log" || fail "$(tail -n 5 "$work/large.log")"
build directory > /dev/null
client path-info -r "$path" > /dev/null

echo "== a collection"
client build -o "$work/home/kept" -f "$work/tests.nix" needs
mkdir "$PREFIX/store/00000000000000000000000000000000-left"
as_root store gc > "$work/gc.log" 2>&1 || fail "$(cat "$work/gc.log")"
[ -e "$path" ] && [ -e "$input" ] || fail "a path with a root is gone"
[ ! -e "$PREFIX/store/00000000000000000000000000000000-left" ] || fail "a leftover stays"
[ "$(find "$PREFIX/store" -maxdepth 1 -name '*-directory' | wc -l)" -eq 0 ] || fail "a path without a root stays"

if [ "$nix" ]; then
  echo "== the client of the C++ Nix"
  store="unix://$socket?store=$PREFIX/store&state=$PREFIX/var/nix&log=$PREFIX/var/log/nix&real=$PREFIX/store"
  sudo -u nobody env HOME="$work/home" "$nix" --extra-experimental-features nix-command --store "$store" \
    path-info -r "$path" | grep -qxF "$input" || fail "it does not see the paths"
fi
)
status=$?
# Nor does it end if the terminal is gone.
trap '' HUP INT TERM PIPE
if [ $status != 0 ] && [ -e "$work/daemon.log" ]; then
  echo "== the last lines of the daemon, which has written $(wc -l < "$work/daemon.log")" >&2
  tail -n 100 "$work/daemon.log" >&2
fi
clean
rm -r "$work"
if [ $status != 0 ]; then
  echo "the tests have not passed" >&2
  exit 1
fi
echo "all tests have passed"
