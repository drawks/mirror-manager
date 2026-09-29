use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Error, bail, format_err};
use serde_json::Value;

use proxmox_router::cli::{
    CliCommand, CliCommandMap, CommandLineInterface, OUTPUT_FORMAT, format_and_print_result,
    get_output_format,
};
use proxmox_schema::api;
use proxmox_section_config::SectionConfigData;
use proxmox_subscription::SubscriptionStatus;

use proxmox_offline_mirror::config::{MirrorConfig, SubscriptionKey};
use proxmox_offline_mirror::mirror;
use proxmox_offline_mirror::types::{MIRROR_ID_SCHEMA, Snapshot};

use super::get_config_path;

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

#[api(
    input: {
        properties: {
            config: {
                type: String,
                optional: true,
                description: "Path to mirroring config file.",
            },
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            "dry-run": {
                type: bool,
                optional: true,
                default: false,
                description: "Only fetch the indices and print a summary of the missing package files, without downloading them or creating a snapshot.",
            }
        },
    },
 )]
/// Create a repository snapshot, downloading any required files missing from the pool.
async fn create_snapshot(
    config: Option<String>,
    id: String,
    dry_run: bool,
    _param: Value,
) -> Result<(), Error> {
    let config = config.unwrap_or_else(get_config_path);

    let (section_config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let config: MirrorConfig = section_config.lookup("mirror", &id)?;

    let subscription = get_subscription_key(&section_config, &config)?;

    proxmox_offline_mirror::mirror::create_snapshot(
        config,
        &Snapshot::now(),
        subscription,
        dry_run,
    )?;

    Ok(())
}

#[api(
    input: {
        properties: {
            config: {
                type: String,
                optional: true,
                description: "Path to mirroring config file.",
            },
            "dry-run": {
                type: bool,
                optional: true,
                default: false,
                description: "Only fetch the indices and print a summary of the missing package files, without downloading them or creating a snapshot.",
            }
        },
    },
 )]
