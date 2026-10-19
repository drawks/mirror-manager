use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Error, bail, format_err};
use serde_json::Value;

use proxmox_router::cli::{
    CliCommand, CliCommandMap, CommandLineInterface, OUTPUT_FORMAT, format_and_print_result,
    get_output_format,
};
use proxmox_schema::{ApiStringFormat, EnumEntry, Schema, StringSchema, api};
use proxmox_section_config::SectionConfigData;
use proxmox_subscription::SubscriptionStatus;

use proxmox_human_byte::HumanByte;
use proxmox_offline_mirror::config::{MirrorConfig, SubscriptionKey};
use proxmox_offline_mirror::mirror;
use proxmox_offline_mirror::mirror::MirrorAccess;
use proxmox_offline_mirror::prune;
use proxmox_offline_mirror::snapshot_name;
use proxmox_offline_mirror::types::{
    GcSummary, LatestSymlinkEntry, MIRROR_ID_SCHEMA, MirrorGcSummary, MirrorPruneSummary,
    MirrorSnapshotList, PoolVerifySummary, PruneEntry, PruneOptions, PruneSummary,
    SNAPSHOT_NAME_SCHEMA, Snapshot, SnapshotChangedFileEntry, SnapshotFileDiff, SnapshotFileEntry,
    SnapshotListSummary, SnapshotNameEntry, SnapshotPackageDiff, SnapshotRemovalSummary,
    VerifyMode, VerifySummary,
};

use super::get_config_path;

/// Get at mirror `id` for a snapshot operation: locked for a real run, a plain read for a dry
/// run. Returns the whole configuration as well, for looking up the subscription key.
fn open_mirror(
    config_path: &str,
    id: &str,
    dry_run: bool,
) -> Result<(MirrorAccess, SectionConfigData), Error> {
    if dry_run {
        let (section_config, _digest) = proxmox_offline_mirror::config::config(config_path)?;
        let config: MirrorConfig = section_config.lookup("mirror", id)?;
        return Ok((MirrorAccess::DryRun(config), section_config));
    }
    let mirror = mirror::lock_mirror(config_path, id)?;
    let (section_config, _digest) = proxmox_offline_mirror::config::config(config_path)?;
    Ok((MirrorAccess::Locked(mirror), section_config))
}

fn get_subscription_key(
    config: &SectionConfigData,
    mirror: &MirrorConfig,
) -> Result<Option<SubscriptionKey>, Error> {
    if let Some(product) = &mirror.use_subscription {
        let subscriptions: Vec<SubscriptionKey> = config.convert_to_typed_array("subscription")?;
        let key = subscriptions
            .iter()
            .find(|key| {
                if let Ok(Some(info)) = key.info() {
                    info.status == SubscriptionStatus::Active && key.product() == *product
                } else {
                    false
                }
            })
            .ok_or_else(|| {
                format_err!(
                    "Need matching active subscription key for product {product}, but none found."
                )
            })?
            .clone();
        Ok(Some(key))
    } else {
        Ok(None)
    }
}

/// Dedup key for operations that run once per pool: mirrors sharing a base dir share the pool,
/// but configured spellings of the same directory can differ (trailing slash, a symlinked
/// prefix), so resolve the path and fall back to the literal one if resolution fails.
fn pool_dedup_key(base_dir: &str) -> PathBuf {
    std::fs::canonicalize(base_dir).unwrap_or_else(|_| PathBuf::from(base_dir))
}

/// All configured mirrors, sorted by id.
///
/// The configuration iterates a hash map, so without this every all-mirrors command would
/// process, report and attribute shared pools to mirrors in an order that changes from run to run.
fn configured_mirrors(config: &SectionConfigData) -> Result<Vec<MirrorConfig>, Error> {
    let mut mirrors: Vec<MirrorConfig> = config.convert_to_typed_array("mirror")?;
    mirrors.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    Ok(mirrors)
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            "dry-run": {
                type: bool,
                optional: true,
                default: false,
                description: "Only fetch the indices and print a summary of the missing package files, without downloading them or creating a snapshot.",
            },
            "latest-symlink": {
                type: bool,
                optional: true,
                description: "Set to false to leave the latest-snapshot symlink unchanged in \
                    this run. It can only be enabled in the mirror configuration.",
            },
            name: {
                schema: SNAPSHOT_NAME_SCHEMA,
                optional: true,
            },
            "max-downloads": {
                type: usize,
                optional: true,
                default: 1,
                minimum: 1,
                maximum: 4,
                description: "Maximum number of concurrent binary package downloads, kept \
                    low to spare the source repository. Each package is held in memory until \
                    it is stored, so up to this many are in memory at once.",
            },
        },
    },
 )]
