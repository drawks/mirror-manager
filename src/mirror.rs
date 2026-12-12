use std::cmp::max;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};

use anyhow::{Error, bail, format_err};
use flate2::bufread::GzDecoder;
use globset::{Glob, GlobSet, GlobSetBuilder};
use nix::libc;

use proxmox_http::{HttpClient, ProxyConfig};
use proxmox_human_byte::HumanByte;
use proxmox_schema::{ApiType, Schema};
use proxmox_sys::fs::{create_path, file_get_contents};

use crate::config::{MirrorConfig, RepositoryType, SkipConfig, SubscriptionKey, WeakCryptoConfig};
use crate::helpers::http;
use crate::pool::{
    Pool, PoolLockGuard, VerifiedFile, verify_all_checksums, verify_reader_checksums,
};
use crate::snapshot_name::{
    LatestSymlinkFixup, atomic_update_symlink, create_named_symlink, ensure_path_usable_as_symlink,
    fixup_latest_symlink_for_removal, list_snapshot_names, validate_symlink_name,
};
use crate::types::VerifyMode;
use crate::types::{Diff, PackageDelta, PackageDiff, SNAPSHOT_REGEX, Snapshot};
use crate::{FetchResult, Progress, convert_repo_line};

use proxmox_apt::deb822::{
    CheckSums, CompressionType, FileReference, FileReferenceType, PackagesFile, ReleaseFile,
    SourcesFile,
};
use proxmox_apt_api_types::{APTRepository, APTRepositoryPackageType};

use crate::helpers;

mod rpm;

pub(crate) fn mirror_dir(config: &MirrorConfig) -> PathBuf {
    PathBuf::from(&config.base_dir).join(&config.id)
}

/// How long to wait for the per-mirror lock before giving up. A snapshot creation holds it for
/// its whole run, so waiting for it to finish is pointless - report the conflict instead.
const MIRROR_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A mirror's configuration entry together with its held lifecycle lock.
///
/// Every operation that changes which snapshots a mirror has, or what its symlinks mean, works
/// from one of these instead of from a bare [`MirrorConfig`]: creation, removal, pruning, naming
/// and unnaming, removing the whole mirror, and the lifecycle fields of a configuration update.
/// They all read the mirror configuration and the set of names to decide what to do, so two of
/// them running at once could act on a state that the other has already replaced. The lock is
/// taken before any pool lock, and the entry carried here is the one to decide from: it was read
/// while the lock was held, so no configuration update can have replaced it since.
///
/// The pool lock cannot fill this role. It is shared during a snapshot creation, on purpose, so
/// that mirrors sharing one pool can be updated at the same time. That leaves the parts which
/// are per mirror unprotected: two creations started in the same second derive the same
/// temporary directory name and would write into each other's tree, a slow creation finishing
/// after a faster later one would move the latest-symlink back to its older snapshot, and a
/// removal could classify the renamed latest-symlink as an ordinary name and delete it.
///
/// Snapshot creation holds the lock for its whole run, so the other operations are refused while
/// one is running for the same mirror rather than queuing behind it. Dropping this releases it.
///
/// The lock file sits in the base directory next to the mirror directory, not inside it, so
/// neither the pool scan nor a snapshot listing ever sees it. It stays behind when the mirror is
/// removed: deleting it could pull the lock from under an operation that opened the file just
/// before, and an empty hidden file in the base directory is harmless.
pub struct LockedMirror {
    config: MirrorConfig,
    _lock: std::fs::File,
}

impl LockedMirror {
    /// Lock the mirror `config` describes and work from that entry as it is.
    ///
    /// For callers that hold the configuration lock, under which the entry cannot change, or that
    /// only need the mirror's directory tree to hold still, like a medium sync. Operations that
    /// decide over the mirror's symlinks go through [`lock_mirror`], which reads the entry under
    /// the lock it takes.
    pub fn from_entry(config: MirrorConfig) -> Result<Self, Error> {
        let base = PathBuf::from(&config.base_dir);
        if !base.is_dir() {
            bail!("mirror base directory {base:?} does not exist");
        }
        let path = base.join(format!(".{}.lck", config.id));
        // Opened separately from the locking, so that only running into the timeout is reported
        // as a conflict, and a lock file that cannot be created at all says so.
        let mut lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .open(&path)
            .map_err(|err| {
                format_err!(
                    "cannot open lock file {path:?} of mirror '{}' - {err}",
                    config.id
                )
            })?;
        // the timeout interrupts the wait with a signal, anything else is a different problem
        proxmox_sys::fs::lock_file(&mut lock, true, Some(MIRROR_LOCK_TIMEOUT)).map_err(|err| {
            if err.kind() == std::io::ErrorKind::Interrupted {
                format_err!(
                    "cannot lock mirror '{}', another snapshot operation is probably still running",
                    config.id
                )
            } else {
                format_err!("cannot lock mirror '{}' - {err}", config.id)
            }
        })?;
        Ok(Self {
            config,
            _lock: lock,
        })
    }

    /// The configuration entry this lock was taken for.
    pub fn config(&self) -> &MirrorConfig {
        &self.config
    }
}

impl std::ops::Deref for LockedMirror {
    type Target = MirrorConfig;

    fn deref(&self) -> &MirrorConfig {
        &self.config
    }
}

/// Take the lifecycle lock of mirror `id` and read its configuration entry under it.
///
/// The lock file lives below the base directory, so the entry has to be read once to find it.
/// A configuration update may land between that read and the lock, which is why the entry is
/// read again once the lock is held: the lifecycle fields cannot change any more at that point,
/// as an update of those takes this very lock. If the update moved the base directory, the lock
/// taken belongs to the old location and the lookup starts over.
pub fn lock_mirror(config_path: &str, id: &str) -> Result<LockedMirror, Error> {
    let lookup = || -> Result<MirrorConfig, Error> {
        let (config, _digest) = crate::config::config(config_path)?;
        config.lookup("mirror", id)
    };
    let mut entry = lookup()?;
    // bounded: a base directory that moves on every attempt is not something to wait out
    for _ in 0..3 {
        let locked = LockedMirror::from_entry(entry)?;
        let current = lookup()?;
        if current.base_dir == locked.base_dir {
            return Ok(LockedMirror {
                config: current,
                _lock: locked._lock,
            });
        }
        entry = current;
    }
    bail!("cannot lock mirror '{id}', its base directory keeps changing");
}

/// A mirror as an operation gets at it: under its lifecycle lock for a real run, or as a plain
/// configuration entry for a dry run, which decides but changes nothing and so needs no lock.
pub enum MirrorAccess {
    Locked(LockedMirror),
    DryRun(MirrorConfig),
}

impl MirrorAccess {
    /// The configuration entry the operation works from.
    pub fn config(&self) -> &MirrorConfig {
        match self {
            MirrorAccess::Locked(mirror) => mirror.config(),
            MirrorAccess::DryRun(config) => config,
        }
    }

    /// Whether the operation only decides, without changing the mirror.
    pub fn is_dry_run(&self) -> bool {
        matches!(self, MirrorAccess::DryRun(_))
    }
}

/// Directory next to the snapshots, in the link directory, where downloads are written before
/// they go into the pool. Hidden, so that garbage collection, medium syncs and listings leave it
/// alone, and on the file system of the pool, so that a download can become a pool entry as it
/// is. Only a snapshot creation downloads to it, which the lifecycle lock keeps to one per
/// mirror, so anything in there when a creation starts is left over from one that crashed.
const DOWNLOAD_DIR: &str = ".downloads";

pub(crate) fn pool(config: &MirrorConfig) -> Result<Pool, Error> {
    let pool_dir = PathBuf::from(&config.base_dir).join(".pool");
    Pool::open(&mirror_dir(config), &pool_dir)
}

/// Recreate the link directory of a mirror whose pool directory exists but whose link directory
/// is gone.
///
/// Garbage collection in older versions removed the link directory itself once it was empty,
/// which also made every mirror removal with --remove-data fail after deleting the data and
/// keep the configuration entry. An empty link directory is all such a mirror lacks. Only the
/// operations that change a mirror put it back, snapshot creation, garbage collection and
/// removal, so that reading commands and dry runs keep leaving the directory alone.
fn restore_link_dir(config: &MirrorConfig) -> Result<(), Error> {
    let pool_dir = PathBuf::from(&config.base_dir).join(".pool");
    let link_dir = mirror_dir(config);
    if pool_dir.is_dir() && !link_dir.exists() {
        create_path(&link_dir, None, None)
            .map_err(|err| format_err!("Failed to recreate link directory {link_dir:?} - {err}"))?;
    }
    Ok(())
}

/// Outcome of a snapshot removal, for callers reporting to the user.
///
/// The snapshot is gone once this exists. Moving its names and the latest symlink off it
/// beforehand, and deleting its files afterwards, can fail without undoing that. Such failures
/// are reported here instead of as an error, so that a caller removing several snapshots can tell
/// a snapshot that is still there from one that is gone but left something behind.
pub struct SnapshotRemovalInfo {
    /// Snapshot names (pinned symlinks) removed along with their target.
    pub removed_names: Vec<String>,
    /// Names pointing at the removed snapshot that could not be removed, with the reason. They
    /// dangle now, `mirror snapshot unname` cleans them up.
    pub failed_names: Vec<(String, String)>,
    /// What happened to the auto-maintained latest symlink.
    pub latest_symlink: LatestSymlinkFixup,
    /// Why deleting the files of the snapshot failed, if it did. They are left behind under a
    /// hidden name, which the next garbage collection removes.
    pub leftover: Option<String>,
}

impl SnapshotRemovalInfo {
    /// Cleanup steps that failed, while the snapshot is removed nonetheless.
    pub fn cleanup_errors(&self) -> Vec<String> {
        let mut errors: Vec<String> = self
            .failed_names
            .iter()
            .map(|(name, err)| format!("failed to remove snapshot name '{name}' - {err}"))
            .collect();
        if let LatestSymlinkFixup::Failed { name, error } = &self.latest_symlink {
            errors.push(format!("failed to adjust '{name}' symlink - {error}"));
        }
        if let Some(err) = &self.leftover {
            errors.push(err.clone());
        }
        errors
    }

