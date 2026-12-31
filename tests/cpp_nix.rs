//! Where the C++ Nix is, with which tests compare.

use std::path::Path;

/// A program of the C++ Nix, or `program` itself if it is an absolute path. The development shell `comparisons` has the
/// directory in `CPP_NIX`, as the `nix` of `PATH` may be this one.
pub(crate) fn cpp_nix(program: &str) -> String {
    let directory = std::env::var("CPP_NIX");
    let directory = directory.unwrap_or_else(|_| panic!("this needs `nix develop .#comparisons`"));
    Path::new(&directory).join(program).display().to_string()
}