/// Create a repository snapshot, downloading any required files missing from the pool.
async fn create_snapshot(
    id: String,
    dry_run: bool,
    latest_symlink: Option<bool>,
    name: Option<String>,
    max_downloads: Option<usize>,
    _param: Value,
) -> Result<(), Error> {
    let config_path = get_config_path();

    let (mirror, section_config) = open_mirror(&config_path, &id, dry_run)?;
    let subscription = get_subscription_key(&section_config, mirror.config())?;

    proxmox_offline_mirror::mirror::create_snapshot(
        &mirror,
        &Snapshot::now(),
        subscription,
        proxmox_offline_mirror::mirror::CreateSnapshotOptions {
            name: name.as_deref(),
            max_downloads,
            latest_symlink,
        },
    )?;

    Ok(())
}

#[api(
    input: {
        properties: {
            "dry-run": {
                type: bool,
                optional: true,
                default: false,
                description: "Only fetch the indices and print a summary of the missing package files, without downloading them or creating a snapshot.",
            },
            "latest-symlink": {
                type: bool,
                optional: true,
                description: "Set to false to leave the latest-snapshot symlink unchanged in \
                    this run. It can only be enabled in the mirror configuration.",
            },
            "max-downloads": {
                type: usize,
                optional: true,
                default: 1,
                minimum: 1,
                maximum: 4,
                description: "Maximum number of concurrent binary package downloads, kept \
                    low to spare the source repository. Each package is held in memory until \
                    it is stored, so up to this many are in memory at once.",
            },
        },
    },
 )]
/// Create a snapshot of each configured mirror, downloading required files missing from the pool.
async fn create_snapshots(
    dry_run: bool,
    latest_symlink: Option<bool>,
    max_downloads: Option<usize>,
    _param: Value,
) -> Result<(), Error> {
    let config_path = get_config_path();

    let (section_config, _digest) = proxmox_offline_mirror::config::config(&config_path)?;
    let mirror_ids: Vec<String> = configured_mirrors(&section_config)?
        .into_iter()
        .map(|mirror| mirror.id)
        .collect();

    // keyed by id, so the summary lists the mirrors in the order the run processed them
    let mut results = BTreeMap::new();

    for mirror_id in mirror_ids {
        // Read the entry per mirror rather than keeping the array loaded at the start: this
        // loop runs for as long as all the fetches take, so a configuration change made in
        // between must not be missed for a mirror that is only reached hours later.
        println!("\nCREATING SNAPSHOT FOR '{mirror_id}'..");
        let (mirror, section_config) = match open_mirror(&config_path, &mirror_id, dry_run) {
            Ok(opened) => opened,
            Err(err) => {
                eprintln!("Skipping mirror '{mirror_id}' - {err}");
                results.insert(mirror_id, Err(err));
                continue;
            }
        };
        let subscription = match get_subscription_key(&section_config, mirror.config()) {
            Ok(opt_key) => opt_key,
            Err(err) => {
                eprintln!("Skipping mirror '{mirror_id}' - {err}");
                results.insert(mirror_id, Err(err));
                continue;
            }
        };
        let res = proxmox_offline_mirror::mirror::create_snapshot(
            &mirror,
            &Snapshot::now(),
            subscription,
            proxmox_offline_mirror::mirror::CreateSnapshotOptions {
                name: None,
                max_downloads,
                latest_symlink,
            },
        );
        if let Err(err) = &res {
            eprintln!("Failed to create snapshot for '{mirror_id}' - {err}");
        }

        results.insert(mirror_id, res);
    }

    println!("\nSUMMARY:");
    for (mirror_id, _res) in results.iter().filter(|(_, res)| res.is_ok()) {
        println!("{mirror_id}: OK"); // TODO update once we have a proper return value
    }

    let mut fail = false;

    for (mirror_id, res) in results.into_iter().filter(|(_, res)| res.is_err()) {
        fail = true;
        eprintln!("{mirror_id}: ERR - {}", res.unwrap_err());
    }

    if fail {
        bail!("Failed to create snapshots for all configured mirrors.");
    }

    Ok(())
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
                optional: true,
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        },
    },
 )]
