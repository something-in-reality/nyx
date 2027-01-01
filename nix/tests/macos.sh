# Tests nyx on a Mac: users, permissions, the sandbox, launchd, connections, and collections.
#
# `NYX` is a package of nyx that was built for the prefix `PREFIX`, and `TESTS` the file with what is built.
# `INPUTS` lists the files of the machine that it needs.
#
# If `IS_ROOT` is set, this needs root. The store is then in a disk image that is mounted at the prefix, with a group of
# its own, and launchd runs the daemon. The builders run as users that exist already, since macOS lets a program delete
# users only if it has full access to the disk. The tests neither make nor change them. Without them, they print how to
# make them. Otherwise one ordinary user is the daemon, the client and the builder, and the tests that need root are left
# out. The end says which these are.
#
# Each test ends after a limit, and so does the whole script. At the end, all that the tests have made is removed, also
# after a failure, apart from the file with the output if root runs this. A thing that exists already is not touched, and
# an error.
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
if [ "$IS_ROOT" ]; then
  [ "$(id -u)" = 0 ] || fail "this needs root"
else
  [ "$(id -u)" != 0 ] || fail "this is for a user other than root"
fi
for program in nyx nyx-sandbox; do
  grep -qF "$PREFIX/store" "$NYX/bin/$program" || fail "$program was built for another store than that in $PREFIX"
done
for path in "$PREFIX" /private/tmp/nyx-test-temporary; do [ ! -e "$path" ] || fail "$path exists"; done
if [ "$IS_ROOT" ]; then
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
fi

work=$(mktemp -d /private/tmp/nyx-test.XXXXXX)
chmod 755 "$work"
# The output goes to a file first, so that it is complete if nobody reads it here.
output=$(mktemp /private/tmp/nyx-test-output.XXXXXX)
tail -n +1 -f "$output" &
reader=$!
exec > "$output" 2>&1
[ ! "$IS_ROOT" ] || echo "all output is in $output"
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
        ;;
      processes)
        # Those for clients go on without the daemon, and builders may go on without those.
        pkill -KILL -f "$NYX/bin/"
        [ ! "$IS_ROOT" ] || pkill -KILL -u "$(IFS=,; echo "${users[*]}")"
        ;;
      temporary) rm -f /private/tmp/nyx-test-temporary ;;
      group) dscl . -delete "/Groups/$group" ;;
      image) hdiutil detach -quiet -force "$PREFIX" ;;
      directory)
        # It is empty without the image. Without root, it is the store.
        if [ "$IS_ROOT" ]; then rmdir "$PREFIX"; else chmod -R u+w "$PREFIX" && rm -r "$PREFIX"; fi ||
          echo "cannot remove $PREFIX" >&2
        ;;
    esac
  done
}

# A user who is not trusted. The one for builders would be ended.
client() {
  local as=()
  [ ! "$IS_ROOT" ] || as=(sudo -u nobody)
  "${as[@]}" env HOME="$work/home" NIX_CONF_DIR="$work/conf" NIX_REMOTE=daemon "$NYX/bin/nyx" "$@"
}
# A user who is.
trusted() {
  env HOME="$work/home" XDG_CACHE_HOME="$work/cache" NIX_CONF_DIR="$work/conf" NIX_REMOTE=daemon "$NYX/bin/nyx" "$@"
}
build() { client build -L --no-link --print-out-paths -f "$TESTS" "$@"; }
# The processes of the builders that run.
builders() {
  if [ "$IS_ROOT" ]; then
    pgrep -l -u "$(IFS=,; echo "${users[*]}")"
  else
    pgrep -l -f 'read -t [0-9]* x <&2'
  fi
}
wait_for() {
  local text=$1
  shift
  for _ in $(seq 100); do ! "$@" > /dev/null 2>&1 || return 0; sleep 0.1; done
  fail "$text"
}
# shellcheck disable=SC2329 # `wait_for` calls it.
no_builders() { ! builders; }
# Whether a text has this line.
has_line() { case $'\n'$1$'\n' in *$'\n'$2$'\n'*) ;; *) return 1 ;; esac; }
is_valid() { client path-info "$1" > /dev/null 2>&1; }

