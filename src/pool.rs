use std::cmp::max;
use std::collections::{HashMap, hash_map::Entry};
use std::fs::{File, Metadata, hard_link};
use std::io::{Read, Write};
use std::ops::Deref;
use std::os::linux::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Error, bail, format_err};
use nix::unistd;

use proxmox_apt::deb822::CheckSums;
use proxmox_human_byte::HumanByte;
use proxmox_sys::fs::{CreateOptions, create_path, file_get_contents};
use proxmox_time::epoch_i64;
use walkdir::WalkDir;

use crate::types::VerifyMode;

use crate::types::{Diff, Snapshot};

#[derive(Debug)]
/// Pool consisting of two (possibly overlapping) directory trees:
/// - pool_dir contains checksum files added by `add_file`
/// - link_dir contains directories and hardlinks to checksum files created by `link_file`
///
/// Files are considered orphaned and eligible for GC if they either only exist in pool_dir
/// or only exist in link dir.
pub(crate) struct Pool {
    pool_dir: PathBuf,
    link_dir: PathBuf,
}

/// Lock guard used to guard against concurrent modification
pub(crate) struct PoolLockGuard<'lock> {
    pool: &'lock Pool,
    _lock: Option<File>,
}

impl Pool {
    /// Create a new pool by creating `pool_dir` and `link_dir`.
    ///
    /// Pool dir can already exist, link dir must not exist before calling this function, or be
    /// empty.
    pub(crate) fn create(link_dir: &Path, pool: &Path) -> Result<Self, Error> {
        // An empty one is taken over: it can be left behind by an operation that recreated it
        // for a mirror that was being removed at the same time.
        if link_dir.exists() && link_dir.read_dir()?.next().is_some() {
            bail!("Pool link dir {link_dir:?} already exists.");
        }

        if !pool.exists() {
            create_path(pool, None, None)?;
        }

        create_path(link_dir, None, None)?;

        Ok(Self {
            pool_dir: pool.to_path_buf(),
            link_dir: link_dir.to_path_buf(),
        })
    }

    /// Open an existing pool. `pool_dir` and `link_dir` must exist.
    pub(crate) fn open(link_dir: &Path, pool: &Path) -> Result<Self, Error> {
        if !link_dir.exists() {
            bail!("Pool link dir {link_dir:?} doesn't exist.")
        }

        if !pool.exists() {
            bail!("Pool dir {pool:?} doesn't exist.");
        }

        Ok(Self {
            pool_dir: pool.to_path_buf(),
            link_dir: link_dir.to_path_buf(),
        })
    }

    /// Acquire an exclusive lock for destructive operations (GC, destroy, unlink).
    pub(crate) fn lock(&self) -> Result<PoolLockGuard<'_>, Error> {
        let timeout = std::time::Duration::new(30, 0);
        let lock = Some(proxmox_sys::fs::open_file_locked(
            self.lock_path(),
            timeout,
            true,
            CreateOptions::default(),
        )?);

        Ok(PoolLockGuard {
            pool: self,
            _lock: lock,
        })
    }

    /// Acquire a shared lock for non-destructive operations (add, link, read).
    ///
    /// Multiple shared locks can be held concurrently, allowing parallel snapshot creations. An
    /// exclusive lock (for GC/destroy) waits for all shared locks to be released first.
    ///
    /// Shared holders never remove a pool entry, so an entry that exists when a shared lock is
    /// taken stays valid for as long as it is held. The one exception is a misfiled name, a wrong
    /// extra name on the inode of another file, which `add_file` atomically replaces by a name for
    /// the right content; the inode stays.
    /// Corrupt content is repaired inside the existing inode by [`PoolLockGuard::add_file`] rather
    /// than unlinked, which keeps every hardlink that `link_dir` already holds registered and
    /// fixes the snapshots using it instead of turning them into garbage collection fodder.
    pub(crate) fn lock_shared(&self) -> Result<PoolLockGuard<'_>, Error> {
        let timeout = std::time::Duration::new(30, 0);
        let lock = Some(proxmox_sys::fs::open_file_locked(
            self.lock_path(),
            timeout,
            false,
            CreateOptions::default(),
        )?);

        Ok(PoolLockGuard {
            pool: self,
            _lock: lock,
        })
    }

    /// Returns whether the pool contains a file for the given checksum.
    pub(crate) fn contains(&self, checksums: &CheckSums) -> bool {
        match self.get_checksum_paths(checksums) {
            Ok(paths) => paths.iter().any(|path| path.exists()),
            Err(_err) => false,
        }
    }

    /// Returns the file contents for a given checksum, optionally `verify`ing whether the on-disk
    /// data matches the checksum.
    pub(crate) fn get_contents(
        &self,
        checksums: &CheckSums,
        verify: bool,
    ) -> Result<Vec<u8>, Error> {
        let source = self
            .get_checksum_paths(checksums)?
            .into_iter()
            .find(|path| path.exists())
            .ok_or_else(|| format_err!("Pool doesn't contain file with this checksum."))?;

        let data = file_get_contents(source)?;
        if verify {
            verify_all_checksums(checksums, &data)?
        };
        Ok(data)
    }

    // Helper to return all possible checksum file paths for a given checksum. Checksums considered
    // insecure will be ignored.
    fn get_checksum_paths(&self, checksums: &CheckSums) -> Result<Vec<PathBuf>, Error> {
        if !checksums.is_secure() {
            bail!("pool cannot operate on files lacking secure checksum!");
        }

        let mut res = Vec::new();

        if let Some(sha512) = checksums.sha512 {
            let mut pool = self.pool_dir.clone();
            pool.push("sha512");
            pool.push(hex::encode(sha512));
            res.push(pool);
        }

        if let Some(sha256) = checksums.sha256 {
            let mut pool = self.pool_dir.clone();
            pool.push("sha256");
            pool.push(hex::encode(sha256));
            res.push(pool);
        }

        if res.is_empty() {
            bail!("Couldn't determine any checksum paths.");
        }

        Ok(res)
    }

    fn path_in_pool(&self, path: &Path) -> bool {
        path.starts_with(&self.pool_dir)
    }

    /// Whether `path` lies below the link directory. `Path::starts_with` compares components as
    /// they are, without resolving `..`, and the relative part comes from repository indices, so
    /// anything but plain names in it is refused rather than trusted to stay inside.
    fn path_in_link_dir(&self, path: &Path) -> bool {
        path.strip_prefix(&self.link_dir).is_ok_and(|relative| {
            relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        })
    }

    fn lock_path(&self) -> PathBuf {
        let mut lock_path = self.pool_dir.clone();
        lock_path.push(".lock");
        lock_path
    }

    fn replacement_lock_path(&self) -> PathBuf {
        self.pool_dir.join(".replace.lock")
    }

    fn is_lock_path(&self, path: &Path) -> bool {
        path == self.lock_path() || path == self.replacement_lock_path()
    }

    /// Acquire the lock serializing the replacement of misfiled names, see
    /// [`PoolLockGuard::replace_misfiled`]. Only taken while holding a pool lock.
    fn lock_replacement(&self) -> Result<File, Error> {
        proxmox_sys::fs::open_file_locked(
            self.replacement_lock_path(),
            std::time::Duration::new(30, 0),
            true,
            CreateOptions::default(),
        )
    }

    pub(crate) fn get_path(&self, rel_path: &Path) -> Result<PathBuf, Error> {
        let mut path = self.link_dir.clone();
        path.push(rel_path);

        if self.path_in_link_dir(&path) {
            Ok(path)
        } else {
            bail!("Relative path not inside pool's link directory.");
        }
    }

    /// Verify pool checksum files.
    ///
    /// In `Full` mode, every file is read and its checksum verified against the filename. In
    /// `Size` mode, only existence is checked, and that a file is not empty unless empty data is
    /// what its checksum describes, a quick sanity check without reading file contents.
    ///
    /// The shared lock is (re)acquired per file: verifying a large pool takes far longer than
    /// the lock acquisition timeout, and holding one lock across the whole run would starve
    /// exclusive lockers like GC or a snapshot removal.
    /// Entries removed by such a concurrent operation after the initial scan are skipped, not
    /// counted as errors.
    ///
    /// Returns `(verified_count, error_count, total_bytes)`.
    pub(crate) fn verify(&self, mode: VerifyMode) -> Result<(usize, usize, u64), Error> {
        let (inode_map, _) = self.lock_shared()?.get_inode_csum_map()?;
        let total = inode_map.len();
        let label = if mode.needs_full_verify() {
            "checksum-verifying"
        } else {
            "checking"
        };
        eprintln!("{label} {total} pool files..");

        let mut verified = 0usize;
        let mut errors = 0usize;
        let mut total_bytes = 0u64;
        let progress_modulo = max(total / 20, 1);

        for checksums in inode_map.values() {
            let _locked = self.lock_shared()?;
            let paths = self.get_checksum_paths(checksums)?;
            let Some(path) = paths.iter().find(|p| p.exists()) else {
                eprintln!("skipping {paths:?} - removed by a concurrent operation");
                continue;
            };

            if mode.needs_full_verify() {
                match Digests::of_file(path) {
                    Ok(digests) => {
                        total_bytes += digests.len;
                        if let Err(err) = digests.verify(checksums) {
                            eprintln!("FAILED: {path:?} - {err}");
                            errors += 1;
                        } else {
                            verified += 1;
                        }
                    }
                    Err(err) => {
                        eprintln!("FAILED: {path:?} - read error: {err}");
                        errors += 1;
                    }
                }
            } else {
                match path.metadata() {
                    Ok(meta) => {
                        total_bytes += meta.len();
                        // an empty index is legitimate, its checksum says whether empty is right
                        if meta.len() == 0 && checksums.verify(&[]).is_err() {
                            eprintln!("FAILED: {path:?} - zero-length file");
                            errors += 1;
                        } else {
                            verified += 1;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        eprintln!("FAILED: {path:?} - stat error: {err}");
                        errors += 1;
                    }
                }
            }

            if (verified + errors).is_multiple_of(progress_modulo) {
                eprintln!("Progress: {}/{total} files checked..", verified + errors);
            }
        }

        Ok((verified, errors, total_bytes))
    }
}

