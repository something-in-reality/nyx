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
| `daemon` | A store that a Nix daemon manages, on this machine or behind `ssh` |
| `nyx` | The program, with `build`, `eval`, `flake update`, `path-info` and `copy` |

The client of the daemon protocol is from [Harmonia](https://github.com/nix-community/harmonia).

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

## What does not work yet

- nyx has no daemon of its own. A user who does not own `/nix/store` needs the daemon of Nix 2.20 or later, whose protocol is 1.37 or later. Lix has an older protocol.
- The sandbox for macOS compiles, but has never run.
- Content-addressed and impure derivations are an error.
- Flakes have no registry, submodules, LFS or Mercurial, and no access tokens for GitHub.
- The settings in `nix.conf` are not read.
- There is no `nix develop`, `nix run`, `nix profile` or `nix repl`.

The documentation of `eval` and `flake` lists the smaller differences.

## Comparisons with Nix

These find no differences from Nix 2.35 on `aarch64-linux`:

- 757 expressions of the language and 451 flake references;
- the derivation paths of a NixOS system, some packages and 300 random attributes of nixpkgs;
- the archives, database, derivations and exports of an installed system, and copies to and from binary caches;
- the builds of 66 small derivations (which of them fail, and the logs and outputs of the others), and of 28 packages that are bit for bit those of the public cache;
- the output of the program, and a build on another machine through `ssh`.

`cargo test` runs what needs no Nix, and `cargo test -- --ignored` the rest. `crates/eval/examples/compare.rs` compares evaluations of nixpkgs.
