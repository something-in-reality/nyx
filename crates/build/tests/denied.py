"""Tries what a builder must not do, and prints what happens."""

import os
import socket
import stat
import sys


def attempt(name, action):
    try:
        print(name, "->", action())
    except Exception as error:
        print(name, "->", type(error).__name__, getattr(error, "errno", None))


def write(path):
    with open(path, "a") as file:
        file.write("x")
    return os.listdir(os.path.dirname(path)) and "written"


def mode(path):
    return oct(os.lstat(path).st_mode)


source = os.environ["input"]
open("file", "w").close()

for bits in (0o4755, 0o2755, 0o6755, 0o1755, 0o755):
    attempt(f"chmod {bits:o}", lambda: (os.chmod("file", bits), mode("file")))
    attempt(f"fchmod {bits:o}", lambda: os.fchmod(os.open("file", os.O_RDONLY), bits))
    attempt(f"fchmodat {bits:o}", lambda: os.chmod("file", bits, follow_symlinks=False))
attempt("mkdir", lambda: (os.mkdir("directory", 0o6755), mode("directory")))

attempt("setxattr", lambda: os.setxattr("file", "user.a", b"1"))
attempt("fsetxattr", lambda: os.setxattr(os.open("file", os.O_RDWR), "user.a", b"1"))
attempt("lsetxattr", lambda: os.setxattr("file", "user.a", b"1", follow_symlinks=False))
attempt("getxattr", lambda: os.getxattr("file", "user.a"))
attempt("listxattr", lambda: os.listxattr("file"))
attempt("access control list", lambda: os.setxattr("file", "system.posix_acl_access", b""))

attempt("block device", lambda: os.mknod("device", stat.S_IFBLK | 0o600, os.makedev(254, 2)))
attempt("character device", lambda: os.mknod("device", stat.S_IFCHR | 0o600, os.makedev(1, 3)))
attempt("setuid", lambda: os.setuid(0))
attempt("setgid", lambda: os.setgid(0))
attempt("setgroups", lambda: os.setgroups([]))
attempt("chown to another user", lambda: os.chown("file", 0, 0))
attempt("host name", lambda: socket.sethostname("other"))
attempt("priority", lambda: os.nice(-1))
attempt("chroot", lambda: os.chroot("/build"))
attempt("kill the first process", lambda: os.kill(1, 9) if os.getpid() != 1 else None)
attempt("kernel settings", lambda: write("/proc/sys/kernel/hostname"))
attempt("kernel trigger", lambda: write("/proc/sysrq-trigger"))

attempt("address of a host", lambda: socket.getaddrinfo("cache.nixos.org", 443))
attempt("connection", lambda: socket.create_connection(("1.1.1.1", 80), 3))
attempt("connection with IPv6", lambda: socket.create_connection(("2606:4700:4700::1111", 80), 3))
attempt("loopback", lambda: bool(socket.create_server(("127.0.0.1", 0)).getsockname()))
attempt("loopback with IPv6", lambda: bool(socket.create_server(("::1", 0), family=socket.AF_INET6)))
attempt("raw socket", lambda: socket.socket(socket.AF_INET, socket.SOCK_RAW, 1))
attempt("interfaces", lambda: socket.if_nameindex())

for path in ["/etc/passwd", "/etc/shadow", "/home", "/root", "/run", "/sys", "/usr", "/var", "/lib"]:
    attempt(f"read {path}", lambda: os.stat(path) and "exists")
attempt("write to an input", lambda: write(source))
attempt("remove an input", lambda: os.remove(source))
attempt("replace an input", lambda: os.rename("file", source))
attempt("hard link to an input", lambda: os.link(source, "link"))
attempt("write to /etc", lambda: write("/bin/sh"))
attempt("other store paths", lambda: write("/nix/store/other"))
attempt("other processes", lambda: [name for name in os.listdir("/proc") if name.isdigit()] == [str(os.getpid())])
sys.stdout.flush()
