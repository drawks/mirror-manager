use std::fmt::Display;
use std::path::PathBuf;
use std::str::FromStr;

use anyhow::{Error, bail};
use serde::{Deserialize, Serialize};

use proxmox_schema::{
    ApiStringFormat, ApiType, ArraySchema, IntegerSchema, Schema, StringSchema, Updater, api,
    const_regex,
};
use proxmox_serde::{forward_deserialize_to_from_str, forward_serialize_to_display};
use proxmox_time::{epoch_i64, epoch_to_rfc3339_utc, parse_rfc3339};

/// Verification mode for cached pool files.
#[api(type: String)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Updater)]
pub enum VerifyMode {
    /// No verification of existing files.
    None,
    /// Check file size only (cheap).
    Size,
    /// Full checksum verification (IO-intensive).
    Full,
}

impl VerifyMode {
    pub fn needs_full_verify(&self) -> bool {
        matches!(self, VerifyMode::Full)
    }
}

impl Display for VerifyMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyMode::None => f.write_str("none"),
            VerifyMode::Size => f.write_str("size"),
            VerifyMode::Full => f.write_str("full"),
        }
    }
}

impl FromStr for VerifyMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // accept every spelling the boolean schema parser did for the legacy `verify` option,
        // existing configs must keep parsing
        match s.to_ascii_lowercase().as_str() {
            "none" | "false" | "no" | "off" | "0" => Ok(VerifyMode::None),
            "size" => Ok(VerifyMode::Size),
            "full" | "true" | "yes" | "on" | "1" => Ok(VerifyMode::Full),
            _ => bail!("unknown verify mode '{s}' (expected none, size, or full)"),
        }
    }
}

forward_serialize_to_display!(VerifyMode);
forward_deserialize_to_from_str!(VerifyMode);

#[rustfmt::skip]
#[macro_export]
// copied from PBS
macro_rules! PROXMOX_SAFE_ID_REGEX_STR { () => { r"(?:[A-Za-z0-9_][A-Za-z0-9._\-]*)" }; }

const_regex! {
    // copied from PBS
    pub(crate) PROXMOX_SAFE_ID_REGEX = concat!(r"^", PROXMOX_SAFE_ID_REGEX_STR!(), r"$");

}
pub const PROXMOX_SAFE_ID_FORMAT: ApiStringFormat =
    ApiStringFormat::Pattern(&PROXMOX_SAFE_ID_REGEX);

/// Schema for config IDs
pub const MIRROR_ID_SCHEMA: Schema = StringSchema::new("Mirror name.")
    .format(&PROXMOX_SAFE_ID_FORMAT)
    .min_length(3)
    .max_length(32)
    .schema();

/// Schema for config IDs
pub const MEDIA_ID_SCHEMA: Schema = StringSchema::new("Medium name.")
    .format(&PROXMOX_SAFE_ID_FORMAT)
    .min_length(3)
    .max_length(32)
    .schema();

/// Default name for the latest-snapshot symlink.
pub const DEFAULT_LATEST_SYMLINK_NAME: &str = "last";

/// Schema for the latest-snapshot symlink name, so an invalid name is rejected before it is
/// stored in the configuration.
pub const LATEST_SYMLINK_NAME_SCHEMA: Schema =
    StringSchema::new("Name of the latest-snapshot symlink.")
        .format(&PROXMOX_SAFE_ID_FORMAT)
        .min_length(2)
        .max_length(64)
        .default(DEFAULT_LATEST_SYMLINK_NAME)
        .schema();

// Keys are matched loosely and treated opaquely: only the leading product tag is inspected (by
// SubscriptionKey::product), while the trailing '.*' covers the rest, including the optional
// '-arm-' architecture marker of arm64 keys. This keeps the mirror architecture-agnostic; do not
// tighten it into a per-architecture format, that would silently stop accepting arm64 keys.
#[rustfmt::skip]
#[macro_export]
macro_rules! PROXMOX_SUBSCRIPTION_KEY_REGEX_STR { () => { r"(?:pom-|pve\d+[a-z]-|pbs[a-z]-|pmg[a-z]-).*" }; }

const_regex! {
    PROXMOX_SUBSCRIPTION_KEY_REGEX = concat!(r"^", PROXMOX_SUBSCRIPTION_KEY_REGEX_STR!(), r"$");
}
pub const PROXMOX_SUBSCRIPTION_KEY_FORMAT: ApiStringFormat =
    ApiStringFormat::Pattern(&PROXMOX_SUBSCRIPTION_KEY_REGEX);

pub const PROXMOX_SUBSCRIPTION_KEY_SCHEMA: Schema = StringSchema::new("Subscription key.")
    .format(&PROXMOX_SUBSCRIPTION_KEY_FORMAT)
    .schema();

#[rustfmt::skip]
#[macro_export]
macro_rules! PROXMOX_SERVER_ID_REGEX_STR { () => { r"[a-fA-F0-9]{32}" }; }

