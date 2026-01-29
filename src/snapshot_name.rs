//! The latest-snapshot symlink, which lives in the mirror directory next to the timestamp-named
//! snapshot directories and advances with every successful snapshot creation.

use std::os::unix;
use std::path::Path;

use anyhow::{Error, bail, format_err};

use crate::config::MirrorConfig;
use crate::mirror::{list_snapshots, mirror_dir};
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

/// Atomically update the symlink at `dir/symlink_name` to point to `target`.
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
/// longer matches the configured name it stops being recognized as the auto-maintained symlink.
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
        Ok(_) => bail!("'{name}' already exists in the mirror directory - remove it first"),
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

/// Before removing snapshot `removed`, re-point the "latest" symlink if it serves that snapshot,
/// to the newest snapshot older than it, or remove the symlink if there is none.
///
/// Called before the snapshot directory goes, so the stable path never serves a tree that is
/// being deleted. A newer snapshot is passed over: it exists only if it was created without
/// updating the symlink, which keeps it off the stable path on purpose.
pub(crate) fn fixup_latest_symlink_for_removal(
    config: &MirrorConfig,
    removed: &Snapshot,
) -> Result<(), Error> {
    let symlink_name = match config.get_latest_symlink_name() {
        Some(name) => name,
        None => return Ok(()),
    };

    let dir = mirror_dir(config);
    let symlink_path = dir.join(symlink_name);

    // Only act if the path is a symlink that currently points to the removed snapshot, in
    // whatever form a hand-made one uses. A regular file there is not ours to replace.
    if latest_symlink_snapshot(config, symlink_name)? != Some(*removed) {
        return Ok(());
    }

    let snapshots = list_snapshots(config)?;
    match snapshots.iter().rev().find(|snapshot| *snapshot < removed) {
        Some(latest) => {
            atomic_update_symlink(&dir, symlink_name, &latest.to_string())?;
            println!("Updated '{symlink_name}' symlink -> {latest}");
        }
        None => {
            std::fs::remove_file(&symlink_path)
                .map_err(|err| format_err!("Failed to remove '{symlink_name}' symlink - {err}"))?;
            println!("Removed '{symlink_name}' symlink (no older snapshot remaining)");
        }
    }

    Ok(())
}