impl PoolLockGuard<'_> {
    /// Check whether the pool contains a usable file with the expected size.
    ///
    /// Returns `Ok(true)` if the file exists and is usable, or `Ok(false)` if it is missing or
    /// unusable. Nothing is removed: a caller told `false` re-fetches the file and hands the
    /// verified data to [`Self::add_file`], which repairs the entry in place.
    ///
    /// `expected_size` comes from the repository index, so a disagreement is not on its own
    /// evidence that the stored data is wrong - the index can be. An entry whose size differs
    /// is therefore checksum-verified, and kept if it verifies.
    pub(crate) fn contains_with_size(
        &self,
        checksums: &CheckSums,
        expected_size: usize,
    ) -> Result<bool, Error> {
        for path in &self.get_checksum_paths(checksums)? {
            if let Ok(meta) = path.metadata() {
                if meta.len() == expected_size as u64 {
                    return Ok(true);
                }
                // `expected_size` comes from the repository index, not from the pool, so a size
                // disagreement does not by itself mean the stored data is bad. Confirm against
                // the checksum before reporting a miss: a re-fetch capped at the index's wrong
                // size would fail, so a correct entry must not be thrown away over it.
                let content_ok = verify_file_checksums(checksums, path).is_ok();
                if content_ok {
                    eprintln!(
                        "Warning: pool file {path:?} has size {} instead of {expected_size} \
                         as the index says, but its content verifies, keeping it",
                        meta.len(),
                    );
                    return Ok(true);
                }
                eprintln!(
                    "Warning: pool file {path:?} has size {} instead of {expected_size} and \
                     fails verification, fetching it again",
                    meta.len(),
                );
                return Ok(false);
            }
        }
        Ok(false)
    }

    /// Check whether the pool contains a file whose content matches `checksums`.
    ///
    /// Returns `Ok(true)` if the file exists and its data verifies, or `Ok(false)` if missing
    /// or if the content does not match. Like [`Self::contains_with_size`] this only reports,
    /// the repair happens in [`Self::add_file`] once the caller has fetched correct data.
    pub(crate) fn contains_verified(&self, checksums: &CheckSums) -> Result<bool, Error> {
        for path in &self.get_checksum_paths(checksums)? {
            if !path.exists() {
                continue;
            }
            // an unreadable file is as unusable as one with the wrong content
            if let Err(err) = verify_file_checksums(checksums, path) {
                eprintln!(
                    "Warning: pool file {path:?} failed verification, fetching it again - {err}"
                );
                return Ok(false);
            }
            return Ok(true);
        }
        Ok(false)
    }

    // Helper to scan the pool for all checksum files and the total link count. The resulting
    // HashMap can be used to check whether files in `link_dir` are properly registered in the
    // pool or orphaned.
    fn get_inode_csum_map(&self) -> Result<(HashMap<u64, CheckSums>, u64), Error> {
        let mut inode_map: HashMap<u64, CheckSums> = HashMap::new();
        let mut link_count = 0;

        for pool_entry in WalkDir::new(&self.pool.pool_dir).into_iter() {
            let pool_entry = pool_entry?;
            let name = pool_entry.file_name().to_owned();

            let path = pool_entry.into_path();
            if self.is_lock_path(&path) {
                continue;
            };

            // Skip tempfiles before stat-ing: `publish_pool_file_exclusive` unlinks them right
            // after linking, and this walk runs under a shared lock, so a concurrent add can
            // make one vanish between readdir and stat, which is no reason to abort the scan.
            if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".tmp."))
            {
                continue;
            }
            let meta = match path.metadata() {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => bail!("Failed to stat pool entry {path:?} - {err}"),
            };
            if meta.is_file() {
                let parent_dir_name = path
                    .parent()
                    .and_then(|parent_dir| parent_dir.file_name())
                    .and_then(|dir_name| dir_name.to_str());

                if parent_dir_name.is_none()
                    || (parent_dir_name != Some("sha256") && parent_dir_name != Some("sha512"))
                {
                    eprintln!("skipping unknown pool path {path:?}");
                    continue;
                }

                let csum = match name.len() {
                    128 => {
                        let mut bytes = [0u8; 64];
                        hex::decode_to_slice(name.to_string_lossy().as_bytes(), &mut bytes)?;
                        CheckSums {
                            sha512: Some(bytes),
                            ..Default::default()
                        }
                    }
                    64 => {
                        let mut bytes = [0u8; 32];
                        hex::decode_to_slice(name.to_string_lossy().as_bytes(), &mut bytes)?;
                        CheckSums {
                            sha256: Some(bytes),
                            ..Default::default()
                        }
                    }
                    len => {
                        eprintln!("Invalid checksum file name length {len}: {path:?}");
                        continue;
                    }
                };

                let existing = inode_map.entry(meta.st_ino());

                if let Entry::Vacant(_) = existing {
                    link_count += meta.st_nlink();
                }

                existing.or_default().merge(&csum)?;
            }
        }

        Ok((inode_map, link_count))
    }

    /// Syncs the pool into a target pool, optionally verifying file contents along the way.
    ///
    /// This proceeds in four phases:
    /// - iterate over source pool checksum files to obtain information about existing files
    /// - iterate over source pool links, add missing checksum files and links to target pool
    /// - iterate over target pool links, remove those which are not present in source pool
    /// - if links were removed in phase 3, run GC on target pool
    pub(crate) fn sync_pool(
        &self,
        target: &Pool,
        verify: VerifyMode,
        sync: bool,
    ) -> Result<(), Error> {
        let target = target.lock()?;

        let (inode_map, total_link_count) = self.get_inode_csum_map()?;

        let total_count = inode_map.len();
        println!("Found {total_count} pool checksum files.");

        let mut added_count = 0usize;
        let mut added_size = 0usize;
        let mut link_count = 0usize;

        println!("Looking for new files and links..");
        let mut checked_link_count = 0;
        let progress_modulo = max(total_link_count / 50, 10) as usize;
        let mut last_progress = epoch_i64();

        for link_entry in WalkDir::new(&self.pool.link_dir)
            .into_iter()
            .filter_entry(not_transient)
        {
            let link_entry = link_entry?;
            if link_entry.file_type().is_symlink() {
                continue;
            }
            let path = link_entry.into_path();

            let meta = path.metadata()?;
            if !meta.is_file() {
                continue;
            };

            checked_link_count += 1;

            match inode_map.get(&meta.st_ino()) {
                Some(csum) => {
                    // A target entry failing the size or full check is re-added from the source
                    // below, which repairs it in place, instead of failing the sync. Size mode
                    // compares against the source file's size, catching truncated target copies at
                    // stat cost.
                    let present = match verify {
                        VerifyMode::Full => target.contains_verified(csum)?,
                        VerifyMode::Size => target.contains_with_size(csum, meta.len() as usize)?,
                        VerifyMode::None => target.contains(csum),
                    };
                    if !present {
                        // Checked against every digest unless verification is turned off for the
                        // medium: hashing costs little next to writing to it, and a damaged file
                        // must not end up there.
                        let source = self
                            .get_checksum_paths(csum)?
                            .into_iter()
                            .find(|path| path.exists())
                            .ok_or_else(|| format_err!("pool file for {path:?} is missing"))?;
                        let checked = !matches!(verify, VerifyMode::None);
                        let len = target.copy_file_from(&source, csum, checked, sync)?;

                        added_count += 1;
                        added_size += len as usize;
                    }

                    let path = path.strip_prefix(&self.pool.link_dir)?;

                    if target.link_file(csum, path)? {
                        link_count += 1;
                    }
                }
                None => bail!("Found file not part of source pool: {path:?}"),
            }

            if checked_link_count % progress_modulo == 0 || last_progress + 30 < epoch_i64() {
                last_progress = epoch_i64();
                println!(
                    "Progress: checked {checked_link_count} links; added {added_count} files ({}) / {link_count} links to target pool",
                    HumanByte::from(added_size),
                );
            }
        }
        println!(
            "Stats: checked {checked_link_count} links; added {added_count} files ({}) / {link_count} links to target pool",
            HumanByte::from(added_size),
        );

        println!("Looking for vanished files..");
        let mut vanished_count = 0usize;
        let mut orphaned_count: usize = 0usize;
        let (target_inode_map, _target_link_count) = target.get_inode_csum_map()?;

        for link_entry in WalkDir::new(&target.link_dir).into_iter() {
            let link_entry = link_entry?;
            if link_entry.file_type().is_symlink() {
                continue;
            }
            let path = link_entry.into_path();
            if target.path_in_pool(&path) {
                continue;
            };

            let meta = path.metadata()?;
            if !meta.is_file() {
                continue;
            };

            let rel_path = path.strip_prefix(&target.pool.link_dir)?;
            // a transient tree an earlier sync copied goes, even while the source still has it
            let transient = rel_path.components().next().is_some_and(|first| {
                transient_top_level_name(&first.as_os_str().to_string_lossy())
            });
            if transient || !self.pool.get_path(rel_path)?.exists() {
                match target_inode_map.get(&meta.st_ino()) {
                    Some(_csum) => {
                        target.unlink_file(&path, true)?;
                        vanished_count += 1;
                    }
                    None => {
                        eprintln!("Found path in target pool that is not registered: {path:?}");
                        orphaned_count += 1;
                    }
                }
            }
        }

        if vanished_count > 0 || orphaned_count > 0 {
            if vanished_count > 0 {
                println!("Unlinked {vanished_count} vanished files.");
            }
            if orphaned_count > 0 {
                println!("Found {orphaned_count} orphaned files.");
            }
            println!("Running GC now.");
            let (count, size) = target.gc()?;
            println!(
                "GC removed {count} files, freeing {}",
                HumanByte::from(size)
            );
        } else {
            println!("None found.")
        }

        println!(
            "Syncing done: added {added_count} files ({}) / {link_count} links to target pool",
            HumanByte::from(added_size),
        );

        Ok(())
    }

    /// Add `data` to the pool under `checksums`, repairing a damaged entry if one is there.
    ///
    /// If `checksums` contains multiple trusted checksums, they will be linked to the first
    /// checksum file. The caller must have verified `data` against `checksums` beforehand.
    ///
    /// Safe to call concurrently under shared locks: a missing path is published via a
    /// tempfile + `link(2)` that fails atomically with EEXIST if another writer got there
    /// first, so the inode that pre-existing hardlinks under `link_dir` already point to is
    /// never rotated. Secondary checksum paths use the same EEXIST-tolerant `hard_link`.
    ///
    /// An existing path holding different bytes is rewritten in place instead. The pool is
    /// addressed by content, so `data` is by definition what that path must hold, which makes
    /// the rewrite idempotent no matter how many callers do it at once. Keeping the inode is
    /// the point: replacing it would orphan every hardlink `link_dir` holds and let the next
    /// garbage collection strip the file from the snapshots using it, whereas the rewrite
    /// repairs all of them at once.
    pub(crate) fn add_file(
        &self,
        data: &[u8],
        checksums: &CheckSums,
        sync: bool,
    ) -> Result<(), Error> {
        let csum_paths = self.pool.get_checksum_paths(checksums)?;

        // A repair writes over content that older snapshots already link, so `data` has to
        // match every digest it gets stored under, not only the one the caller checked. A
        // reference carrying the SHA512 of one file and the SHA256 of another passes the
        // download check on the first and would otherwise be written over the second one's
        // entry. Only paid for when an entry exists, publishing never touches existing content.
        if csum_paths.iter().any(|path| path.exists()) {
            verify_all_checksums(checksums, data)
                .map_err(|err| format_err!("refusing to repair pool entry - {err}"))?;
        }

        self.add_content(csum_paths, Content::Bytes(data), sync)
    }

    /// Add a file to the pool under `checksums` like [`add_file`](Self::add_file), without
    /// reading it into memory. The file was checked against every digest while it was written,
    /// and becomes the pool entry itself if there is none yet.
    pub(crate) fn add_verified_file(
        &self,
        file: &VerifiedFile,
        checksums: &CheckSums,
        sync: bool,
    ) -> Result<(), Error> {
        if file.checksums != *checksums {
            bail!("{:?} was verified against other checksums", file.path);
        }
        let csum_paths = self.pool.get_checksum_paths(checksums)?;
        self.add_content(csum_paths, Content::File(file), sync)
    }

    /// Copy `source`, an entry of another pool, into this one under `checksums`. The copy goes in
    /// pieces through a file in the pool directory, which the exclusive lock keeps garbage
    /// collection away from, rather than through memory. Unless `checked`, its content is trusted
    /// to match `checksums`, but only for a new entry: like in [`add_file`](Self::add_file), an
    /// existing one is only rewritten with content checked against every digest.
    ///
    /// Returns the size of the copied file.
    pub(crate) fn copy_file_from(
        &self,
        source: &Path,
        checksums: &CheckSums,
        checked: bool,
        sync: bool,
    ) -> Result<u64, Error> {
        let csum_paths = self.pool.get_checksum_paths(checksums)?;
        let mut reader =
            File::open(source).map_err(|err| format_err!("Failed to open {source:?} - {err}"))?;
        let dir = &self.pool.pool_dir;
        let file = if checked || csum_paths.iter().any(|path| path.exists()) {
            VerifiedFile::write(&mut reader, checksums, dir, sync)
        } else {
            VerifiedFile::write_unchecked(&mut reader, checksums, dir, sync)
        }
        .map_err(|err| format_err!("Failed to copy {source:?} - {err}"))?;
        self.add_content(csum_paths, Content::File(&file), sync)?;
        Ok(file.len())
    }

    fn add_content(
        &self,
        csum_paths: Vec<PathBuf>,
        content: Content<'_>,
        sync: bool,
    ) -> Result<(), Error> {
        let mut csum_paths = csum_paths.into_iter();
        let first = csum_paths
            .next()
            .ok_or_else(|| format_err!("Failed to determine first checksum path"))?;

        if !self.repair_or_replace(&first, content, None, sync)? {
            ensure_parent_dir_exists(&first)?;
            match content {
                Content::Bytes(data) => publish_pool_file_exclusive(&first, data, sync)?,
                // Linked rather than copied: the file is on the same file system as the pool,
                // and complete and synced already. Another writer that published first holds
                // the same content, see `publish_pool_file_exclusive`.
                Content::File(file) => match hard_link(&file.path, &first) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => bail!("Failed to link {:?} at {first:?} - {err}", file.path),
                },
            }
        }
        for target in csum_paths {
            if self.repair_or_replace(&target, content, Some(&first), sync)? {
                continue;
            }
            ensure_parent_dir_exists(&target)?;
            match hard_link(&first, &target) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format_err!(
                        "Failed to link {first:?} at {target:?} - {err}"
                    ));
                }
            }
        }

        Ok(())
    }

    /// Bring an existing pool name at `target` in line with `content` like [`repair_pool_file`],
    /// and replace it if it is misfiled. `source` is a pool name holding the content already,
    /// which a replacement links rather than holding the content in an inode of its own.
    ///
    /// Returns whether `target` holds the content now. `Ok(false)` means the caller still has to
    /// publish it.
    fn repair_or_replace(
        &self,
        target: &Path,
        content: Content<'_>,
        source: Option<&Path>,
        sync: bool,
    ) -> Result<bool, Error> {
        match repair_pool_file(target, content, sync)? {
            PoolEntry::Present => Ok(true),
            PoolEntry::Missing => Ok(false),
            PoolEntry::Misfiled(_) => self.replace_misfiled(target, content, source, sync),
        }
    }

    /// Replace `target`, found to be a misfiled name, for
    /// [`repair_or_replace`](Self::repair_or_replace).
    ///
    /// Shared holders adding the same file can find the same misfiled name at once. One replacing
    /// it after another has done so already would drop the inode the snapshot of the other one
    /// links, which garbage collection then deletes as an orphan. So this decides again under a
    /// lock of its own, which every replacement holds.
    fn replace_misfiled(
        &self,
        target: &Path,
        content: Content<'_>,
        source: Option<&Path>,
        sync: bool,
    ) -> Result<bool, Error> {
        let _lock = self.pool.lock_replacement()?;
        match repair_pool_file(target, content, sync)? {
            PoolEntry::Present => Ok(true),
            PoolEntry::Missing => Ok(false),
            PoolEntry::Misfiled(owner) => {
                eprintln!(
                    "Pool file {target:?} holds the content of {owner:?}, replacing the wrong name \
                     instead of repairing the file"
                );
                replace_pool_name(target, content, source, sync)?;
                Ok(true)
            }
        }
    }

    /// Links previously added file into `path` (relative to `link_dir`). Missing parent
    /// directories will be created automatically.
    pub(crate) fn link_file(&self, checksums: &CheckSums, path: &Path) -> Result<bool, Error> {
        let path = self.pool.get_path(path)?;
        if !self.pool.path_in_link_dir(&path) {
            bail!(
                "Cannot link file outside of pool - {:?} -> {:?}.",
                self.pool.link_dir,
                path
            );
        }

        let csum_paths = self.pool.get_checksum_paths(checksums)?;

        let source = csum_paths
            .iter()
            .find(|path| path.exists())
            .ok_or_else(|| format_err!("Cannot link file which doesn't exist in pool."))?;

        if !self.pool.path_in_pool(source) {
            bail!("Cannot link to file outside of pool.");
        }

        link_file_do(source, &path)
    }

    /// Unlink a previously linked file at `path` (absolute, must be below `link_dir`). Optionally
    /// remove any parent directories that became empty.
    pub(crate) fn unlink_file(
        &self,
        mut path: &Path,
        remove_empty_parents: bool,
    ) -> Result<(), Error> {
        if !self.pool.path_in_link_dir(path) {
            bail!("Cannot unlink file outside of pool.");
        }

        unistd::unlink(path)?;

        if !remove_empty_parents {
            return Ok(());
        }

        while let Some(parent) = path.parent() {
            path = parent;

            if !self.pool.path_in_link_dir(path)
                || path == self.pool.link_dir
                || path.read_dir()?.next().is_some()
            {
                break;
            }

            std::fs::remove_dir(path)?;
        }

        Ok(())
    }

    /// Remove a directory tree at `path` (absolute, must be below `link_dir`)
    pub(crate) fn remove_dir(&self, path: &Path) -> Result<(), Error> {
        if !self.pool.path_in_link_dir(path) {
            bail!("Cannot unlink file outside of pool.");
        }

        std::fs::remove_dir_all(path)
            .map_err(|err| format_err!("Failed to remove {path:?} - {err}"))
    }

    /// Run a garbage collection, removing
    /// - any checksum files that have no links outside of `pool_dir`
    /// - any files in `link_dir` that have no corresponding checksum files
    /// - any empty directories below `link_dir` remaining after the file removal
    pub(crate) fn gc(&self) -> Result<(usize, u64), Error> {
        let (inode_map, _link_count) = self.get_inode_csum_map()?;

        // Reclaim stale tempfiles left by a crashed `publish_pool_file_exclusive`: each is an
        // extra hardlink to a real pool inode that inflates its link count, so the entry would
        // otherwise look permanently in-use and never be collected below. Adds hold the shared
        // lock, so under this exclusive lock any `.tmp.` file is provably abandoned. Sweep them
        // up front so the link-count comparison in the pool-dir pass sees the corrected count.
        for entry in WalkDir::new(&self.pool.pool_dir).into_iter() {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".tmp."))
            {
                let path = entry.path();
                eprintln!("Removing stale tempfile {path:?}");
                unistd::unlink(path)?;
            }
        }

        let mut count = 0;
        let mut size = 0;

        let handle_entry = |entry: Result<walkdir::DirEntry, walkdir::Error>,
                            count: &mut usize,
                            size: &mut u64,
                            remove_empty_dir: bool|
         -> Result<(), Error> {
            let entry = entry?;
            if entry.file_type().is_symlink() {
                return Ok(());
            }
            let path = entry.into_path();
            if self.is_lock_path(&path) {
                return Ok(());
            }

            let meta = path.metadata()?;
            if remove_empty_dir
                && meta.is_dir()
                && path != self.pool.link_dir
                && path.read_dir()?.next().is_none()
            {
                std::fs::remove_dir(path)?;
                return Ok(());
            }
            if !meta.is_file() {
                return Ok(());
            };
            let remove = if let Some(csum) = inode_map.get(&meta.st_ino()) {
                let expected_link_count = self
                    .get_checksum_paths(csum)?
                    .iter()
                    .filter(|path| path.exists())
                    .count();
                let actual_link_count = meta.st_nlink() as usize;

                match actual_link_count.cmp(&expected_link_count) {
                    std::cmp::Ordering::Less => {
                        eprintln!("Something fishy going on with {path:?}");
                        false
                    }
                    std::cmp::Ordering::Equal => {
                        // only checksum files remaining
                        eprintln!("Removing {path:?}");
                        true
                    }
                    std::cmp::Ordering::Greater => {
                        // still has regular links to checksum files
                        false
                    }
                }
            } else {
                eprintln!("Removing orphan: {path:?}");
                true
            };

            if remove {
                *count += 1;
                *size += meta.st_size();
                unistd::unlink(&path)?;
            }
            Ok(())
        };

        // Leftovers of snapshot removals are removed as a whole before, see `mirror::gc`, and one
        // still there could not be, so it would only fail the collection of everything else. The
        // pool files it links stay, as they are still linked. A filter on the walk does not stop
        // it from descending with `contents_first`, hence the check of the first path component.
        WalkDir::new(&self.pool.link_dir)
            .contents_first(true)
            .into_iter()
            .filter(|entry| {
                entry.as_ref().map_or(true, |entry| {
                    !entry
                        .path()
                        .strip_prefix(&self.pool.link_dir)
                        .ok()
                        .and_then(|relative| relative.components().next())
                        .is_some_and(|first| first.as_os_str().to_string_lossy().starts_with('.'))
                })
            })
            .try_for_each(|entry| handle_entry(entry, &mut count, &mut size, true))?;
        WalkDir::new(&self.pool.pool_dir)
            .into_iter()
            .try_for_each(|entry| handle_entry(entry, &mut count, &mut size, false))?;

        Ok((count, size))
    }

    /// Destroy this pool instance by removing `link_dir` and running a GC. The pool base dir will remain.
    pub(crate) fn destroy(self) -> Result<(), Error> {
        // remove links so GC can pick them up
        std::fs::remove_dir_all(&self.link_dir)?;

        // GC expects the link dir to exist
        create_path(&self.link_dir, None, None)?;
        self.gc()?;

        // now remove the empty one again
        std::fs::remove_dir_all(&self.link_dir)?;
        Ok(())
    }

    /// Rename a link or directory from `from` to `to` (both relative to `link_dir`).
    pub(crate) fn rename(&self, from: &Path, to: &Path) -> Result<(), Error> {
        let mut abs_from = self.link_dir.clone();
        abs_from.push(from);

        let mut abs_to = self.link_dir.clone();
        abs_to.push(to);

        if !self.path_in_link_dir(&abs_from) || !self.path_in_link_dir(&abs_to) {
            bail!("Can only rename within pool..");
        }

        std::fs::rename(&abs_from, &abs_to)
            .map_err(|err| format_err!("Failed to rename {abs_from:?} to {abs_to:?} - {err}"))
    }

    /// Calculate diff between two pool dirs
    pub(crate) fn diff_dirs(&self, path: &Path, other_path: &Path) -> Result<Diff, Error> {
        let mut diff = Diff::default();

        let handle_entry = |entry: Result<walkdir::DirEntry, walkdir::Error>,
                            base: &Path,
                            other_base: &Path,
                            changed: Option<&mut Vec<(PathBuf, u64)>>,
                            missing: &mut Vec<(PathBuf, u64)>|
         -> Result<(), Error> {
            let entry = entry?;
            if entry.file_type().is_symlink() {
                return Ok(());
            }
            let path = entry.into_path();

            let meta = path.metadata()?;
            if !meta.is_file() {
                return Ok(());
            };

            let relative = path.strip_prefix(base)?;
            let mut absolute = other_base.to_path_buf();
            absolute.push(relative);
            if absolute.exists() {
                if let Some(changed) = changed {
                    let other_meta = absolute.metadata()?;
                    if other_meta.st_ino() != meta.st_ino() {
                        changed.push((
                            relative.to_path_buf(),
                            meta.st_size().abs_diff(other_meta.st_size()),
                        ));
                    }
                }
            } else {
                missing.push((relative.to_path_buf(), meta.st_size()));
            }

            Ok(())
        };

        let path = self.get_path(path)?;
        let other_path = self.get_path(other_path)?;

        WalkDir::new(&path).into_iter().try_for_each(|entry| {
            handle_entry(
                entry,
                &path,
                &other_path,
                Some(&mut diff.changed.paths),
                &mut diff.removed.paths,
            )
        })?;
        WalkDir::new(&other_path)
            .into_iter()
            .try_for_each(|entry| {
                handle_entry(entry, &other_path, &path, None, &mut diff.added.paths)
            })?;

        Ok(diff)
    }

    /// Calculate diff between two pools
    pub(crate) fn diff_pools(&self, other: &Pool) -> Result<Diff, Error> {
        let mut diff = Diff::default();

        let handle_entry = |entry: Result<walkdir::DirEntry, walkdir::Error>,
                            pool: &Pool,
                            pool_csums: &HashMap<u64, CheckSums>,
                            other_pool: &Pool,
                            other_csums: &HashMap<u64, CheckSums>,
                            changed: Option<&mut Vec<(PathBuf, u64)>>,
                            missing: &mut Vec<(PathBuf, u64)>|
         -> Result<(), Error> {
            let entry = entry?;
            if entry.file_type().is_symlink() {
                return Ok(());
            }
            let path = entry.into_path();

            let meta = path.metadata()?;
            if !meta.is_file() {
                return Ok(());
            };

            let base = &pool.link_dir;

            let relative = path.strip_prefix(base)?;
            let absolute = other_pool.get_path(relative)?;
            if absolute.exists() {
                if let Some(changed) = changed {
                    let csum = match pool_csums.get(&meta.st_ino()) {
                        Some(csum) => csum,
                        None => {
                            eprintln!("{path:?} path not registered with pool.");
                            changed.push((relative.to_path_buf(), 0)); // TODO add warning/error field?
                            return Ok(());
                        }
                    };
                    let other_meta = absolute.metadata()?;
                    let other_csum = match other_csums.get(&other_meta.st_ino()) {
                        Some(csum) => csum,
                        None => {
                            eprintln!("{absolute:?} path not registered with pool.");
                            changed.push((relative.to_path_buf(), 0)); // TODO add warning/error field?
                            return Ok(());
                        }
                    };
                    if csum != other_csum {
                        changed.push((
                            relative.to_path_buf(),
                            meta.st_size().abs_diff(other_meta.st_size()),
                        ));
                    }
                }
            } else {
                missing.push((relative.to_path_buf(), meta.st_size()));
            }

            Ok(())
        };

        let other = other.lock_shared()?;
        let (csums, _) = self.get_inode_csum_map()?;
        let (other_csums, _) = other.get_inode_csum_map()?;

        WalkDir::new(&self.link_dir)
            .into_iter()
            .filter_entry(not_transient)
            .try_for_each(|entry| {
                handle_entry(
                    entry,
                    self,
                    &csums,
                    &other,
                    &other_csums,
                    Some(&mut diff.changed.paths),
                    &mut diff.removed.paths,
                )
            })?;
        WalkDir::new(&other.link_dir)
            .into_iter()
            .try_for_each(|entry| {
                handle_entry(
                    entry,
                    &other,
                    &other_csums,
                    self,
                    &csums,
                    None,
                    &mut diff.added.paths,
                )
            })?;

        Ok(diff)
    }

    pub(crate) fn list_files(&self) -> Result<Vec<(PathBuf, Metadata)>, Error> {
        let mut file_list = Vec::new();
        WalkDir::new(&self.link_dir)
            .into_iter()
            .filter_entry(not_transient)
            .try_for_each(|entry| -> Result<(), Error> {
                let entry = entry?;
                if entry.file_type().is_symlink() {
                    return Ok(());
                }
                let path = entry.into_path();
                let meta = path.metadata()?;
                let relative = path.strip_prefix(&self.link_dir)?;

                file_list.push((relative.to_path_buf(), meta));
                Ok(())
            })?;
        Ok(file_list)
    }
}