/// List existing repository snapshots.
async fn list_snapshots(id: Option<String>, param: Value) -> Result<(), Error> {
    let output_format = get_output_format(&param);
    let config = get_config_path();

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;

    let single = id.is_some();
    let mirrors: Vec<MirrorConfig> = if let Some(id) = id {
        vec![config.lookup("mirror", &id)?]
    } else {
        configured_mirrors(&config)?
    };

    let mut res = BTreeMap::new();
    let mut failed = 0u64;
    for mirror_config in &mirrors {
        match mirror::list_snapshots(mirror_config) {
            Ok(list) => {
                // Best-effort: names only annotate the listing, failing to read them must not hide
                // the snapshots themselves.
                let names = snapshot_name::list_snapshot_names(mirror_config).unwrap_or_default();
                // Which snapshot the stable path serves right now, so nobody has to look at the
                // file system for it. Only reported while it points at an existing snapshot.
                let latest = mirror_config.get_latest_symlink_name().and_then(|name| {
                    let snapshot = snapshot_name::latest_symlink_snapshot(mirror_config, name)
                        .ok()
                        .flatten()?;
                    list.contains(&snapshot).then(|| LatestSymlinkEntry {
                        name: name.to_owned(),
                        snapshot,
                    })
                });
                res.insert(mirror_config.id.clone(), (list, names, latest));
            }
            // for an explicitly requested mirror a listing failure must fail the command, only
            // the all-mirrors overview goes on to still show the others, and fails at the end
            Err(err) if single => return Err(err),
            Err(err) => {
                failed += 1;
                eprintln!("Failed to list snapshots for {} - {err}", mirror_config.id);
            }
        }
    }

    if output_format == "text" {
        let mut first = true;
        for (mirror, (list, names, latest)) in &res {
            if first {
                first = false;
            } else {
                println!();
            }
            let mut snap_names: HashMap<Snapshot, Vec<&str>> = HashMap::new();
            for (name, snap) in names {
                snap_names.entry(*snap).or_default().push(name);
            }

            let count = list.len();
            let plural = if count == 1 { "" } else { "s" };
            println!("{mirror} ({count} snapshot{plural}):");
            for snap in list {
                let mut line = format!("- {snap}");
                if let Some(names) = snap_names.get(snap) {
                    let mut names = names.clone();
                    names.sort_unstable();
                    line.push_str(&format!(" ({})", names.join(", ")));
                }
                if let Some(latest) = latest
                    && latest.snapshot == *snap
                {
                    line.push_str(&format!(" [{}]", latest.name));
                }
                println!("{line}");
            }
        }
    } else {
        let summary = SnapshotListSummary {
            mirrors: res
                .into_iter()
                .map(|(id, (snapshots, names, latest_symlink))| {
                    let mut names: Vec<SnapshotNameEntry> = names
                        .into_iter()
                        .map(|(name, snapshot)| SnapshotNameEntry { name, snapshot })
                        .collect();
                    names.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                    MirrorSnapshotList {
                        id,
                        snapshots,
                        names,
                        latest_symlink,
                    }
                })
                .collect(),
        };
        format_and_print_result(&serde_json::to_value(&summary)?, &output_format);
    }

    // Report first, fail afterwards, like the other all-mirrors commands: a scheduled run has to
    // notice a mirror that is missing from the listing.
    if failed > 0 {
        bail!("failed to list the snapshots of {failed} mirror(s)");
    }

    Ok(())
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            snapshot: {
                type: Snapshot,
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
    returns: {
        type: SnapshotRemovalSummary,
    },
 )]
/// Remove a snapshot from a mirror. Its data is only freed by a garbage collection.
async fn remove_snapshot(id: String, snapshot: Snapshot, param: Value) -> Result<(), Error> {
    let output_format = get_output_format(&param);
    let config_path = get_config_path();

    let mirror = mirror::lock_mirror(&config_path, &id)?;
    let info = mirror::remove_snapshot(&mirror, &snapshot)?;

    let cleanup_errors = info.cleanup_errors();
    if output_format == "text" {
        info.print();
    } else {
        let (latest_symlink, latest_symlink_removed) = match info.latest_symlink {
            snapshot_name::LatestSymlinkFixup::Untouched
            | snapshot_name::LatestSymlinkFixup::Failed { .. } => (None, false),
            snapshot_name::LatestSymlinkFixup::Updated { target, .. } => (Some(target), false),
            snapshot_name::LatestSymlinkFixup::Removed { .. } => (None, true),
        };
        let summary = SnapshotRemovalSummary {
            snapshot,
            removed_names: info.removed_names,
            latest_symlink,
            latest_symlink_removed,
            cleanup_errors: cleanup_errors.clone(),
        };
        format_and_print_result(&serde_json::to_value(&summary)?, &output_format);
    }

    // Report first, fail afterwards: the snapshot is gone either way, the caller has to learn
    // what was left behind.
    if !cleanup_errors.is_empty() {
        bail!(
            "removed snapshot {snapshot}, but {} cleanup step(s) failed",
            cleanup_errors.len()
        );
    }

    Ok(())
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
                optional: true,
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
    returns: {
        type: GcSummary,
    },
 )]