set_up() {
  made directory
  mkdir "$PREFIX"
  mkdir "$work/home" "$work/conf"
  # The daemon is that of this user, and so is the client.
  local settings='trusted-users = *'
  if [ "$IS_ROOT" ]; then
    hdiutil create -quiet -size 300m -fs APFS -volname "$name" "$work/image.dmg"
    made image
    hdiutil attach -quiet -nobrowse -owners on -mountpoint "$PREFIX" "$work/image.dmg"
    made group
    dscl . -create "/Groups/$group" PrimaryGroupID $id
    for user in "${users[@]}"; do dscl . -append "/Groups/$group" GroupMembership "$user"; done
    mkdir "$PREFIX/store"
    chown "root:$group" "$PREFIX/store"
    chmod 1775 "$PREFIX/store"
    chown nobody "$work/home"
    echo text > "$PREFIX/wheel"
    chown root:wheel "$PREFIX/wheel"
    chmod 640 "$PREFIX/wheel"
    paths=$PREFIX/wheel
    settings="build-users-group = $group"
  fi
  cat > "$work/conf/nix.conf" << EOF
$settings
substitute = false
max-jobs = 2
extra-sandbox-paths = /bin/mkdir /bin/ln /bin/chmod /bin/dd /usr/bin/nc /usr/bin/ditto ${paths:-} $(tr '\n' ' ' < "$INPUTS")
EOF
  made processes
  if [ "$IS_ROOT" ]; then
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
    made job
    launchctl bootstrap system "$work/job.plist"
  else
    # The store with the root `/` is for root only, unless it has another name.
    NIX_CONF_DIR=$work/conf "$NYX/bin/nyx" --store /private/.. daemon 2> "$work/daemon.log" &
  fi
  wait_for "the daemon does not listen" test -S "$socket"
  client path-info --all
}

# Each test is a function that fails or not, and depends on no other one.