    /// What the removal changed already, for an error that stops it halfway.
    fn changes_made(&self) -> Vec<String> {
        let mut changes = Vec::new();
        if !self.removed_names.is_empty() {
            changes.push(format!(
                "its names {} were removed",
                self.removed_names.join(", ")
            ));
        }
        match &self.latest_symlink {
            LatestSymlinkFixup::Updated { name, target } => {
                changes.push(format!("the '{name}' symlink was moved to {target}"));
            }
            LatestSymlinkFixup::Removed { name } => {
                changes.push(format!("the '{name}' symlink was removed"));
            }
            LatestSymlinkFixup::Untouched | LatestSymlinkFixup::Failed { .. } => {}
        }
        changes
    }

    /// Report the outcome in the interactive text format, cleanup failures on stderr.
    pub fn print(&self) {
        for name in &self.removed_names {
            println!("Removed snapshot name '{name}' (target removed)");
        }
        match &self.latest_symlink {
            LatestSymlinkFixup::Untouched | LatestSymlinkFixup::Failed { .. } => {}
            LatestSymlinkFixup::Updated { name, target } => {
                println!("Updated '{name}' symlink -> {target}");
            }
            LatestSymlinkFixup::Removed { name } => {
                println!("Removed '{name}' symlink (no older snapshot remaining)");
            }
        }
        for err in self.cleanup_errors() {
            eprintln!("{err}");
        }
    }
}

/// `MirrorConfig`, but some fields converted/parsed into usable types.
struct ParsedMirrorConfig {
    pub repository: APTRepository,
    pub architectures: Vec<String>,
    pub pool: Pool,
    pub key: Vec<u8>,
    pub verify_mode: VerifyMode,
    pub sync: bool,
    pub auth: Option<String>,
    pub request_timeout: Option<u64>,
    pub proxy_config: Option<ProxyConfig>,
    pub ignore_errors: bool,
    pub skip: SkipConfig,
    pub weak_crypto: WeakCryptoConfig,
    pub max_downloads: usize,
    /// Where downloads are written before they go into the pool, see [`DOWNLOAD_DIR`].
    pub download_dir: PathBuf,
}

impl TryInto<ParsedMirrorConfig> for MirrorConfig {
    type Error = anyhow::Error;

    fn try_into(self) -> Result<ParsedMirrorConfig, Self::Error> {
        let pool = pool(&self)?;
        let download_dir = mirror_dir(&self).join(DOWNLOAD_DIR);

        if self.repository_type != RepositoryType::Apt {
            bail!("APT repository configuration required for this operation");
        }
        let repository = convert_repo_line(self.repository.clone())?;

        let key_path = self
            .key_path
            .as_deref()
            .ok_or_else(|| format_err!("APT mirrors require 'key-path'"))?;
        let key = file_get_contents(Path::new(key_path))?;

        let weak_crypto = match self.weak_crypto {
            Some(property_string) => {
                let value = (WeakCryptoConfig::API_SCHEMA as Schema)
                    .parse_property_string(&property_string)?;
                serde_json::from_value(value)?
            }
            None => WeakCryptoConfig::default(),
        };

        Ok(ParsedMirrorConfig {
            repository,
            architectures: self.architectures,
            pool,
            key,
            verify_mode: self.verify_mode,
            sync: self.sync,
            auth: None,
            request_timeout: self.request_timeout,
            // parsed once here, so that a malformed proxy setting fails the run with its own
            // error instead of every request with a download failure
            proxy_config: ProxyConfig::from_proxy_env()?,
            ignore_errors: self.ignore_errors,
            skip: self.skip,
            weak_crypto,
            max_downloads: 1,
            download_dir,
        })
    }
}

// Helper to get absolute URL for dist-specific relative `path`.
fn get_dist_url(repo: &APTRepository, path: &str) -> String {
    let dist_root = format!("{}/dists/{}", repo.uris[0], repo.suites[0]);

    format!("{}/{}", dist_root, path)
}

// Helper to get dist-specific path given a `prefix` (snapshot dir) and relative `path`.
fn get_dist_path(repo: &APTRepository, prefix: &Path, path: &str) -> PathBuf {
    let mut base = PathBuf::from(prefix);
    base.push("dists");
    base.push(&repo.suites[0]);
    base.push(path);
    base
}

// Helper to get generic URL given a `repo` and `path`.
fn get_repo_url(repo: &APTRepository, path: &str) -> String {
    format!("{}/{}", repo.uris[0], path)
}

/// Helper to fetch file from URI and optionally verify the responses checksum.
///
/// Only fetches and returns data, doesn't store anything anywhere.
/// Request `uri`, returning its body cut off after `max_size` bytes.
fn repo_request(
    config: &ParsedMirrorConfig,
    uri: &str,
    max_size: usize,
    size_known: bool,
) -> Result<std::io::Take<Box<dyn Read>>, Error> {
    println!("-> GET '{}'..", uri);

    // Only a file a signed index references has a known size, and it always comes with checksums.
    // The Release files are fetched against a generous upper bound instead, which says nothing
    // about how long they take.
    let size = size_known.then_some(max_size);
    let client = http::repository_client(config.proxy_config.clone(), size, config.request_timeout);

    let headers = if let Some(auth) = config.auth.as_deref() {
        let mut map = HashMap::new();
        map.insert("Authorization".to_string(), auth.to_string());
        Some(map)
    } else {
        None
    };

    let response = client.get(uri, headers.as_ref())?;

    let reader: Box<dyn Read> = response.into_body();
    Ok(reader.take(max_size as u64))
}

/// Fetch a repository file into memory, for files whose content is needed, like indices.
///
/// Anything longer than `max_size` is cut off, which fails the verification against `checksums`
/// where there are some.
fn fetch_repo_file(
    config: &ParsedMirrorConfig,
    uri: &str,
    max_size: usize,
    checksums: Option<&CheckSums>,
) -> Result<FetchResult, Error> {
    let mut reader = repo_request(config, uri, max_size, checksums.is_some())?;
    let mut data = Vec::new();
    reader.read_to_end(&mut data)?;

    // Every digest, not only the strongest: the data is stored under each of them, and a
    // reference whose digests disagree with each other must not reach the pool at all.
    if let Some(checksums) = checksums {
        verify_all_checksums(checksums, &data)?;
    }

    Ok(FetchResult {
        fetched: data.len(),
        data,
    })
}

/// Fetch a repository file of `size` bytes to a file in [`ParsedMirrorConfig::download_dir`],
/// verified against `checksums` on the way, for files that only get stored, like packages. Unlike
/// with [`fetch_repo_file`], the memory it takes does not grow with the file, some packages have
/// gigabytes.
fn fetch_repo_file_to_disk(
    config: &ParsedMirrorConfig,
    uri: &str,
    size: usize,
    checksums: &CheckSums,
) -> Result<VerifiedFile, Error> {
    let mut reader = repo_request(config, uri, size, true)?;
    VerifiedFile::write(&mut reader, checksums, &config.download_dir, config.sync)
}

/// Helper to fetch InRelease or Release/Release.gpg files from repository.
///
/// Set `detached` == false to fetch InRelease or to `detached` == true for Release/Release.gpg.
/// Verifies the contained/detached signature and stores all fetched files under `prefix`.
///
/// Returns the verified raw release file data, or None if the "fetch" part itself fails.
fn fetch_release(
    config: &ParsedMirrorConfig,
    prefix: &Path,
    detached: bool,
    dry_run: bool,
) -> Result<Option<FetchResult>, Error> {
    let (name, fetched, sig) = if detached {
        println!("Fetching Release/Release.gpg files");
        let sig = match fetch_repo_file(
            config,
            &get_dist_url(&config.repository, "Release.gpg"),
            1024 * 1024,
            None,
        ) {
            Ok(res) => res,
            Err(err) => {
                eprintln!("Release.gpg fetch failure: {err}");
                return Ok(None);
            }
        };

        let mut fetched = match fetch_repo_file(
            config,
            &get_dist_url(&config.repository, "Release"),
            256 * 1024 * 1024,
            None,
        ) {
            Ok(res) => res,
            Err(err) => {
                eprintln!("Release fetch failure: {err}");
                return Ok(None);
            }
        };
        fetched.fetched += sig.fetched;
        ("Release(.gpg)", fetched, Some(sig.data()))
    } else {
        println!("Fetching InRelease file");
        let fetched = match fetch_repo_file(
            config,
            &get_dist_url(&config.repository, "InRelease"),
            256 * 1024 * 1024,
            None,
        ) {
            Ok(res) => res,
            Err(err) => {
                eprintln!("InRelease fetch failure: {err}");
                return Ok(None);
            }
        };
        ("InRelease", fetched, None)
    };

    println!("Verifying '{name}' signature using provided repository key..");
    let content = fetched.data_ref();
    let verified =
        helpers::verify_signature(content, &config.key, sig.as_deref(), &config.weak_crypto)?;
    println!("Success");

    let sha512 = Some(openssl::sha::sha512(content));
    let csums = CheckSums {
        sha512,
        ..Default::default()
    };

    if dry_run {
        return Ok(Some(FetchResult {
            data: verified,
            fetched: fetched.fetched,
        }));
    }

    let locked = &config.pool.lock_shared()?;

    locked.add_file(content, &csums, config.sync)?;

    if detached {
        locked.link_file(
            &csums,
            Path::new(&get_dist_path(&config.repository, prefix, "Release")),
        )?;
        let sig = sig.unwrap();
        let sha512 = Some(openssl::sha::sha512(&sig));
        let csums = CheckSums {
            sha512,
            ..Default::default()
        };
        locked.add_file(&sig, &csums, config.sync)?;
        locked.link_file(
            &csums,
            Path::new(&get_dist_path(&config.repository, prefix, "Release.gpg")),
        )?;
    } else {
        locked.link_file(
            &csums,
            Path::new(&get_dist_path(&config.repository, prefix, "InRelease")),
        )?;
    }

    Ok(Some(FetchResult {
        data: verified,
        fetched: fetched.fetched,
    }))
}

/// Decompress `raw` according to `compression`, copying it unchanged for `None`.
///
/// With the `expected` size from a reference, the output is allocated up front, and stops one
/// byte past that size: more data cannot match the reference anyway, and the cap keeps a damaged
/// or hostile file from growing the buffer without bound.
fn decompress(
    raw: &[u8],
    compression: Option<CompressionType>,
    expected: Option<usize>,
) -> Result<Vec<u8>, Error> {
    const MAX_PREALLOCATION: usize = 512 * 1024 * 1024;
    let mut buf = Vec::with_capacity(expected.unwrap_or(0).min(MAX_PREALLOCATION));
    let limit = expected.map_or(u64::MAX, |size| size as u64 + 1);
    decoder(raw, compression)
        .take(limit)
        .read_to_end(&mut buf)?;
    Ok(buf)
}