const_regex! {
    PROXMOX_SERVER_ID_REGEX = concat!(r"^", PROXMOX_SERVER_ID_REGEX_STR!(), r"$");
}
pub const PROXMOX_SERVER_ID_FORMAT: ApiStringFormat =
    ApiStringFormat::Pattern(&PROXMOX_SERVER_ID_REGEX);

pub const PROXMOX_SERVER_ID_SCHEMA: Schema = StringSchema::new("Server ID.")
    .format(&PROXMOX_SERVER_ID_FORMAT)
    .schema();

/// Schema for snapshot names (human-readable aliases).
///
/// Uses PROXMOX_SAFE_ID format. A full RFC3339 timestamp cannot collide because of the `:`
/// characters, which are not in the SAFE_ID alphabet; partial-timestamp-shaped names such as
/// `2026-01-30T15` are accepted by SAFE_ID but cannot collide with any real snapshot directory.
pub const SNAPSHOT_NAME_SCHEMA: Schema = StringSchema::new("Snapshot name.")
    .format(&PROXMOX_SAFE_ID_FORMAT)
    .min_length(2)
    .max_length(64)
    .schema();

#[rustfmt::skip]
#[macro_export]
macro_rules! SNAPSHOT_RE { () => (r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z") }
const_regex! {
    pub(crate) SNAPSHOT_REGEX = concat!(r"^", SNAPSHOT_RE!() ,r"$");
}

#[api(
    type: String,
    format: &ApiStringFormat::Pattern(&SNAPSHOT_REGEX),
)]
#[derive(Debug, Clone, Copy, Hash, PartialEq, PartialOrd, Eq, Ord)]
/// Mirror snapshot timestamp in UTC, like 2025-03-05T14:30:45Z.
pub struct Snapshot(i64);

forward_serialize_to_display!(Snapshot);
forward_deserialize_to_from_str!(Snapshot);

impl Snapshot {
    pub fn now() -> Self {
        Self(epoch_i64())
    }

    /// Returns the underlying epoch timestamp.
    pub fn epoch(&self) -> i64 {
        self.0
    }
}

impl Display for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let formatted = epoch_to_rfc3339_utc(self.0).map_err(|_| std::fmt::Error)?;
        f.write_str(&formatted)
    }
}

impl FromStr for Snapshot {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(parse_rfc3339(s)?))
    }
}

pub const PRUNE_SCHEMA_KEEP_LAST: Schema = IntegerSchema::new("Keep the last <N> snapshots.")
    .minimum(1)
    .schema();

pub const PRUNE_SCHEMA_KEEP_HOURLY: Schema =
    IntegerSchema::new("Keep snapshots for the last <N> different hours.")
        .minimum(1)
        .schema();

pub const PRUNE_SCHEMA_KEEP_DAILY: Schema =
    IntegerSchema::new("Keep snapshots for the last <N> different days.")
        .minimum(1)
        .schema();

pub const PRUNE_SCHEMA_KEEP_WEEKLY: Schema =
    IntegerSchema::new("Keep snapshots for the last <N> different weeks.")
        .minimum(1)
        .schema();

pub const PRUNE_SCHEMA_KEEP_MONTHLY: Schema =
    IntegerSchema::new("Keep snapshots for the last <N> different months.")
        .minimum(1)
        .schema();

pub const PRUNE_SCHEMA_KEEP_YEARLY: Schema =
    IntegerSchema::new("Keep snapshots for the last <N> different years.")
        .minimum(1)
        .schema();

/// Pruning retention options.
///
/// At least one option must be set for pruning to do anything, the prune functions refuse an
/// all-unset set of options instead of treating it as "remove everything".
///
/// Bucket boundaries are evaluated in UTC (matching the snapshot directory names, which use
/// `Z`-suffixed RFC 3339 timestamps). This keeps retention deterministic across host timezone
/// changes; in a tz that is many hours off UTC, weekly/monthly buckets may straddle the
/// local-calendar boundary by a few hours.
#[api(
    properties: {
        "keep-last": {
            schema: PRUNE_SCHEMA_KEEP_LAST,
            optional: true,
        },
        "keep-hourly": {
            schema: PRUNE_SCHEMA_KEEP_HOURLY,
            optional: true,
        },
        "keep-daily": {
            schema: PRUNE_SCHEMA_KEEP_DAILY,
            optional: true,
        },
        "keep-weekly": {
            schema: PRUNE_SCHEMA_KEEP_WEEKLY,
            optional: true,
        },
        "keep-monthly": {
            schema: PRUNE_SCHEMA_KEEP_MONTHLY,
            optional: true,
        },
        "keep-yearly": {
            schema: PRUNE_SCHEMA_KEEP_YEARLY,
            optional: true,
        },
    }
)]
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct PruneOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_last: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_hourly: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_daily: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_weekly: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_monthly: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_yearly: Option<usize>,
}