/// Whether a walk of a link directory enters `entry`. Next to the snapshots, the top level holds
/// a hidden leftover of a snapshot removal that could not delete all files, and the `.tmp` tree
/// of a snapshot creation that is running or was interrupted. Neither is part of a snapshot, so a
/// medium gets neither, and its diff and listing leave them out.
fn not_transient(entry: &walkdir::DirEntry) -> bool {
    entry.depth() != 1 || !transient_top_level_name(&entry.file_name().to_string_lossy())
}

/// Whether `name`, at the top of a link directory, belongs to one of the transient entries that
/// [`not_transient`] leaves out.
fn transient_top_level_name(name: &str) -> bool {
    name.starts_with('.')
        || name
            .strip_suffix(".tmp")
            .is_some_and(|snapshot| snapshot.parse::<Snapshot>().is_ok())
}

/// Verify `data` against every secure digest in `checksums`, not only the strongest one.
///
/// `CheckSums::verify` stops at the first digest it trusts, which is enough to accept a download
/// but not to store it: the pool files the data under each digest it is given, so all of them
/// have to match before the data may be written under their names.
pub(crate) fn verify_all_checksums(checksums: &CheckSums, data: &[u8]) -> Result<(), Error> {
    Digests::of_slice(data).verify(checksums)
}

