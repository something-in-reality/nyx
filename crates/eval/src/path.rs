//! Paths as the language sees them: absolute, as bytes, without `.`, `..` and double slashes.

use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

/// Resolves `.`, `..` and repeated slashes without looking at the file system.
pub(crate) fn normalize(path: &[u8]) -> Vec<u8> {
    let mut normal = Vec::with_capacity(path.len());
    for component in path.split(|&byte| byte == b'/') {
        match component {
            b"" | b"." => {}
            b".." => normal.truncate(memchr::memrchr(b'/', &normal).unwrap_or(0)),
            _ => {
                normal.push(b'/');
                normal.extend_from_slice(component);
            }
        }
    }
    if normal.is_empty() {
        normal.push(b'/');
    }
    normal
}

/// The path of the operating system.
pub(crate) fn as_path(path: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(path))
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn dots_and_slashes() {
        for (path, normal) in
            [("/", "/"), ("/a//b/./c/", "/a/b/c"), ("/a/../../b", "/b"), ("/a/..", "/"), ("", "/")]
        {
            assert_eq!(normalize(path.as_bytes()), normal.as_bytes());
        }
    }
}