test_users() {
  local path uid input
  path=$(build needs)
  read -r uid input < "$path"
  if [ "$IS_ROOT" ]; then
    [ "$uid" -gt $id ] && [ "$uid" -le $((id + ${#users[@]})) ] || fail "the builder was the user $uid"
  else
    [ "$uid" = "$(id -u)" ] || fail "the builder was the user $uid"
  fi
  [ "$(stat -f '%u %Lp' "$path")" = "$(id -u) 444" ] || fail "$(ls -l "$path")"
  [ -e "$input" ] || fail "$input does not exist"
  has_line "$(client path-info -r "$path")" "$input" || fail "the reference is not registered"
}

test_groups() {
  local found expected
  found=$(cat "$(build groups)")
  # The errors are those for a file that the builder may not read, and for one that does not exist.
  if [ "$IS_ROOT" ]; then expected="$id $id 13"; else expected="$(id -g) $(id -g) 2"; fi
  [ "$found" = "$expected" ] || fail "they are $found"
}

test_directory() { [ "$(cat "$(build directory)")" = a ]; }

test_tree() {
  local path
  path=$(build tree)
  [ "$(cat "$path/link")" = text ] || fail "the link leads to another text"
  [ "$(stat -f '%u %Lp %m' "$path" "$path/inner" "$path/program" "$path/inner/file")" = "$(
    for mode in 555 555 555 444; do echo "$(id -u) $mode 1"; done
  )" ] || fail "$(ls -lReO@ "$path")"
}

test_several() {
  local outputs out dev
  outputs=$(build 'several^*')
  out=$(grep -v -e '-dev$' <<< "$outputs")
  dev=$(grep -e '-dev$' <<< "$outputs")
  [ "$(cat "$dev")" = "$out" ] && [ -f "$out" ] || fail "$outputs"
  has_line "$(client path-info -r "$dev")" "$out" || fail "the reference is not registered"
}

test_fixed() { [ "$(cat "$(build fixed)")" = a ]; }

test_many() { [ -f "$(build many)" ]; }

test_inputs() { [ -f "$(build inputs)" ]; }

test_again() {
  local path
  path=$(build directory)
  trusted store delete "$path"
  [ ! -e "$path" ] || fail "it is still there"
  [ "$(build directory)" = "$path" ] && [ -f "$path" ] || fail "it was not built again"
}

test_failing() {
  local path
  path=$(client eval --raw -f "$TESTS" failing.outPath)
  ! build failing || fail "it has not failed"
  [ ! -e "$path" ] || fail "what it left is in the store"
  ! is_valid "$path" || fail "its output is valid"
}

test_denied() {
  local name failures=
  nc -U "$socket" < /dev/null || fail "this does not reach the daemon either"
  for name in passwords hosts users data metadata program store state tcp udp localhost name daemon \
    tcp-with-localhost daemon-with-network; do
    build "denied-$name" > /dev/null || failures+=" $name"
  done
  ! build builtin 2> "$work/builtin.log" || failures+=" builtin"
  grep -q "not permitted" "$work/builtin.log" || { cat "$work/builtin.log"; failures+=" builtin"; }
  [ -z "$failures" ] || fail "the sandbox allows, or the test does not work:$failures"
}

test_sockets() { [ "$(cat "$(build sockets)")" = text ]; }

test_local() { [ "$(cat "$(build local)")" = text ]; }

test_fetched() { [ "$(cat "$(build fetched)")" = a ]; }

test_downloaded() { grep -q "^StoreDir" "$(build downloaded)"; }

test_rules() {
  ! trusted build --no-link -f "$TESTS" rules 2> "$work/rules.log" || fail "a derivation may add rules"
  grep -q __sandboxProfile "$work/rules.log" || fail "$(cat "$work/rules.log")"
}

test_temporary() {
  made temporary
  [ "$(cat "$(build temporary)")" = a ]
}

test_flags() {
  local path files
  path=$(build flags)
  files=$(ls -lReO "$path")
  # Neither a flag nor an access control list.
  ! grep -e uchg -e " allow " <<< "$files" || fail "$files"
  [ "$(cat "$path/link" "$path/tree/file" "$path/open")" = texttexttext ] || fail "$files"
  [ -z "$(ls "$PREFIX/var/nix/builds")" ] || fail "the directory of the build stays"
  trusted store delete "$path"
}

test_compressed() {
  local path
  path=$(build compressed)
  [ "$(wc -l < "$path")" -eq 20000 ] || fail "$(ls -lO@ "$path")"
}

test_linked() {
  ! build linked 2> "$work/linked.log" || fail "the output is valid"
  # The sandbox may not even allow the link.
  grep -e "belongs to another user" -e "not permitted" "$work/linked.log" || fail "$(cat "$work/linked.log")"
}

# What the users of builders have shared.
shared_memory() { ipcs | grep -F "$group"; }

test_shared_memory() {
  [ "$(wc -l < "$(build shared-memory)")" -eq 3 ] || fail "the builder has made none"
  ! shared_memory || fail "it stays"
}

test_successors() {
  build successors > /dev/null
  ! builders || fail "they run on"
}

test_leaves() {
  build leaves > /dev/null
  wait_for "a process of a builder runs on: $(builders || true)" no_builders
}

test_ends_with_its_client() {
  client build -L --no-link -f "$TESTS" slow > "$work/slow.log" 2>&1 &
  wait_for "the builder does not start" grep -q started "$work/slow.log"
  pkill -KILL -f "$NYX/bin/nyx build -L --no-link -f $TESTS slow" || fail "there is no client"
  wait_for "the builder runs on without its client" no_builders
}

test_ends_after_its_time() {
  ! client build --option timeout 2 --no-link -f "$TESTS" slow 2> "$work/time.log" || fail "there was no limit"
  grep -q "timed out after 2 seconds" "$work/time.log" || fail "$(cat "$work/time.log")"
  wait_for "the builder runs on" no_builders
}

pid_of_daemon() { launchctl print "system/$label" | awk '$1 == "pid" { print $3 }'; }

test_daemon_is_replaced() {
  local building before path
  path=$(build directory)
  client build -L --no-link -f "$TESTS" brief > "$work/brief.log" 2>&1 &
  building=$!
  wait_for "the builder does not start" grep -q started "$work/brief.log"
  before=$(pid_of_daemon)
  launchctl kickstart -k "system/$label"
  wait_for "the new daemon does not answer" client path-info "$path"
  [ "$before" != "$(pid_of_daemon)" ] || fail "the daemon was not replaced"
  kill -0 $building || fail "the build has ended with the old daemon"
  wait $building || fail "$(cat "$work/brief.log")"
}

test_full_disk() {
  ! build large > /dev/null 2> "$work/large.log" || fail "the disk is not full"
  grep -qi "no space left" "$work/large.log" || fail "$(tail -n 5 "$work/large.log")"
  test_again
}

test_relay() {
  local path
  path=$(build directory)
  [ "$(client --store "ssh-ng://localhost?remote-program=$NYX/bin/nyx%20daemon" path-info "$path")" = "$path" ]
}

test_collection() {
  local kept gone left=$PREFIX/store/00000000000000000000000000000000-left
  client build -o "$work/home/kept" -f "$TESTS" needs
  kept=$(readlink "$work/home/kept")
  gone=$(build directory)
  mkdir "$left"
  trusted store gc
  [ -f "$kept" ] && [ -f "$(cut -d ' ' -f 2 "$kept")" ] || fail "a path with a root is gone"
  [ ! -e "$left" ] || fail "a leftover stays"
  [ ! -e "$gone" ] || fail "a path without a root stays"
  ! is_valid "$gone" || fail "a path without a root is valid"
}

test_client_of_nix() {
  local path store
  path=$(build user)
  store="unix://$socket?store=$PREFIX/store&state=$PREFIX/var/nix&log=$PREFIX/var/log/nix&real=$PREFIX/store"
  has_line "$(sudo -u nobody env HOME="$work/home" "$nix" --extra-experimental-features nix-command \
    --store "$store" path-info -r "$path")" "$path" || fail "it does not see the path"
}

# What helps to find out why a test has failed.
# shellcheck disable=SC2012 # It is for people.
state() {
  echo "-- the newest files of the store"
  ls -lteO@ "$PREFIX/store" | head -n 40
  echo "-- the last valid paths, with their size and whether they were built here"
  sqlite3 -readonly "$PREFIX/var/nix/db/db.sqlite" \
    'select id, path, narSize, ultimate from ValidPaths order by id desc limit 20'
  echo "-- what is left in the directory of builds"
  ls -lReO@ "$PREFIX/var/nix/builds" | head -n 40
  echo "-- the owners and the modes of the directories"
  ls -lden / "$PREFIX" "$PREFIX/store" "$PREFIX/var" "$PREFIX/var/nix" "$PREFIX/var/nix/builds"
  echo "-- the processes of builders"
  builders
  local file
  for file in "$work"/*.log; do
    echo "-- the last lines of ${file##*/}, which has $(wc -l < "$file")"
    tail -n 50 "$file"
  done
  if [ "$IS_ROOT" ]; then
    echo "-- what the sandbox has denied within the last minute"
    log show --last 1m --style compact --predicate 'sender == "Sandbox"' |
      grep -E 'Sandbox: (sh|bash|mkdir|ln|chmod|chflags|id|sandbox-exec|nyx[^(]*)\(' | tail -n 50
  fi
}

failed=()
left_out=()
stopped=
incomplete=
last_error=
times=0
# A test and the whole script end after these times, in seconds.
limit=90
limit_of_all=420

# Kills a process and those that it has started.
kill_all() {
  local child
  for child in $(pgrep -P "$1"); do kill_all "$child"; done
  kill -KILL "$1" 2> /dev/null
}

# Runs a command, and ends it after a time, or when none is left for the whole script.
limited() {
  local seconds=$1 rest=$((limit_of_all - SECONDS)) end pid
  shift
  [ $rest -gt "$seconds" ] || seconds=$rest
  end=$((SECONDS + seconds))
  "$@" &
  pid=$!
  while kill -0 $pid 2> /dev/null; do
    if [ "$stopped" ] || [ $SECONDS -ge $end ]; then
      echo "FAILED: it has not ended within $seconds seconds"
      # The builders end with their clients.
      kill_all $pid
      break
    fi
    sleep 0.1
  done
  wait $pid 2> /dev/null
}

# What `run` starts: after an error, it does not go on.
strictly() {
  set -e
  "$1"
}

# Runs a function in a process of its own, so that the next ones and the clean-up run whatever it does. In a condition,
# the function would go on after an error.
run() {
  local status before error
  [ ! "$stopped" ] || return
  if [ $SECONDS -ge $limit_of_all ]; then
    left_out+=("$1 (it has not run)")
    incomplete=1
    return
  fi
  echo "== $1"
  before=$(stat -f %z "$output")
  limited $limit strictly "$2"
  status=$?
  [ $status != 0 ] || return
  failed+=("$1")
  error=$(error_after "$before")
  if [ "$error" ] && [ "$error" = "$last_error" ]; then times=$((times + 1)); else times=1; fi
  last_error=$error
  if [ $times = 3 ]; then
    echo "the last three tests have failed with the same error, so the rest is left out"
    limit_of_all=0
  fi
  [ $times = 1 ] || return
  printf '\n== after the failure of: %s\n' "$1" >> "$work/report"
  limited 20 state >> "$work/report" 2>&1
}

# The first error in the output after this many bytes, without the names of paths.
error_after() {
  tail -c "+$(($1 + 1))" "$output" | sed -nE '/error:|FAILED:/ { s/[0-9a-z]{32}[^ :,]*/…/g; s/^[^ ]*> //; p; q; }'
}

# The same for a test that needs root.
run_as_root() {
  if [ "$IS_ROOT" ]; then run "$@"; else left_out+=("$1 (this needs root)"); fi
}

set +e
: > "$work/daemon.log"
trap 'stopped=1' HUP INT TERM PIPE
run "setting up $PREFIX" set_up
if [ ${#failed[@]} = 0 ]; then
  run "a builder is a user of the group, and its output belongs to the store" test_users
  run "a builder has the group of builders, and no other" test_groups
  run "a builder uses its directory" test_directory
  run "a tree gets the metadata of the store" test_tree
  run "a derivation has several outputs" test_several
  run "a fixed output" test_fixed
  run "several builds at once" test_many
  run "a build with thousands of inputs" test_inputs
  run "a path that was deleted is built again" test_again
  run "a build that fails leaves nothing" test_failing
  run "nothing of a build runs on" test_leaves
  run "a builder ends with its client" test_ends_with_its_client
  run "a builder ends after its time" test_ends_after_its_time
  run "the sockets in the directory of a build" test_sockets
  run "the directory for temporary files of all users" test_temporary
  run "an output loses its flags and its access control lists" test_flags
  run "a file that the system has compressed keeps its contents" test_compressed
  run "the network of this machine" test_local
  run "a fixed output has the network" test_fetched
  run "a download" test_downloaded
  run "a process with pipes passes a connection on to the daemon" test_relay
  run "a derivation adds no rules to the sandbox" test_rules
  run_as_root "the sandbox denies what a builder does not need" test_denied
  run_as_root "an output has no file of another user" test_linked
  run_as_root "nothing stays of the memory that a builder has shared" test_shared_memory
  run_as_root "nothing runs on of processes that start each other" test_successors
  run_as_root "the daemon is replaced while something is built" test_daemon_is_replaced
  if [ "$nix" ] || [ ! "$IS_ROOT" ]; then
    run_as_root "the client of the C++ Nix" test_client_of_nix
  else
    left_out+=("the client of the C++ Nix (there is no \`nix\` in \`PATH\`)")
  fi
  run_as_root "a full disk" test_full_disk
  run "a collection" test_collection
fi
# Nor does this end if the terminal is gone.
trap '' HUP INT TERM PIPE
[ ${#failed[@]} = 0 ] || cat "$work/report"
clean
rm -r "$work"
if [ "$stopped" ] || [ "$incomplete" ] || [ ${#failed[@]} != 0 ]; then
  echo "the tests have not passed${stopped:+: they were stopped}"
  for name in "${failed[@]}"; do echo "FAILED: $name"; done
  status=1
else
  echo "all tests that ran have passed"
  status=0
fi
for name in "${left_out[@]}"; do echo "LEFT OUT: $name"; done
# Time for what is left to read.
sleep 1
kill $reader 2> /dev/null
[ "$IS_ROOT" ] || rm "$output"
[ $status = 0 ]