/// Verify the file at `path` against every secure digest in `checksums`, see
/// [`verify_all_checksums`], reading it in pieces rather than into memory as a whole.
pub(crate) fn verify_file_checksums(checksums: &CheckSums, path: &Path) -> Result<(), Error> {
    Digests::of_file(path)
        .map_err(|err| format_err!("Failed to read {path:?} - {err}"))?
        .verify(checksums)
}

/// Verify what `reader` yields against every secure digest in `checksums`, reading it in pieces.
pub(crate) fn verify_reader_checksums(
    checksums: &CheckSums,
    reader: &mut impl Read,
) -> Result<(), Error> {
    Digests::copy(reader, &mut std::io::sink())?.verify(checksums)
}

/// SHA256 and SHA512 of some content, and its length.
struct Digests {
    sha256: [u8; 32],
    sha512: [u8; 64],
    len: u64,
}

impl Digests {
    fn of_slice(data: &[u8]) -> Self {
        Self {
            sha256: openssl::sha::sha256(data),
            sha512: openssl::sha::sha512(data),
            len: data.len() as u64,
        }
    }

    fn of_file(path: &Path) -> std::io::Result<Self> {
        Self::copy(&mut File::open(path)?, &mut std::io::sink())
    }

    /// The digests of what `reader` yields, which is copied to `writer` on the way in pieces, so
    /// that content of any size takes the same small amount of memory.
    fn copy(reader: &mut impl Read, writer: &mut impl Write) -> std::io::Result<Self> {
        let mut sha256 = openssl::sha::Sha256::new();
        let mut sha512 = openssl::sha::Sha512::new();
        let mut len = 0u64;
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let read = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(read) => read,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            sha256.update(&buf[..read]);
            sha512.update(&buf[..read]);
            writer.write_all(&buf[..read])?;
            len += read as u64;
        }
        Ok(Self {
            sha256: sha256.finish(),
            sha512: sha512.finish(),
            len,
        })
    }

    /// Check these against every secure digest in `checksums`, not only the strongest one.
    fn verify(&self, checksums: &CheckSums) -> Result<(), Error> {
        if !checksums.is_secure() {
            bail!("no SHA256 or SHA512 checksum to verify against");
        }
        if let Some(expected) = checksums.sha512
            && self.sha512 != expected
        {
            bail!(
                "SHA512 mismatch: {} != {}",
                hex::encode(self.sha512),
                hex::encode(expected)
            );
        }
        if let Some(expected) = checksums.sha256
            && self.sha256 != expected
        {
            bail!(
                "SHA256 mismatch: {} != {}",
                hex::encode(self.sha256),
                hex::encode(expected)
            );
        }
        Ok(())
    }
}

