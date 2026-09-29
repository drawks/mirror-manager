use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Command;
use std::{collections::HashMap, path::Path};

use anyhow::{Error, bail, format_err};

use proxmox_http::HttpClient;
use proxmox_offline_mirror::types::Snapshot;
use proxmox_subscription::{ProductType, SubscriptionInfo};
use proxmox_sys::command::run_command;
use proxmox_sys::fs::file_get_contents;
use proxmox_sys::fs::{CreateOptions, replace_file};
use proxmox_time::epoch_to_rfc3339_utc;
use serde_json::Value;

use proxmox_router::cli::{
    CliCommand, CliCommandMap, CliEnvironment, OUTPUT_FORMAT, format_and_print_result,
    get_output_format, run_cli_command,
};
use proxmox_schema::{ApiType, Schema, StringSchema, api, param_bail};

use proxmox_offline_mirror::helpers::http;
use proxmox_offline_mirror::helpers::tty::{
    read_bool_from_tty, read_selection_from_tty, read_string_from_tty,
};
use proxmox_offline_mirror::medium::{self, MIRROR_STATE_FILE, MediumState, generate_repo_snippet};

/// Converts a string slice to a Path, if it exists, otherwise returns an error result.
fn mountpoint_to_path_exists(mountpoint: &str) -> Result<&Path, Error> {
    let mountpoint = Path::new(mountpoint);
    if !mountpoint.exists() {
        bail!("Medium mountpoint doesn't exist.");
    }
    Ok(mountpoint)
}

fn load_mirror_state(source: &str) -> Result<MediumState, Error> {
    let raw = if source.starts_with("http://") || source.starts_with("https://") {
        let state_url = format!("{}/{MIRROR_STATE_FILE}", source.trim_end_matches('/'));

        let response = http::client()?.get(&state_url, None)?;
        if !response.status().is_success() {
            bail!(
                "Failed to download mirror state from {}: {}",
                state_url,
                response.status()
            );
        }

        response.into_body()
    } else {
        let statefile = mountpoint_to_path_exists(source)?
            .to_path_buf()
            .join(MIRROR_STATE_FILE);

        file_get_contents(&statefile)?
    };

    serde_json::from_slice(&raw).map_err(Error::from)
}

fn set_subscription_key(
    product: &ProductType,
    subscription: &SubscriptionInfo,
) -> Result<String, Error> {
    let data = proxmox_base64::encode(serde_json::to_vec(subscription)?);

    let cmd = match product {
        ProductType::Pve => {
            let mut cmd = Command::new("pvesubscription");
            cmd.arg("set-offline-key");
            cmd.arg(data);
            cmd
        }
        ProductType::Pbs => {
            let mut cmd = Command::new("proxmox-backup-manager");
            cmd.arg("subscription");
            cmd.arg("set-offline-key");
            cmd.arg(data);
            cmd
        }
        ProductType::Pmg => {
            let mut cmd = Command::new("pmgsubscription");
            cmd.arg("set-offline-key");
            cmd.arg(data);
            cmd
        }
        ProductType::Pom => unreachable!(),
    };

    run_command(cmd, Some(|v| v == 0))
}