/// Create a snapshot of each configured mirror, downloading required files missing from the pool.
async fn create_snapshots(
    config: Option<String>,
    dry_run: bool,
    _param: Value,
) -> Result<(), Error> {
    let config = config.unwrap_or_else(get_config_path);

    let (section_config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let mirrors: Vec<MirrorConfig> = section_config.convert_to_typed_array("mirror")?;

    let mut results = HashMap::new();

    for mirror in mirrors {
        let mirror_id = mirror.id.clone();
        println!("\nCREATING SNAPSHOT FOR '{mirror_id}'..");
        let subscription = match get_subscription_key(&section_config, &mirror) {
            Ok(opt_key) => opt_key,
            Err(err) => {
                eprintln!("Skipping mirror '{mirror_id}' - {err}");
                results.insert(mirror_id, Err(err));
                continue;
            }
        };
        let res = proxmox_offline_mirror::mirror::create_snapshot(
            mirror,
            &Snapshot::now(),
            subscription,
            dry_run,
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
            config: {
                type: String,
                optional: true,
                description: "Path to mirroring config file.",
            },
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
async fn list_snapshots(
    config: Option<String>,
    id: Option<String>,
    param: Value,
) -> Result<(), Error> {
    let output_format = get_output_format(&param);
    let config = config.unwrap_or_else(get_config_path);

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let res = if let Some(id) = id {
        let config: MirrorConfig = config.lookup("mirror", &id)?;

        let list = mirror::list_snapshots(&config)?;
        let mut map = BTreeMap::new();
        map.insert(config.id, list);
        map
    } else {
        let mirrors: Vec<MirrorConfig> = config.convert_to_typed_array("mirror")?;
        mirrors
            .into_iter()
            .fold(BTreeMap::new(), |mut map, mirror| {
                match mirror::list_snapshots(&mirror) {
                    Ok(list) => {
                        map.insert(mirror.id, list);
                    }
                    Err(err) => eprintln!("Failed to list snapshots for {} - {err}", mirror.id),
                }
                map
            })
    };

    if output_format == "text" {
        let mut first = true;
        for (mirror, list) in res {
            if first {
                first = false;
            } else {
                println!();
            }
            let count = list.len();
            let plural = if count == 1 { "" } else { "s" };
            println!("{mirror} ({count} snapshot{plural}):");
            for snap in &list {
                println!("- {snap}");
            }
        }
    } else {
        let map = serde_json::json!(res);
        format_and_print_result(&map, &output_format);
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            config: {
                type: String,
                optional: true,
                description: "Path to mirroring config file.",
            },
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
 )]
/// Remove a snapshot from a mirror. Its data is only freed by a garbage collection.
async fn remove_snapshot(
    config: Option<String>,
    id: String,
    snapshot: Snapshot,
    _param: Value,
) -> Result<(), Error> {
    let config = config.unwrap_or_else(get_config_path);

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let config: MirrorConfig = config.lookup("mirror", &id)?;
    mirror::remove_snapshot(&config, &snapshot)?;

    Ok(())
}

#[api(
    input: {
        properties: {
            config: {
                type: String,
                optional: true,
                description: "Path to mirroring config file.",
            },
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
 )]
/// Run garbage collection on a mirror's pool, or on the pools of all mirrors if no ID is given.
async fn garbage_collect(
    config: Option<String>,
    id: Option<String>,
    _param: Value,
) -> Result<(), Error> {
    let config = config.unwrap_or_else(get_config_path);

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;

    let mut error_count = 0;
    let (count, size) = if let Some(id) = id {
        let config: MirrorConfig = config.lookup("mirror", &id)?;
        mirror::gc(&config)?
    } else {
        let mut total_count = 0;
        let mut total_size = 0;
        let mut base_dirs = HashSet::new();

        for mirror_config in config.convert_to_typed_array::<MirrorConfig>("mirror")? {
            if base_dirs.insert(pool_dedup_key(&mirror_config.base_dir)) {
                match mirror::gc(&mirror_config) {
                    Ok((count, size)) => {
                        println!(
                            "{}: removed {count} files totalling {size}b",
                            mirror_config.id
                        );
                        total_count += count;
                        total_size += size;
                    }
                    Err(err) => {
                        error_count += 1;
                        eprintln!("{}: failed to run GC - {err}", mirror_config.id);
                    }
                }
            } else {
                println!(
                    "{}: base dir '{}' already GCed",
                    mirror_config.id, mirror_config.base_dir
                );
            }
            println!();
        }
        if error_count > 0 {
            eprintln!("Encountered {error_count} errors, please check log.");
        }
        (total_count, total_size)
    };

    println!("Removed {} files totalling {}b", count, size);

    // Report first, fail afterwards: a scheduled run has to notice a pool it could not collect.
    if error_count > 0 {
        bail!("failed to collect {error_count} pool(s)");
    }

    Ok(())
}

#[api(
    input: {
        properties: {
            config: {
                type: String,
                optional: true,
                description: "Path to mirroring config file.",
            },
            id: {
                schema: MIRROR_ID_SCHEMA,
            },
            snapshot: {
                type: Snapshot,
            },
            other_snapshot: {
                type: Snapshot,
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
    config: Option<String>,
    id: String,
    snapshot: Snapshot,
    other_snapshot: Snapshot,
    _param: Value,
) -> Result<(), Error> {
    let config = config.unwrap_or_else(get_config_path);

    let (config, _digest) = proxmox_offline_mirror::config::config(&config)?;
    let config: MirrorConfig = config.lookup("mirror", &id)?;
    let mut diff = mirror::diff_snapshots(&config, &snapshot, &other_snapshot)?;
    let sort = |(path, _): &(PathBuf, u64), (other_path, _): &(PathBuf, u64)| path.cmp(other_path);
    diff.added.paths.sort_unstable_by(sort);
    diff.changed.paths.sort_unstable_by(sort);
    diff.removed.paths.sort_unstable_by(sort);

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
        );

    let cmd_def = CliCommandMap::new()
        .insert("snapshot", snapshot_cmds)
        .insert(
            "gc",
            CliCommand::new(&API_METHOD_GARBAGE_COLLECT).arg_param(&["id"]),
        );

    cmd_def.into()
}
