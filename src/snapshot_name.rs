//! Both are symlinks in the mirror directory next to the timestamp-named snapshot directories:
//! the auto-maintained "latest" one advances with every successful snapshot creation, while
//! names assigned by the user stay pinned to their target.

use std::collections::HashMap;
use std::os::unix;
use std::path::Path;

use anyhow::{Error, bail, format_err};

use crate::config::MirrorConfig;
use crate::mirror::{LockedMirror, list_snapshots, mirror_dir, pool};
use crate::types::{PROXMOX_SAFE_ID_REGEX, Snapshot};

/// Reject symlink names that could escape the mirror dir or contain path separators.
pub(crate) fn validate_symlink_name(name: &str) -> Result<(), Error> {
    if !PROXMOX_SAFE_ID_REGEX.is_match(name) {
        bail!("invalid symlink name '{name}' - must match [A-Za-z0-9_][A-Za-z0-9._-]*");
    }
    Ok(())
}

/// Refuse a regular file or directory squatting `dir/symlink_name`: that almost always means
/// the user keeps something at that path themselves (a manual `last` marker, a custom export,
/// ...) and silently destroying it would be data loss without recourse.
pub(crate) fn ensure_path_usable_as_symlink(dir: &Path, symlink_name: &str) -> Result<(), Error> {
    // lstat: only refuse to clobber non-symlinks. An existing symlink (ours or pointing at
    // a snapshot) is fair game - that's the steady-state update case.
    match std::fs::symlink_metadata(dir.join(symlink_name)) {
        Ok(meta) if !meta.file_type().is_symlink() => {
            bail!(
                "'{symlink_name}' in {dir:?} is not a symlink - remove it or configure another \
                 latest-symlink-name"
            );
        }
        _ => Ok(()),
    }
}

/// Atomically update the symlink at `dir/symlink_name` to point to `target`, replacing any
/// existing symlink at that path. Use [`create_named_symlink`] for non-clobbering creation.
pub(crate) fn atomic_update_symlink(
    dir: &Path,
    symlink_name: &str,
    target: &str,
) -> Result<(), Error> {
    validate_symlink_name(symlink_name)?;
    ensure_path_usable_as_symlink(dir, symlink_name)?;
    let symlink_path = dir.join(symlink_name);

    // Use a per-call unique temp name so racing callers (and stale leftovers from crashed
    // previous processes) don't collide. symlink(2) is atomic - if the path exists it returns
    // EEXIST without clobbering, which the unique name effectively prevents.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = dir.join(format!(
        ".{symlink_name}.tmp.{}.{nonce}",
        std::process::id(),
    ));
    unix::fs::symlink(target, &tmp_path)?;
    if let Err(err) = std::fs::rename(&tmp_path, &symlink_path) {
        // Clean up the temp on rename failure so we don't leave debris in the mirror dir.
        let _ = std::fs::remove_file(&tmp_path);
        bail!("Failed to update '{symlink_name}' symlink to '{target}' - {err}");
    }

    Ok(())
}

/// Remove a no-longer-configured latest-snapshot symlink from the mirror directory.
///
/// Disabling the feature would otherwise strand it: nothing updates it again, and since it no
/// longer matches the configured name it stops being recognized as the auto-maintained symlink
/// and starts being reported as a pinned snapshot name.
///
/// Returns whether a symlink was actually removed. A missing path is not an error; a regular
/// file or directory at that path is left alone, as it is not ours to delete.
pub fn remove_latest_symlink(config: &MirrorConfig, name: &str) -> Result<bool, Error> {
    let path = mirror_dir(config).join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            std::fs::remove_file(&path)
                .map_err(|err| format_err!("Failed to remove '{name}' symlink - {err}"))?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => bail!("Failed to stat '{name}' - {err}"),
    }
}

/// Check whether `name` can become this mirror's latest-snapshot symlink in place of the
/// current one.
///
/// Meant for validating a configuration change before it is saved: a name that cannot be used
/// would otherwise be stored and make every following snapshot creation fail. A name that exists
/// in the mirror directory already is refused whatever it is, rather than replaced, as it can be
/// a link someone relies on.
pub fn check_latest_symlink_usable(config: &MirrorConfig, name: &str) -> Result<(), Error> {
    validate_symlink_name(name)?;
    match std::fs::symlink_metadata(mirror_dir(config).join(name)) {
        Ok(_) => bail!(
            "'{name}' already exists in the mirror directory - remove it first, with \
             'mirror snapshot unname' if it is a snapshot name"
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => bail!("Failed to stat '{name}' - {err}"),
    }
}

/// Point the latest-snapshot symlink `name` of this mirror at `target`.
pub fn set_latest_symlink(config: &MirrorConfig, name: &str, target: &str) -> Result<(), Error> {
    atomic_update_symlink(&mirror_dir(config), name, target)
}

/// Read the target of the latest-snapshot symlink `name`, if it currently is one.
pub fn read_latest_symlink(config: &MirrorConfig, name: &str) -> Result<Option<String>, Error> {
    let path = mirror_dir(config).join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = std::fs::read_link(&path)
                .map_err(|err| format_err!("Failed to read '{name}' symlink - {err}"))?;
            Ok(target.to_str().map(str::to_owned))
        }
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => bail!("Failed to stat '{name}' - {err}"),
    }
}

