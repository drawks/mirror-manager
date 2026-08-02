//! Decides which snapshots a `mirror snapshot prune` run keeps, following the same bucket-based
//! approach as Proxmox Backup Server, and applies that decision by removing the rest.

use std::collections::{HashMap, HashSet};

use anyhow::{Error, bail};

use proxmox_human_byte::HumanByte;

use crate::mirror::{MirrorAccess, SnapshotRemovalInfo, gc, list_snapshots, remove_snapshot};
use crate::snapshot_name::{latest_symlink_snapshot, list_snapshot_names};
use crate::types::{PruneOptions, Snapshot};

/// Why a snapshot is being kept during pruning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepReason {
    Named,
    LatestSymlink,
    KeepLast,
    KeepHourly,
    KeepDaily,
    KeepWeekly,
    KeepMonthly,
    KeepYearly,
}

impl std::fmt::Display for KeepReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeepReason::Named => write!(f, "named"),
            KeepReason::LatestSymlink => write!(f, "latest-symlink"),
            KeepReason::KeepLast => write!(f, "keep-last"),
            KeepReason::KeepHourly => write!(f, "keep-hourly"),
            KeepReason::KeepDaily => write!(f, "keep-daily"),
            KeepReason::KeepWeekly => write!(f, "keep-weekly"),
            KeepReason::KeepMonthly => write!(f, "keep-monthly"),
            KeepReason::KeepYearly => write!(f, "keep-yearly"),
        }
    }
}

/// Result of prune computation for a single snapshot.
#[derive(Debug)]
pub struct PruneAction {
    pub snapshot: Snapshot,
    pub keep: Option<KeepReason>,
}