/// Run garbage collection on a mirror's pool, or on the pools of all mirrors if no ID is given.
async fn garbage_collect(id: Option<String>, param: Value) -> Result<(), Error> {
    let output_format = get_output_format(&param);
    let text = output_format == "text";
    let config = get_config_path();

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;

    let mut per_mirror = Vec::new();
    let mut error_count = 0u64;
    let (count, size) = if let Some(id) = id {
        let config: MirrorConfig = config.lookup("mirror", &id)?;
        let res = mirror::gc(&config)?;
        per_mirror.push((id, res));
        res
    } else {
        let mut total_count = 0;
        let mut total_size = 0;
        let mut base_dirs = HashSet::new();

        for mirror_config in configured_mirrors(&config)? {
            if base_dirs.insert(pool_dedup_key(&mirror_config.base_dir)) {
                match mirror::gc(&mirror_config) {
                    Ok((count, size)) => {
                        if text {
                            println!(
                                "{}: removed {count} files totalling {}",
                                mirror_config.id,
                                HumanByte::from(size),
                            );
                        }
                        per_mirror.push((mirror_config.id.clone(), (count, size)));
                        total_count += count;
                        total_size += size;
                    }
                    Err(err) => {
                        error_count += 1;
                        eprintln!("{}: failed to run GC - {err}", mirror_config.id);
                    }
                }
            } else if text {
                println!(
                    "{}: base dir '{}' already GCed",
                    mirror_config.id, mirror_config.base_dir
                );
            }
            if text {
                println!();
            }
        }
        if error_count > 0 {
            eprintln!("Encountered {error_count} errors, please check log.");
        }
        (total_count, total_size)
    };

    if text {
        println!(
            "Removed {} files totalling {}",
            count,
            HumanByte::from(size)
        );
    } else {
        let summary = gc_summary(per_mirror, error_count);
        format_and_print_result(&serde_json::to_value(&summary)?, &output_format);
    }

    // Report first, fail afterwards: a scheduled run has to notice a pool it could not collect.
    if error_count > 0 {
        bail!("failed to collect {error_count} pool(s)");
    }

    Ok(())
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            snapshot: {
                type: Snapshot,
            },
            other_snapshot: {
                type: Snapshot,
            },
            packages: {
                type: bool,
                optional: true,
                default: false,
                description: "List differences per binary and source package instead of per stored file.",
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
 )]
