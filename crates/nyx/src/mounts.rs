//! Writing to a store that is mounted read-only.

use std::path::Path;

use anyhow::Result;

/// Lets this process write to the store in `root`, if it is root and the store is mounted read-only, as NixOS does.
/// Other processes still cannot.
///
/// This only has an effect on the threads that start later.
#[cfg(target_os = "linux")]
pub(crate) fn make_writable(root: &Path) -> Result<()> {
    use std::io;

    use anyhow::Context as _;
    use nix::sched::{CloneFlags, unshare};
    use rustix::fs::{StatVfsMountFlags, statvfs};
    use rustix::mount::{MountFlags, mount_remount};

    let store = root.join(store::STORE_DIR.trim_start_matches('/'));
    // The store may not exist yet.
    let Ok(status) = statvfs(&store) else { return Ok(()) };
    if !rustix::process::geteuid().is_root() || !status.f_flag.contains(StatVfsMountFlags::RDONLY) {
        return Ok(());
    }
    let mut flags = MountFlags::BIND;
    for (is_set, flag) in [
        (StatVfsMountFlags::NODEV, MountFlags::NODEV),
        (StatVfsMountFlags::NOSUID, MountFlags::NOSUID),
        (StatVfsMountFlags::NOEXEC, MountFlags::NOEXEC),
    ] {
        flags.set(flag, status.f_flag.contains(is_set));
    }
    let remount = || {
        unshare(CloneFlags::CLONE_NEWNS)?;
        mount_remount(&store, flags, c"")?;
        io::Result::Ok(())
    };
    remount().with_context(|| format!("cannot make '{}' writable", store.display()))
}

/// The store is never mounted read-only here.
#[cfg(not(target_os = "linux"))]
#[expect(clippy::unnecessary_wraps, reason = "it can fail on other systems")]
pub(crate) fn make_writable(_root: &Path) -> Result<()> {
    Ok(())
}
