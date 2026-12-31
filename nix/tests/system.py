import shlex

machine.wait_for_unit("multi-user.target")
system = machine.succeed("readlink -f /run/current-system").strip()


def as_user(command):
    return f"su - alice -c {shlex.quote(command)}"


def build(attribute, options="--no-link"):
    return machine.succeed(f"nix build --print-out-paths -f /etc/expression.nix {attribute} {options}").strip()


with subtest("the system has no other Nix"):
    closure = machine.succeed(f"nix-store -qR {system}").splitlines()
    assert len(closure) > 100, closure
    others = [path for path in closure if "-nix-2" in path and "-nix-nyx-" not in path]
    assert not others, others
    # The machine has registered its store with this program.
    assert machine.succeed(f"nix path-info -r {system}").splitlines() == closure

with subtest("users build and evaluate"):
    path = machine.succeed(as_user("nix build --no-link --print-out-paths -f /etc/expression.nix other")).strip()
    assert machine.succeed(f"cat {path}") == "other\n"
    version = machine.succeed(as_user("nix eval --impure --raw --expr builtins.nixVersion"))
    assert version in machine.succeed("nix --version"), version

with subtest("another machine uses the store through ssh"):
    machine.succeed("ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/id_ed25519")
    machine.succeed("install -D -o alice /root/.ssh/id_ed25519.pub /home/alice/.ssh/authorized_keys")
    machine.succeed("ssh-keyscan localhost > /root/.ssh/known_hosts")
    machine.wait_for_unit("sshd.service")
    for user in ["alice", "root"]:
        machine.succeed("cp /root/.ssh/id_ed25519.pub /root/.ssh/authorized_keys")
        info = machine.succeed(f"nix path-info --store ssh-ng://{user}@localhost {path}").strip()
        assert info == path, info
    machine.succeed("echo text > /tmp/file")
    machine.succeed(f"nix copy --no-check-sigs --to /tmp/other {path}")
    machine.succeed(f"nix copy --no-check-sigs --from /tmp/other --to ssh-ng://alice@localhost {path}")

with subtest("a collection deletes old generations and what they needed"):
    profile = "/nix/var/nix/profiles/test"
    old, new = build("old"), build("new")
    for path in [old, new]:
        machine.succeed(f"nix-env -p {profile} --set {path}")
    generations = machine.succeed(f"nix-env --list-generations -p {profile}").splitlines()
    assert [line.split()[0] for line in generations] == ["1", "2"] and "(current)" in generations[1], generations
    machine.succeed("systemctl start nix-gc.service", f"test -e {old} -a -e {new}")
    machine.succeed(f"touch -h -d '50 days ago' {profile}-1-link", f"touch -h -d '40 days ago' {profile}-2-link")
    machine.succeed("systemctl start nix-gc.service", f"test -e {new}")
    machine.fail(f"test -e {old} -o -e {profile}-1-link")

with subtest("the machine switches to another system"):
    # A switch fails if the session of a user ends meanwhile.
    machine.wait_until_fails("systemctl is-active user@1000.service")
    other = f"{system}/specialisation/other"
    machine.succeed(f"nix-env -p /nix/var/nix/profiles/system --set $(readlink -f {other})")
    machine.succeed(f"{other}/bin/switch-to-configuration test >&2", "test -e /etc/other")
    machine.succeed(f"{system}/bin/switch-to-configuration test >&2", "test ! -e /etc/other")
    machine.fail("systemctl --failed --no-legend | grep .")