/// Print differences between two snapshots.
async fn diff_snapshots(
    id: String,
    snapshot: Snapshot,
    other_snapshot: Snapshot,
    packages: bool,
    param: Value,
) -> Result<(), Error> {
    let output_format = get_output_format(&param);
    let text = output_format == "text";
    let config = get_config_path();

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let config: MirrorConfig = config.lookup("mirror", &id)?;

    if packages {
        let diff = SnapshotPackageDiff {
            binary: mirror::diff_snapshot_packages(&config, &snapshot, &other_snapshot, false)?,
            source: mirror::diff_snapshot_packages(&config, &snapshot, &other_snapshot, true)?,
        };
        if !text {
            format_and_print_result(&serde_json::to_value(&diff)?, &output_format);
            return Ok(());
        }
        for (kind, diff) in [("Binary", &diff.binary), ("Source", &diff.source)] {
            println!(
                "{kind} packages: {} added, {} removed, {} changed",
                diff.added.len(),
                diff.removed.len(),
                diff.changed.len(),
            );
            let versions = |v: &[String]| v.join(", ");
            for delta in &diff.added {
                println!("\t+ {} {}", delta.name, versions(&delta.new_versions));
            }
            for delta in &diff.removed {
                println!("\t- {} {}", delta.name, versions(&delta.old_versions));
            }
            for delta in &diff.changed {
                println!(
                    "\t~ {} {} -> {}",
                    delta.name,
                    versions(&delta.old_versions),
                    versions(&delta.new_versions),
                );
            }
            println!();
        }
        return Ok(());
    }

    let mut diff = mirror::diff_snapshots(&config, &snapshot, &other_snapshot)?;
    let sort = |(path, _): &(PathBuf, u64), (other_path, _): &(PathBuf, u64)| path.cmp(other_path);
    diff.added.paths.sort_unstable_by(sort);
    diff.changed.paths.sort_unstable_by(sort);
    diff.removed.paths.sort_unstable_by(sort);

    if !text {
        let files = |member: &proxmox_offline_mirror::types::DiffMember| -> Vec<SnapshotFileEntry> {
            member
                .paths
                .iter()
                .map(|(path, size)| SnapshotFileEntry {
                    path: path.to_string_lossy().into_owned(),
                    size: *size,
                })
                .collect()
        };
        let changed_files = diff
            .changed
            .paths
            .iter()
            .map(|(path, size_difference)| SnapshotChangedFileEntry {
                path: path.to_string_lossy().into_owned(),
                size_difference: *size_difference,
            })
            .collect();
        let res = SnapshotFileDiff {
            added: files(&diff.added),
            removed: files(&diff.removed),
            changed: changed_files,
        };
        format_and_print_result(&serde_json::to_value(&res)?, &output_format);
        return Ok(());
    }

    println!("{other_snapshot} added {} file(s)", diff.added.paths.len());
    for (path, size) in diff.added.paths {
        println!("\t{path:?}: +{size}b");
    }

    println!(
        "\n{other_snapshot} removed {} file(s)",
        diff.removed.paths.len()
    );
    for (path, size) in diff.removed.paths {
        println!("\t{path:?}: -{size}b");
    }

    println!(
        "\n {} file(s) diff between {snapshot} and {other_snapshot}",
        diff.changed.paths.len()
    );
    for (path, size) in diff.changed.paths {
        println!("\t{path:?}: +-{size}b");
    }

    Ok(())
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            snapshot: {
                type: Snapshot,
            },
            name: {
                schema: SNAPSHOT_NAME_SCHEMA,
            },
        }
    },
 )]
/// Assign a name to a snapshot.
async fn name_snapshot(
    id: String,
    snapshot: Snapshot,
    name: String,
    _param: Value,
) -> Result<(), Error> {
    let config_path = get_config_path();

    let mirror = mirror::lock_mirror(&config_path, &id)?;
    snapshot_name::name_snapshot(&mirror, &snapshot, &name)?;
    println!("Named snapshot '{snapshot}' as '{name}'");

    Ok(())
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            name: {
                schema: SNAPSHOT_NAME_SCHEMA,
            },
        }
    },
 )]
/// Remove a snapshot name (does not remove the snapshot data).
async fn unname_snapshot(id: String, name: String, _param: Value) -> Result<(), Error> {
    let config_path = get_config_path();

    let mirror = mirror::lock_mirror(&config_path, &id)?;
    snapshot_name::unname_snapshot(&mirror, &name)?;
    println!("Removed snapshot name '{name}'");

    Ok(())
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            "keep-options": {
                type: PruneOptions,
                flatten: true,
            },
            "dry-run": {
                type: bool,
                optional: true,
                default: false,
                description: "Only show what would be removed.",
            },
            gc: {
                type: bool,
                optional: true,
                default: false,
                description: "Run garbage collection after pruning.",
            },
            "ignore-names": {
                type: bool,
                optional: true,
                default: false,
                description: "Don't protect named snapshots from pruning.",
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        },
    },
 )]