/// A reader decompressing `raw` according to `compression`, passing it through for `None`.
fn decoder(raw: &[u8], compression: Option<CompressionType>) -> Box<dyn Read + '_> {
    match compression {
        None => Box::new(raw),
        Some(CompressionType::Gzip) => Box::new(GzDecoder::new(raw)),
        Some(CompressionType::Bzip2) => Box::new(bzip2::read::BzDecoder::new(raw)),
        Some(CompressionType::Lzma) | Some(CompressionType::Xz) => {
            Box::new(xz2::read::XzDecoder::new_multi_decoder(raw))
        }
    }
}

/// Helper to fetch an index file referenced by a `ReleaseFile`.
///
/// Since these usually come in compressed and uncompressed form, with the latter often not
/// actually existing in the source repository as file, this fetches and if necessary decompresses
/// to obtain a copy of the uncompressed data.
/// Will skip fetching if both references are already available with the expected checksum in the
/// pool, in which case they will just be re-linked under the new path.
///
/// Returns the uncompressed data.
fn fetch_index_file(
    config: &ParsedMirrorConfig,
    prefix: &Path,
    reference: &FileReference,
    uncompressed: Option<&FileReference>,
    by_hash: bool,
    dry_run: bool,
) -> Result<FetchResult, Error> {
    let url = get_dist_url(&config.repository, &reference.path);
    let path = get_dist_path(&config.repository, prefix, &reference.path);

    let mut use_cache = true;
    if let Some(uncompressed) = uncompressed {
        let uncompressed_path = get_dist_path(&config.repository, prefix, &uncompressed.path);

        // Hold one shared lock across the checks, the reads and both link operations so a
        // concurrent exclusive GC cannot remove a pool entry between the check and its use.
        let locked = config.pool.lock_shared()?;
        // Only package indices decide what gets mirrored, and only their data is used. Any other
        // index, like the Contents ones of hundreds of megabytes, is linked as the pool has it
        // once both forms pass the configured check, without reading it on every run. Otherwise
        // it is decompressed to a file below, from a stored compressed copy where it can be.
        if !reference.file_type.is_package_index() {
            if pool_has_usable(&locked, config, reference)
                && pool_has_usable(&locked, config, uncompressed)
            {
                if !dry_run {
                    locked.link_file(&reference.checksums, &path)?;
                    locked.link_file(&uncompressed.checksums, &uncompressed_path)?;
                }
                return Ok(FetchResult {
                    data: Vec::new(),
                    fetched: 0,
                });
            }
        } else {
            // A miss falls through to the fetch below instead of failing the run: it hands
            // verified data to `add_file`, which repairs a damaged entry in place, the same
            // recovery the package and plain file paths perform.
            match cached_index_data(&locked, config, reference, uncompressed) {
                Some(Ok(data)) => {
                    if dry_run {
                        return Ok(FetchResult { data, fetched: 0 });
                    }
                    // Both forms are linked into the snapshot, so the stored uncompressed copy
                    // gets the configured check too: a truncated one would quietly shrink the
                    // snapshot to the packages it still lists. The data verified above repairs it
                    // where it fails.
                    if reference.path != uncompressed.path
                        && !pool_has_usable(&locked, config, uncompressed)
                    {
                        locked.add_file(&data, &uncompressed.checksums, config.sync)?;
                    }
                    // Ensure they're linked at current path
                    locked.link_file(&reference.checksums, &path)?;
                    locked.link_file(&uncompressed.checksums, &uncompressed_path)?;
                    return Ok(FetchResult { data, fetched: 0 });
                }
                // The cached copy passed the configured check, yet does not decompress to what
                // the reference says, so the check could not see the damage: fetch it again
                // rather than serve the same copy once more, which would fail the same way.
                Some(Err(err)) => {
                    eprintln!(
                        "Warning: cached '{}' is unusable, fetching it again - {err}",
                        reference.path
                    );
                    use_cache = false;
                }
                None => {}
            }
        }
    }

    let urls = if by_hash {
        let mut urls = Vec::new();
        if let Some((base_url, _file_name)) = url.rsplit_once('/') {
            if let Some(sha512) = reference.checksums.sha512 {
                urls.push(format!("{base_url}/by-hash/SHA512/{}", hex::encode(sha512)));
            }
            if let Some(sha256) = reference.checksums.sha256 {
                urls.push(format!("{base_url}/by-hash/SHA256/{}", hex::encode(sha256)));
            }
        }
        urls.push(url);
        urls
    } else {
        vec![url]
    };

    let fetch = |use_cache| {
        urls.iter()
            .fold(None, |res, url| match res {
                Some(Ok(res)) => Some(Ok(res)),
                _ => Some(fetch_plain_file(
                    config, url, &path, reference, dry_run, use_cache,
                )),
            })
            .ok_or_else(|| format_err!("Failed to retrieve {}", reference.path))?
    };
    let res = fetch(use_cache)?;

    // Only package indices are read. Any other index is stored as it is, and nothing but its
    // uncompressed form is derived from it, decompressed to a file, if the Release file lists
    // one next to it: without that reference there is nothing to check a decompression against.
    if !reference.file_type.is_package_index() {
        let Some(uncompressed) =
            uncompressed.filter(|uncompressed| uncompressed.path != reference.path)
        else {
            return Ok(res.without_data());
        };
        match store_decompressed(config, prefix, &res, reference, uncompressed, dry_run) {
            Ok(()) => return Ok(res.without_data()),
            // like a cached package index that does not decompress to its reference above
            Err(err) if use_cache && res.fetched == 0 => {
                eprintln!(
                    "Warning: cached '{}' is unusable, fetching it again - {err}",
                    reference.path
                );
                let res = fetch(false)?;
                store_decompressed(config, prefix, &res, reference, uncompressed, dry_run)?;
                return Ok(res.without_data());
            }
            Err(err) => return Err(err),
        }
    }

    let res = FetchResult {
        data: decompress(
            res.data_ref(),
            reference.file_type.compression(),
            uncompressed.map(|uncompressed| uncompressed.size),
        )?,
        fetched: res.fetched,
    };

    // The download was verified against its own reference. The uncompressed one is a separate
    // entry in the Release file that nothing forces to agree with it, and the data is stored
    // and returned under that reference: a repository listing a stale uncompressed digest would
    // otherwise get the new content filed under the old one's name.
    if let Some(uncompressed) = uncompressed {
        verify_all_checksums(&uncompressed.checksums, res.data_ref()).map_err(|err| {
            format_err!(
                "decompressed '{}' does not match the repository's reference for '{}' - {err}",
                reference.path,
                uncompressed.path
            )
        })?;
    }

    if dry_run {
        return Ok(res);
    }

    let locked = &config.pool.lock_shared()?;
    if let Some(uncompressed) = uncompressed {
        locked.add_file(res.data_ref(), &uncompressed.checksums, config.sync)?;

        // Ensure it's linked at current path
        let uncompressed_path = get_dist_path(&config.repository, prefix, &uncompressed.path);
        locked.link_file(&uncompressed.checksums, &uncompressed_path)?;
    }

    Ok(res)
}

/// Store the decompressed form of the index in `res`, which lists no packages.
///
/// Such an index only gets stored, and some are hundreds of MiB once decompressed, like the
/// Contents ones: decompressed in pieces, to a file, rather than into memory. Checked against
/// the uncompressed reference like the package indices, see `fetch_index_file`.
fn store_decompressed(
    config: &ParsedMirrorConfig,
    prefix: &Path,
    res: &FetchResult,
    reference: &FileReference,
    uncompressed: &FileReference,
    dry_run: bool,
) -> Result<(), Error> {
    let mismatch = |err: Error| {
        format_err!(
            "decompressed '{}' does not match the repository's reference for '{}' - {err}",
            reference.path,
            uncompressed.path
        )
    };
    let mut reader = decoder(res.data_ref(), reference.file_type.compression())
        .take(uncompressed.size as u64 + 1);
    let checksums = &uncompressed.checksums;
    if dry_run {
        // a dry run stores nothing, and has no lock that would keep the download directory to
        // itself
        return verify_reader_checksums(checksums, &mut reader).map_err(mismatch);
    }
    let file = VerifiedFile::write(&mut reader, checksums, &config.download_dir, config.sync)
        .map_err(mismatch)?;
    let locked = config.pool.lock_shared()?;
    locked.add_verified_file(&file, checksums, config.sync)?;
    let uncompressed_path = get_dist_path(&config.repository, prefix, &uncompressed.path);
    locked.link_file(checksums, &uncompressed_path)?;
    Ok(())
}

/// Helper to fetch a file referenced by a `ReleaseFile`, returning its content.
///
/// Will skip fetching if matching file already exists locally, in which case it will just be
/// re-linked under the new path.
///
/// With `use_cache` false the file is fetched even if the pool has a copy, for a copy the caller
/// found unusable in a way the configured check does not see.
fn fetch_plain_file(
    config: &ParsedMirrorConfig,
    url: &str,
    file: &Path,
    reference: &FileReference,
    dry_run: bool,
    use_cache: bool,
) -> Result<FetchResult, Error> {
    let checksums = &reference.checksums;
    // Two-phase like the package fetch paths: serve cache hits and link under one short-lived
    // shared lock, but never hold it across the network fetch, where a slow download would
    // starve an exclusive locker like GC into its acquisition timeout. The pool is
    // content-addressed, so fetchers racing for the same file converge on re-add.
    if use_cache {
        let locked = config.pool.lock_shared()?;
        // A miss, an unreadable or damaged entry included, is served by the re-fetch below,
        // which hands correct data to `add_file` to repair the entry in place and with it every
        // snapshot already linking the file.
        if let Some(data) = pool_cached_contents(&locked, config, reference) {
            if !dry_run {
                // Ensure it's linked at current path
                locked.link_file(checksums, file)?;
            }
            return Ok(FetchResult { data, fetched: 0 });
        }
    }

    let fetched = fetch_repo_file(config, url, reference.size, Some(checksums))?;

    let locked = config.pool.lock_shared()?;
    locked.add_file(fetched.data_ref(), checksums, config.sync)?;
    if !dry_run {
        // Ensure it's linked at current path
        locked.link_file(checksums, file)?;
    }

    Ok(fetched)
}

/// Initialize a new mirror (by creating the corresponding pool).
pub fn init(config: &MirrorConfig) -> Result<(), Error> {
    validate_config(config)?;
    let pool_dir = PathBuf::from(&config.base_dir).join(".pool");

    let dir = mirror_dir(config);

    Pool::create(&dir, &pool_dir)?;
    Ok(())
}