/// What gets stored in a pool entry: data in memory, or a file too large to hold there.
#[derive(Clone, Copy)]
enum Content<'a> {
    Bytes(&'a [u8]),
    File(&'a VerifiedFile),
}

impl Content<'_> {
    fn len(&self) -> u64 {
        match self {
            Content::Bytes(data) => data.len() as u64,
            Content::File(file) => file.len,
        }
    }
}

/// A file whose content was checked against every secure digest of `checksums` while it was
/// written, for [`PoolLockGuard::add_verified_file`], or trusted to match them for a copy between
/// pools with verification turned off, see [`write_unchecked`](Self::write_unchecked). Removed
/// again when dropped, the pool entry made from it stays.
pub(crate) struct VerifiedFile {
    path: PathBuf,
    len: u64,
    checksums: CheckSums,
}

impl VerifiedFile {
    /// Write what `reader` yields to a new file in `dir`, which has to be on the file system of
    /// the pool it is going to be added to, and verify it against `checksums` on the way.
    ///
    /// The name starts with `.tmp.`, which pool scans skip and garbage collection sweeps up in the
    /// pool directory, should a crash leave one behind there.
    pub(crate) fn write(
        reader: &mut impl Read,
        checksums: &CheckSums,
        dir: &Path,
        sync: bool,
    ) -> Result<Self, Error> {
        Self::write_do(reader, checksums, dir, sync, true)
    }

    /// Like [`write`](Self::write), but without computing any digest: the content is trusted to
    /// match `checksums`. Only for [`PoolLockGuard::copy_file_from`], which never lets such a
    /// file rewrite an existing pool entry.
    fn write_unchecked(
        reader: &mut impl Read,
        checksums: &CheckSums,
        dir: &Path,
        sync: bool,
    ) -> Result<Self, Error> {
        Self::write_do(reader, checksums, dir, sync, false)
    }

    fn write_do(
        reader: &mut impl Read,
        checksums: &CheckSums,
        dir: &Path,
        sync: bool,
        checked: bool,
    ) -> Result<Self, Error> {
        let path = dir.join(tmp_file_name("verified"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&path)
            .map_err(|err| format_err!("Failed to create {path:?} - {err}"))?;
        let mut verified = Self {
            path,
            len: 0,
            checksums: *checksums,
        };
        // Tells a failing source, like a download running into its timeout, which is reported as
        // it is, from a failing write, which names the file.
        let mut read_failed = false;
        let mut source = ReadTracker {
            inner: reader,
            failed: &mut read_failed,
        };
        let copied = match checked {
            true => {
                Digests::copy(&mut source, &mut file).map(|digests| (digests.len, Some(digests)))
            }
            false => {
                let mut source = std::io::BufReader::with_capacity(1024 * 1024, &mut source);
                std::io::copy(&mut source, &mut file).map(|len| (len, None))
            }
        };
        let (len, digests) = copied.map_err(|err| match read_failed {
            true => format_err!("{err}"),
            false => format_err!("Failed to write {:?} - {err}", verified.path),
        })?;
        if let Some(digests) = digests {
            digests.verify(checksums)?;
        }
        if sync {
            file.sync_all()
                .map_err(|err| format_err!("Failed to sync {:?} - {err}", verified.path))?;
        }
        verified.len = len;
        Ok(verified)
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }
}

impl Drop for VerifiedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A reader noting whether it failed, for telling its errors from those of a writer.
struct ReadTracker<'a, R> {
    inner: R,
    failed: &'a mut bool,
}

impl<R: Read> Read for ReadTracker<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let result = self.inner.read(buf);
        *self.failed = result.is_err();
        result
    }
}

/// Whether the files at `a` and `b` hold the same bytes, compared in pieces.
fn same_content(a: &Path, b: &Path) -> std::io::Result<bool> {
    let (mut a, mut b) = (File::open(a)?, File::open(b)?);
    let mut buf_a = vec![0u8; 1024 * 1024];
    let mut buf_b = vec![0u8; 1024 * 1024];
    loop {
        let read = a.read(&mut buf_a)?;
        if read == 0 {
            return Ok(b.read(&mut buf_b[..1])? == 0);
        }
        match b.read_exact(&mut buf_b[..read]) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(err) => return Err(err),
        }
        if buf_a[..read] != buf_b[..read] {
            return Ok(false);
        }
    }
}

/// A name for a temporary file, unique within this process and among processes.
fn tmp_file_name(suffix: &str) -> String {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".tmp.{}.{counter}.{suffix}", std::process::id())
}

fn link_file_do(source: &Path, target: &Path) -> Result<bool, Error> {
    ensure_parent_dir_exists(target)?;
    if !source.exists() {
        bail!("Cannot link file that doesn't exist.");
    }

    if target.exists() {
        let source_inode = source.metadata()?.st_ino();
        let target_inode = target.metadata()?.st_ino();
        if source_inode == target_inode {
            return Ok(false);
        } else {
            bail!(
                "Target path {:?} already exists as link to ino#{:?}, unlink first.",
                target,
                target_inode
            );
        }
    }

    hard_link(source, target)
        .map_err(|err| format_err!("Failed to link {:?} at {:?} - {}", source, target, err))?;

    Ok(true)
}
fn ensure_parent_dir_exists(path: &Path) -> Result<(), Error> {
    let parent = path
        .parent()
        .ok_or_else(|| format_err!("Cannot create parent directory of {:?}", path))?;
    create_path(parent, None, None).map(|_| ())
}

/// What a pool name holds, compared with the content it should hold.
enum PoolEntry {
    /// Nothing, the name does not exist.
    Missing,
    /// The content, possibly after a repair in place.
    Present,
    /// The content of the other pool file named by the path, see [`filed_elsewhere`].
    Misfiled(PathBuf),
}

/// Bring an existing pool file at `target` in line with `content`, keeping its inode.
///
/// Every hardlink under `link_dir` shares this inode, so writing through it repairs each
/// snapshot that references the file. Unlinking and republishing instead would leave those
/// hardlinks pointing at an inode the pool no longer knows, which garbage collection then
/// deletes out of snapshots that were never part of the operation.
///
/// The exception is an inode that holds another valid pool file, see [`filed_elsewhere`]. It is
/// left alone and reported as misfiled then, only its wrong name may be replaced.
///
/// The content is written before the file is truncated to its new length, so a reader racing the
/// repair sees either old or new bytes in the overlapping range but never a file that briefly
/// went empty.
fn repair_pool_file(target: &Path, content: Content<'_>, sync: bool) -> Result<PoolEntry, Error> {
    let meta = match std::fs::metadata(target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(PoolEntry::Missing),
        Err(err) => bail!("Failed to stat pool file {target:?} - {err}"),
    };

    // Identical content, the common case of another writer having published it a moment ago, can
    // only come with the same size. An unreadable file is as damaged as one with the wrong content.
    let mut current = None;
    if meta.len() == content.len() {
        match content {
            Content::Bytes(data) => match std::fs::read(target) {
                Ok(existing) if existing == data => return Ok(PoolEntry::Present),
                Ok(existing) => current = Some(existing),
                Err(_) => {}
            },
            Content::File(file) => {
                if same_content(target, &file.path).unwrap_or(false) {
                    return Ok(PoolEntry::Present);
                }
            }
        }
    }

    // A repair has to know whose content it would overwrite.
    if let Ok(Some(owner)) = filed_elsewhere(target, current.as_deref(), &meta) {
        return Ok(PoolEntry::Misfiled(owner));
    }

    eprintln!("Repairing damaged pool file {target:?} in place");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(target)
        .map_err(|err| format_err!("Failed to open pool file {target:?} for repair - {err}"))?;
    let written = match content {
        Content::Bytes(data) => file.write_all(data),
        Content::File(source) => File::open(&source.path)
            .and_then(|mut source| std::io::copy(&mut source, &mut file))
            .map(|_| ()),
    };
    written.map_err(|err| format_err!("Failed to repair pool file {target:?} - {err}"))?;
    file.set_len(content.len())
        .map_err(|err| format_err!("Failed to truncate pool file {target:?} - {err}"))?;
    if sync {
        file.sync_all()
            .map_err(|err| format_err!("Failed to sync repaired pool file {target:?} - {err}"))?;
    }

    Ok(PoolEntry::Present)
}

