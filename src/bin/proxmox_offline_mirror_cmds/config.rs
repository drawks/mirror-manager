use std::env;
use std::fs::remove_dir_all;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Error, bail};
use serde_json::Value;

use proxmox_router::cli::{
    CliCommand, CliCommandMap, ColumnConfig, CommandLineInterface, OUTPUT_FORMAT,
    default_table_format_options, format_and_print_result_full, get_output_format,
};
use proxmox_schema::{ApiType, ArraySchema, ReturnType, api, param_bail};
use proxmox_section_config::SectionConfigData;

use proxmox_offline_mirror::config::{
    DeletableMirrorProperty, MediaConfig, MediaConfigUpdater, MirrorConfig, MirrorConfigUpdater,
};
use proxmox_offline_mirror::medium;
use proxmox_offline_mirror::mirror;
use proxmox_offline_mirror::snapshot_name;
use proxmox_offline_mirror::types::{MEDIA_ID_SCHEMA, MIRROR_ID_SCHEMA};

static CONFIG_PATH: OnceLock<String> = OnceLock::new();

pub fn set_config_path(path: Option<String>) {
    let path = path.unwrap_or_else(|| {
        env::var("PROXMOX_OFFLINE_MIRROR_CONFIG")
            .unwrap_or_else(|_| "/etc/proxmox-offline-mirror.cfg".to_string())
    });
    CONFIG_PATH.set(path).expect("config path already set");
}

pub fn get_config_path() -> String {
    CONFIG_PATH.get().cloned().unwrap_or_else(|| {
        env::var("PROXMOX_OFFLINE_MIRROR_CONFIG")
            .unwrap_or_else(|_| "/etc/proxmox-offline-mirror.cfg".to_string())
    })
}

/// Whether the base directory of a mirror exists and is writable, which every snapshot operation
/// needs. Where it is not, none can be running, so there is nothing to serialize the lifecycle
/// lock against, and its file could not even be created.
fn base_dir_writable(base_dir: &str) -> bool {
    let base_dir = Path::new(base_dir);
    base_dir.is_dir() && nix::unistd::access(base_dir, nix::unistd::AccessFlags::W_OK).is_ok()
}

pub const LIST_MIRRORS_RETURN_TYPE: ReturnType = ReturnType {
    optional: false,
    schema: &ArraySchema::new("Returns the list of mirrors.", &MirrorConfig::API_SCHEMA).schema(),
};

pub const SHOW_MIRROR_RETURN_TYPE: ReturnType = ReturnType {
    schema: &MirrorConfig::API_SCHEMA,
    optional: true,
};

pub const LIST_MEDIA_RETURN_TYPE: ReturnType = ReturnType {
    optional: false,
    schema: &ArraySchema::new("Returns the list of mirrors.", &MediaConfig::API_SCHEMA).schema(),
};

pub const SHOW_MEDIUM_RETURN_TYPE: ReturnType = ReturnType {
    schema: &MediaConfig::API_SCHEMA,
    optional: true,
};

fn validate_medium_mirrors(data: &MediaConfig, config: &SectionConfigData) -> Result<(), Error> {
    let mirrors: Vec<MirrorConfig> = config.convert_to_typed_array("mirror")?;
    for mirror in mirrors
        .iter()
        .filter(|mirror| data.mirrors.contains(&mirror.id))
    {
        medium::validate_mirror(mirror)?;
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
 )]
/// List configured mirrors
async fn list_mirror(param: Value) -> Result<Value, Error> {
    let config = get_config_path();

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let config: Vec<MirrorConfig> = config.convert_to_typed_array("mirror")?;

    let output_format = get_output_format(&param);
    let options = default_table_format_options()
        .column(ColumnConfig::new("id").header("ID"))
        .column(ColumnConfig::new("repository"))
        .column(ColumnConfig::new("base-dir"))
        .column(ColumnConfig::new("verify-mode"))
        .column(ColumnConfig::new("sync"));

    format_and_print_result_full(
        &mut serde_json::json!(config),
        &LIST_MIRRORS_RETURN_TYPE,
        &output_format,
        &options,
    );

    Ok(Value::Null)
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
 )]