/// Prune snapshots according to retention options.
async fn prune_snapshots(
    id: String,
    keep_options: PruneOptions,
    dry_run: bool,
    gc: bool,
    ignore_names: bool,
    param: Value,
) -> Result<(), Error> {
    let output_format = get_output_format(&param);
    let config_path = get_config_path();

    let (mirror, _section_config) = open_mirror(&config_path, &id, dry_run)?;
    let info = prune::prune_snapshots(&mirror, &keep_options, gc, ignore_names)?;

    let failures = info.failure_count() + info.cleanup_error_count();
    let gc_failed = info.gc_error.is_some();
    if output_format == "text" {
        info.print();
    } else {
        let mirror = mirror_prune_summary(&id, &info);
        let summary = PruneSummary {
            kept: mirror.kept,
            removed: mirror.removed,
            // Emit the document whenever a collection was attempted, like `prune-all` does, so
            // a failed collection is distinguishable from one that was never requested.
            gc: (gc && !dry_run).then(|| {
                let results = info.gc.map(|res| (id.clone(), res)).into_iter().collect();
                gc_summary(results, u64::from(gc_failed))
            }),
            mirrors: vec![mirror],
            dry_run,
            errors: failures as u64,
        };
        format_and_print_result(&serde_json::to_value(&summary)?, &output_format);
    }

    // Report first, fail afterwards: the snapshots are already removed at this point, so the
    // caller needs to see which ones went and which did not, whatever the exit status says.
    match (failures, gc_failed) {
        (0, false) => Ok(()),
        (0, true) => bail!("garbage collection failed"),
        (n, false) => bail!("{n} error(s) while removing snapshots"),
        (n, true) => bail!("{n} error(s) while removing snapshots, and garbage collection failed"),
    }
}

/// Convert one mirror's prune outcome into its reportable summary.
fn mirror_prune_summary(id: &str, info: &prune::PruneInfo) -> MirrorPruneSummary {
    let snapshots: Vec<PruneEntry> = info
        .actions
        .iter()
        .map(|action| {
            let error = info
                .failures
                .iter()
                .find(|(snapshot, _)| *snapshot == action.snapshot)
                .map(|(_, err)| err.clone());
            let cleanup_errors = info
                .removals
                .iter()
                .find(|(snapshot, _)| *snapshot == action.snapshot)
                .map(|(_, removal)| removal.cleanup_errors())
                .unwrap_or_default();
            PruneEntry {
                snapshot: action.snapshot,
                keep: action.keep.is_some(),
                reason: action.keep.as_ref().map(|reason| reason.to_string()),
                names: info
                    .names
                    .get(&action.snapshot)
                    .cloned()
                    .unwrap_or_default(),
                error,
                cleanup_errors,
            }
        })
        .collect();
    // On a dry run nothing is applied, so report the selection; otherwise report what actually
    // happened, so a partially failed run does not claim snapshots it could not remove.
    let selected = info.remove_count() as u64;
    MirrorPruneSummary {
        id: id.to_string(),
        kept: snapshots.len() as u64 - selected,
        removed: info.removed_count() as u64,
        snapshots,
    }
}

/// Build a [`GcSummary`] from per-mirror garbage collection results and a failure count.
fn gc_summary(per_mirror: Vec<(String, (usize, u64))>, errors: u64) -> GcSummary {
    let removed_files = per_mirror.iter().map(|(_, (count, _))| *count as u64).sum();
    let removed_bytes = per_mirror.iter().map(|(_, (_, size))| *size).sum();
    GcSummary {
        mirrors: per_mirror
            .into_iter()
            .map(|(id, (count, size))| MirrorGcSummary {
                id,
                removed_files: count as u64,
                removed_bytes: size,
            })
            .collect(),
        removed_files,
        removed_bytes,
        errors,
    }
}

#[api(
    input: {
        properties: {
            "keep-options": {
                type: PruneOptions,
                flatten: true,
            },
            "dry-run": {
                type: bool,
                optional: true,
                default: false,
                description: "Only show what would be removed.",
            },
            gc: {
                type: bool,
                optional: true,
                default: false,
                description: "Run garbage collection after pruning.",
            },
            "ignore-names": {
                type: bool,
                optional: true,
                default: false,
                description: "Don't protect named snapshots from pruning.",
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        },
    },
 )]