/// The snapshot of this mirror that the latest-snapshot symlink `name` points at, if any.
///
/// A symlink made or rolled back by hand counts as well, see [`symlink_target_snapshot`], not
/// only the bare timestamp this tool writes.
pub fn latest_symlink_snapshot(
    config: &MirrorConfig,
    name: &str,
) -> Result<Option<Snapshot>, Error> {
    let dir = mirror_dir(config);
    let path = dir.join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => bail!("Failed to stat '{name}' - {err}"),
    }
    let target = std::fs::read_link(&path)
        .map_err(|err| format_err!("Failed to read '{name}' symlink - {err}"))?;
    Ok(symlink_target_snapshot(&dir, &target))
}

/// The snapshot of the mirror in directory `dir` that a symlink target there refers to.
///
/// Accepts the bare timestamp this tool writes, also as `./<timestamp>` or with a trailing
/// slash, and an absolute path into the mirror directory, as a symlink made by hand may use.
/// A relative target leading elsewhere, such as `../other-mirror/<timestamp>`, or an absolute
/// one into another directory, refers to a snapshot of another mirror, whose timestamps can
/// coincide with this one's.
pub(crate) fn symlink_target_snapshot(dir: &Path, target: &Path) -> Option<Snapshot> {
    let snapshot = target.file_name()?.to_str()?.parse::<Snapshot>().ok()?;
    let parent = target.parent()?;
    let in_dir = if target.is_absolute() {
        std::fs::canonicalize(parent).ok()? == std::fs::canonicalize(dir).ok()?
    } else {
        parent == Path::new("") || parent == Path::new(".")
    };
    in_dir.then_some(snapshot)
}

/// Create a new named symlink at `dir/name` -> `target`, failing if the name is already taken.
///
/// Uses `symlink(2)`'s atomic EEXIST semantics - no TOCTOU between a stat-check and creation.
pub(crate) fn create_named_symlink(dir: &Path, name: &str, target: &str) -> Result<(), Error> {
    validate_symlink_name(name)?;
    let symlink_path = dir.join(name);
    unix::fs::symlink(target, &symlink_path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            format_err!(
                "snapshot name '{name}' is already in use (a stale name can be removed with \
                 'mirror snapshot unname')"
            )
        } else {
            format_err!("Failed to create snapshot name '{name}' - {err}")
        }
    })
}

/// How the latest-snapshot symlink was adjusted when a snapshot was removed.
pub enum LatestSymlinkFixup {
    /// The symlink did not point at the removed snapshot, or none is maintained.
    Untouched,
    /// Re-pointed to the newest snapshot older than the removed one.
    Updated { name: String, target: Snapshot },
    /// Removed, as no older snapshot remains for it.
    Removed { name: String },
    /// Pointed at the removed snapshot, but could not be adjusted. It dangles until the next
    /// snapshot creation puts it right.
    Failed { name: String, error: String },
}

/// Before removing snapshot `removed`, re-point the "latest" symlink if it serves that snapshot,
/// to the newest snapshot older than it, or remove the symlink if there is none.
///
/// Called before the snapshot directory goes, so the stable path never serves a tree that is
/// being deleted. A newer snapshot is passed over: it exists only if it was created without
/// updating the symlink, which keeps it off the stable path on purpose.
///
/// Reports a failure as [`LatestSymlinkFixup::Failed`] rather than as an error: the removal goes
/// ahead regardless, and the caller has to be able to report both.
pub(crate) fn fixup_latest_symlink_for_removal(
    config: &MirrorConfig,
    removed: &Snapshot,
) -> LatestSymlinkFixup {
    let symlink_name = match config.get_latest_symlink_name() {
        Some(name) => name,
        None => return LatestSymlinkFixup::Untouched,
    };
    match fixup_latest_symlink(config, symlink_name, removed) {
        Ok(fixup) => fixup,
        Err(err) => LatestSymlinkFixup::Failed {
            name: symlink_name.to_string(),
            error: err.to_string(),
        },
    }
}