/// Show full mirror config
async fn show_mirror(id: String, param: Value) -> Result<Value, Error> {
    let config = get_config_path();

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let mut config = config.lookup_json("mirror", &id)?;

    let output_format = get_output_format(&param);
    format_and_print_result_full(
        &mut config,
        &SHOW_MIRROR_RETURN_TYPE,
        &output_format,
        &default_table_format_options(),
    );
    Ok(Value::Null)
}

#[api(
    protected: true,
    input: {
        properties: {
            data: {
                type: MirrorConfig,
                flatten: true,
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        },
    },
)]
/// Create new mirror config entry.
async fn add_mirror(data: MirrorConfig, _param: Value) -> Result<Value, Error> {
    let config = get_config_path();

    let _lock = proxmox_offline_mirror::config::lock_config(&config)?;

    let (mut section_config, _digest) = proxmox_offline_mirror::config::config(&config)?;

    if section_config.sections.contains_key(&data.id) {
        param_bail!("name", "mirror config entry '{}' already exists.", data.id);
    }

    mirror::init(&data)?;

    section_config.set_data(&data.id, "mirror", &data)?;
    proxmox_offline_mirror::config::save_config(&config, &section_config)?;

    Ok(Value::Null)
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            "remove-data": {
                type: bool,
                description: "Remove mirror data as well.",
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
 )]
/// Remove mirror config entry.
async fn remove_mirror(id: String, remove_data: bool, _param: Value) -> Result<Value, Error> {
    let config_file = get_config_path();

    let _lock = proxmox_offline_mirror::config::lock_config(&config_file)?;

    // TODO (optionally?) remove media entries?
    let (mut section_config, _digest) = proxmox_offline_mirror::config::config(&config_file)?;
    let config: MirrorConfig = match section_config.lookup("mirror", &id) {
        Ok(config) => config,
        Err(_) => param_bail!("id", "mirror config entry '{}' does not exist!", id),
    };

    // Removing a mirror changes what it has more thoroughly than anything else, so it takes the
    // lifecycle lock like the rest, and holds it until the entry is gone from the configuration
    // as well: an operation started in between would otherwise still find the entry and work on
    // a mirror whose data is already destroyed. A base directory that is already gone has
    // nothing left to serialize against, and nothing to destroy either. Neither has one that is
    // not writable, where no snapshot operation can run, and where the lock file could not even
    // be created: dropping just the entry then works as it always did.
    let base_dir = Path::new(&config.base_dir);
    let _mirror_lock = if base_dir.is_dir() && (remove_data || base_dir_writable(&config.base_dir))
    {
        let mirror = mirror::LockedMirror::from_entry(config)?;
        if remove_data {
            mirror::destroy(&mirror)?;
        }
        Some(mirror)
    } else if remove_data {
        bail!(
            "cannot remove the data of mirror '{id}', its base directory '{}' does not exist",
            config.base_dir
        );
    } else {
        None
    };

    section_config.sections.remove(&id);
    proxmox_offline_mirror::config::save_config(&config_file, &section_config)?;

    Ok(Value::Null)
}