/// Validate fields whose interpretation depends on the configured repository format.
pub fn validate_config(config: &MirrorConfig) -> Result<(), Error> {
    if config.repository_type == RepositoryType::RpmMd {
        rpm::validate_config(config)?;
    } else if config.key_path.is_none() {
        bail!("APT mirrors require 'key-path'");
    }
    Ok(())
}

/// Destroy a mirror (by destroying the corresponding pool's link dir followed by GC).
///
/// This removes every snapshot at once, so it must not run while a creation, removal or prune is
/// working on the same mirror, which the lifecycle lock rules out. `config mirror remove` holds
/// that lock for the whole operation, which covers the configuration entry as well.
pub fn destroy(mirror: &LockedMirror) -> Result<(), Error> {
    restore_link_dir(mirror)?;
    let pool: Pool = pool(mirror)?;
    pool.lock()?.destroy()?;

    Ok(())
}

/// List snapshots
pub fn list_snapshots(config: &MirrorConfig) -> Result<Vec<Snapshot>, Error> {
    let _pool: Pool = pool(config)?;

    let mut list: Vec<Snapshot> = vec![];

    let path = mirror_dir(config);

    proxmox_sys::fs::scandir(
        libc::AT_FDCWD,
        &path,
        &SNAPSHOT_REGEX,
        |_l2_fd, snapshot, file_type| {
            if file_type != nix::dir::Type::Directory {
                return Ok(());
            }

            list.push(snapshot.parse()?);

            Ok(())
        },
    )?;

    list.sort_unstable();

    Ok(list)
}

struct MirrorProgress {
    warnings: Vec<String>,
    dry_run: Progress,
    total: Progress,
    skip_count: usize,
    skip_bytes: usize,
}

fn convert_to_globset(config: &ParsedMirrorConfig) -> Result<Option<GlobSet>, Error> {
    Ok(if let Some(skipped_packages) = &config.skip.skip_packages {
        let mut globs = GlobSetBuilder::new();
        for glob in skipped_packages {
            let glob = Glob::new(glob)?;
            globs.add(glob);
        }
        let globs = globs.build()?;
        Some(globs)
    } else {
        None
    })
}

/// Pre-compute the set of sections to skip for a given component.
///
/// Each configured section pattern is expanded to also match the `component/section` form,
/// allowing O(1) lookup instead of O(N) linear scan with per-package string allocations.
fn build_skip_sections_set(
    config: &ParsedMirrorConfig,
    component: &str,
) -> Option<HashSet<String>> {
    config.skip.skip_sections.as_ref().map(|sections| {
        let mut set = HashSet::with_capacity(sections.len() * 2);
        for s in sections {
            set.insert(s.clone());
            set.insert(format!("{component}/{s}"));
        }
        set
    })
}

fn fetch_binary_packages(
    config: &ParsedMirrorConfig,
    component: &str,
    packages_indices: HashMap<&String, PackagesFile>,
    dry_run: bool,
    prefix: &Path,
    progress: &mut MirrorProgress,
) -> Result<(), Error> {
    let skip_sections = build_skip_sections_set(config, component);
    let skip_globs = convert_to_globset(config)?;

    for (basename, references) in packages_indices {
        let total_files = references.files.len();
        if total_files == 0 {
            println!("\n{basename} - no files, skipping.");
            continue;
        } else {
            println!("\n{basename} - {total_files} total file(s)");
        }

        let mut fetch_progress = Progress::new();
        let mut skip_count = 0usize;
        let mut skip_bytes = 0usize;

        // Filter out skipped packages
        let packages: Vec<_> = references
            .files
            .into_iter()
            .filter(|package| {
                if let Some(ref set) = skip_sections
                    && set.contains(&package.section)
                {
                    println!(
                        "\tskipping {} - {}b (section '{}')",
                        package.package, package.size, package.section
                    );
                    skip_count += 1;
                    skip_bytes += package.size;
                    return false;
                }
                if let Some(ref globs) = skip_globs
                    && globs.is_match(&package.package)
                {
                    // Only reach back for the full match list when we actually skip, so the
                    // hot "no-match" path stays on is_match's short-circuit.
                    let patterns = config.skip.skip_packages.as_deref().unwrap_or(&[]);
                    let matched: Vec<&str> = globs
                        .matches(&package.package)
                        .iter()
                        .filter_map(|i| patterns.get(*i).map(String::as_str))
                        .collect();
                    println!(
                        "\tskipping {} - {}b (package glob(s): {})",
                        package.package,
                        package.size,
                        matched.join(", "),
                    );
                    skip_count += 1;
                    skip_bytes += package.size;
                    return false;
                }
                true
            })
            .collect();

        if dry_run {
            for package in &packages {
                let url = get_repo_url(&config.repository, &package.file);
                if config.pool.contains(&package.checksums) {
                    fetch_progress.update(&FetchResult {
                        data: vec![],
                        fetched: 0,
                    });
                } else {
                    println!("\t(dry-run) GET missing '{url}' ({}b)", package.size);
                    fetch_progress.update(&FetchResult {
                        data: vec![],
                        fetched: package.size,
                    });
                }
            }
        } else {
            // Prepare work items with pre-computed URLs and paths
            let work: Vec<WorkItem> = packages
                .iter()
                .map(|p| {
                    let mut path = PathBuf::from(prefix);
                    path.push(&p.file);
                    WorkItem {
                        url: get_repo_url(&config.repository, &p.file),
                        full_path: path,
                        size: p.size,
                        checksums: p.checksums,
                    }
                })
                .collect();

            fetch_binary_work_concurrent(config, &work, basename, &mut fetch_progress, progress)?;
        }

        println!("\tProgress: {fetch_progress}");
        if dry_run {
            progress.dry_run += fetch_progress;
        } else {
            progress.total += fetch_progress;
        }
        if skip_count > 0 {
            progress.skip_count += skip_count;
            progress.skip_bytes += skip_bytes;
            println!(
                "Skipped downloading {skip_count} packages totalling {}",
                HumanByte::from(skip_bytes)
            );
        }
    }

    Ok(())
}

/// A package file to process during snapshot creation: linked from the pool if cached,
/// downloaded from `url` otherwise.
struct WorkItem {
    url: String,
    /// Path of the hardlink to create under the (temporary) snapshot directory.
    full_path: PathBuf,
    /// Expected file size according to the package index.
    size: usize,
    checksums: CheckSums,
}

/// Whether the pool holds a usable copy of `reference`, checked as the configured verify mode
/// demands: existence only, the size the repository index gives, or the full checksum.
///
/// An entry that cannot be read counts as missing, like one that fails its check: the caller
/// then fetches the file again and `add_file` repairs the entry in place, with it every
/// snapshot already linking the file.
fn pool_has_usable(
    locked: &PoolLockGuard<'_>,
    config: &ParsedMirrorConfig,
    reference: &FileReference,
) -> bool {
    pool_has_usable_checksums(locked, config, &reference.checksums, reference.size)
}

/// The pool's copy of `reference` if it is usable as the configured verify mode demands, for
/// callers that need the content rather than a link. In full mode the read that checks the data
/// is the one that returns it, so a cached index is not read and checksummed twice.
///
/// `None` for a missing entry, and for one that cannot be read or fails its check, like
/// [`pool_has_usable`].
fn pool_cached_contents(
    locked: &PoolLockGuard<'_>,
    config: &ParsedMirrorConfig,
    reference: &FileReference,
) -> Option<Vec<u8>> {
    let checksums = &reference.checksums;
    let verify = config.verify_mode == VerifyMode::Full;
    let present = if verify {
        locked.contains(checksums)
    } else {
        pool_has_usable(locked, config, reference)
    };
    if !present {
        return None;
    }
    match locked.get_contents(checksums, verify) {
        Ok(data) => Some(data),
        Err(err) => {
            eprintln!(
                "Warning: cached '{}' failed verification, fetching it again - {err}",
                reference.path
            );
            None
        }
    }
}

/// The uncompressed content of index `reference` as the pool has it.
///
/// `None` if the stored copy of `reference` is missing or fails the configured check. Otherwise
/// the copy has to decompress to what the `uncompressed` reference says, the relation the fetch
/// path verifies too: the two are separate entries in the Release file, and serving the stored
/// uncompressed copy as it is would let a repository listing a stale uncompressed digest through
/// whenever both copies are cached already, for example after a dry run or a failed attempt.
fn cached_index_data(
    locked: &PoolLockGuard<'_>,
    config: &ParsedMirrorConfig,
    reference: &FileReference,
    uncompressed: &FileReference,
) -> Option<Result<Vec<u8>, Error>> {
    let cached = pool_cached_contents(locked, config, reference)?;
    if reference.path == uncompressed.path {
        return Some(Ok(cached));
    }
    let compression = reference.file_type.compression();
    Some(
        decompress(&cached, compression, Some(uncompressed.size)).and_then(|data| {
            verify_all_checksums(&uncompressed.checksums, &data)?;
            Ok(data)
        }),
    )
}

/// [`pool_has_usable`] for callers holding the checksums and expected size separately.
fn pool_has_usable_checksums(
    locked: &PoolLockGuard<'_>,
    config: &ParsedMirrorConfig,
    checksums: &CheckSums,
    expected_size: usize,
) -> bool {
    let checked = match config.verify_mode {
        VerifyMode::Full => locked.contains_verified(checksums),
        VerifyMode::Size => locked.contains_with_size(checksums, expected_size),
        VerifyMode::None => Ok(locked.contains(checksums)),
    };
    match checked {
        Ok(usable) => usable,
        Err(err) => {
            eprintln!("Warning: cached file is unusable, fetching it again - {err}");
            false
        }
    }
}