#[api(
    input: {
        properties: {
        },
    },
)]
/// Interactive setup wizard.
async fn setup(_param: Value) -> Result<(), Error> {
    if !std::io::stdin().is_terminal() {
        bail!("Setup wizard can only run interactively.");
    }

    let mountpoint = read_string_from_tty("Path to medium mountpoint", None)?;
    let mountpoint = mountpoint_to_path_exists(&mountpoint)?;

    let statefile = mountpoint.to_path_buf().join(MIRROR_STATE_FILE);

    println!("Loading state from {statefile:?}..");
    let raw = file_get_contents(&statefile)?;
    let state: MediumState = serde_json::from_slice(&raw)?;
    println!(
        "Last sync timestamp: {}",
        epoch_to_rfc3339_utc(state.last_sync)?
    );

    let mut selected_repos = HashMap::new();

    enum Action {
        SelectMirrorSnapshot,
        DeselectMirrorSnapshot,
        GenerateSourcesList,
        UpdateOfflineSubscription,
        Quit,
    }
    let actions = &[
        (
            Action::SelectMirrorSnapshot,
            "Add mirror & snapshot to selected repositories.",
        ),
        (
            Action::DeselectMirrorSnapshot,
            "Remove mirror & snapshot from selected repositories.",
        ),
        (
            Action::GenerateSourcesList,
            "Generate 'sources.list.d' snippet for accessing selected repositories.",
        ),
        (
            Action::UpdateOfflineSubscription,
            "Update offline subscription key",
        ),
        (Action::Quit, "Quit."),
    ];

    loop {
        println!();
        if selected_repos.is_empty() {
            println!("No repositories selected so far.");
        } else {
            println!("Selected repositories:");
            for (mirror, (_info, snapshot)) in selected_repos.iter() {
                println!("\t- {mirror}/{snapshot}");
            }
        }
        println!();

        let action = read_selection_from_tty("Select action", actions, Some(0))?;
        println!();

        match action {
            Action::SelectMirrorSnapshot => {
                let mirrors: Vec<(&str, &str)> = state
                    .mirrors
                    .keys()
                    .filter_map(|k| {
                        if selected_repos.contains_key(k) {
                            None
                        } else {
                            Some((k.as_ref(), k.as_ref()))
                        }
                    })
                    .collect();

                if mirrors.is_empty() {
                    println!("All mirrors already selected.");
                    continue;
                }

                let selected_mirror = read_selection_from_tty("Select mirror", &mirrors, None)?;
                let snapshots: Vec<(Snapshot, String)> =
                    medium::list_snapshots(mountpoint, selected_mirror)?
                        .into_iter()
                        .map(|s| (s, s.to_string()))
                        .collect();
                if snapshots.is_empty() {
                    println!("Mirror doesn't have any synced snapshots.");
                    continue;
                }

                let snapshots: Vec<(&Snapshot, &str)> = snapshots
                    .iter()
                    .map(|(snap, string)| (snap, string.as_ref()))
                    .collect();
                let selected_snapshot = read_selection_from_tty(
                    "Select snapshot",
                    &snapshots,
                    Some(snapshots.len() - 1),
                )?;

                selected_repos.insert(
                    selected_mirror.to_string(),
                    (
                        state.mirrors.get(*selected_mirror).unwrap(),
                        **selected_snapshot,
                    ),
                );
            }
            Action::DeselectMirrorSnapshot => {
                let mirrors: Vec<(&str, &str)> = selected_repos
                    .keys()
                    .map(|k| (k.as_ref(), k.as_ref()))
                    .collect();

                let selected_mirror =
                    read_selection_from_tty("Deselect mirror", &mirrors, None)?.to_string();
                selected_repos.remove(&selected_mirror);
            }
            Action::GenerateSourcesList => {
                let lines = generate_repo_snippet(mountpoint, &selected_repos)?;
                println!("Generated sources.list.d snippet:");
                let data = lines.join("\n");
                println!();
                println!("-----8<-----");
                println!("{data}");
                println!("----->8-----");
                if read_bool_from_tty("Configure snippet as repository source", Some(true))? {
                    let snippet_file_name = loop {
                        let file = read_string_from_tty(
                            "Enter filename under '/etc/apt/sources.list.d/' (will be overwritten)",
                            Some("offline-mirror.list"),
                        )?;
                        if file.contains('/') {
                            eprintln!("Invalid file name.");
                        } else {
                            break file;
                        }
                    };
                    let mut file = PathBuf::from("/etc/apt/sources.list.d");
                    file.push(snippet_file_name);
                    replace_file(file, data.as_bytes(), CreateOptions::default(), true)?;
                } else {
                    println!(
                        "Add above snippet to system's repository entries (/etc/apt/sources.list.d/) manually to configure."
                    );
                }

                println!("Now run 'apt update && apt full-upgrade' to upgrade system.");
                println!();
            }
            Action::UpdateOfflineSubscription => {
                let server_id_candidates = proxmox_subscription::get_hardware_address_candidates()?
                    .into_iter()
                    .map(|server_id| server_id.to_string())
                    .collect::<Vec<_>>();
                let mut subscriptions: Vec<((ProductType, &SubscriptionInfo), &str)> = state
                    .subscriptions
                    .iter()
                    .filter(|sub| {
                        if let Some(server_id) = sub.serverid.as_ref() {
                            server_id_candidates.contains(server_id)
                        } else {
                            false
                        }
                    })
                    .filter_map(|sub| {
                        sub.get_product_type()
                            .ok()
                            .and_then(|prod| Some(((prod, sub), sub.key.as_ref()?.as_str())))
                    })
                    .filter(|((found_product, _), _)| found_product != &ProductType::Pom)
                    .collect();

                subscriptions.sort_by(|((prod_a, sub_a), _), ((prod_b, sub_b), _)| {
                    if prod_a == prod_b {
                        return sub_b
                            .get_next_due_date()
                            .ok()
                            .cmp(&sub_a.get_next_due_date().ok());
                    }

                    prod_a.cmp(prod_b)
                });

                if subscriptions.is_empty() {
                    println!("No matching subscription key found for server ID candidates:");
                    for server_id in server_id_candidates {
                        println!("- {server_id}");
                    }
                } else {
                    let (product, info) =
                        read_selection_from_tty("Select key", &subscriptions, None)?;
                    set_subscription_key(product, info)?;
                }
            }
            Action::Quit => {
                break;
            }
        }
    }

    Ok(())
}