/// Compute which snapshots to keep or remove based on retention options.
///
/// Snapshots must be sorted oldest-first (as returned by `list_snapshots`).
/// Named snapshots (those with symlink names) are protected unless `ignore_names` is set.
///
/// Returns a list of `PruneAction` for every input snapshot, newest-first.
pub fn compute_prune_actions(
    snapshots: &[Snapshot],
    named: &HashSet<Snapshot>,
    options: &PruneOptions,
    ignore_names: bool,
) -> Result<Vec<PruneAction>, Error> {
    if !options.keeps_something() {
        bail!("no prune options specified, refusing to remove all snapshots");
    }

    // Internal marks mirroring PBS' `PruneMark` (pbs-datastore/src/prune.rs). A snapshot rejected
    // as a bucket duplicate by a finer rule is marked `Remove` so a coarser rule whose buckets are
    // not nested in the finer one (weekly vs monthly/yearly) cannot resurrect it. `None` means
    // undecided and maps to removal only if no rule ever keeps it.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        Protected,
        Keep(KeepReason),
        Remove,
    }

    let mut marks: Vec<Option<Mark>> = vec![None; snapshots.len()];

    // Protect named snapshots first. They stay transparent to bucket accounting (matching PBS):
    // excluded from the already-covered set below and skipped without filling their bucket, so a
    // non-named sibling in the same bucket can still be kept.
    if !ignore_names {
        for (mark, snapshot) in marks.iter_mut().zip(snapshots) {
            if named.contains(snapshot) {
                *mark = Some(Mark::Protected);
            }
        }
    }

    // keep-last has one bucket per snapshot, so it only ever keeps the newest `count` undecided
    // snapshots and never produces `Remove` duplicates.
    let mark_by_counter = |marks: &mut [Option<Mark>], count: usize, reason: KeepReason| {
        let mut kept = 0;
        for mark in marks.iter_mut().rev() {
            if kept >= count {
                break;
            }
            if mark.is_none() {
                *mark = Some(Mark::Keep(reason));
                kept += 1;
            }
        }
    };

    // Bucket the UTC snapshot timestamps via `strftime_utc`, using the same format strings PBS
    // uses. UTC keeps bucket boundaries deterministic across host timezone changes. Two passes
    // mirror PBS' `mark_selections`: first collect every bucket already covered by an earlier
    // keep rule, then walk newest-first keeping the newest undecided snapshot of each
    // not-yet-covered bucket up to `count`. Pre-collecting is what makes coverage independent of
    // walk order, so a bucket the (non-nested) weekly rule already kept does not get a distinct
    // month/year slot spent on a different snapshot of the same period.
    let mark_by_bucket = |marks: &mut [Option<Mark>],
                          count: usize,
                          reason: KeepReason,
                          fmt: &str|
     -> Result<(), Error> {
        let mut already_covered: HashSet<String> = HashSet::new();
        for (mark, snapshot) in marks.iter().zip(snapshots) {
            if let Some(Mark::Keep(_)) = mark {
                already_covered.insert(proxmox_time::strftime_utc(fmt, snapshot.epoch())?);
            }
        }

        let mut kept_buckets: HashSet<String> = HashSet::new();
        for (mark, snapshot) in marks.iter_mut().zip(snapshots).rev() {
            if mark.is_some() {
                continue;
            }
            let bucket = proxmox_time::strftime_utc(fmt, snapshot.epoch())?;
            if already_covered.contains(&bucket) {
                continue;
            }
            if kept_buckets.contains(&bucket) {
                *mark = Some(Mark::Remove);
                continue;
            }
            if kept_buckets.len() >= count {
                break;
            }
            kept_buckets.insert(bucket);
            *mark = Some(Mark::Keep(reason));
        }
        Ok(())
    };

    if let Some(n) = options.keep_last {
        mark_by_counter(&mut marks, n, KeepReason::KeepLast);
    }
    if let Some(n) = options.keep_hourly {
        mark_by_bucket(&mut marks, n, KeepReason::KeepHourly, "%Y/%j/%H")?;
    }
    if let Some(n) = options.keep_daily {
        mark_by_bucket(&mut marks, n, KeepReason::KeepDaily, "%Y/%j")?;
    }
    if let Some(n) = options.keep_weekly {
        mark_by_bucket(&mut marks, n, KeepReason::KeepWeekly, "%G/%V")?;
    }
    if let Some(n) = options.keep_monthly {
        mark_by_bucket(&mut marks, n, KeepReason::KeepMonthly, "%Y/%m")?;
    }
    if let Some(n) = options.keep_yearly {
        mark_by_bucket(&mut marks, n, KeepReason::KeepYearly, "%Y")?;
    }

    // Map internal marks to actions, newest-first for display. Both `Remove` and undecided prune.
    let actions = snapshots
        .iter()
        .zip(marks)
        .rev()
        .map(|(snapshot, mark)| PruneAction {
            snapshot: *snapshot,
            keep: match mark {
                Some(Mark::Protected) => Some(KeepReason::Named),
                Some(Mark::Keep(reason)) => Some(reason),
                Some(Mark::Remove) | None => None,
            },
        })
        .collect();

    Ok(actions)
}

/// Outcome of a prune run, for callers reporting to the user.
pub struct PruneInfo {
    /// Per-snapshot decisions, newest-first.
    pub actions: Vec<PruneAction>,
    /// Names pinned to a snapshot, sorted, for the snapshots in `actions`.
    pub names: HashMap<Snapshot, Vec<String>>,
    /// Details of each snapshot whose directory was removed, empty on a dry run. A removal can
    /// still carry cleanup errors, for a symlink that could not be adjusted afterwards.
    pub removals: Vec<(Snapshot, SnapshotRemovalInfo)>,
    /// Snapshots whose removal failed, with the reason. Their directory is still there.
    pub failures: Vec<(Snapshot, String)>,
    /// Whether a garbage collection was requested.
    pub gc_requested: bool,
    /// Removed pool files and freed bytes, if a garbage collection actually ran.
    pub gc: Option<(usize, u64)>,
    /// Why the requested garbage collection failed, if it did.
    pub gc_error: Option<String>,
    /// Whether this was a dry run, so nothing in `actions` was applied.
    pub dry_run: bool,
}

impl PruneInfo {
    /// Number of snapshots selected for removal, whether that removal then succeeded or not.
    pub fn remove_count(&self) -> usize {
        self.actions.iter().filter(|a| a.keep.is_none()).count()
    }