/// Link `checksums` from the pool to `full_path` if the pool has content for it, checked
/// according to the configured verify mode.
///
/// A cached entry failing the size or full check is reported as a miss, so the caller
/// re-downloads it and `add_file` repairs the pool entry in place. Takes its own short-lived
/// shared lock, so callers iterating a large, mostly-cached batch do not keep an exclusive
/// lock waiting until its timeout expires, for example one taken by a garbage collection -
/// with full verification such a batch can take minutes.
fn link_if_cached(
    config: &ParsedMirrorConfig,
    checksums: &CheckSums,
    expected_size: usize,
    full_path: &Path,
) -> Result<bool, Error> {
    let locked = config.pool.lock_shared()?;
    if !pool_has_usable_checksums(&locked, config, checksums, expected_size) {
        return Ok(false);
    }
    match locked.link_file(checksums, full_path) {
        Ok(_) => Ok(true),
        // Report a cache miss rather than failing the whole run if the entry disappeared
        // between the check and the link. No shared holder removes pool entries, so this needs
        // something outside the tool deleting from the pool, but recovering costs one download.
        Err(_) if !locked.contains(checksums) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Fetch binary packages using a two-phase approach.
///
/// Phase 1: link packages already present in the pool, one short-lived lock per package.
/// Phase 2: download missing ones using `max_downloads` threads.
fn fetch_binary_work_concurrent(
    config: &ParsedMirrorConfig,
    work: &[WorkItem],
    basename: &str,
    fetch_progress: &mut Progress,
    progress: &mut MirrorProgress,
) -> Result<(), Error> {
    // Phase 1: link cached packages, collect the uncached ones (as indices into `work`)
    let mut to_download: Vec<usize> = Vec::new();
    for (i, item) in work.iter().enumerate() {
        match link_if_cached(config, &item.checksums, item.size, &item.full_path) {
            Ok(true) => {
                fetch_progress.update(&FetchResult {
                    data: vec![],
                    fetched: 0,
                });
                // periodic progress also while only linking, a large cached repository would
                // otherwise stay silent until the first download
                if fetch_progress
                    .file_count()
                    .is_multiple_of(max(work.len() / 100, 1))
                {
                    println!("\tProgress: {fetch_progress}");
                }
            }
            Ok(false) => to_download.push(i),
            Err(err) if config.ignore_errors => {
                let msg = format!("{basename}: failed to reuse cached '{}' - {err}", item.url);
                eprintln!("{msg}");
                progress.warnings.push(msg);
            }
            Err(err) => return Err(err),
        }
    }

    if to_download.is_empty() {
        return Ok(());
    }

    let n_threads = config.max_downloads.min(to_download.len());
    if n_threads > 1 {
        println!(
            "\tDownloading {} new file(s) using {n_threads} threads..",
            to_download.len()
        );
    } else {
        println!("\tDownloading {} new file(s)..", to_download.len());
    }

    // Phase 2: download concurrently, process results as they arrive.
    //
    // A finished download waits in the download directory until the main thread has stored it.
    // A worker needs one of `n_threads` tokens to start a download, which the main thread hands
    // back once it stored that package: at most `n_threads` downloads exist at once, counting the
    // one being stored, so they cannot pile up while storing is slower than downloading.
    let cancel = AtomicBool::new(false);
    let work_index = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<Result<(usize, VerifiedFile), Error>>();
    let (token_tx, token_rx) = mpsc::sync_channel::<()>(n_threads);
    for _ in 0..n_threads {
        token_tx.send(())?;
    }
    let tokens = Mutex::new(token_rx);

    let result: Result<(), Error> = std::thread::scope(|s| {
        // Owned by the main thread's part, so that returning early drops it and wakes workers
        // waiting for a token, which the scope has to join.
        let token_tx = token_tx;
        for _ in 0..n_threads {
            let tx = tx.clone();
            let cancel = &cancel;
            let work_index = &work_index;
            let to_download = &to_download;
            let tokens = &tokens;
            s.spawn(move || {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = work_index.fetch_add(1, Ordering::Relaxed);
                    if idx >= to_download.len() {
                        break;
                    }
                    let token = match tokens.lock() {
                        Ok(tokens) => tokens.recv(),
                        Err(_) => break,
                    };
                    if token.is_err() {
                        break;
                    }
                    let work_idx = to_download[idx];
                    let item = &work[work_idx];
                    let result =
                        fetch_repo_file_to_disk(config, &item.url, item.size, &item.checksums)
                            .map(|file| (work_idx, file))
                            .map_err(|err| format_err!("failed to fetch '{}' - {err}", item.url));
                    if tx.send(result).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);

        // Main thread: receive downloads, add to pool, link. Re-acquire the lock per item so
        // that GC/prune/destroy can run while workers are still downloading.
        for msg in rx {
            let item_result = msg.and_then(|(work_idx, file)| {
                let item = &work[work_idx];
                {
                    let locked = config.pool.lock_shared()?;
                    locked.add_verified_file(&file, &item.checksums, config.sync)?;
                    locked.link_file(&item.checksums, &item.full_path)?;
                }
                fetch_progress.update(&FetchResult {
                    data: Vec::new(),
                    fetched: file.len() as usize,
                });

                let total = work.len();
                if fetch_progress
                    .file_count()
                    .is_multiple_of(max(total / 100, 1))
                {
                    println!("\tProgress: {fetch_progress}");
                }
                Ok(())
            });
            match item_result {
                Ok(()) => {}
                Err(err) if config.ignore_errors => {
                    let msg = format!("{basename}: {err}");
                    eprintln!("{msg}");
                    progress.warnings.push(msg);
                }
                Err(err) => {
                    // Signal workers to stop picking up new work. In-flight fetches are not
                    // interrupted - workers finish their current `fetch_repo_file` before
                    // checking `cancel` again, so propagation latency is bounded by the
                    // client's request timeout (see `helpers::http`).
                    cancel.store(true, Ordering::Relaxed);
                    return Err(err);
                }
            }
            // the package is stored, or given up on, so another download may start
            let _ = token_tx.send(());
        }
        Ok(())
    });

    result
}

fn fetch_source_packages(
    config: &ParsedMirrorConfig,
    component: &str,
    source_packages_indices: HashMap<&String, SourcesFile>,
    dry_run: bool,
    prefix: &Path,
    progress: &mut MirrorProgress,
) -> Result<(), Error> {
    let skip_sections = build_skip_sections_set(config, component);
    let skip_globs = convert_to_globset(config)?;

    for (basename, references) in source_packages_indices {
        let total_source_packages = references.source_packages.len();
        if total_source_packages == 0 {
            println!("\n{basename} - no files, skipping.");
            continue;
        } else {
            println!("\n{basename} - {total_source_packages} total source package(s)");
        }

        let mut fetch_progress = Progress::new();
        let mut skip_count = 0usize;
        let mut skip_bytes = 0usize;
        let mut work_items: Vec<WorkItem> = Vec::new();
        for package in references.source_packages {
            if let Some(ref set) = skip_sections
                && package.section.as_ref().is_some_and(|s| set.contains(s))
            {
                println!(
                    "\tskipping {} - {}b (section '{}')",
                    package.package,
                    package.size(),
                    package.section.as_ref().unwrap(),
                );
                skip_count += 1;
                skip_bytes += package.size();
                continue;
            }
            if let Some(ref globs) = skip_globs
                && globs.is_match(&package.package)
            {
                let patterns = config.skip.skip_packages.as_deref().unwrap_or(&[]);
                let matched: Vec<&str> = globs
                    .matches(&package.package)
                    .iter()
                    .filter_map(|i| patterns.get(*i).map(String::as_str))
                    .collect();
                println!(
                    "\tskipping {} - {}b (package glob(s): {})",
                    package.package,
                    package.size(),
                    matched.join(", "),
                );
                skip_count += 1;
                skip_bytes += package.size();
                continue;
            }

            for file_reference in package.files.values() {
                let path = format!("{}/{}", package.directory, file_reference.file);
                let url = get_repo_url(&config.repository, &path);
                let mut full_path = PathBuf::from(prefix);
                full_path.push(&path);
                work_items.push(WorkItem {
                    url,
                    full_path,
                    size: file_reference.size,
                    checksums: file_reference.checksums,
                });
            }
        }

        if dry_run {
            for item in &work_items {
                if config.pool.contains(&item.checksums) {
                    fetch_progress.update(&FetchResult {
                        data: vec![],
                        fetched: 0,
                    });
                } else {
                    println!("\t(dry-run) GET missing '{}' ({}b)", item.url, item.size);
                    fetch_progress.update(&FetchResult {
                        data: vec![],
                        fetched: item.size,
                    });
                }
            }
        } else {
            // Phase 1: link cached files, collect uncached for fetching
            let mut to_fetch: Vec<&WorkItem> = Vec::new();
            for item in &work_items {
                match link_if_cached(config, &item.checksums, item.size, &item.full_path) {
                    Ok(true) => {
                        fetch_progress.update(&FetchResult {
                            data: vec![],
                            fetched: 0,
                        });
                        // periodic progress also while only linking, a large cached repository
                        // would otherwise stay silent until the first download
                        if fetch_progress
                            .file_count()
                            .is_multiple_of(max(work_items.len() / 100, 1))
                        {
                            println!("\tProgress: {fetch_progress}");
                        }
                    }
                    Ok(false) => to_fetch.push(item),
                    Err(err) if config.ignore_errors => {
                        let msg =
                            format!("{basename}: failed to reuse cached '{}' - {err}", item.url);
                        eprintln!("{msg}");
                        progress.warnings.push(msg);
                    }
                    Err(err) => return Err(err),
                }
            }

            // Phase 2: fetch uncached files sequentially. Re-acquire the lock per item so
            // that GC/prune/destroy aren't blocked by an hours-long source fetch loop.
            if !to_fetch.is_empty() {
                let total_to_fetch = to_fetch.len();
                println!("\tDownloading {total_to_fetch} new file(s)..");
                for item in to_fetch {
                    // Check the pool again right before fetching: a source index lists the
                    // orig tarball once per version it carries, so a later item is often the
                    // very file an earlier download just added. This also picks up files that
                    // another mirror sharing the pool added since the first pass.
                    let item_result =
                        link_if_cached(config, &item.checksums, item.size, &item.full_path)
                            .and_then(|cached| {
                                if cached {
                                    return Ok(FetchResult {
                                        data: vec![],
                                        fetched: 0,
                                    });
                                }
                                let file = fetch_repo_file_to_disk(
                                    config,
                                    &item.url,
                                    item.size,
                                    &item.checksums,
                                )
                                .map_err(|err| {
                                    format_err!(
                                        "failed to fetch source file '{}' - {err}",
                                        item.url
                                    )
                                })?;
                                let locked = config.pool.lock_shared()?;
                                locked.add_verified_file(&file, &item.checksums, config.sync)?;
                                locked.link_file(&item.checksums, &item.full_path)?;
                                Ok(FetchResult {
                                    data: Vec::new(),
                                    fetched: file.len() as usize,
                                })
                            });
                    match item_result {
                        Ok(result) => fetch_progress.update(&result),
                        Err(err) if config.ignore_errors => {
                            let msg = format!("{basename}: {err}");
                            eprintln!("{msg}");
                            progress.warnings.push(msg);
                        }
                        Err(err) => return Err(err),
                    }

                    if fetch_progress
                        .file_count()
                        .is_multiple_of(max(total_to_fetch / 100, 1))
                    {
                        println!("\tProgress: {fetch_progress}");
                    }
                }
            }
        }

        println!("\tProgress: {fetch_progress}");
        if dry_run {
            progress.dry_run += fetch_progress;
        } else {
            progress.total += fetch_progress;
        }
        if skip_count > 0 {
            progress.skip_count += skip_count;
            progress.skip_bytes += skip_bytes;
            println!(
                "Skipped downloading {skip_count} packages totalling {}",
                HumanByte::from(skip_bytes)
            );
        }
    }

    Ok(())
}

/// Optional knobs for [`create_snapshot`]. Use `..Default::default()` to keep defaults.
#[derive(Default)]
pub struct CreateSnapshotOptions<'a> {
    /// If set, atomically tag the new snapshot with the given name.
    pub name: Option<&'a str>,
    /// Maximum concurrent binary-package downloads (1-4). `None` keeps the conservative
    /// default of 1.
    pub max_downloads: Option<usize>,
    /// `Some(false)` leaves the configured latest-snapshot symlink alone for this run. `None`
    /// follows the configuration, and `Some(true)` is refused if the configuration disables it.
    pub latest_symlink: Option<bool>,
}

/// Create a new snapshot of the remote repository, fetching and storing files as needed.
///
/// Operates in three phases:
/// - Fetch and verify release files
/// - Fetch referenced indices according to config
/// - Fetch binary packages referenced by package indices
///
/// Files will be linked in a temporary directory and only renamed to the final, valid snapshot
/// directory at the end. In case of error, leftover `XXX.tmp` directories at the top level of
/// `base_dir` can be safely removed once the next snapshot was successfully created, as they only
/// contain hardlinks.
///
/// An error means no snapshot was created: the last steps, naming the snapshot and updating the
/// latest-symlink, undo the rename again if they fail. A real run needs the mirror's lifecycle
/// lock for its whole duration, including that finalization, so only one creation per mirror
/// runs at a time. A dry run writes to the pool but never touches the mirror directory, so it
/// gets by without the lock, and blocking it behind a hours-long real run would be unhelpful.
pub fn create_snapshot(
    mirror: &MirrorAccess,
    snapshot: &Snapshot,
    subscription: Option<SubscriptionKey>,
    options: CreateSnapshotOptions<'_>,
) -> Result<(), Error> {
    let dry_run = mirror.is_dry_run();
    let config = mirror.config();
    let CreateSnapshotOptions {
        name: snapshot_name,
        max_downloads,
        latest_symlink,
    } = options;
    // Clamp here too, not only in the CLI schema: direct library-API callers bypass the schema
    // bound and could otherwise spawn an unbounded number of download threads.
    let max_downloads = max_downloads.unwrap_or(1).clamp(1, 4);

    // Which symlink to move at the end: the configured one, unless this run skips it. The
    // override cannot enable the symlink either: a symlink that only a single run maintained
    // would be left behind as a stray link that nothing updates any more, indistinguishable
    // from one the user placed in the mirror directory on purpose.
    let symlink_name = match (latest_symlink, config.get_latest_symlink_name()) {
        (Some(false), _) => None,
        (Some(true), None) => bail!(
            "the latest symlink is disabled for mirror '{}', it can only be enabled in the \
             configuration",
            config.id
        ),
        (_, configured) => configured.map(str::to_owned),
    };
    let symlink_mirror_dir = mirror_dir(config);
    let snapshot_name = snapshot_name.map(str::to_owned);

    // Validate snapshot name up-front so that we fail before doing any work. The EEXIST-safe
    // symlink(2) at commit time stays authoritative for the already-in-use check, the
    // best-effort lstat here just fails obvious collisions before hours of fetching.
    if let Some(ref name) = snapshot_name {
        validate_symlink_name(name)?;
        // Against the configured name, not the one this run maintains: a run that skips the
        // symlink update must not pin under the name the next regular run moves, the pin would
        // be classified as the latest symlink and silently moved along.
        if config.get_latest_symlink_name() == Some(name.as_str()) {
            bail!("snapshot name '{name}' collides with the latest-symlink name");
        }
        if !dry_run && std::fs::symlink_metadata(symlink_mirror_dir.join(name)).is_ok() {
            bail!(
                "snapshot name '{name}' is already in use (a stale name can be removed with \
                 'mirror snapshot unname')"
            );
        }
    }

    // Fail fast on an unusable symlink target: the authoritative check in
    // `atomic_update_symlink` only runs after the full fetch, which for a big repository would
    // mean hours of work thrown away over a name that never could have been used.
    if !dry_run && let Some(name) = symlink_name.as_deref() {
        validate_symlink_name(name)?;
        ensure_path_usable_as_symlink(&symlink_mirror_dir, name)?;
    }

    let auth = if let Some(product) = &config.use_subscription {
        match subscription {
            None => {
                bail!(
                    "Mirror {} requires a subscription key, but none given.",
                    config.id
                );
            }
            Some(key) if key.product() == *product => {
                let base64 = proxmox_base64::encode(format!("{}:{}", key.key, key.server_id));
                Some(format!("basic {base64}"))
            }
            Some(key) => {
                bail!(
                    "Repository product type '{}' and key product type '{}' don't match.",
                    product,
                    key.product()
                );
            }
        }
    } else {
        None
    };

    if !dry_run {
        restore_link_dir(config)?;
    }
    let download_dir = mirror_dir(config).join(DOWNLOAD_DIR);
    if !dry_run {
        prepare_download_dir(&download_dir)?;
    }
    let pool = pool(config)?;

    let prefix = format!("{snapshot}.tmp");
    let prefix = Path::new(&prefix);

    let mut progress = MirrorProgress {
        warnings: Vec::new(),
        skip_count: 0,
        skip_bytes: 0,
        dry_run: Progress::new(),
        total: Progress::new(),
    };

    if config.repository_type == RepositoryType::RpmMd {
        rpm::create_snapshot(
            config,
            prefix,
            dry_run,
            auth.as_deref(),
            max_downloads,
            &mut progress,
        )?;
    } else {
        let mut config: ParsedMirrorConfig = config.clone().try_into()?;
        config.auth = auth;
        config.max_downloads = max_downloads;

        let parse_release = |res: FetchResult, name: &str| -> Result<ReleaseFile, Error> {
            println!("Parsing {name}..");
            let parsed: ReleaseFile = res.data[..].try_into()?;
            println!(
                "'{name}' file has {} referenced files..",
                parsed.files.len()
            );
            Ok(parsed)
        };

        // we want both on-disk for compat reasons, if both are available
        let release = fetch_release(&config, prefix, true, dry_run)?
            .map(|res| {
                progress.total.update(&res);
                parse_release(res, "Release")
            })
            .transpose()?;

        let in_release = fetch_release(&config, prefix, false, dry_run)?
            .map(|res| {
                progress.total.update(&res);
                parse_release(res, "InRelease")
            })
            .transpose()?;

        // at least one must be available to proceed
        let release = release
            .or(in_release)
            .ok_or_else(|| format_err!("Neither Release(.gpg) nor InRelease available!"))?;

        let mut per_component = HashMap::new();
        let mut others = Vec::new();
        let binary = &config
            .repository
            .types
            .contains(&APTRepositoryPackageType::Deb);
        let source = &config
            .repository
            .types
            .contains(&APTRepositoryPackageType::DebSrc);

        for (basename, references) in &release.files {
            let reference = references.first();
            let reference = if let Some(reference) = reference {
                reference.clone()
            } else {
                continue;
            };
            let skip_components = !&config.repository.components.contains(&reference.component);

            let skip = skip_components
                || match &reference.file_type {
                    FileReferenceType::Ignored => true,
                    FileReferenceType::PDiff => true, // would require fetching the patches as well
                    FileReferenceType::Sources(_) => !source,
                    _ => {
                        if let Some(arch) = reference.file_type.architecture() {
                            !binary || !config.architectures.contains(arch)
                        } else {
                            false
                        }
                    }
                };
            if skip {
                println!("Skipping {}", reference.path);
                others.push(reference);
            } else {
                let list = per_component
                    .entry(reference.component)
                    .or_insert_with(Vec::new);
                list.push(basename);
            }
        }
        println!();

        let mut indices_size = 0_usize;
        let mut total_count = 0;

        for (component, references) in &per_component {
            println!("Component '{component}'");

            let mut component_indices_size = 0;

            for basename in references {
                for reference in release.files.get(*basename).unwrap() {
                    println!("\t{:?}: {:?}", reference.path, reference.file_type);
                    component_indices_size += reference.size;
                }
            }
            indices_size += component_indices_size;

            let component_count = references.len();
            total_count += component_count;

            println!("Component references count: {component_count}");
            println!(
                "Component indices size: {}",
                HumanByte::from(component_indices_size)
            );
            if references.is_empty() {
                println!("\tNo references found..");
            }
        }
        println!("Total indices count: {total_count}");
        println!("Total indices size: {}", HumanByte::from(indices_size));

        if !others.is_empty() {
            println!("Skipped {} references", others.len());
        }
        println!();

        let mut packages_size = 0_usize;
        #[allow(clippy::type_complexity)]
        let mut per_component_indices: HashMap<
            String,
            (
                HashMap<&String, PackagesFile>,
                HashMap<&String, SourcesFile>,
            ),
        > = HashMap::new();

        let mut failed_references = Vec::new();
        for (component, references) in per_component {
            println!("\nFetching indices for component '{component}'");
            let mut component_deb_size = 0;
            let mut component_dsc_size = 0;

            let mut fetch_progress = Progress::new();

            let (packages_indices, source_packages_indices) =
                per_component_indices.entry(component.clone()).or_default();

            for basename in references {
                println!("\tFetching '{basename}'..");
                let files = release.files.get(basename).unwrap();
                let uncompressed_ref = files.iter().find(|reference| reference.path == *basename);

                let mut package_index_data = None;

                for reference in files {
                    // if both compressed and uncompressed are referenced, the uncompressed file may
                    // not exist on the server
                    if Some(reference) == uncompressed_ref && files.len() > 1 {
                        continue;
                    }

                    // this will ensure the uncompressed file will be written locally
                    let res = match fetch_index_file(
                        &config,
                        prefix,
                        reference,
                        uncompressed_ref,
                        release.aquire_by_hash,
                        dry_run,
                    ) {
                        Ok(res) => res,
                        Err(err) if !reference.file_type.is_package_index() => {
                            let msg = format!(
                                "Failed to fetch '{:?}' type reference '{}', skipping - {err}",
                                reference.file_type, reference.path
                            );
                            eprintln!("{msg}");
                            progress.warnings.push(msg);
                            failed_references.push(reference);
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    fetch_progress.update(&res);

                    if package_index_data.is_none() && reference.file_type.is_package_index() {
                        package_index_data = Some((&reference.file_type, res.data()));
                    }
                }
                if let Some((reference_type, data)) = package_index_data {
                    match reference_type {
                        FileReferenceType::Packages(_, _) => {
                            let packages: PackagesFile = data[..].try_into()?;
                            let size: usize = packages.files.iter().map(|p| p.size).sum();
                            println!(
                                "\t{} packages totalling {}",
                                packages.files.len(),
                                HumanByte::from(size)
                            );
                            component_deb_size += size;

                            packages_indices.entry(basename).or_insert(packages);
                        }
                        FileReferenceType::Sources(_) => {
                            let source_packages: SourcesFile = data[..].try_into()?;
                            let size: usize = source_packages
                                .source_packages
                                .iter()
                                .map(|s| s.size())
                                .sum();
                            println!(
                                "\t{} source packages totalling {}",
                                source_packages.source_packages.len(),
                                HumanByte::from(size),
                            );
                            component_dsc_size += size;
                            source_packages_indices
                                .entry(basename)
                                .or_insert(source_packages);
                        }
                        unknown => {
                            eprintln!("Unknown package index '{unknown:?}', skipping processing..")
                        }
                    }
                }
                println!("Progress: {fetch_progress}");
            }

            println!(
                "Total deb size for component: {}",
                HumanByte::from(component_deb_size)
            );
            packages_size += component_deb_size;

            println!(
                "Total dsc size for component: {}",
                HumanByte::from(component_dsc_size)
            );
            packages_size += component_dsc_size;

            progress.total += fetch_progress;
        }
        println!("Total deb size: {}", HumanByte::from(packages_size));
        if !failed_references.is_empty() {
            eprintln!("Failed to download non-package-index references:");
            for reference in failed_references {
                eprintln!("\t{}", reference.path);
            }
        }

        for (component, (packages_indices, source_packages_indices)) in per_component_indices {
            println!("\nFetching {component} packages..");
            fetch_binary_packages(
                &config,
                &component,
                packages_indices,
                dry_run,
                prefix,
                &mut progress,
            )?;

            fetch_source_packages(
                &config,
                &component,
                source_packages_indices,
                dry_run,
                prefix,
                &mut progress,
            )?;
        }
    }

    if dry_run {
        println!(
            "\nDry-run Stats (metadata fetched, not persisted):\n{}",
            progress.total
        );
        println!(
            "\nDry-run stats (packages, new == missing):\n{}",
            progress.dry_run
        );
    } else {
        println!("\nStats: {}", progress.total);
    }
    if progress.skip_count > 0 {
        println!(
            "Skipped downloading {} packages totalling {}",
            progress.skip_count,
            HumanByte::from(progress.skip_bytes),
        );
    }

    if !progress.warnings.is_empty() {
        eprintln!("Warnings:");
        for msg in progress.warnings {
            eprintln!("- {msg}");
        }
    }

    if !dry_run {
        println!("\nRotating temp. snapshot in-place: {prefix:?} -> \"{snapshot}\"");
        // The shared lock is enough: it keeps GC out, the lifecycle lock keeps everything else
        // acting on this mirror away, and the rename is atomic for a diff reading alongside.
        // Waiting for the exclusive one would also wait for long shared holders, like a medium
        // sync of another mirror on this pool, and fail the run after all of its fetching.
        let locked = pool.lock_shared()?;
        let final_path = format!("{snapshot}");

        // Reserve the snapshot name before the rename: if a concurrent `mirror snapshot name`
        // claimed it during our fetch, `create_named_symlink` fails with EEXIST and we abort
        // before committing, rather than leaving a committed-but-unnamed snapshot. The symlink
        // dangles until the rename below makes it resolve.
        if let Some(name) = &snapshot_name {
            create_named_symlink(&symlink_mirror_dir, name, &snapshot.to_string())?;
        }

        if let Err(err) = locked.rename(prefix, Path::new(&final_path)) {
            if let Some(name) = &snapshot_name {
                let _ = std::fs::remove_file(symlink_mirror_dir.join(name));
            }
            return Err(err);
        }

        if let Some(name) = &snapshot_name {
            println!("Created snapshot name '{name}' -> {snapshot}");
        }

        // Update the "latest" symlink after the snapshot has been committed.
        if let Some(name) = &symlink_name {
            // Undo the rename if this fails, so a failed run never leaves a snapshot behind. A
            // caller that gets an error would otherwise have to guess whether to retry, and a
            // retry would build a second snapshot next to the first one. Everything fetched
            // stays in the pool, so the retry only has to link it up again.
            if let Err(err) = atomic_update_symlink(&symlink_mirror_dir, name, &final_path) {
                if let Err(undo) = locked.rename(Path::new(&final_path), prefix) {
                    return Err(format_err!(
                        "{err}, and moving the snapshot back to {prefix:?} failed as well - \
                         {undo}. Snapshot {snapshot} exists, but the '{name}' symlink does not \
                         point to it."
                    ));
                }
                if let Some(name) = &snapshot_name {
                    let _ = std::fs::remove_file(symlink_mirror_dir.join(name));
                }
                return Err(err);
            }
            println!("Updated '{name}' symlink -> {snapshot}");
        }

        // Trees of earlier runs of this mirror that failed or were killed are obsolete now that
        // one succeeded: what this snapshot needed of theirs, it links itself. They are kept
        // until then because they keep the files they fetched safe from a garbage collection
        // meanwhile, which a retry reuses instead of downloading them again. The lifecycle lock
        // keeps other creations of this mirror out, the shared pool lock garbage collection.
        remove_stale_tmp_trees(&symlink_mirror_dir);

        // empty by now, every download is either in the pool or removed again
        let _ = std::fs::remove_dir(&download_dir);
    }

    Ok(())
}

/// Remove the `<snapshot>.tmp` trees in the mirror directory `dir`, left behind by snapshot
/// creations that failed or were killed. Only reports what it cannot remove, the snapshot that
/// made them obsolete is complete.
fn remove_stale_tmp_trees(dir: &Path) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!("Failed to look for leftovers of interrupted runs in {dir:?} - {err}");
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_tmp_tree = name
            .to_str()
            .and_then(|name| name.strip_suffix(".tmp"))
            .is_some_and(|snapshot| snapshot.parse::<Snapshot>().is_ok());
        if !is_tmp_tree || !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            continue;
        }
        let path = entry.path();
        match std::fs::remove_dir_all(&path) {
            Ok(()) => println!("Removed {name:?}, left behind by an interrupted snapshot creation"),
            Err(err) => eprintln!("Failed to remove leftover {path:?} - {err}"),
        }
    }
}

/// Start with an empty [`DOWNLOAD_DIR`]. Anything in it is a partial download of a crashed run,
/// which cannot be resumed and is removed.
fn prepare_download_dir(dir: &Path) -> Result<(), Error> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => bail!("Failed to clear download directory {dir:?} - {err}"),
    }
    create_path(dir, None, None)
        .map_err(|err| format_err!("Failed to create download directory {dir:?} - {err}"))?;
    Ok(())
}