// A field of type `ProductType` gets that type's schema, whose description only names the type,
// and the api macro takes no other description for it.
const PRODUCT_SCHEMA: Schema = StringSchema::new(
    "Only activate the subscription key of this product, instead of those of all products.",
)
.format(
    ProductType::API_SCHEMA
        .unwrap_string_schema()
        .unwrap_format(),
)
.schema();

#[api(
    input: {
        properties: {
            source: {
                type: String,
                description: "Path to medium mountpoint or URL for key activation",
            },
            product: {
                schema: PRODUCT_SCHEMA,
                optional: true,
            },
        },
    },
)]
/// Configures an offline subscription key
async fn setup_offline_key(
    source: String,
    product: Option<ProductType>,
    _param: Value,
) -> Result<(), Error> {
    if product == Some(ProductType::Pom) {
        param_bail!(
            "product",
            format_err!("Proxmox Offline Mirror does not support offline operations.")
        );
    }

    println!("Loading state from {}..", source);
    let state = load_mirror_state(&source)?;
    println!(
        "Last sync timestamp: {}",
        epoch_to_rfc3339_utc(state.last_sync)?
    );

    let server_id_candidates = proxmox_subscription::get_hardware_address_candidates()?
        .into_iter()
        .map(|server_id| server_id.to_string())
        .collect::<Vec<_>>();

    let subscriptions: HashMap<ProductType, &SubscriptionInfo> = state
        .subscriptions
        .iter()
        .filter(|sub| {
            if let Some(server_id) = sub.serverid.as_ref() {
                server_id_candidates.contains(server_id)
            } else {
                false
            }
        })
        .filter_map(|sub| sub.get_product_type().ok().map(|prod| (prod, sub)))
        .filter(|(found_product, _)| {
            (product.is_none() || Some(found_product) == product.as_ref())
                && found_product != &ProductType::Pom
        })
        .fold(HashMap::new(), |mut map, (found_product, sub)| {
            if let Some(existing) = map.get(&found_product) {
                if existing.get_next_due_date().ok() < sub.get_next_due_date().ok() {
                    map.insert(found_product, sub);
                }
            } else {
                map.insert(found_product, sub);
            }
            map
        });

    if subscriptions.is_empty() {
        bail!(
            "No matching subscription key found for server ID candidates:\n{}",
            server_id_candidates.join(", ")
        );
    }

    for (product, subscription) in subscriptions {
        eprintln!("Setting offline subscription key for {product}...");
        match set_subscription_key(&product, subscription) {
            Ok(output) if !output.is_empty() => eprintln!("success: {output}"),
            Ok(_) => eprintln!("success."),
            Err(err) => eprintln!("error: {err}"),
        }
    }

    Ok(())
}