/// Prune snapshots for all configured mirrors.
async fn prune_all_snapshots(
    keep_options: PruneOptions,
    dry_run: bool,
    gc: bool,
    ignore_names: bool,
    param: Value,
) -> Result<(), Error> {
    let output_format = get_output_format(&param);
    let text = output_format == "text";
    let config_path = get_config_path();

    let (config, _digest) = proxmox_offline_mirror::config::config(&config_path)?;

    // Validate up front: with no keep options every per-mirror call would fail with the same
    // error, producing a pile of identical messages before the final bail.
    if !keep_options.keeps_something() {
        bail!("no prune options specified, refusing to remove all snapshots");
    }

    let mut prune_errors = 0u64;
    let mut gc_errors = 0u64;
    let mut per_mirror = Vec::new();
    // Deduplicate GC by base dir: mirrors commonly share a base directory (and thus a pool),
    // and running GC once per mirror would re-walk the same tree N times.
    let mut gc_targets: HashMap<PathBuf, MirrorConfig> = HashMap::new();
    let mirror_ids: Vec<String> = configured_mirrors(&config)?
        .into_iter()
        .map(|mirror| mirror.id)
        .collect();
    for mirror_id in mirror_ids {
        // Read the entry per mirror, for the same reason as `create-all`: the earlier mirrors
        // of this run can take a long time, and a configuration change made in the meantime
        // has to apply to the ones still to come.
        if text {
            println!("Pruning '{mirror_id}'..");
        }
        let mirror = match open_mirror(&config_path, &mirror_id, dry_run) {
            Ok((mirror, _section_config)) => mirror,
            Err(err) => {
                prune_errors += 1;
                eprintln!("  skipping mirror '{mirror_id}' - {err}");
                continue;
            }
        };
        match prune::prune_snapshots(&mirror, &keep_options, false, ignore_names) {
            Ok(info) => {
                if text {
                    info.print();
                }
                prune_errors += (info.failure_count() + info.cleanup_error_count()) as u64;
                per_mirror.push(mirror_prune_summary(&mirror_id, &info));
            }
            Err(err) => {
                prune_errors += 1;
                eprintln!("  failed to prune '{mirror_id}' - {err}");
            }
        }
        if gc {
            gc_targets
                .entry(pool_dedup_key(&mirror.config().base_dir))
                .or_insert_with(|| mirror.config().clone());
        }
        if text {
            println!();
        }
    }

    // Deduplicated through a map, so collect in id order like the pruning above ran, rather
    // than in whatever order the map hands out this time.
    let mut gc_targets: Vec<MirrorConfig> = gc_targets.into_values().collect();
    gc_targets.sort_unstable_by(|a, b| a.id.cmp(&b.id));

    let mut gc_results = Vec::new();
    if dry_run {
        if text && !gc_targets.is_empty() {
            println!(
                "Dry run: would run garbage collection on {} pool(s).",
                gc_targets.len()
            );
        }
    } else {
        for mirror_config in &gc_targets {
            if text {
                println!(
                    "Running garbage collection on '{}'..",
                    mirror_config.base_dir
                );
            }
            match mirror::gc(mirror_config) {
                Ok((count, bytes)) => {
                    if text {
                        println!("Removed {count} files totalling {}", HumanByte::from(bytes));
                    }
                    gc_results.push((mirror_config.id.clone(), (count, bytes)));
                }
                Err(err) => {
                    gc_errors += 1;
                    eprintln!(
                        "  garbage collection of '{}' failed - {err}",
                        mirror_config.base_dir
                    );
                }
            }
        }
    }

    if !text {
        let summary = PruneSummary {
            kept: per_mirror.iter().map(|m| m.kept).sum(),
            removed: per_mirror.iter().map(|m| m.removed).sum(),
            mirrors: per_mirror,
            dry_run,
            // Emit the document whenever a collection was attempted, so an all-failed run is
            // distinguishable from one where --gc was never passed.
            gc: (gc && !dry_run).then(|| gc_summary(gc_results, gc_errors)),
            errors: prune_errors,
        };
        format_and_print_result(&serde_json::to_value(&summary)?, &output_format);
    }

    let error_count = prune_errors + gc_errors;
    if error_count > 0 {
        bail!("encountered {error_count} error(s) during pruning or garbage collection");
    }

    Ok(())
}

const VERIFY_POOL_MODE_SCHEMA: Schema = StringSchema::new(
    "Use 'full' for checksum verification or 'size' to detect unexpectedly empty files.",
)
.format(&ApiStringFormat::Enum(&[
    EnumEntry::new("full", "Read every pool file and verify its checksum."),
    EnumEntry::new("size", "Check for unexpectedly empty pool files."),
]))
.default("full")
.schema();

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
                optional: true,
            },
            mode: {
                schema: VERIFY_POOL_MODE_SCHEMA,
                optional: true,
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
    returns: {
        type: VerifySummary,
    },
 )]
