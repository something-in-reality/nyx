import shlex

machine.wait_for_unit("sockets.target")
system = machine.succeed("readlink -f /run/current-system").strip()


def as_user(user, command):
    return f"su - {user} -c {shlex.quote(command)}"


def build(attribute, options="--no-link --print-out-paths"):
    return f"nix build -L -f /etc/derivations.nix {attribute} {options}"


def serves(program):
    """Checks which program the service runs."""
    assert program in machine.succeed("systemctl show -P ExecStart nix-daemon.service"), program


def wait_for_end_of_connections():
    machine.wait_until_fails("ps -eo args | grep '[d]aemon --stdio'", timeout=600)


def verify():
    """Checks the contents of all paths. A derivation may be damaged after a crash, and is then deleted."""
    status, output = machine.execute("NIX_REMOTE=local nix-store --verify --check-contents 2>&1")
    # Nix forgets a path whose files are gone, and calls that a success.
    wrong = [line for line in output.splitlines() if "disappeared" in line or "was modified" in line]
    others = [line for line in wrong if ".drv'" not in line]
    assert not others and (status == 0 or wrong), output
    damaged = " ".join(line.split("'")[1] for line in wrong if "was modified" in line)
    print(f"{len(wrong)} derivations are damaged")
    if damaged:
        machine.succeed(f"nix-store --delete $(nix-store --query --referrers-closure {damaged})")


with subtest("nyx serves the store, with a process for each client"):
    serves("/bin/nyx")
    info = machine.succeed("nix store info 2>&1")
    assert "Store URL: daemon" in info, info
    machine.succeed(as_user("alice", "nix store info >&2"))
    wait_for_end_of_connections()

with subtest("builders run as users of their own"):
    output = machine.succeed(as_user("alice", build("user") + " 2>&1"))
    print(output)
    path = output.split()[-1]
    owner = machine.succeed(f"stat -c '%U %a' {path}").strip()
    assert owner == "root 444", owner
    # The user in the sandbox is one of `nixbld` outside of it.
    machine.execute(as_user("alice", build("slow-20")) + " >/dev/null 2>&1 &")
    uid = machine.wait_until_succeeds("ps -eo uid,args | grep '[r]ead -t 20 x' | awk '{ print $1 }' | grep -m 1 .", timeout=60)
    assert 30001 <= int(uid) <= 30032, uid
    machine.succeed("pkill -u alice nix")
    machine.wait_until_fails("ps -eo args | grep '[r]ead -t 20 x'", timeout=5)

with subtest("only trusted users add what nobody has signed"):
    source = machine.succeed("echo contents > /tmp/file; nix store add /tmp/file").strip()
    machine.succeed(f"nix copy --no-check-sigs --to file:///tmp/other {path}")
    machine.succeed(f"nix store delete {path}")
    copy = f"nix copy --no-check-sigs --from file:///tmp/other {path}"
    error = machine.fail(as_user("bob", copy + " 2>&1"))
    assert "lacks a signature" in error, error
    machine.succeed(as_user("alice", copy))
    machine.succeed(as_user("bob", "echo mine > mine; nix store add mine"))
    warning = machine.succeed(as_user("bob", build("user", "--no-link --option keep-outputs true") + " 2>&1"))
    assert "keep-outputs" in warning and "trusted" in warning, warning

with subtest("many connections"):
    machine.succeed("""python3 - >&2 <<'P'
import resource, socket, struct, time
resource.setrlimit(resource.RLIMIT_NOFILE, (4096, 4096))
hello = struct.pack('<QQ', 0x6e697863, 1 << 8 | 37)
def connect():
    connection = socket.socket(socket.AF_UNIX)
    connection.settimeout(600)
    connection.connect('/nix/var/nix/daemon-socket/socket')
    return connection
start = time.monotonic()
connections = [connect() for _ in range(300)]
for connection in connections: connection.sendall(hello)
for connection in connections:
    answer = b''
    while len(answer) < 16: answer += connection.recv(16) or exit('closed')
print('300 connections in %.1f s' % (time.monotonic() - start))
P""")
    wait_for_end_of_connections()
    machine.succeed("systemctl is-active nix-daemon.socket", "nix store info")