#[api(
    input: {
        properties: {
            mountpoint: {
                type: String,
                description: "Path to medium mountpoint",
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        },
    },
)]
/// Prints status of medium
async fn status(mountpoint: String, param: Value) -> Result<(), Error> {
    let output_format = get_output_format(&param);

    let mountpoint = mountpoint_to_path_exists(&mountpoint)?;
    let statefile = mountpoint.to_path_buf().join(MIRROR_STATE_FILE);

    let raw = file_get_contents(&statefile)?;
    let state: MediumState = serde_json::from_slice(&raw)?;

    if output_format == "text" {
        println!("Last sync: {}", epoch_to_rfc3339_utc(state.last_sync)?);
        for (mirror, info) in &state.mirrors {
            println!("\nMirror {mirror}:");
            match medium::list_snapshots(mountpoint, mirror) {
                Ok(snapshots) => {
                    match (snapshots.first(), snapshots.last()) {
                        (Some(first), Some(last)) if first == last => {
                            println!("1 snapshot: {}", first);
                        }
                        (Some(first), Some(last)) => {
                            println!("{} snapshots: '{first}..{last}'", snapshots.len());
                        }
                        _ => {
                            println!("No snapshots.");
                        }
                    };
                    if let Some(last) = snapshots.last() {
                        println!(
                            "repository config: {}",
                            proxmox_offline_mirror::generate_repo_file_line(
                                mountpoint, mirror, info, last
                            )?
                        );
                    }
                }
                Err(err) => {
                    println!("Failed to obtain snapshot list - {err}");
                }
            }
        }
    } else {
        let mut json: serde_json::value::Map<String, Value> = serde_json::json!(state)
            .as_object()
            .ok_or_else(|| format_err!("Failed to serialize state file"))?
            .to_owned();
        for mirror in state.mirrors.keys() {
            let mirror_json = json
                .get_mut("mirrors")
                .and_then(|v| v.as_object_mut())
                .and_then(|o| o.get_mut(mirror))
                .and_then(|v| v.as_object_mut())
                .ok_or_else(|| format_err!("Failed to obtain JSON field for mirror {mirror}"))?;

            match medium::list_snapshots(mountpoint, mirror) {
                Ok(snapshots) => {
                    mirror_json.insert("snapshots".to_owned(), serde_json::json!(snapshots));
                }
                Err(err) => {
                    mirror_json.insert(
                        "errors".to_owned(),
                        serde_json::json!(format!("Failed to obtain snapshot list - {err}")),
                    );
                }
            }
        }
        json.remove("subscriptions");
        format_and_print_result(&serde_json::to_value(&json)?, &output_format);
    }

    Ok(())
}

fn main() {
    let rpcenv = CliEnvironment::new();

    let cmd_def = CliCommandMap::new()
        .insert("setup", CliCommand::new(&API_METHOD_SETUP))
        .insert("status", CliCommand::new(&API_METHOD_STATUS))
        .insert(
            "offline-key",
            CliCommand::new(&API_METHOD_SETUP_OFFLINE_KEY),
        );

    run_cli_command(
        cmd_def,
        rpcenv,
        Some(|future| proxmox_async::runtime::main(future)),
    );
}