/// Name of a snapshot directory while its files are deleted.
///
/// Hidden, and not matching the snapshot pattern, so that neither listings nor symlink
/// attribution see a snapshot that is on its way out, and a deletion failing halfway leaves no
/// partial snapshot behind under the snapshot's own name.
fn removal_dir_name(snapshot: &Snapshot) -> String {
    format!(".{snapshot}.removing")
}

/// Remove a snapshot by removing the corresponding snapshot directory. To actually free up space,
/// a garbage collection needs to be run afterwards.
///
/// The names and the latest symlink pointing at the snapshot are moved off it first, so that
/// neither serves a tree that is being deleted. Then the snapshot is taken out of view in one
/// step, by renaming it to a hidden name, and only that hidden tree is deleted. Failing to adjust
/// a symlink or to delete all files does not undo the removal, it is reported in the returned
/// info. An error means the snapshot is still in place.
pub fn remove_snapshot(
    mirror: &LockedMirror,
    snapshot: &Snapshot,
) -> Result<SnapshotRemovalInfo, Error> {
    let pool: Pool = pool(mirror)?;
    let snapshot_dir = snapshot.to_string();
    let path = pool.get_path(Path::new(&snapshot_dir))?;

    // Exclusive, so that a diff, which reads snapshots under the pool lock, cannot read this one
    // while it goes, and a garbage collection does not remove the hidden tree underneath.
    let locked = pool.lock()?;

    if !path.is_dir() {
        bail!("snapshot '{snapshot}' does not exist");
    }

    // A leftover of an earlier removal of the same snapshot would make the rename below fail
    // after the names are gone already. Under the exclusive lock it is garbage like any other.
    let hidden = removal_dir_name(snapshot);
    let hidden_path = pool.get_path(Path::new(&hidden))?;
    if hidden_path.exists() {
        locked.remove_dir(&hidden_path)?;
    }

    // Listed under the lock, so that a name assigned before the lock was taken is not missed.
    let names = list_snapshot_names(mirror)?;
    let dir = mirror_dir(mirror);
    let mut removed_names = Vec::new();
    let mut failed_names = Vec::new();
    for (name, target) in names {
        if target == *snapshot {
            match std::fs::remove_file(dir.join(&name)) {
                Ok(()) => removed_names.push(name),
                Err(err) => failed_names.push((name, err.to_string())),
            }
        }
    }
    removed_names.sort_unstable();
    failed_names.sort_unstable();

    let mut info = SnapshotRemovalInfo {
        removed_names,
        failed_names,
        latest_symlink: fixup_latest_symlink_for_removal(mirror, snapshot),
        leftover: None,
    };

    // A rename is atomic and changes nothing if it fails, unlike a deletion, which can stop
    // halfway and leave a partial tree behind.
    if let Err(err) = locked.rename(Path::new(&snapshot_dir), Path::new(&hidden)) {
        let changes = info.changes_made();
        if changes.is_empty() {
            return Err(err);
        }
        bail!(
            "{err} - the snapshot is still in place, although {}",
            changes.join(" and ")
        );
    }

    // Only files nothing refers to any more are affected from here on.
    if let Err(err) = locked.remove_dir(&hidden_path) {
        info.leftover = Some(format!(
            "some files of the removed snapshot are left in '{hidden}' for the next garbage \
             collection - {err}"
        ));
    }
    drop(locked);
    Ok(info)
}