#[api(
    input: {
        properties: {
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            update: {
                type: MirrorConfigUpdater,
                flatten: true,
            },
            delete: {
                description: "Properties to reset to their default.",
                type: Array,
                optional: true,
                items: {
                    type: DeletableMirrorProperty,
                },
            },
        },
    },
)]
/// Update mirror config entry.
pub fn update_mirror(
    update: MirrorConfigUpdater,
    delete: Option<Vec<DeletableMirrorProperty>>,
    id: String,
) -> Result<(), Error> {
    let config_file = get_config_path();

    let _lock = proxmox_offline_mirror::config::lock_config(&config_file)?;

    let (mut config, _digest) = proxmox_offline_mirror::config::config(&config_file)?;

    let mut data: MirrorConfig = config.lookup("mirror", &id)?;

    // Keep the entry as it is stored right now. The latest-symlink transition further down has
    // to find the old symlink where it currently lies, and the very same update may be moving
    // both the base directory and the symlink name.
    let old_config = data.clone();
    let old_name = old_config.get_latest_symlink_name().map(str::to_owned);

    for property in delete.unwrap_or_default() {
        // Which of the two was meant cannot be told, so refuse rather than silently pick one.
        let also_set = match property {
            DeletableMirrorProperty::RepositoryType => update.repository_type.is_some(),
            DeletableMirrorProperty::KeyPath => update.key_path.is_some(),
            DeletableMirrorProperty::AllowUnsignedMetadata => {
                update.allow_unsigned_metadata.is_some()
            }
            DeletableMirrorProperty::UseSubscription => update.use_subscription.is_some(),
            DeletableMirrorProperty::IgnoreErrors => update.ignore_errors.is_some(),
            DeletableMirrorProperty::SkipPackages => update.skip.skip_packages.is_some(),
            DeletableMirrorProperty::SkipSections => update.skip.skip_sections.is_some(),
            DeletableMirrorProperty::WeakCrypto => update.weak_crypto.is_some(),
            DeletableMirrorProperty::LatestSymlink => update.latest_symlink.is_some(),
            DeletableMirrorProperty::LatestSymlinkName => update.latest_symlink_name.is_some(),
            DeletableMirrorProperty::RequestTimeout => update.request_timeout.is_some(),
        };
        if also_set {
            let name = serde_json::to_value(property)?;
            bail!("cannot set and delete {name} in the same update");
        }
        match property {
            DeletableMirrorProperty::RepositoryType => data.repository_type = Default::default(),
            DeletableMirrorProperty::KeyPath => data.key_path = None,
            DeletableMirrorProperty::AllowUnsignedMetadata => data.allow_unsigned_metadata = false,
            DeletableMirrorProperty::UseSubscription => data.use_subscription = None,
            DeletableMirrorProperty::IgnoreErrors => data.ignore_errors = false,
            DeletableMirrorProperty::SkipPackages => data.skip.skip_packages = None,
            DeletableMirrorProperty::SkipSections => data.skip.skip_sections = None,
            DeletableMirrorProperty::WeakCrypto => data.weak_crypto = None,
            DeletableMirrorProperty::LatestSymlink => data.latest_symlink = None,
            DeletableMirrorProperty::LatestSymlinkName => data.latest_symlink_name = None,
            DeletableMirrorProperty::RequestTimeout => data.request_timeout = None,
        }
    }

    if let Some(key_path) = update.key_path {
        data.key_path = Some(key_path)
    }
    if let Some(repository_type) = update.repository_type {
        data.repository_type = repository_type
    }
    if let Some(allow_unsigned_metadata) = update.allow_unsigned_metadata {
        data.allow_unsigned_metadata = allow_unsigned_metadata
    }
    if let Some(repository) = update.repository {
        data.repository = repository
    }
    if let Some(base_dir) = update.base_dir {
        data.base_dir = base_dir
    }
    if let Some(architectures) = update.architectures {
        data.architectures = architectures
    }
    if let Some(sync) = update.sync {
        data.sync = sync
    }
    if let Some(verify_mode) = update.verify_mode {
        data.verify_mode = verify_mode
    }
    if let Some(ignore_errors) = update.ignore_errors {
        data.ignore_errors = ignore_errors
    }
    if let Some(use_subscription) = update.use_subscription {
        data.use_subscription = Some(use_subscription);
    }

    if let Some(skip_packages) = update.skip.skip_packages {
        data.skip.skip_packages = Some(skip_packages);
    }

    if let Some(skip_sections) = update.skip.skip_sections {
        data.skip.skip_sections = Some(skip_sections);
    }

    if let Some(weak_crypto) = update.weak_crypto {
        data.weak_crypto = Some(weak_crypto);
    }
    if let Some(latest_symlink) = update.latest_symlink {
        data.latest_symlink = Some(latest_symlink);
    }
    if let Some(latest_symlink_name) = update.latest_symlink_name {
        data.latest_symlink_name = Some(latest_symlink_name);
    }
    if let Some(request_timeout) = update.request_timeout {
        data.request_timeout = Some(request_timeout);
    }
    let new_name = data.get_latest_symlink_name().map(str::to_owned);
    let symlink_change = new_name != old_name;
    let base_dir_change = data.base_dir != old_config.base_dir;

    if symlink_change && base_dir_change {
        bail!(
            "cannot change base-dir and the latest-symlink settings in one update, as moving the \
             symlink depends on whether the snapshots were moved already. Change base-dir first, \
             then the latest-symlink settings."
        );
    }

    // Both of these are lifecycle changes, so they take the lifecycle lock of the mirror as it
    // is stored now. The symlink one for the obvious reason, a snapshot creation maintains that
    // very symlink at the end of its run. The base directory one because the lock file lives
    // below the base directory: moving it moves the lock itself, and an operation still running
    // under the old one would become invisible to everything started afterwards. A base
    // directory that is already gone, or not writable, has nothing left to serialize against,
    // the same exceptions `config mirror remove` makes.
    let _mirror_lock =
        if (symlink_change || base_dir_change) && base_dir_writable(&old_config.base_dir) {
            Some(mirror::LockedMirror::from_entry(old_config.clone())?)
        } else {
            None
        };

    // Check everything that could make the new name unusable before storing it, otherwise a
    // rejected name would be saved and break every following snapshot creation.
    if symlink_change && let Some(new) = new_name.as_deref() {
        // Refuse to claim a name that is pinned to a snapshot: the auto-maintained symlink
        // would silently repoint it on the next snapshot creation, and the transition below
        // would delete it outright. Keyed off the effective new name rather than off the passed
        // argument, so re-enabling the feature cannot claim a name pinned while it was off.
        // Listed against the pre-update config, so the name being moved away from stays
        // excluded and re-setting the current name remains a no-op.
        if snapshot_name::list_snapshot_names(&old_config)?.contains_key(new) {
            bail!(
                "cannot use snapshot name '{new}' as latest-symlink-name - remove the name \
                 first with 'mirror snapshot unname'"
            );
        }
        snapshot_name::check_latest_symlink_usable(&old_config, new)?;
    }

    // Change the symlink before storing the configuration, and undo that if storing fails. The
    // other order leaves the old symlink behind whenever changing it fails, under a name the
    // stored configuration no longer maintains, where nothing updates it any more.
    mirror::validate_config(&data)?;
    config.set_data(&id, "mirror", &data)?;
    let change = if symlink_change {
        change_latest_symlink(&old_config, old_name.as_deref(), new_name.as_deref())?
    } else {
        SymlinkChange::Unchanged
    };

    if let Err(err) = proxmox_offline_mirror::config::save_config(&config_file, &config) {
        if let Err(undo) = change.revert(&old_config) {
            bail!("{err}, and restoring the latest symlink failed as well - {undo}");
        }
        return Err(err);
    }
    change.report();

    Ok(())
}