time_query = f"""python3 - <<'P'
import subprocess, time
times = []
for _ in range(100):
    start = time.monotonic()
    subprocess.run(['nix', 'path-info', '--store', 'daemon', '{system}'], check=True, capture_output=True)
    times.append(time.monotonic() - start)
print(sorted(times)[50] * 1000)
P"""
with subtest("the listener is killed while something is built"):
    machine.succeed(f"systemd-run --unit=build-listener bash -lc {shlex.quote(build('slow-33'))}")
    machine.wait_until_succeeds("ps -eo args | grep '[r]ead -t 33'", timeout=60)
    machine.succeed("systemctl kill --kill-whom=main -s KILL nix-daemon.service")
    machine.wait_until_fails("systemctl is-active nix-daemon.service")
    machine.succeed("nix store info", "systemctl is-active nix-daemon.service")
    machine.succeed("ps -eo args | grep '[r]ead -t 33'")
    machine.wait_until_fails("systemctl is-active build-listener")
    machine.succeed("[ $(systemctl show -P Result build-listener) = success ]")

with subtest("a collection by the timer's service"):
    machine.succeed("nix build -o /root/kept -f /etc/derivations.nix user")
    machine.succeed("systemctl start nix-gc.service")
    machine.fail(f"test -e {source}")
    machine.succeed(f"test -e {path}", "nix-store --query --roots " + path + " | grep kept")
    verify()

with subtest("a crash during operations"):
    for _ in range(3):
        machine.execute("(" + build("chain") + ") >/dev/null 2>&1 &")
        machine.execute("(while :; do nix-store --gc; done) >/dev/null 2>&1 &")
        machine.succeed("head -c 200M /dev/urandom > /tmp/large")
        machine.execute("nix store add /tmp/large >/dev/null 2>&1 &")
        machine.sleep(3)
        machine.crash()
        machine.start()
        machine.wait_for_unit("sockets.target")
        verify()
    machine.succeed(build("chain"))
    verify()

with subtest("a power loss right after a registration"):
    machine.succeed("nix-store --gc")
    path = machine.succeed(build("chain-3")).strip()
    # The database is on the disk from here on, whether or not the files are.
    machine.succeed("""python3 -c '
import sqlite3
print(sqlite3.connect("/nix/var/nix/db/db.sqlite").execute("pragma wal_checkpoint(truncate)").fetchall())'""")
    machine.crash()
    machine.start()
    machine.wait_for_unit("sockets.target")
    machine.succeed(f"nix path-info {path}")
    verify()

with subtest("a setting that nyx does not have"):
    error = machine.fail(f"{system}/specialisation/wrong/bin/switch-to-configuration test 2>&1")
    assert "unknown setting 'colour'" in error, error
    machine.succeed("nix store info")

with subtest("to the daemon of Nix and back, while something is built"):
    times = []
    for number, (wanted, attribute) in enumerate([("specialisation/nix/", "slow-31"), ("", "slow-32")]):
        machine.succeed(f"systemd-run --unit=build-{number} bash -lc {shlex.quote(build(attribute))}")
        machine.wait_until_succeeds("ps -eo args | grep '[r]ead -t 3'", timeout=60)
        machine.succeed(f"{system}/{wanted}bin/switch-to-configuration test >&2")
        machine.succeed("nix store info >&2", build("user"))
        machine.succeed("ps -eo args | grep '[r]ead -t 3'")
        machine.wait_until_fails(f"systemctl is-active build-{number}")
        machine.succeed(f"[ $(systemctl show -P Result build-{number}) = success ]")
        serves("nix-daemon" if wanted else "/bin/nyx")
        times.append(float(machine.succeed(time_query)))
    verify()

# These say little about a machine that is not emulated.
print(f"path-info takes {times[1]:.1f} ms with nyx and {times[0]:.1f} ms with the daemon of Nix")