/// Run a garbage collection on the underlying pool.
pub fn gc(config: &MirrorConfig) -> Result<(usize, u64), Error> {
    restore_link_dir(config)?;
    let pool: Pool = pool(config)?;
    let locked = pool.lock()?;

    // Snapshot removals that could not delete all files leave them behind under a hidden name.
    // Under the exclusive lock no removal is in progress, so they can go now, for every mirror
    // sharing the pool: their files stay in the pool for as long as these still link them.
    for leftover in removal_leftovers(config)? {
        eprintln!("Removing leftover {leftover:?} of an earlier snapshot removal");
        if let Err(err) = std::fs::remove_dir_all(&leftover) {
            eprintln!("Failed to remove {leftover:?} - {err}");
        }
    }

    locked.gc()
}

/// Leftovers of snapshot removals in the link directories of all mirrors in the base
/// directory of `config`, see [`removal_dir_name`].
///
/// Other directories there, which cannot be read, like a `lost+found` of a file system mounted
/// as the base directory, are skipped rather than failing the collection.
fn removal_leftovers(config: &MirrorConfig) -> Result<Vec<PathBuf>, Error> {
    let mut leftovers = Vec::new();
    for mirror in std::fs::read_dir(&config.base_dir)? {
        let mirror = mirror?;
        let name = mirror.file_name();
        if name.to_string_lossy().starts_with('.') || !mirror.file_type()?.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(mirror.path()) else {
            continue;
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let is_leftover = name
                .strip_prefix('.')
                .and_then(|name| name.strip_suffix(".removing"))
                .is_some_and(|snapshot| snapshot.parse::<Snapshot>().is_ok());
            if is_leftover && entry.file_type()?.is_dir() {
                leftovers.push(entry.path());
            }
        }
    }
    Ok(leftovers)
}