/// Check pool integrity without repairing files.
async fn verify_pool(id: Option<String>, mode: Option<String>, param: Value) -> Result<(), Error> {
    let output_format = get_output_format(&param);
    let text = output_format == "text";
    // the schema restricts the input to the enumerated mode names, this cannot fail
    let mode = mode.as_deref().unwrap_or("full").parse::<VerifyMode>()?;

    let config = get_config_path();

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;

    let mirrors: Vec<MirrorConfig> = if let Some(id) = id {
        vec![config.lookup("mirror", &id)?]
    } else {
        configured_mirrors(&config)?
    };

    let mut verified_dirs = HashSet::new();
    let mut pools = Vec::new();
    let mut total_verified = 0usize;
    let mut total_errors = 0usize;
    let mut pool_errors = 0usize;
    let mut total_bytes = 0u64;

    for mirror_config in &mirrors {
        if !verified_dirs.insert(pool_dedup_key(&mirror_config.base_dir)) {
            if text {
                println!(
                    "{}: pool in '{}' already verified",
                    mirror_config.id, mirror_config.base_dir
                );
            }
            continue;
        }

        if text {
            println!(
                "Verifying pool at '{}' (via mirror '{}')..",
                mirror_config.base_dir, mirror_config.id,
            );
        }
        match mirror::verify(mirror_config, mode) {
            Ok((verified, errors, bytes)) => {
                total_verified += verified;
                total_errors += errors;
                total_bytes += bytes;
                pools.push(PoolVerifySummary {
                    id: mirror_config.id.clone(),
                    base_dir: mirror_config.base_dir.clone(),
                    verified: verified as u64,
                    failed: errors as u64,
                    bytes,
                });
                if text {
                    println!(
                        "  {verified} verified, {errors} failed ({})",
                        HumanByte::from(bytes),
                    );
                }
            }
            Err(err) => {
                eprintln!(
                    "  failed to verify pool at '{}' - {err}",
                    mirror_config.base_dir,
                );
                pool_errors += 1;
            }
        }
        if text {
            println!();
        }
    }

    if text {
        println!(
            "Total: {total_verified} verified, {total_errors} failed ({})",
            HumanByte::from(total_bytes),
        );
        if pool_errors > 0 {
            println!("{pool_errors} pool(s) could not be verified");
        }
    } else {
        let summary = VerifySummary {
            pools,
            verified: total_verified as u64,
            failed: total_errors as u64,
            bytes: total_bytes,
            errors: pool_errors as u64,
        };
        format_and_print_result(&serde_json::to_value(&summary)?, &output_format);
    }

    match (total_errors, pool_errors) {
        (0, 0) => {}
        (files, 0) => bail!("{files} file(s) failed verification"),
        (0, pools) => bail!("{pools} pool(s) could not be verified"),
        (files, pools) => {
            bail!("{files} file(s) failed verification, {pools} pool(s) could not be verified")
        }
    }

    Ok(())
}

pub fn mirror_commands() -> CommandLineInterface {
    let snapshot_cmds = CliCommandMap::new()
        .insert(
            "create",
            CliCommand::new(&API_METHOD_CREATE_SNAPSHOT).arg_param(&["id"]),
        )
        .insert("create-all", CliCommand::new(&API_METHOD_CREATE_SNAPSHOTS))
        .insert(
            "list",
            CliCommand::new(&API_METHOD_LIST_SNAPSHOTS).arg_param(&["id"]),
        )
        .insert(
            "remove",
            CliCommand::new(&API_METHOD_REMOVE_SNAPSHOT).arg_param(&["id", "snapshot"]),
        )
        .insert(
            "diff",
            CliCommand::new(&API_METHOD_DIFF_SNAPSHOTS).arg_param(&[
                "id",
                "snapshot",
                "other_snapshot",
            ]),
        )
        .insert(
            "name",
            CliCommand::new(&API_METHOD_NAME_SNAPSHOT).arg_param(&["id", "snapshot", "name"]),
        )
        .insert(
            "unname",
            CliCommand::new(&API_METHOD_UNNAME_SNAPSHOT).arg_param(&["id", "name"]),
        )
        .insert(
            "prune",
            CliCommand::new(&API_METHOD_PRUNE_SNAPSHOTS).arg_param(&["id"]),
        )
        .insert(
            "prune-all",
            CliCommand::new(&API_METHOD_PRUNE_ALL_SNAPSHOTS),
        );

    let cmd_def = CliCommandMap::new()
        .insert("snapshot", snapshot_cmds)
        .insert(
            "gc",
            CliCommand::new(&API_METHOD_GARBAGE_COLLECT).arg_param(&["id"]),
        )
        .insert(
            "verify",
            CliCommand::new(&API_METHOD_VERIFY_POOL).arg_param(&["id"]),
        );

    cmd_def.into()
}
