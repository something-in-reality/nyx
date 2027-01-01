# nyx

nyx is an implementation of Nix in Rust. It is a set of crates that a program can use in place of the command `nix`, and a program that has the names, commands and options of Nix. The formats, the store paths and the behaviour of the language are those of Nix 2.35.

It is young, and has what a few NixOS machines and their owner need. What it does not have is an error, and is listed below.

## Crates

| Crate | Contents |
| --- | --- |
| `store` | Hashes, store paths, archives, the store directory and its database, garbage collection, profiles, binary caches |
| `eval` | The Nix language: a parser, a lazy evaluator and the builtin functions |
| `flake` | Flake references, fetching sources, `flake.lock` |
| `build` | Building derivations in a sandbox |
| `daemon` | A store that a Nix daemon manages, on this machine or behind `ssh`; a daemon; the settings of `nix.conf` |
| `shell` | The environment of a derivation, for the shell of a developer |
| `nyx` | The program |

The daemon protocol is from [Harmonia](https://github.com/nix-community/harmonia).

## Use

The crates are not on crates.io. Add those that you need as Git dependencies with this repository as `git` and a commit as `rev`. This evaluates an output of the flake in the current directory, and prints it as JSON:

```rust
use daemon::{Daemon, SOCKET};
use flake::LocalFlake;
use std::{error::Error, sync::Arc};

fn main() -> Result<(), Box<dyn Error>> {
    let store = Daemon::connect(SOCKET, "/", Box::new(|event| eprintln!("{event}")))?;
    println!("{}", LocalFlake::new(Arc::new(store)).json("packages.x86_64-linux")?);
    Ok(())
}
```

`cargo doc --open` shows the interfaces. The program has the options of Nix: `cargo run -p nyx -- build --no-link --print-out-paths .#default`.

## The daemon

On NixOS, the module `nixosModules.default` of the flake serves the store of the machine with nyx in place of the daemon of Nix. The programs of Nix use it as before. `nyx daemon` starts `nyx daemon --stdio` for each connection to the socket, so a client that ends takes its builders with it. What is built during an update, or during a switch from or to the daemon of Nix, goes on. `nix.daemon.enable = true` brings the daemon of Nix back.

The daemon uses the store, the database and the locks of Nix, so a machine can go back to the daemon of Nix at any time. It has the settings of `nix.conf` that `nyx config show` prints, and refuses others; see [Settings](#settings). `nixos-rebuild` and Locket check them before they switch.

The files of a path are on the disk before it is valid, so that a loss of power leaves no valid path without them. Derivations and other texts are the exception, as everything is in Nix by default: one of the last seconds can be damaged, and nyx then says to delete it and to evaluate again.

Every user may connect, at most 1,000 times at once. A builder with a fixed output sees no variables of the daemon but those for proxies and certificates, whatever `impureEnvVars` names.

A collection ends with an error if it cannot read a root of the system, wherever that leads. A root of a user that cannot be read, such as a link `result` on a disk that is away for a moment, keeps nothing, and the collection names it, as `--print-dead` does.

The log of the daemon has a line for the start of each collection, with what started it and for which user, and one for its end, with the number of paths and bytes.

As root, builders run as the members of the group that `build-users-group` names, `nixbld` by default, on Linux and on macOS. Without this group, or if it has no members, root can't build. NixOS, nix-darwin and the installer of Nix create it. Before and after a build, all processes of its user end, also those of a person who is in this group, as with the C++ Nix. So nobody else builds as root with these users meanwhile: neither `nixos-install` nor a build with `--store <directory>` while the daemon builds.

It does not optimise, verify or repair a store, and does not build on other machines by itself. Channels need the builder `builtin:unpack-channel`, which it does not have.

## The program

The package `nix` of the flake has the program by the names of Nix, so that it can be `nix.package` in NixOS:

```nix
{
  imports = [ nyx.nixosModules.default ];
  nix.package = nyx.packages.x86_64-linux.nix;
  # These are built with the C++ Nix, or for it.
  documentation.nixos.enable = false;
  system.tools.nixos-rebuild.enable = false;
  system.tools.nixos-option.enable = false;
}
```

| Name | Commands |
| --- | --- |
| `nix`, `nyx` | `build`, `eval`, `run`, `develop`, `print-dev-env`, `shell`, `fmt`, `path-info`, `copy`, `log`; `flake` with `update`, `lock`, `check`, `show`, `metadata`, `archive` and `prefetch`; `store` with `info`, `delete`, `gc` and `diff-closures`; `derivation show`, `hash convert`, `config show`, `daemon` |
| `nix-store` | `--query`, `--realise`, `--delete`, `--gc`, `--export`, `--import`, `--load-db`, `--check-validity` |
| `nix-env` | `--profile` with `--set`, `--list-generations`, `--switch-generation` or `--rollback` |
| `nix-collect-garbage` | `--delete-older-than` |
| `nix-daemon` | `--stdio` |

An option or an argument that has no effect here is an error, except for those that only say how much Nix prints. So `--log-format internal-json` is one, and `nix store delete` takes store paths only.

A flake reference such as `nixpkgs` stands for what `/etc/nix/registry.json` says, which NixOS writes from `nix.registry`. There is no registry on the network.

## Settings

`nyx config show` prints the settings, which have the names and the meaning that they have in Nix 2.35. Some can have one value only, such as `sandbox`, and another one is an error. These differ:

- By default, `builders` is empty and names no file, `sandbox-fallback` is `false`, and `system-features` has no `uid-range`.
- `extra-platforms` is empty by default, except for `i686-linux` on `x86_64-linux`. Nix adds the levels of the processor, such as `x86_64-v3-linux`, and `x86_64-darwin` where Rosetta is installed.
- `use-xdg-base-directories` can have both values and changes nothing, as no command here uses one of these directories unless it is named.

Nix has these settings on Linux, and nyx does not. In a file or as an option, such a setting is an error, as are the older names of settings, such as `build-cores`. Only the daemon ignores one that a client sends.

`abort-on-warn`, `accept-flake-config`, `allow-dirty`, `allow-dirty-locks`, `allow-import-from-derivation`, `allow-new-privileges`, `allow-symlinked-store`, `allow-unsafe-native-code-during-evaluation`, `allowed-impure-host-deps`, `allowed-uris`, `always-allow-substitutes`, `auto-allocate-uids`, `bash-prompt`, `bash-prompt-prefix`, `bash-prompt-suffix`, `build-dir`, `build-hook`, `build-poll-interval`, `builders-use-substitutes`, `commit-lock-file-summary`, `compress-build-log`, `debugger-on-trace`, `debugger-on-warn`, `diff-hook`, `download-buffer-size`, `download-speed`, `eval-attrset-update-layer-rhs-threshold`, `eval-cache`, `eval-profile-file`, `eval-profiler`, `eval-profiler-frequency`, `eval-system`, `external-builders`, `filetransfer-retry-attempts`, `filetransfer-retry-delay`, `filetransfer-retry-delay-rate-limited`, `filetransfer-retry-jitter`, `filetransfer-retry-max-delay`, `filter-syscalls`, `flake-registry`, `fsync-metadata`, `fsync-store-paths`, `gc-reserved-space`, `hashed-mirrors`, `http-connections`, `http2`, `http3`, `id-count`, `ignore-try`, `ignored-acls`, `impersonate-linux-26`, `impure-env`, `json-log-path`, `keep-build-log`, `keep-env-derivations`, `keep-failed`, `lint-absolute-path-literals`, `lint-short-path-literals`, `lint-url-literals`, `max-build-log-size`, `max-call-depth`, `max-substitution-jobs`, `min-free-check-interval`, `nar-buffer-size`, `narinfo-cache-meta-ttl`, `narinfo-cache-negative-ttl`, `narinfo-cache-positive-ttl`, `netrc-file`, `nix-path`, `nix-shell-always-looks-for-shell-nix`, `nix-shell-shebang-arguments-relative-to-script`, `plugin-files`, `post-build-hook`, `pre-build-hook`, `preallocate-contents`, `print-missing`, `pure-eval`, `require-drop-supplementary-groups`, `restrict-eval`, `run-diff-hook`, `sandbox-build-dir`, `sandbox-dev-shm-size`, `secret-key-files`, `show-trace`, `ssl-cert-file`, `stalled-download-timeout`, `start-id`, `store`, `sync-before-registering`, `trace-function-calls`, `trace-import-from-derivation`, `trace-verbose`, `trust-tarballs-from-git-forges`, `upgrade-nix-store-path-url`, `use-case-hack`, `use-cgroups`, `use-registries`, `use-sqlite-wal`, `user-agent-suffix`, `warn-large-path-threshold`, `warn-short-path-literals`.

## What does not work yet

- The client needs the daemon of nyx, or that of Nix 2.20 or later, whose protocol is 1.37 or later. Lix has an older protocol.
- On macOS, no machine has nyx as its daemon yet, and there is no module for nix-darwin. What has run is the test of the flake, `test-macos`, as root on one Mac: it has a store of its own, and covers the sandbox and the daemon under launchd. The setting `sandbox` has to be `true`, and a derivation with `__sandboxProfile` is an error, as with Nix. `__impureHostDeps` has no effect: every builder can read `/System/Library`, `/usr/lib`, `/bin/sh` and the usual devices, and nothing else that this attribute may name.
- Content-addressed and impure derivations are an error.
- Flakes have no submodules, LFS or Mercurial.
- There is no `nix profile`, `nix repl`, `nix search`, `nix-build`, `nix-shell` or `nix-instantiate`, and there are no channels.
- `path-info --json` has no `registrationTime`, and `flake metadata` no fingerprint.
- `nix-collect-garbage --delete-older-than` deletes generations in the directories of the user who calls it only. For root, it warns about each directory of another user, whose old generations the C++ Nix would delete.
- `nix-store -r` says by its exit code which kind of failure there was (100, 101, 102 or 104), but only with a store that it opens itself. Through a daemon the exit code is 1, as with Nix.
- A question whether a path is valid also keeps the path, until the connection ends. So it waits for the answer of a collection that is running, and can fail on a full disk. With the C++ Nix, it only reads.

The documentation of `eval` and `flake` lists the smaller differences.

## Comparisons with Nix

These find no differences from Nix 2.35 on `aarch64-linux`:

- 757 expressions of the language and 451 flake references;
- the derivation paths of a NixOS system, some packages and 300 random attributes of nixpkgs;
- the archives, database, derivations and exports of an installed system, and copies to and from binary caches;
- the builds of 66 small derivations (which of them fail, and the logs and outputs of the others), and of 28 packages that are bit for bit those of the public cache;
- the output of about 75 calls of the program, of which six fail as with Nix, and a build on another machine through `ssh`;
- the variables, functions and options of 11 development shells;
- the rows of the database and the output of the programs of Nix after the same operations through both daemons.

The functional tests of Nix that can use the store of the system succeed with the daemon of nyx, except for the one of channels.

`cargo test` runs what needs no Nix, and `nix develop .#comparisons -c cargo test -- --ignored` the rest: this shell has the C++ Nix to compare with, wherever `nix` is nyx. `nix flake check` runs the tests with machines. `crates/eval/examples/compare.rs` compares evaluations of nixpkgs.