impl PruneOptions {
    /// Returns true if at least one keep option was explicitly specified, regardless of value.
    ///
    /// This deliberately diverges from PBS's `KeepOptions::keeps_something` (which sums the values
    /// and checks `> 0`): here an explicit `--keep-last 0` counts as a deliberate "keep nothing"
    /// and proceeds through the normal pruning path instead of being rejected as if no option was
    /// given. The CLI enforces `minimum: 1` on each option, so the zero case is reachable only via
    /// the library API (covered by `test_prune_explicit_zero_keep_last`).
    pub fn keeps_something(&self) -> bool {
        self.keep_last.is_some()
            || self.keep_hourly.is_some()
            || self.keep_daily.is_some()
            || self.keep_weekly.is_some()
            || self.keep_monthly.is_some()
            || self.keep_yearly.is_some()
    }
}

/// Entries of Diff
#[derive(Default)]
pub struct DiffMember {
    pub paths: Vec<(PathBuf, u64)>,
}

/// Differences between two pools or pool directories
#[derive(Default)]
pub struct Diff {
    pub added: DiffMember,
    pub changed: DiffMember,
    pub removed: DiffMember,
}

/// A single package (binary or source) that differs between two snapshots.
pub struct PackageDelta {
    /// Package identity: ``<name>:<arch>`` for binary packages, the plain name for source
    /// packages.
    pub name: String,
    /// Versions in the older snapshot. Empty if the package was added.
    pub old_versions: Vec<String>,
    /// Versions in the newer snapshot. Empty if the package was removed.
    pub new_versions: Vec<String>,
}

/// Package-level differences between two snapshots, each list sorted by name.
#[derive(Default)]
pub struct PackageDiff {
    /// Packages only present in the newer snapshot.
    pub added: Vec<PackageDelta>,
    /// Packages only present in the older snapshot.
    pub removed: Vec<PackageDelta>,
    /// Packages present in both snapshots with different versions.
    pub changed: Vec<PackageDelta>,
}

const SNAPSHOT_LIST_SCHEMA: Schema =
    ArraySchema::new("Snapshots, oldest first.", &Snapshot::API_SCHEMA).schema();

/// A name pinned to a snapshot.
#[api(
    properties: {
        name: { schema: SNAPSHOT_NAME_SCHEMA },
        snapshot: { type: Snapshot },
    }
)]
#[derive(Serialize)]
pub struct SnapshotNameEntry {
    /// The assigned name.
    pub name: String,
    /// The snapshot it is pinned to.
    pub snapshot: Snapshot,
}

const SNAPSHOT_NAME_LIST_SCHEMA: Schema = ArraySchema::new(
    "Assigned names, sorted by name.",
    &SnapshotNameEntry::API_SCHEMA,
)
.schema();

/// The latest-snapshot symlink, if the mirror maintains one that points at a snapshot.
#[api(
    properties: {
        name: { schema: LATEST_SYMLINK_NAME_SCHEMA },
        snapshot: { type: Snapshot },
    }
)]
#[derive(Serialize)]
pub struct LatestSymlinkEntry {
    /// The symlink name.
    pub name: String,
    /// The snapshot it currently points to.
    pub snapshot: Snapshot,
}

/// Snapshots of one mirror.
#[api(
    properties: {
        id: { schema: MIRROR_ID_SCHEMA },
        snapshots: { schema: SNAPSHOT_LIST_SCHEMA },
        names: { schema: SNAPSHOT_NAME_LIST_SCHEMA },
        "latest-symlink": {
            type: LatestSymlinkEntry,
            optional: true,
        },
    }
)]
#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct MirrorSnapshotList {
    /// Mirror name.
    pub id: String,
    /// Snapshots of this mirror, oldest first.
    pub snapshots: Vec<Snapshot>,
    /// Names pinned to snapshots of this mirror.
    pub names: Vec<SnapshotNameEntry>,
    /// The latest-snapshot symlink, if the mirror maintains one that points at a snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_symlink: Option<LatestSymlinkEntry>,
}

const MIRROR_SNAPSHOT_LIST_SCHEMA: Schema = ArraySchema::new(
    "Per-mirror snapshot listings, sorted by mirror id.",
    &MirrorSnapshotList::API_SCHEMA,
)
.schema();

/// Snapshot listing.
#[api(
    properties: {
        mirrors: { schema: MIRROR_SNAPSHOT_LIST_SCHEMA },
    }
)]
#[derive(Serialize)]
pub struct SnapshotListSummary {
    /// Per-mirror snapshot listings.
    pub mirrors: Vec<MirrorSnapshotList>,
}

#[cfg(test)]
mod tests {
    use super::PROXMOX_SUBSCRIPTION_KEY_REGEX;

    #[test]
    fn subscription_key_regex_stays_architecture_agnostic() {
        // both x86 keys and arm64 keys (carrying the '-arm-' marker) must be accepted, so the
        // mirror can manage offline keys for either architecture
        for key in [
            "pve4s-0011223344",
            "pve4s-arm-0011223344",
            "pbss-0011223344",
            "pbss-arm-0011223344",
            "pmgs-arm-0011223344",
            "pom-0011223344",
        ] {
            assert!(
                PROXMOX_SUBSCRIPTION_KEY_REGEX.is_match(key),
                "{key} must match"
            );
        }
    }
}