/// The other pool name of the inode at `target`, if its content is correctly filed under that
/// name. `current` is that content if the caller has read it already, otherwise the file is
/// hashed as it is read, without holding all of it in memory.
///
/// Such an inode is not damaged but misfiled: `target` is a wrong extra name for a valid file.
/// Versions before the pool checked every digest could create these from inconsistent metadata,
/// adding the SHA256 name of one file to the inode of another whose SHA512 had verified. Writing
/// the data for `target` into it would overwrite that other file in every snapshot linking it.
fn filed_elsewhere(
    target: &Path,
    current: Option<&[u8]>,
    meta: &Metadata,
) -> std::io::Result<Option<PathBuf>> {
    let Some(pool_dir) = target.parent().and_then(Path::parent) else {
        return Ok(None);
    };
    let digests = match current {
        Some(content) => Digests::of_slice(content),
        None => Digests::of_file(target)?,
    };
    let candidates = [
        pool_dir.join("sha512").join(hex::encode(digests.sha512)),
        pool_dir.join("sha256").join(hex::encode(digests.sha256)),
    ];
    Ok(candidates.into_iter().find(|path| {
        path != target
            && std::fs::metadata(path).is_ok_and(|other| {
                other.st_dev() == meta.st_dev() && other.st_ino() == meta.st_ino()
            })
    }))
}

/// Atomically publish `data` at `target`, leaving any pre-existing inode alone.
///
/// Writes to a unique tempfile in the same directory and then `link(2)`s it to `target`.
/// If `target` already exists, `link(2)` fails with EEXIST and we treat that as success: the
/// pool is content-addressed by `target`'s name, so the existing inode has the same content
/// and any hardlinks under `link_dir` that already reference it must remain valid. Plain
/// `replace_file` (tempfile + `rename(2)`) would unconditionally rotate the inode and turn
/// those hardlinks into orphans for the next GC.
fn publish_pool_file_exclusive(target: &Path, data: &[u8], sync: bool) -> Result<(), Error> {
    let parent = target
        .parent()
        .ok_or_else(|| format_err!("pool path {target:?} has no parent"))?;
    let target_name = target
        .file_name()
        .ok_or_else(|| format_err!("pool path {target:?} has no file name"))?
        .to_string_lossy();
    let tmp_path = parent.join(tmp_file_name(&target_name));

    let result = (|| -> Result<(), Error> {
        let mut tmp = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp_path)?;
        tmp.write_all(data)?;
        if sync {
            tmp.sync_all()?;
        }
        drop(tmp);

        match hard_link(&tmp_path, target) {
            Ok(()) => Ok(()),
            // Another writer published this checksum first. Content-addressed: their content
            // is identical to ours by construction, so leave their inode in place.
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(format_err!(
                "Failed to link pool tempfile {tmp_path:?} to {target:?} - {err}"
            )),
        }
    })();

    let _ = std::fs::remove_file(&tmp_path);
    result
}

/// Atomically replace the pool name `target` by a name for `content`, so that the name never goes
/// missing: a link to `source` if given, a link to the file of `content`, or a new file with it.
///
/// Unlike [`publish_pool_file_exclusive`] this replaces what `target` holds, which must only
/// happen with the replacement lock held, after deciding that the name is misfiled.
fn replace_pool_name(
    target: &Path,
    content: Content<'_>,
    source: Option<&Path>,
    sync: bool,
) -> Result<(), Error> {
    let parent = target
        .parent()
        .ok_or_else(|| format_err!("pool path {target:?} has no parent"))?;
    let target_name = target
        .file_name()
        .ok_or_else(|| format_err!("pool path {target:?} has no file name"))?
        .to_string_lossy();
    let tmp_path = parent.join(tmp_file_name(&target_name));

    let result = (|| -> Result<(), Error> {
        match (source, content) {
            (Some(source), _) => hard_link(source, &tmp_path)?,
            (None, Content::File(file)) => hard_link(&file.path, &tmp_path)?,
            (None, Content::Bytes(data)) => {
                let mut tmp = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o644)
                    .open(&tmp_path)?;
                tmp.write_all(data)?;
                if sync {
                    tmp.sync_all()?;
                }
            }
        }
        std::fs::rename(&tmp_path, target)?;
        Ok(())
    })();

    let _ = std::fs::remove_file(&tmp_path);
    result.map_err(|err| format_err!("Failed to replace misfiled pool name {target:?} - {err}"))
}