    /// Number of snapshots that are actually gone, or would be on a dry run.
    pub fn removed_count(&self) -> usize {
        if self.dry_run {
            self.remove_count()
        } else {
            self.removals.len()
        }
    }

    /// Number of snapshots that were selected for removal but could not be removed.
    pub fn failure_count(&self) -> usize {
        self.failures.len()
    }

    /// Number of cleanup steps that failed after a snapshot was already removed.
    pub fn cleanup_error_count(&self) -> usize {
        self.removals
            .iter()
            .map(|(_, info)| info.cleanup_errors().len())
            .sum()
    }

    /// Report the outcome in the interactive text format.
    pub fn print(&self) {
        if self.actions.is_empty() {
            println!("No snapshots to prune.");
        }
        for action in &self.actions {
            let suffix = match self.names.get(&action.snapshot) {
                Some(names) => format!(" ({})", names.join(", ")),
                None => String::new(),
            };
            match &action.keep {
                Some(reason) => println!("keep:   {}{suffix} ({reason})", action.snapshot),
                None => println!("remove: {}{suffix}", action.snapshot),
            }
        }

        let remove_count = self.remove_count();
        if self.dry_run {
            if !self.actions.is_empty() {
                if self.gc_requested {
                    println!(
                        "\nDry run: would remove {remove_count} snapshot(s) and run garbage collection."
                    );
                } else {
                    println!("\nDry run: would remove {remove_count} snapshot(s).");
                }
            }
            return;
        }

        if !self.actions.is_empty() {
            if remove_count == 0 {
                println!("\nNothing to prune.");
            } else {
                println!(
                    "\nRemoved {} of {remove_count} selected snapshot(s)",
                    self.removals.len()
                );
                for (_snapshot, info) in &self.removals {
                    info.print();
                }
                for (snapshot, err) in &self.failures {
                    eprintln!("Failed to remove {snapshot} - {err}");
                }
            }
        }

        if let Some((count, bytes)) = self.gc {
            println!(
                "\nGarbage collection removed {count} files totalling {}",
                HumanByte::from(bytes)
            );
        }
        if let Some(err) = &self.gc_error {
            eprintln!("\nGarbage collection failed - {err}");
        }
    }
}

