# nyx

nyx is an implementation of Nix in Rust. It is a set of crates that a program can use in place of the command `nix`, and a small program `nyx` that shows how they fit together. The formats, the store paths and the behaviour of the language are those of Nix 2.35.

It is young: use it beside Nix, and not in its place.

## Crates

| Crate | Contents |
| --- | --- |
| `store` | Hashes, store paths, archives, the store directory and its database, garbage collection, profiles, binary caches |
| `eval` | The Nix language: a parser, a lazy evaluator and the builtin functions |
| `flake` | Flake references, fetching sources, `flake.lock` |
| `build` | Building derivations in a sandbox |
| `daemon` | A store that a Nix daemon manages, on this machine or behind `ssh`; a daemon; the settings of `nix.conf` |
| `nyx` | The program, with `build`, `eval`, `flake update`, `path-info`, `copy`, `config show` and `daemon` |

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

On NixOS, the module `nixosModules.default` of the flake serves the store of the machine with nyx in place of the daemon of Nix. The programs of Nix stay, and use it as before. `nyx daemon` starts `nyx daemon --stdio` for each connection to the socket, so a client that ends takes its builders with it. What is built during an update, or during a switch from or to the daemon of Nix, goes on. `nix.daemon.enable = true` brings the daemon of Nix back.

The daemon uses the store, the database and the locks of Nix, so a machine can go back to the daemon of Nix at any time. It has the settings of `nix.conf` that `nyx config show` prints, and refuses others. `nixos-rebuild` and Locket check them before they switch.

The files of a path are on the disk before it is valid, so that a loss of power leaves no valid path without them. Derivations and other texts are the exception, as everything is in Nix by default: one of the last seconds can be damaged, and nyx then says to delete it and to evaluate again.

Every user may connect, at most 1,000 times at once. A builder with a fixed output sees no variables of the daemon but those for proxies and certificates, whatever `impureEnvVars` names.

A collection ends with an error if it cannot read a root of the system, wherever that leads. A root of a user that cannot be read, such as a link `result` on a disk that is away for a moment, keeps nothing, and the collection names it, as `--print-dead` does.

As root, builders run as the users 30001 to 30032, which NixOS has for them. Before and after a build, all processes of its user end. So nobody else builds as root with these users meanwhile: neither `nixos-install` nor a build with `--store <directory>` while the daemon builds.

It does not optimise, verify or repair a store, and does not build on other machines by itself. Channels need the builder `builtin:unpack-channel`, which it does not have.

## What does not work yet

- The client needs the daemon of nyx, or that of Nix 2.20 or later, whose protocol is 1.37 or later. Lix has an older protocol.
- The sandbox for macOS compiles, but has never run. The program `nyx` does not compile there yet, only the libraries.
- The daemon ignores settings of a client that it does not have. `--timeout` and `--max-silent-time` are among them: a build runs until it ends or its client does.
- Content-addressed and impure derivations are an error.
- Flakes have no registry, submodules, LFS or Mercurial, and no access tokens for GitHub.
- Only the daemon reads the settings in `nix.conf`. The program has a few options of its own.
- There is no `nix develop`, `nix run`, `nix profile` or `nix repl`. The daemon serves those of Nix.

The documentation of `eval` and `flake` lists the smaller differences.

## Comparisons with Nix

These find no differences from Nix 2.35 on `aarch64-linux`:

- 757 expressions of the language and 451 flake references;
- the derivation paths of a NixOS system, some packages and 300 random attributes of nixpkgs;
- the archives, database, derivations and exports of an installed system, and copies to and from binary caches;
- the builds of 66 small derivations (which of them fail, and the logs and outputs of the others), and of 28 packages that are bit for bit those of the public cache;
- the output of the program, and a build on another machine through `ssh`;
- the rows of the database and the output of the programs of Nix after the same operations through both daemons.

The functional tests of Nix that can use the store of the system succeed with the daemon of nyx, except for the one of channels.

`cargo test` runs what needs no Nix, and `cargo test -- --ignored` the rest. `nix flake check` runs the tests with machines. `crates/eval/examples/compare.rs` compares evaluations of nixpkgs.