impl Deref for PoolLockGuard<'_> {
    type Target = Pool;

    fn deref(&self) -> &Self::Target {
        self.pool
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    /// A throwaway directory that holds a pool's `link`/`pool` subtrees and removes itself on drop.
    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            static CTR: AtomicU64 = AtomicU64::new(0);
            let n = CTR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("pom-pool-test.{}.{n}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            TestDir { path }
        }

        fn pool(&self) -> Pool {
            Pool::create(&self.path.join("link"), &self.path.join("pool")).unwrap()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn sha256_only(data: &[u8]) -> CheckSums {
        CheckSums {
            sha256: Some(openssl::sha::sha256(data)),
            ..Default::default()
        }
    }

    fn pool_file_of(pool: &Pool, csums: &CheckSums) -> PathBuf {
        pool.get_checksum_paths(csums)
            .unwrap()
            .into_iter()
            .find(|p| p.exists())
            .expect("pool file exists")
    }

    /// A stale `.tmp.` hardlink left by a crashed `publish_pool_file_exclusive` must not keep an
    /// otherwise-orphaned pool inode alive: gc must sweep the tempfile and then reclaim the inode,
    /// reporting the freed bytes.
    #[test]
    fn test_gc_reclaims_orphaned_inode_despite_stale_tempfile() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let data = b"orphaned-by-design pool content";
        let csums = sha256_only(data);

        {
            let locked = pool.lock().unwrap();
            locked.add_file(data, &csums, false).unwrap();
            locked.link_file(&csums, Path::new("dists/foo")).unwrap();
        }
        let pool_file = pool_file_of(&pool, &csums);

        // simulate the crash window: an extra hardlink to the inode, inflating its link count
        let name = pool_file.file_name().unwrap().to_str().unwrap().to_owned();
        let tmp_link = pool_file
            .parent()
            .unwrap()
            .join(format!(".tmp.99999.0.{name}"));
        hard_link(&pool_file, &tmp_link).unwrap();

        // drop the only real reference, leaving an orphan (pool file + stale tmp link)
        {
            let locked = pool.lock().unwrap();
            let link = pool.get_path(Path::new("dists/foo")).unwrap();
            locked.unlink_file(&link, true).unwrap();
        }

        let (count, freed) = pool.lock().unwrap().gc().unwrap();
        assert!(!tmp_link.exists(), "stale tempfile must be swept");
        assert!(!pool_file.exists(), "orphaned pool inode must be collected");
        assert_eq!(count, 1, "gc must count the reclaimed file");
        assert_eq!(freed as usize, data.len(), "gc must report the freed bytes");
    }

    /// A size disagreement alone must not destroy a pool entry: `expected_size` comes from the
    /// repository index, which can be wrong, and dropping a correct entry would also strip the
    /// file from every snapshot linking it. Only content that actually fails verification goes.
    #[test]
    fn test_contains_with_size_keeps_verifying_entry() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let data = b"sized pool content";
        let csums = sha256_only(data);
        pool.lock().unwrap().add_file(data, &csums, false).unwrap();

        let locked = pool.lock().unwrap();
        assert!(
            locked.contains_with_size(&csums, data.len()).unwrap(),
            "correct size matches"
        );
        assert!(pool.contains(&csums), "correctly sized entry is kept");

        assert!(
            locked.contains_with_size(&csums, data.len() + 1).unwrap(),
            "a wrong expected size is not trusted over the content itself"
        );
        assert!(
            pool.contains(&csums),
            "an entry that verifies survives a bogus index size"
        );

        // now corrupt the content: the size disagreement is corroborated and a miss reported
        let pool_file = pool_file_of(&pool, &csums);
        std::fs::write(&pool_file, b"corrupted, different length").unwrap();
        assert!(
            !locked.contains_with_size(&csums, data.len()).unwrap(),
            "corrupt content is reported as absent"
        );
        assert!(
            pool_file.exists(),
            "the entry stays in place, repairing it is `add_file`'s job"
        );
    }

    /// The size check is what makes size mode cheap: it must stat, not read. A same-length
    /// corruption is therefore expected to go unnoticed, which is what full mode is for.
    #[test]
    fn test_contains_with_size_does_not_read_content() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let data = b"content size mode must not read back";
        let csums = sha256_only(data);
        pool.lock().unwrap().add_file(data, &csums, false).unwrap();

        let pool_file = pool_file_of(&pool, &csums);
        let mut bytes = std::fs::read(&pool_file).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(&pool_file, &bytes).unwrap();
        assert!(
            pool.lock_shared()
                .unwrap()
                .contains_with_size(&csums, data.len())
                .unwrap(),
            "a matching size is accepted without reading the content"
        );
        assert!(
            !pool
                .lock_shared()
                .unwrap()
                .contains_verified(&csums)
                .unwrap(),
            "while full mode notices"
        );
    }

    /// Repairing corrupt content must write through the existing inode. Replacing it would turn
    /// every hardlink already in `link_dir` into an orphan, so the next garbage collection would
    /// delete the file out of snapshots that had nothing to do with the repair.
    #[test]
    fn test_add_file_repairs_corrupt_entry_in_place() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let data = b"the content this checksum stands for";
        let csums = sha256_only(data);
        pool.lock().unwrap().add_file(data, &csums, false).unwrap();

        let old_snapshot = Path::new("2026-01-01T00:00:00Z/dists/foo");
        pool.lock()
            .unwrap()
            .link_file(&csums, old_snapshot)
            .unwrap();
        let linked = pool.get_path(old_snapshot).unwrap();

        let pool_file = pool_file_of(&pool, &csums);
        let inode_before = std::fs::metadata(&pool_file).unwrap().ino();
        std::fs::write(&pool_file, b"truncated").unwrap();
        assert!(
            !pool.lock().unwrap().contains_verified(&csums).unwrap(),
            "the damage is detected"
        );

        pool.lock().unwrap().add_file(data, &csums, false).unwrap();

        assert_eq!(
            std::fs::metadata(&pool_file).unwrap().ino(),
            inode_before,
            "the repair must not rotate the inode"
        );
        assert_eq!(
            std::fs::read(&linked).unwrap(),
            data,
            "the snapshot that linked the file is repaired along with the pool entry"
        );
        assert!(
            pool.lock().unwrap().contains_verified(&csums).unwrap(),
            "the repaired entry verifies again"
        );

        // and the repaired file must survive a collection, unlike a replaced inode would
        let (count, _freed) = pool.lock().unwrap().gc().unwrap();
        assert_eq!(count, 0, "nothing was orphaned by the repair");
        assert!(linked.exists(), "the snapshot keeps its file");
    }

    /// Repairing an entry rewrites content that older snapshots link, so the data must match
    /// every digest it is filed under. A reference carrying the SHA512 of one file and the
    /// SHA256 of another passes `CheckSums::verify`, which stops at the SHA512, and must still
    /// be refused before it can be written over the other file's entry.
    #[test]
    fn test_add_file_refuses_repair_with_mismatching_digest() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let good = b"the file an older snapshot depends on";
        let good_csums = sha256_only(good);
        pool.lock()
            .unwrap()
            .add_file(good, &good_csums, false)
            .unwrap();
        let old_snapshot = Path::new("2026-01-01T00:00:00Z/pool/good.deb");
        pool.lock()
            .unwrap()
            .link_file(&good_csums, old_snapshot)
            .unwrap();
        let linked = pool.get_path(old_snapshot).unwrap();

        let other = b"a different file with a forged SHA256";
        let mixed = CheckSums {
            sha512: Some(openssl::sha::sha512(other)),
            sha256: good_csums.sha256,
            ..Default::default()
        };
        assert!(
            mixed.verify(other).is_ok(),
            "the dependency accepts the data on the SHA512 alone"
        );
        assert!(
            verify_all_checksums(&mixed, other).is_err(),
            "checking every digest catches the forged SHA256"
        );

        let err = pool
            .lock()
            .unwrap()
            .add_file(other, &mixed, false)
            .expect_err("the repair must be refused");
        assert!(
            err.to_string().contains("SHA256 mismatch"),
            "the refusal names the digest that failed: {err}"
        );
        assert_eq!(
            std::fs::read(&linked).unwrap(),
            good,
            "the older snapshot keeps its content"
        );
        let sha512_path = pool.get_checksum_paths(&mixed).unwrap()[0].clone();
        assert!(
            !sha512_path.exists(),
            "nothing was published before the refusal either"
        );
    }

    const MISFILED_VALID: &[u8] = b"a valid file an older snapshot depends on";
    const MISFILED_OTHER: &[u8] = b"the other file, whose SHA256 name went onto the wrong inode";

    /// Set up the SHA256 name of `MISFILED_OTHER` on the inode of `MISFILED_VALID`, which an
    /// older snapshot links. Returns that snapshot's link, the misfiled name, and the checksums
    /// the other file is added with.
    fn misfile(pool: &Pool) -> (PathBuf, PathBuf, CheckSums) {
        let valid_csums = CheckSums {
            sha512: Some(openssl::sha::sha512(MISFILED_VALID)),
            ..Default::default()
        };
        pool.lock()
            .unwrap()
            .add_file(MISFILED_VALID, &valid_csums, false)
            .unwrap();
        let old_snapshot = Path::new("2026-01-01T00:00:00Z/pool/valid.deb");
        pool.lock()
            .unwrap()
            .link_file(&valid_csums, old_snapshot)
            .unwrap();
        let linked = pool.get_path(old_snapshot).unwrap();

        let other_csums = CheckSums {
            sha512: Some(openssl::sha::sha512(MISFILED_OTHER)),
            sha256: Some(openssl::sha::sha256(MISFILED_OTHER)),
            ..Default::default()
        };
        let misfiled = pool
            .get_checksum_paths(&other_csums)
            .unwrap()
            .into_iter()
            .find(|path| path.parent().unwrap().ends_with("sha256"))
            .unwrap();
        std::fs::create_dir_all(misfiled.parent().unwrap()).unwrap();
        hard_link(pool_file_of(pool, &valid_csums), &misfiled).unwrap();
        (linked, misfiled, other_csums)
    }

    /// A name an older version added for the wrong file, the SHA256 name of one file on the inode
    /// of another whose SHA512 had verified, must not be repaired by writing through that inode:
    /// it holds a valid file under its correct name, which every snapshot linking it would lose.
    /// Only the wrong name gets a new inode.
    #[test]
    fn test_add_file_replaces_misfiled_name() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let (linked, misfiled, other_csums) = misfile(&pool);
        let (valid, other) = (MISFILED_VALID, MISFILED_OTHER);

        pool.lock_shared()
            .unwrap()
            .add_file(other, &other_csums, false)
            .unwrap();

        assert_eq!(
            std::fs::read(&linked).unwrap(),
            valid,
            "the older snapshot keeps the valid file"
        );
        assert_eq!(
            std::fs::read(&misfiled).unwrap(),
            other,
            "the misfiled name holds its own content now"
        );
        assert_ne!(
            std::fs::metadata(&misfiled).unwrap().ino(),
            std::fs::metadata(&linked).unwrap().ino(),
            "under an inode of its own"
        );
    }

    /// Writers replacing the same misfiled name at once, under shared locks, must all succeed:
    /// the name can vanish under each of them at any step, replaced by another one of them.
    #[test]
    fn test_concurrent_misfiled_replacement_is_safe() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let (linked, misfiled, other_csums) = misfile(&pool);

        const WRITERS: usize = 8;
        let barrier = std::sync::Barrier::new(WRITERS);
        std::thread::scope(|s| {
            for _ in 0..WRITERS {
                let (pool, barrier, csums) = (&pool, &barrier, &other_csums);
                s.spawn(move || {
                    barrier.wait();
                    pool.lock_shared()
                        .unwrap()
                        .add_file(MISFILED_OTHER, csums, false)
                        .unwrap();
                });
            }
        });

        assert_eq!(std::fs::read(&linked).unwrap(), MISFILED_VALID);
        assert_eq!(std::fs::read(&misfiled).unwrap(), MISFILED_OTHER);
    }

    /// A writer that found a name misfiled, but replaces it only after another one did and linked
    /// the result into its snapshot, must leave that replacement alone. With a SHA256-only
    /// reference there is no other name to link to, so replacing it again would drop the inode
    /// the snapshot links, which garbage collection then deletes.
    #[test]
    fn test_late_misfiled_replacement_keeps_the_earlier_one() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let (linked, misfiled, _) = misfile(&pool);
        let csums = sha256_only(MISFILED_OTHER);

        let snapshot = Path::new("2026-02-01T00:00:00Z/pool/other.deb");
        let locked = pool.lock_shared().unwrap();
        locked.add_file(MISFILED_OTHER, &csums, false).unwrap();
        locked.link_file(&csums, snapshot).unwrap();
        // the slower writer goes on with the decision it made before the replacement
        locked
            .replace_misfiled(&misfiled, Content::Bytes(MISFILED_OTHER), None, false)
            .unwrap();
        drop(locked);

        let snapshot = pool.get_path(snapshot).unwrap();
        assert_eq!(
            std::fs::metadata(&snapshot).unwrap().ino(),
            std::fs::metadata(&misfiled).unwrap().ino(),
            "the snapshot still links the pool file"
        );
        pool.lock().unwrap().gc().unwrap();
        assert_eq!(std::fs::read(&snapshot).unwrap(), MISFILED_OTHER);
        assert_eq!(std::fs::read(&linked).unwrap(), MISFILED_VALID);
    }

    fn verified(dir: &TestDir, data: &[u8], csums: &CheckSums) -> VerifiedFile {
        VerifiedFile::write(&mut &data[..], csums, &dir.path, false).unwrap()
    }

    fn tmp_files_in(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".tmp.")
            })
            .collect()
    }

    /// Content that does not match its checksums never becomes a verified file, and leaves no
    /// file behind either.
    #[test]
    fn test_verified_file_rejects_mismatching_content() {
        let dir = TestDir::new();
        let csums = sha256_only(b"the expected content");
        let result = VerifiedFile::write(&mut &b"something else"[..], &csums, &dir.path, false);
        assert!(result.is_err(), "the mismatch is an error");
        assert!(
            tmp_files_in(&dir.path).is_empty(),
            "and the file is gone again"
        );
    }

    /// A failing source, like a download running into its timeout, is reported as it is rather
    /// than as a failure to write the file.
    #[test]
    fn test_verified_file_reports_read_errors_as_they_are() {
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("timed out reading response"))
            }
        }
        let dir = TestDir::new();
        let result = VerifiedFile::write(&mut Failing, &sha256_only(b"data"), &dir.path, false);
        assert_eq!(
            result.err().map(|err| err.to_string()).as_deref(),
            Some("timed out reading response")
        );
        assert!(
            tmp_files_in(&dir.path).is_empty(),
            "and the file is gone again"
        );
    }

    /// A verified file becomes the pool entry as it is, under every checksum name, and its own
    /// name goes away once it is dropped.
    #[test]
    fn test_add_verified_file_publishes() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let data = b"a package that is never held in memory";
        let csums = CheckSums {
            sha256: Some(openssl::sha::sha256(data)),
            sha512: Some(openssl::sha::sha512(data)),
            ..Default::default()
        };
        let file = verified(&dir, data, &csums);
        let file_inode = std::fs::metadata(&file.path).unwrap().ino();
        pool.lock_shared()
            .unwrap()
            .add_verified_file(&file, &csums, false)
            .unwrap();
        drop(file);

        assert!(
            tmp_files_in(&dir.path).is_empty(),
            "the file's own name is gone"
        );
        for path in pool.get_checksum_paths(&csums).unwrap() {
            assert_eq!(
                std::fs::read(&path).unwrap(),
                data,
                "{path:?} holds the content"
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().ino(),
                file_inode,
                "linked, not copied"
            );
        }
    }

    /// Like `test_add_file_repairs_corrupt_entry_in_place`, with the correct content in a file.
    #[test]
    fn test_add_verified_file_repairs_corrupt_entry_in_place() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let data = b"the content this checksum stands for";
        let csums = sha256_only(data);
        pool.lock().unwrap().add_file(data, &csums, false).unwrap();
        let old_snapshot = Path::new("2026-01-01T00:00:00Z/pool/foo.deb");
        pool.lock()
            .unwrap()
            .link_file(&csums, old_snapshot)
            .unwrap();
        let linked = pool.get_path(old_snapshot).unwrap();

        let pool_file = pool_file_of(&pool, &csums);
        let inode_before = std::fs::metadata(&pool_file).unwrap().ino();
        // same length, so that the comparison of the content decides, not the size
        std::fs::write(&pool_file, b"THE content this checksum stands for").unwrap();

        let file = verified(&dir, data, &csums);
        pool.lock_shared()
            .unwrap()
            .add_verified_file(&file, &csums, false)
            .unwrap();

        assert_eq!(
            std::fs::metadata(&pool_file).unwrap().ino(),
            inode_before,
            "the repair must not rotate the inode"
        );
        assert_eq!(
            std::fs::read(&linked).unwrap(),
            data,
            "the snapshot that linked the file is repaired along with the pool entry"
        );
    }

    /// Like `test_add_file_replaces_misfiled_name`, with the other file's content in a file.
    #[test]
    fn test_add_verified_file_replaces_misfiled_name() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let (linked, misfiled, other_csums) = misfile(&pool);

        let file = verified(&dir, MISFILED_OTHER, &other_csums);
        pool.lock_shared()
            .unwrap()
            .add_verified_file(&file, &other_csums, false)
            .unwrap();

        assert_eq!(std::fs::read(&linked).unwrap(), MISFILED_VALID);
        assert_eq!(std::fs::read(&misfiled).unwrap(), MISFILED_OTHER);
        assert_ne!(
            std::fs::metadata(&misfiled).unwrap().ino(),
            std::fs::metadata(&linked).unwrap().ino(),
            "the misfiled name got an inode of its own"
        );
    }

    /// A file verified against some checksums must not be stored under others.
    #[test]
    fn test_add_verified_file_refuses_other_checksums() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let file = verified(&dir, b"one file", &sha256_only(b"one file"));
        let result = pool.lock_shared().unwrap().add_verified_file(
            &file,
            &sha256_only(b"another file"),
            false,
        );
        assert!(result.is_err());
    }

    /// Without checking, a copy between pools is trusted to match its checksums, even if it
    /// does not.
    #[test]
    fn test_copy_file_from_trusts_unchecked_copy() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let csums = sha256_only(b"the content the checksum stands for");
        let source = dir.path.join("source");
        std::fs::write(&source, b"damaged content").unwrap();

        let locked = pool.lock().unwrap();
        assert!(
            locked.copy_file_from(&source, &csums, true, false).is_err(),
            "a checked copy refuses the damaged content"
        );
        assert_eq!(
            locked
                .copy_file_from(&source, &csums, false, false)
                .unwrap(),
            15
        );
        drop(locked);

        assert_eq!(
            std::fs::read(pool_file_of(&pool, &csums)).unwrap(),
            b"damaged content"
        );
        assert!(
            tmp_files_in(&dir.path).is_empty(),
            "no temporary file is left behind"
        );
    }

    /// Even without checking, an existing entry, which snapshots may link, is only rewritten with
    /// checked content.
    #[test]
    fn test_copy_file_from_checks_before_rewriting_an_entry() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let data = b"the content this checksum stands for";
        let csums = sha256_only(data);
        pool.lock().unwrap().add_file(data, &csums, false).unwrap();
        let pool_file = pool_file_of(&pool, &csums);
        // same length, so that the comparison of the content decides, not the size
        let damaged = b"THE content this checksum stands for";
        std::fs::write(&pool_file, damaged).unwrap();

        let source = dir.path.join("source");
        std::fs::write(&source, b"the content this checksum stands FOR").unwrap();
        let result = pool
            .lock()
            .unwrap()
            .copy_file_from(&source, &csums, false, false);
        assert!(
            result.is_err(),
            "damaged content must not rewrite the entry"
        );
        assert_eq!(std::fs::read(&pool_file).unwrap(), damaged);

        std::fs::write(&source, data).unwrap();
        pool.lock()
            .unwrap()
            .copy_file_from(&source, &csums, false, false)
            .unwrap();
        assert_eq!(
            std::fs::read(&pool_file).unwrap(),
            data,
            "checked content repairs it in place"
        );
    }

    #[test]
    fn test_same_content() {
        let dir = TestDir::new();
        let write = |name: &str, data: &[u8]| {
            let path = dir.path.join(name);
            std::fs::write(&path, data).unwrap();
            path
        };
        let a = write("a", b"some content");
        assert!(same_content(&a, &write("same", b"some content")).unwrap());
        assert!(!same_content(&a, &write("other", b"some CONTENT")).unwrap());
        assert!(!same_content(&a, &write("shorter", b"some")).unwrap());
        assert!(!same_content(&a, &write("longer", b"some content and more")).unwrap());
    }

    /// Concurrent publishers of the same checksum under shared locks must all succeed - the
    /// losing writers tolerate the `link(2)` EEXIST - and leave one pool entry whose content
    /// still matches its checksum. The winner's inode must survive the losers, otherwise a
    /// hardlink taken by a snapshot creation running alongside them would end up orphaned.
    #[test]
    fn test_concurrent_add_file_is_safe() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let data = b"content fetched by many racing workers at once";
        let csums = sha256_only(data);

        // Nothing is published up front and all writers start together, so they race on the
        // publish itself. Each links a snapshot path right after its add, as a creation does.
        const WRITERS: usize = 8;
        let barrier = std::sync::Barrier::new(WRITERS);
        let linked_inodes: Vec<u64> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..WRITERS)
                .map(|i| {
                    let (pool, barrier, csums) = (&pool, &barrier, &csums);
                    s.spawn(move || {
                        barrier.wait();
                        let locked = pool.lock_shared().unwrap();
                        locked.add_file(data, csums, false).unwrap();
                        let path = PathBuf::from(format!("2026-01-0{}T00:00:00Z/f.deb", i + 1));
                        locked.link_file(csums, &path).unwrap();
                        std::fs::metadata(pool.get_path(&path).unwrap())
                            .unwrap()
                            .ino()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let pool_inode = std::fs::metadata(pool_file_of(&pool, &csums))
            .unwrap()
            .ino();
        assert!(
            linked_inodes.iter().all(|inode| *inode == pool_inode),
            "a racing add must not rotate the inode under a snapshot that already linked it"
        );
        let got = pool
            .lock_shared()
            .unwrap()
            .get_contents(&csums, true)
            .unwrap();
        assert_eq!(got, data, "published content matches its checksum");
    }

    /// Paths below the link directory come from repository indices, so one climbing out again
    /// with `..` has to be refused like an absolute one, and nothing may be created outside.
    #[test]
    fn test_get_path_refuses_escaping_paths() {
        let dir = TestDir::new();
        let pool = dir.pool();
        assert!(pool.get_path(Path::new("dists/testing/Release")).is_ok());
        for escaping in [
            "../escaped",
            "dists/../../escaped",
            "/etc/escaped",
            "pool/../../pool/sha256/escaped",
        ] {
            assert!(
                pool.get_path(Path::new(escaping)).is_err(),
                "'{escaping}' must be refused"
            );
        }

        let data = b"content a hostile index tries to place elsewhere";
        let csums = sha256_only(data);
        let locked = pool.lock().unwrap();
        locked.add_file(data, &csums, false).unwrap();
        assert!(
            locked
                .link_file(&csums, Path::new("../escaped/file"))
                .is_err()
        );
        assert!(!dir.path.join("escaped").exists(), "nothing was created");
    }

    /// `verify` must actually detect damage: full mode catches a same-length byte flip that size
    /// mode cannot, and size mode catches a zero-length truncation.
    #[test]
    fn test_verify_detects_corruption() {
        let dir = TestDir::new();
        let pool = dir.pool();
        let data = b"verifiable pool content blob";
        let csums = sha256_only(data);
        pool.lock().unwrap().add_file(data, &csums, false).unwrap();

        let (verified, errors, _) = pool
            .lock_shared()
            .unwrap()
            .verify(VerifyMode::Full)
            .unwrap();
        assert_eq!((verified, errors), (1, 0), "clean pool verifies");

        let pool_file = pool_file_of(&pool, &csums);

        // same-length corruption: size mode is blind to it, full mode catches it
        let mut bytes = std::fs::read(&pool_file).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(&pool_file, &bytes).unwrap();
        let (_, size_errors, _) = pool
            .lock_shared()
            .unwrap()
            .verify(VerifyMode::Size)
            .unwrap();
        assert_eq!(
            size_errors, 0,
            "size mode cannot see same-length corruption"
        );
        let (_, full_errors, _) = pool
            .lock_shared()
            .unwrap()
            .verify(VerifyMode::Full)
            .unwrap();
        assert_eq!(full_errors, 1, "full mode catches same-length corruption");

        // zero-length truncation: size mode catches this one
        std::fs::write(&pool_file, b"").unwrap();
        let (_, zero_errors, _) = pool
            .lock_shared()
            .unwrap()
            .verify(VerifyMode::Size)
            .unwrap();
        assert_eq!(zero_errors, 1, "size mode catches a zero-length file");

        // unless empty is what the checksum describes, like for an empty package index
        let empty = sha256_only(b"");
        pool.lock().unwrap().add_file(b"", &empty, false).unwrap();
        let (verified, errors, _) = pool
            .lock_shared()
            .unwrap()
            .verify(VerifyMode::Size)
            .unwrap();
        assert_eq!(
            (verified, errors),
            (1, 1),
            "a legitimately empty file verifies, the truncated one still fails"
        );
    }
}