fn fixup_latest_symlink(
    config: &MirrorConfig,
    symlink_name: &str,
    removed: &Snapshot,
) -> Result<LatestSymlinkFixup, Error> {
    let dir = mirror_dir(config);
    let symlink_path = dir.join(symlink_name);

    // Only act if the path is a symlink that currently points to the removed snapshot, in
    // whatever form a hand-made one uses. A regular file there is not ours to replace.
    if latest_symlink_snapshot(config, symlink_name)? != Some(*removed) {
        return Ok(LatestSymlinkFixup::Untouched);
    }

    let snapshots = list_snapshots(config)?;
    match snapshots.iter().rev().find(|snapshot| *snapshot < removed) {
        Some(latest) => {
            atomic_update_symlink(&dir, symlink_name, &latest.to_string())?;
            Ok(LatestSymlinkFixup::Updated {
                name: symlink_name.to_string(),
                target: *latest,
            })
        }
        None => {
            std::fs::remove_file(&symlink_path)
                .map_err(|err| format_err!("Failed to remove '{symlink_name}' symlink - {err}"))?;
            Ok(LatestSymlinkFixup::Removed {
                name: symlink_name.to_string(),
            })
        }
    }
}

/// List named snapshots (symlinks pointing to timestamp directories) in the mirror directory.
///
/// Returns a map of name -> Snapshot, excluding the auto-maintained latest-symlink.
pub fn list_snapshot_names(config: &MirrorConfig) -> Result<HashMap<String, Snapshot>, Error> {
    let dir = mirror_dir(config);
    let mut names = HashMap::new();

    let read_dir = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        Err(err) => return Err(err.into()),
    };

    let latest_symlink_name = config.get_latest_symlink_name();

    for entry in read_dir {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_symlink() {
            continue;
        }

        let name = entry.file_name().to_string_lossy().to_string();

        // Skip hidden files (temp symlinks, etc.)
        if name.starts_with('.') {
            continue;
        }

        // Skip the auto-maintained latest-symlink
        if latest_symlink_name == Some(name.as_str()) {
            continue;
        }

        // Attribute the target to a snapshot of this mirror, in the bare-timestamp form that
        // `name_snapshot` writes or as a link made by hand. Skip dangling reservations:
        // `create_snapshot --name` publishes the symlink BEFORE the rename and rolls back on
        // failure, but a hard-kill between the two leaves a name pointing at a never-committed
        // timestamp; surfacing those would confuse `mirror snapshot list`.
        let target = match std::fs::read_link(entry.path()) {
            Ok(target) => target,
            // raced with a concurrent unname, the name is simply gone
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let Some(snapshot) = symlink_target_snapshot(&dir, &target) else {
            continue;
        };
        if !dir.join(snapshot.to_string()).is_dir() {
            continue;
        }
        names.insert(name, snapshot);
    }

    Ok(names)
}

/// Assign a name to a snapshot by creating a symlink.
///
/// Needs the lifecycle lock, as the collision check reads the configured latest-symlink name,
/// which a configuration update may be replacing.
pub fn name_snapshot(mirror: &LockedMirror, snapshot: &Snapshot, name: &str) -> Result<(), Error> {
    if let Some(latest_name) = mirror.get_latest_symlink_name()
        && name == latest_name
    {
        bail!("snapshot name '{name}' collides with the latest-symlink name");
    }

    // A shared pool lock on top, so naming cannot interleave with an exclusive holder like
    // `remove_snapshot`, whose name cleanup is based on a listing taken under that lock.
    let pool = pool(mirror)?;
    let _lock = pool.lock_shared()?;

    let dir = mirror_dir(mirror);
    let snapshot_path = dir.join(snapshot.to_string());
    if !snapshot_path.is_dir() {
        bail!("snapshot '{snapshot}' does not exist");
    }

    create_named_symlink(&dir, name, &snapshot.to_string())
}

/// Remove a snapshot name (symlink only, not the underlying snapshot data).
///
/// Needs the lifecycle lock for the same reason as [`name_snapshot`].
pub fn unname_snapshot(mirror: &LockedMirror, name: &str) -> Result<(), Error> {
    validate_symlink_name(name)?;
    if let Some(latest_name) = mirror.get_latest_symlink_name()
        && name == latest_name
    {
        bail!("'{name}' is the latest symlink, not a snapshot name");
    }

    // A shared pool lock on top, as an exclusive pool holder like `remove_snapshot` bases its
    // name cleanup on a listing that must not change under it.
    let pool = pool(mirror)?;
    let _lock = pool.lock_shared()?;

    let dir = mirror_dir(mirror);
    let symlink_path = dir.join(name);

    match std::fs::symlink_metadata(&symlink_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            std::fs::remove_file(&symlink_path)?;
            Ok(())
        }
        Ok(_) => bail!("'{name}' is not a snapshot name (not a symlink)"),
        Err(err) => bail!("snapshot name '{name}' not found - {err}"),
    }
}