/// Prune snapshots according to retention options.
///
/// Reports what it decided and did rather than printing, so callers can render the outcome as
/// text or as a structured document. On a dry run nothing is removed and `removals` stays empty.
///
/// A real run needs the lifecycle lock for the whole run, not one per removal: both the snapshot
/// list and the name listing feed `compute_prune_actions`, so a removal finishing in between
/// would leave the run deciding over a snapshot that no longer exists, and with `--keep-last 1`
/// it would keep the one that just went and remove the last survivor. A dry run changes nothing
/// and stays lock-free, so it still works while a creation runs.
pub fn prune_snapshots(
    mirror: &MirrorAccess,
    options: &PruneOptions,
    run_gc: bool,
    ignore_names: bool,
) -> Result<PruneInfo, Error> {
    // Validate options up front so behavior is consistent regardless of whether the mirror
    // currently has any snapshots.
    if !options.keeps_something() {
        bail!("no prune options specified, refusing to remove all snapshots");
    }

    let dry_run = mirror.is_dry_run();
    let config = mirror.config();
    let snapshots = list_snapshots(config)?;

    let mut info = PruneInfo {
        actions: Vec::new(),
        names: HashMap::new(),
        removals: Vec::new(),
        failures: Vec::new(),
        gc_requested: run_gc,
        gc: None,
        gc_error: None,
        dry_run,
    };

    if !snapshots.is_empty() {
        // Propagate errors here: silently treating a read failure as "no names" would drop the
        // protection that named snapshots are supposed to provide and delete data the user
        // marked to keep.
        let named_map = list_snapshot_names(config)?;
        let named_set: HashSet<Snapshot> = named_map.values().copied().collect();
        for (name, snap) in &named_map {
            info.names.entry(*snap).or_default().push(name.clone());
        }
        for names in info.names.values_mut() {
            names.sort_unstable();
        }

        info.actions = compute_prune_actions(&snapshots, &named_set, options, ignore_names)?;

        // Never remove what the latest symlink serves. That is the newest snapshot, which every
        // keep option keeps anyway, unless a creation skipped the symlink update: then removing it
        // would move the stable path back to an older snapshot, or remove it if there is none.
        // Read errors propagate for the same reason as with the names above.
        if let Some(name) = config.get_latest_symlink_name()
            && let Some(latest) = latest_symlink_snapshot(config, name)?
            && let Some(action) = info
                .actions
                .iter_mut()
                .find(|action| action.snapshot == latest && action.keep.is_none())
        {
            action.keep = Some(KeepReason::LatestSymlink);
        }

        if let MirrorAccess::Locked(locked) = mirror {
            // Record a failed removal and carry on rather than propagating: bailing here would
            // discard the whole report, leaving the caller unable to say which snapshots were
            // already gone. The failure count is reported back and turns into an error at the
            // end of the run.
            for action in &info.actions {
                if action.keep.is_none() {
                    match remove_snapshot(locked, &action.snapshot) {
                        Ok(removal) => info.removals.push((action.snapshot, removal)),
                        Err(err) => info.failures.push((action.snapshot, err.to_string())),
                    }
                }
            }
        }
    }

    // Run GC also when nothing was pruned, a scheduled prune with --gc should still collect
    // garbage left behind by earlier interrupted or failed runs. A dry run stays read-only,
    // including for a mirror without any snapshots.
    // Record a failed collection instead of propagating it, for the same reason as above: the
    // snapshots are already gone at this point, so bailing would leave the caller with no way
    // to report what the run did before it ran into trouble.
    if run_gc && !dry_run {
        match gc(config) {
            Ok(result) => info.gc = Some(result),
            Err(err) => info.gc_error = Some(err.to_string()),
        }
    }

    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn snap(s: &str) -> Snapshot {
        Snapshot::from_str(s).unwrap()
    }

    fn snaps(timestamps: &[&str]) -> Vec<Snapshot> {
        timestamps.iter().map(|s| snap(s)).collect()
    }

    fn kept(actions: &[PruneAction]) -> Vec<(&Snapshot, &KeepReason)> {
        actions
            .iter()
            .filter_map(|a| a.keep.as_ref().map(|r| (&a.snapshot, r)))
            .collect()
    }

    fn removed(actions: &[PruneAction]) -> Vec<&Snapshot> {
        actions
            .iter()
            .filter(|a| a.keep.is_none())
            .map(|a| &a.snapshot)
            .collect()
    }

    #[test]
    fn test_prune_no_options_fails() {
        let snapshots = snaps(&["2025-01-01T00:00:00Z"]);
        let named = HashSet::new();
        let options = PruneOptions::default();
        assert!(compute_prune_actions(&snapshots, &named, &options, false).is_err());
    }

    #[test]
    fn test_prune_explicit_zero_keep_last() {
        // An explicit `--keep-last 0` is a valid (if drastic) decision: it means "keep
        // nothing". This must go through the regular pruning path and remove all snapshots,
        // not bail with the "no prune options" guard.
        let snapshots = snaps(&["2025-01-01T00:00:00Z", "2025-01-02T00:00:00Z"]);
        let named = HashSet::new();
        let options = PruneOptions {
            keep_last: Some(0),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &named, &options, false).unwrap();
        assert_eq!(removed(&actions).len(), 2);
    }

    #[test]
    fn test_prune_keep_last() {
        let snapshots = snaps(&[
            "2025-01-01T00:00:00Z",
            "2025-01-02T00:00:00Z",
            "2025-01-03T00:00:00Z",
            "2025-01-04T00:00:00Z",
            "2025-01-05T00:00:00Z",
        ]);
        let named = HashSet::new();
        let options = PruneOptions {
            keep_last: Some(2),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &named, &options, false).unwrap();

        assert_eq!(removed(&actions).len(), 3);
        let k = kept(&actions);
        assert_eq!(k.len(), 2);
        assert_eq!(*k[0].0, snap("2025-01-05T00:00:00Z"));
        assert_eq!(*k[1].0, snap("2025-01-04T00:00:00Z"));

        // When limit exceeds snapshot count, keep all.
        let options = PruneOptions {
            keep_last: Some(10),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &named, &options, false).unwrap();
        assert_eq!(kept(&actions).len(), 5);
        assert_eq!(removed(&actions).len(), 0);
    }

    #[test]
    fn test_prune_keep_daily() {
        // 3 snapshots on day 1, 2 on day 2, 1 on day 3
        let snapshots = snaps(&[
            "2025-01-01T08:00:00Z",
            "2025-01-01T12:00:00Z",
            "2025-01-01T18:00:00Z",
            "2025-01-02T10:00:00Z",
            "2025-01-02T14:00:00Z",
            "2025-01-03T09:00:00Z",
        ]);
        let named = HashSet::new();
        let options = PruneOptions {
            keep_daily: Some(2),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &named, &options, false).unwrap();

        // Keep newest from day 3 and day 2 (2 daily buckets)
        let k = kept(&actions);
        assert_eq!(k.len(), 2);
        assert_eq!(*k[0].0, snap("2025-01-03T09:00:00Z"));
        assert_eq!(*k[1].0, snap("2025-01-02T14:00:00Z"));
        assert_eq!(removed(&actions).len(), 4);
    }

    #[test]
    fn test_prune_named_protected() {
        let snapshots = snaps(&[
            "2025-01-01T00:00:00Z",
            "2025-01-02T00:00:00Z",
            "2025-01-03T00:00:00Z",
        ]);
        let mut named = HashSet::new();
        named.insert(snap("2025-01-01T00:00:00Z"));

        let options = PruneOptions {
            keep_last: Some(1),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &named, &options, false).unwrap();

        // Oldest is named -> protected, newest is keep-last, middle is removed
        let k = kept(&actions);
        assert_eq!(k.len(), 2);
        assert!(
            k.iter()
                .any(|(s, r)| **s == snap("2025-01-01T00:00:00Z") && **r == KeepReason::Named)
        );
        assert!(
            k.iter()
                .any(|(s, r)| **s == snap("2025-01-03T00:00:00Z") && **r == KeepReason::KeepLast)
        );
        assert_eq!(removed(&actions).len(), 1);
        assert_eq!(*removed(&actions)[0], snap("2025-01-02T00:00:00Z"));
    }

    #[test]
    fn test_prune_named_does_not_consume_bucket() {
        // Two snapshots on the same UTC day, the newer one named. keep-daily=1 must still keep
        // the older sibling: a named/protected snapshot is transparent to bucket accounting
        // (matching PBS), so it neither fills nor blocks its bucket.
        let snapshots = snaps(&["2025-01-01T08:00:00Z", "2025-01-01T20:00:00Z"]);
        let mut named = HashSet::new();
        named.insert(snap("2025-01-01T20:00:00Z"));

        let options = PruneOptions {
            keep_daily: Some(1),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &named, &options, false).unwrap();

        let k = kept(&actions);
        assert_eq!(k.len(), 2);
        assert!(
            k.iter()
                .any(|(s, r)| **s == snap("2025-01-01T20:00:00Z") && **r == KeepReason::Named)
        );
        assert!(
            k.iter()
                .any(|(s, r)| **s == snap("2025-01-01T08:00:00Z") && **r == KeepReason::KeepDaily)
        );
        assert_eq!(removed(&actions).len(), 0);
    }

    #[test]
    fn test_prune_ignore_names() {
        let snapshots = snaps(&["2025-01-01T00:00:00Z", "2025-01-02T00:00:00Z"]);
        let mut named = HashSet::new();
        named.insert(snap("2025-01-01T00:00:00Z"));

        let options = PruneOptions {
            keep_last: Some(1),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &named, &options, true).unwrap();

        // With ignore_names, the named snapshot is not protected
        assert_eq!(kept(&actions).len(), 1);
        assert_eq!(*kept(&actions)[0].0, snap("2025-01-02T00:00:00Z"));
        assert_eq!(removed(&actions).len(), 1);
    }

    #[test]
    fn test_prune_rules_additive() {
        // Rules are independent: a snapshot kept by keep-last must not consume
        // keep-daily quota, so keep-daily=1 still picks its own snapshot.
        let snapshots = snaps(&[
            "2025-01-01T10:00:00Z",
            "2025-01-02T10:00:00Z",
            "2025-01-03T10:00:00Z",
        ]);
        let named = HashSet::new();
        let options = PruneOptions {
            keep_last: Some(1),
            keep_daily: Some(1),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &named, &options, false).unwrap();

        // keep-last=1 -> 01-03, keep-daily=1 -> 01-02 (next unseen day)
        let k = kept(&actions);
        assert_eq!(k.len(), 2);
        assert!(
            k.iter()
                .any(|(s, r)| **s == snap("2025-01-03T10:00:00Z") && **r == KeepReason::KeepLast)
        );
        assert!(
            k.iter()
                .any(|(s, r)| **s == snap("2025-01-02T10:00:00Z") && **r == KeepReason::KeepDaily)
        );
        assert_eq!(removed(&actions).len(), 1);
    }

    #[test]
    fn test_prune_empty_snapshots() {
        let snapshots: Vec<Snapshot> = vec![];
        let named = HashSet::new();
        let options = PruneOptions {
            keep_last: Some(1),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &named, &options, false).unwrap();
        assert!(actions.is_empty());
    }

    #[test]
    fn test_prune_keep_hourly() {
        // three snapshots in hour 10, two in hour 11, one in hour 12 (same day)
        let snapshots = snaps(&[
            "2025-06-01T10:15:00Z",
            "2025-06-01T10:45:00Z",
            "2025-06-01T11:05:00Z",
            "2025-06-01T11:55:00Z",
            "2025-06-01T12:30:00Z",
        ]);
        let options = PruneOptions {
            keep_hourly: Some(2),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &HashSet::new(), &options, false).unwrap();
        let k = kept(&actions);
        assert_eq!(k.len(), 2);
        assert_eq!(*k[0].0, snap("2025-06-01T12:30:00Z"));
        assert_eq!(*k[1].0, snap("2025-06-01T11:55:00Z"));
        assert_eq!(removed(&actions).len(), 3);
    }

    #[test]
    fn test_prune_keep_weekly_iso_year_boundary() {
        // 2025-12-29 and 2026-01-01 fall in the same ISO week (2026-W01) but different calendar
        // years. The bucket format is %G/%V (ISO week-year), so they share a bucket; a naive
        // %Y/%V would split them into two weeks. keep-weekly=2 must therefore keep only the newer.
        let snapshots = snaps(&["2025-12-29T00:00:00Z", "2026-01-01T00:00:00Z"]);
        let options = PruneOptions {
            keep_weekly: Some(2),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &HashSet::new(), &options, false).unwrap();
        let k = kept(&actions);
        assert_eq!(k.len(), 1, "both snapshots are in ISO week 2026-W01");
        assert_eq!(*k[0].0, snap("2026-01-01T00:00:00Z"));
        assert_eq!(removed(&actions).len(), 1);
        assert_eq!(*removed(&actions)[0], snap("2025-12-29T00:00:00Z"));
    }

    #[test]
    fn test_prune_keep_monthly() {
        let snapshots = snaps(&[
            "2025-01-15T00:00:00Z",
            "2025-01-20T00:00:00Z",
            "2025-02-10T00:00:00Z",
            "2025-03-05T00:00:00Z",
        ]);
        let options = PruneOptions {
            keep_monthly: Some(2),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &HashSet::new(), &options, false).unwrap();
        let k = kept(&actions);
        assert_eq!(k.len(), 2);
        assert_eq!(*k[0].0, snap("2025-03-05T00:00:00Z"));
        assert_eq!(*k[1].0, snap("2025-02-10T00:00:00Z"));
        assert_eq!(removed(&actions).len(), 2);
    }

    #[test]
    fn test_prune_keep_yearly() {
        let snapshots = snaps(&[
            "2023-06-01T00:00:00Z",
            "2024-03-01T00:00:00Z",
            "2024-09-01T00:00:00Z",
            "2025-01-01T00:00:00Z",
        ]);
        let options = PruneOptions {
            keep_yearly: Some(2),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &HashSet::new(), &options, false).unwrap();
        let k = kept(&actions);
        assert_eq!(k.len(), 2);
        assert_eq!(*k[0].0, snap("2025-01-01T00:00:00Z"));
        assert_eq!(*k[1].0, snap("2024-09-01T00:00:00Z"));
        assert_eq!(removed(&actions).len(), 2);
    }

    #[test]
    fn test_prune_keep_last_blocks_bucket() {
        // Two snapshots on the same day. keep-last=1 keeps the newer; keep-daily=1 must NOT also
        // keep the older, because the kept newer one already occupies that day's bucket. Unlike a
        // named snapshot (which is transparent to buckets), an earlier rule's keep does block.
        let snapshots = snaps(&["2025-06-01T08:00:00Z", "2025-06-01T20:00:00Z"]);
        let options = PruneOptions {
            keep_last: Some(1),
            keep_daily: Some(1),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &HashSet::new(), &options, false).unwrap();
        let k = kept(&actions);
        assert_eq!(k.len(), 1);
        assert_eq!(*k[0].0, snap("2025-06-01T20:00:00Z"));
        assert_eq!(removed(&actions).len(), 1);
        assert_eq!(*removed(&actions)[0], snap("2025-06-01T08:00:00Z"));
    }

    #[test]
    fn test_prune_weekly_does_not_steal_monthly_slot() {
        // Weekly buckets are not nested in months, so a month an earlier keep-weekly rule already
        // covers must not consume a coarser keep-monthly slot (PBS parity). Weekly keeps 04-01
        // (W14) and 03-24 (W13); March is thus covered, so keep-monthly=1 must spend its slot on
        // the older, still-uncovered February rather than on the remaining March snapshot.
        let snapshots = snaps(&[
            "2025-02-15T00:00:00Z", // Feb, ISO 2025-W07
            "2025-03-24T00:00:00Z", // Mar, ISO 2025-W13
            "2025-03-31T00:00:00Z", // Mar, ISO 2025-W14
            "2025-04-01T00:00:00Z", // Apr, ISO 2025-W14
        ]);
        let options = PruneOptions {
            keep_weekly: Some(2),
            keep_monthly: Some(1),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &HashSet::new(), &options, false).unwrap();

        assert!(
            kept(&actions)
                .iter()
                .any(|(s, r)| **s == snap("2025-02-15T00:00:00Z")
                    && **r == KeepReason::KeepMonthly)
        );
        assert_eq!(removed(&actions), vec![&snap("2025-03-31T00:00:00Z")]);
    }

    #[test]
    fn test_prune_weekly_loser_not_resurrected_by_monthly() {
        // A snapshot dropped as a weekly bucket duplicate must not be resurrected by a coarser,
        // non-nested rule: 03-31 loses week W14 to 04-01, so keep-monthly=1 skips it and keeps the
        // older, uncovered February instead (PBS parity - relies on the `Remove` mark).
        let snapshots = snaps(&[
            "2025-02-15T00:00:00Z", // Feb, ISO 2025-W07
            "2025-03-31T00:00:00Z", // Mar, ISO 2025-W14
            "2025-04-01T00:00:00Z", // Apr, ISO 2025-W14
        ]);
        let options = PruneOptions {
            keep_weekly: Some(1),
            keep_monthly: Some(1),
            ..Default::default()
        };
        let actions = compute_prune_actions(&snapshots, &HashSet::new(), &options, false).unwrap();

        let k = kept(&actions);
        assert!(
            k.iter()
                .any(|(s, r)| **s == snap("2025-04-01T00:00:00Z") && **r == KeepReason::KeepWeekly)
        );
        assert!(
            k.iter()
                .any(|(s, r)| **s == snap("2025-02-15T00:00:00Z")
                    && **r == KeepReason::KeepMonthly)
        );
        assert_eq!(removed(&actions), vec![&snap("2025-03-31T00:00:00Z")]);
    }
}