/// A latest-symlink change `config mirror update` made in the mirror directory, kept to undo it
/// if the configuration cannot be stored.
enum SymlinkChange {
    Unchanged,
    Renamed {
        old: String,
        new: String,
        target: String,
    },
    Removed {
        old: String,
        target: String,
    },
}

/// Bring the latest symlink of `mirror` from name `old` to name `new`, where `None` is disabled.
fn change_latest_symlink(
    mirror: &MirrorConfig,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<SymlinkChange, Error> {
    // nothing on disk yet, the next snapshot creation puts the symlink in place
    let Some(old) = old else {
        return Ok(SymlinkChange::Unchanged);
    };
    let Some(target) = snapshot_name::read_latest_symlink(mirror, old)? else {
        return Ok(SymlinkChange::Unchanged);
    };
    match new {
        // Move the symlink instead of dropping it: the whole point of the feature is a stable
        // path, so a rename must not leave the mirror without one until the next snapshot
        // creation.
        Some(new) => {
            snapshot_name::set_latest_symlink(mirror, new, &target)?;
            if let Err(err) = snapshot_name::remove_latest_symlink(mirror, old) {
                let _ = snapshot_name::remove_latest_symlink(mirror, new);
                return Err(err);
            }
            Ok(SymlinkChange::Renamed {
                old: old.to_owned(),
                new: new.to_owned(),
                target,
            })
        }
        None => {
            snapshot_name::remove_latest_symlink(mirror, old)?;
            Ok(SymlinkChange::Removed {
                old: old.to_owned(),
                target,
            })
        }
    }
}

impl SymlinkChange {
    fn revert(&self, mirror: &MirrorConfig) -> Result<(), Error> {
        match self {
            SymlinkChange::Unchanged => Ok(()),
            SymlinkChange::Renamed { old, new, target } => {
                snapshot_name::set_latest_symlink(mirror, old, target)?;
                snapshot_name::remove_latest_symlink(mirror, new)?;
                Ok(())
            }
            SymlinkChange::Removed { old, target } => {
                snapshot_name::set_latest_symlink(mirror, old, target)
            }
        }
    }

    fn report(&self) {
        match self {
            SymlinkChange::Unchanged => {}
            SymlinkChange::Renamed { old, new, .. } => {
                println!("Renamed '{old}' symlink to '{new}'")
            }
            SymlinkChange::Removed { old, .. } => {
                println!("Removed '{old}' symlink, it is no longer maintained")
            }
        }
    }
}

#[api(
    input: {
        properties: {
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
 )]
/// List configured media.
async fn list_media(param: Value) -> Result<Value, Error> {
    let config = get_config_path();

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let config: Vec<MediaConfig> = config.convert_to_typed_array("medium")?;

    let output_format = get_output_format(&param);
    let options = default_table_format_options()
        .column(ColumnConfig::new("id").header("ID"))
        .column(ColumnConfig::new("mountpoint"))
        .column(ColumnConfig::new("mirrors"))
        .column(ColumnConfig::new("verify-mode"))
        .column(ColumnConfig::new("sync"));

    format_and_print_result_full(
        &mut serde_json::json!(config),
        &LIST_MEDIA_RETURN_TYPE,
        &output_format,
        &options,
    );

    Ok(Value::Null)
}

#[api(
    input: {
        properties: {
            id: {
                schema: MEDIA_ID_SCHEMA,
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
 )]
/// Show full medium config entry.
async fn show_medium(id: String, param: Value) -> Result<Value, Error> {
    let config = get_config_path();

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let mut config = config.lookup_json("medium", &id)?;

    let output_format = get_output_format(&param);
    format_and_print_result_full(
        &mut config,
        &SHOW_MEDIUM_RETURN_TYPE,
        &output_format,
        &default_table_format_options(),
    );
    Ok(Value::Null)
}

#[api(
    protected: true,
    input: {
        properties: {
            data: {
                type: MediaConfig,
                flatten: true,
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        },
    },
)]
/// Create new medium config entry.
async fn add_medium(data: MediaConfig, _param: Value) -> Result<Value, Error> {
    let config = get_config_path();

    let _lock = proxmox_offline_mirror::config::lock_config(&config)?;

    let (mut section_config, _digest) = proxmox_offline_mirror::config::config(&config)?;

    if section_config.sections.contains_key(&data.id) {
        param_bail!("name", "config section '{}' already exists.", data.id);
    }

    // TODO check mountpoint and mirrors exist?

    validate_medium_mirrors(&data, &section_config)?;
    section_config.set_data(&data.id, "medium", &data)?;
    proxmox_offline_mirror::config::save_config(&config, &section_config)?;

    Ok(Value::Null)
}

#[api(
    input: {
        properties: {
            id: {
                schema: MEDIA_ID_SCHEMA,
            },
            "remove-data": {
                type: bool,
                description: "Remove ALL DATA on medium as well.",
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    },
 )]
/// Remove medium config entry.
async fn remove_medium(id: String, remove_data: bool, _param: Value) -> Result<Value, Error> {
    let config_file = get_config_path();

    let _lock = proxmox_offline_mirror::config::lock_config(&config_file)?;

    let (mut section_config, _digest) = proxmox_offline_mirror::config::config(&config_file)?;
    match section_config.lookup::<MediaConfig>("medium", &id) {
        Ok(medium) => {
            if remove_data {
                let medium_base = Path::new(&medium.mountpoint);
                if !medium_base.exists() {
                    bail!("Medium mountpoint doesn't exist.");
                }
                remove_dir_all(medium_base)?;
            }

            section_config.sections.remove(&id);
        }
        _ => {
            param_bail!("id", "config section '{}' does not exist!", id);
        }
    }

    proxmox_offline_mirror::config::save_config(&config_file, &section_config)?;

    Ok(Value::Null)
}

#[api(
    input: {
        properties: {
            id: {
                schema: MEDIA_ID_SCHEMA,
            },
            update: {
                type: MediaConfigUpdater,
                flatten: true,
            },
        },
    },
)]
/// Update medium config entry.
pub fn update_medium(update: MediaConfigUpdater, id: String) -> Result<(), Error> {
    let config_file = get_config_path();

    let _lock = proxmox_offline_mirror::config::lock_config(&config_file)?;

    let (mut config, _digest) = proxmox_offline_mirror::config::config(&config_file)?;

    let mut data: MediaConfig = config.lookup("medium", &id)?;

    if let Some(mountpoint) = update.mountpoint {
        data.mountpoint = mountpoint
    }
    if let Some(mirrors) = update.mirrors {
        data.mirrors = mirrors
    }
    if let Some(sync) = update.sync {
        data.sync = sync
    }
    if let Some(verify_mode) = update.verify_mode {
        data.verify_mode = verify_mode
    }

    validate_medium_mirrors(&data, &config)?;
    config.set_data(&id, "medium", &data)?;
    proxmox_offline_mirror::config::save_config(&config_file, &config)?;

    Ok(())
}

pub fn config_commands() -> CommandLineInterface {
    let mirror_cmd_def = CliCommandMap::new()
        .insert("list", CliCommand::new(&API_METHOD_LIST_MIRROR))
        .insert("add", CliCommand::new(&API_METHOD_ADD_MIRROR))
        .insert("show", CliCommand::new(&API_METHOD_SHOW_MIRROR))
        .insert("remove", CliCommand::new(&API_METHOD_REMOVE_MIRROR))
        .insert("update", CliCommand::new(&API_METHOD_UPDATE_MIRROR));

    let media_cmd_def = CliCommandMap::new()
        .insert("list", CliCommand::new(&API_METHOD_LIST_MEDIA))
        .insert("add", CliCommand::new(&API_METHOD_ADD_MEDIUM))
        .insert("show", CliCommand::new(&API_METHOD_SHOW_MEDIUM))
        .insert("remove", CliCommand::new(&API_METHOD_REMOVE_MEDIUM))
        .insert("update", CliCommand::new(&API_METHOD_UPDATE_MEDIUM));

    let cmd_def = CliCommandMap::new()
        .insert("media", media_cmd_def)
        .insert("mirror", mirror_cmd_def);

    cmd_def.into()
}