/// Verify pool files according to the given mode.
///
/// Returns `(verified_count, error_count, total_bytes)`.
pub fn verify(config: &MirrorConfig, mode: VerifyMode) -> Result<(usize, usize, u64), Error> {
    pool(config)?.verify(mode)
}

/// Print differences between two snapshots
pub fn diff_snapshots(
    config: &MirrorConfig,
    snapshot: &Snapshot,
    other_snapshot: &Snapshot,
) -> Result<Diff, Error> {
    let pool = pool(config)?;
    pool.lock_shared()?.diff_dirs(
        Path::new(&format!("{snapshot}")),
        Path::new(&format!("{other_snapshot}")),
    )
}

/// Collect a package -> version(s) map from a snapshot's stored indices.
///
/// `source` selects the `Sources` (source package) indices over the `Packages` (binary package)
/// ones. Binary packages are keyed as `<name>:<arch>` so the same name on different architectures
/// stays distinct; source packages are keyed by their plain name. Snapshot creation writes the
/// uncompressed index whenever the Release file references one, so that is preferred; for
/// repositories shipping only compressed indices a compressed variant is read instead, with one
/// index per directory so nothing is counted twice. The recognized variants are the ones
/// `proxmox-apt` accepts in a Release file, so no index a snapshot can hold is missed.
fn collect_snapshot_packages(
    snapshot_dir: &Path,
    source: bool,
) -> Result<BTreeMap<String, BTreeSet<String>>, Error> {
    let index_name = if source { "Sources" } else { "Packages" };
    let mut packages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    let dists = snapshot_dir.join("dists");
    if !dists.is_dir() {
        // Every mirrored repository stores at least its Release file below `dists`, so a
        // snapshot without that directory is damaged. Reporting an empty package set here
        // would present it as a repository that simply lost all its packages.
        bail!("snapshot {snapshot_dir:?} has no 'dists' directory, it looks incomplete");
    }

    // rank per directory: the plain index wins, compressed variants are fallbacks
    let mut candidates: BTreeMap<PathBuf, (u8, PathBuf, Option<CompressionType>)> = BTreeMap::new();
    for entry in walkdir::WalkDir::new(&dists) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(variant) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(index_name))
        else {
            continue;
        };
        let (rank, compression) = match variant {
            "" => (0, None),
            ".gz" => (1, Some(CompressionType::Gzip)),
            ".xz" => (2, Some(CompressionType::Xz)),
            ".bz2" => (3, Some(CompressionType::Bzip2)),
            ".lzma" => (4, Some(CompressionType::Lzma)),
            _ => continue,
        };
        let Some(dir) = entry.path().parent() else {
            continue;
        };
        let better = candidates
            .get(dir)
            .is_none_or(|(best_rank, ..)| rank < *best_rank);
        if better {
            candidates.insert(dir.to_path_buf(), (rank, entry.into_path(), compression));
        }
    }

    for (_, path, compression) in candidates.into_values() {
        let raw = std::fs::read(&path)?;
        let with_context = |err: Error| format_err!("failed to parse {path:?} - {err}");
        let data = decompress(&raw, compression, None).map_err(with_context)?;
        if source {
            let parsed: SourcesFile = data[..].try_into().map_err(with_context)?;
            for package in parsed.source_packages {
                packages
                    .entry(package.package)
                    .or_default()
                    .insert(package.version);
            }
        } else {
            let parsed: PackagesFile = data[..].try_into().map_err(with_context)?;
            for package in parsed.files {
                packages
                    .entry(format!("{}:{}", package.package, package.architecture))
                    .or_default()
                    .insert(package.version);
            }
        }
    }

    Ok(packages)
}

fn validate_snapshot_format(
    snapshot: &Snapshot,
    snapshot_dir: &Path,
    repository_type: RepositoryType,
) -> Result<(), Error> {
    let has_apt_metadata = snapshot_dir.join("dists").is_dir();
    let has_rpm_metadata = snapshot_dir.join("repodata/repomd.xml").is_file();
    let matches = match repository_type {
        RepositoryType::Apt => has_apt_metadata && !has_rpm_metadata,
        RepositoryType::RpmMd => has_rpm_metadata && !has_apt_metadata,
    };
    if (has_apt_metadata || has_rpm_metadata) && !matches {
        bail!(
            "snapshot '{snapshot}' does not match configured repository type '{repository_type}'"
        );
    }
    Ok(())
}

/// Diff two package -> version(s) maps into added/removed/changed lists, each sorted by name
/// (inherited from the `BTreeMap` iteration order).
fn diff_package_maps(
    old: &BTreeMap<String, BTreeSet<String>>,
    new: &BTreeMap<String, BTreeSet<String>>,
) -> PackageDiff {
    let versions = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>();
    let mut diff = PackageDiff::default();

    for (name, old_versions) in old {
        match new.get(name) {
            None => diff.removed.push(PackageDelta {
                name: name.clone(),
                old_versions: versions(old_versions),
                new_versions: Vec::new(),
            }),
            Some(new_versions) if new_versions != old_versions => diff.changed.push(PackageDelta {
                name: name.clone(),
                old_versions: versions(old_versions),
                new_versions: versions(new_versions),
            }),
            Some(_) => {}
        }
    }

    for (name, new_versions) in new {
        if !old.contains_key(name) {
            diff.added.push(PackageDelta {
                name: name.clone(),
                old_versions: Vec::new(),
                new_versions: versions(new_versions),
            });
        }
    }

    diff
}

/// Compute the package-level differences between two snapshots.
///
/// `source` selects source packages (`Sources` indices) over binary packages (`Packages`).
pub fn diff_snapshot_packages(
    config: &MirrorConfig,
    snapshot: &Snapshot,
    other_snapshot: &Snapshot,
    source: bool,
) -> Result<PackageDiff, Error> {
    let base = mirror_dir(config);
    let snapshot_dir = base.join(snapshot.to_string());
    let other_dir = base.join(other_snapshot.to_string());

    let pool = pool(config)?;
    // Shared lock so a concurrent snapshot removal (exclusive) cannot pull the indices out from
    // under us mid-read; the existence checks must run under it too, or a removal in between
    // would yield a misleading everything-removed diff instead of an error.
    let _lock = pool.lock_shared()?;

    for (snap, dir) in [(snapshot, &snapshot_dir), (other_snapshot, &other_dir)] {
        if !dir.is_dir() {
            bail!("snapshot '{snap}' does not exist");
        }
        validate_snapshot_format(snap, dir, config.repository_type)?;
    }

    let (old, new) = if config.repository_type == RepositoryType::RpmMd {
        (
            rpm::collect_packages(&snapshot_dir, source)?,
            rpm::collect_packages(&other_dir, source)?,
        )
    } else {
        (
            collect_snapshot_packages(&snapshot_dir, source)?,
            collect_snapshot_packages(&other_dir, source)?,
        )
    };
    Ok(diff_package_maps(&old, &new))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg_map(entries: &[(&str, &[&str])]) -> BTreeMap<String, BTreeSet<String>> {
        entries
            .iter()
            .map(|(name, versions)| {
                (
                    name.to_string(),
                    versions.iter().map(|v| v.to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn test_diff_package_maps() {
        let old = pkg_map(&[
            ("keep:amd64", &["1.0"]),
            ("gone:amd64", &["2.0"]),
            ("bump:amd64", &["3.0"]),
            ("multi:amd64", &["1.0"]),
        ]);
        let new = pkg_map(&[
            ("keep:amd64", &["1.0"]),
            ("bump:amd64", &["3.1"]),
            ("multi:amd64", &["1.0", "1.1"]),
            ("fresh:amd64", &["0.1"]),
        ]);

        let diff = diff_package_maps(&old, &new);

        // unchanged packages appear in no list; added/removed/changed sorted by name
        let added: Vec<_> = diff.added.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(added, vec!["fresh:amd64"]);
        assert_eq!(diff.added[0].new_versions, vec!["0.1"]);

        let removed: Vec<_> = diff.removed.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(removed, vec!["gone:amd64"]);
        assert_eq!(diff.removed[0].old_versions, vec!["2.0"]);

        let changed: Vec<_> = diff.changed.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(changed, vec!["bump:amd64", "multi:amd64"]);
        assert_eq!(diff.changed[0].old_versions, vec!["3.0"]);
        assert_eq!(diff.changed[0].new_versions, vec!["3.1"]);
        // a growing version set counts as changed and reports both versions sorted
        assert_eq!(diff.changed[1].new_versions, vec!["1.0", "1.1"]);
    }
}
