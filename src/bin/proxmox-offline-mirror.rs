use std::fmt::Display;
use std::io::IsTerminal;
use std::matches;
use std::path::Path;

use anyhow::{Error, bail, format_err};
use proxmox_offline_mirror::config::SubscriptionKey;
use proxmox_offline_mirror::subscription::{extract_mirror_key, refresh_mirror_key};
use serde::Deserialize;
use serde_json::Value;

use proxmox_router::cli::{
    CliCommand, CliCommandMap, CommandLine, GlobalOptions, complete_file_name,
};
use proxmox_schema::api;
use proxmox_section_config::SectionConfigData;
use proxmox_subscription::ProductType;

use proxmox_offline_mirror::config::{
    MediaConfig, MirrorConfig, RepositoryType, SkipConfig, save_config,
};
use proxmox_offline_mirror::helpers::tty::{
    read_bool_from_tty, read_selection_from_tty, read_string_from_tty,
};
use proxmox_offline_mirror::medium::MIRROR_STATE_FILE;
use proxmox_offline_mirror::mirror;
use proxmox_offline_mirror::types::VerifyMode;
use proxmox_offline_mirror::types::{MEDIA_ID_SCHEMA, MIRROR_ID_SCHEMA};

mod proxmox_offline_mirror_cmds;
use proxmox_offline_mirror_cmds::*;

enum Distro {
    Debian,
    Pbs,
    Pdm,
    Pmg,
    Pve,
    PveCeph,
}

impl Display for Distro {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Distro::Debian => write!(f, "debian"),
            Distro::Pbs => write!(f, "pbs"),
            Distro::Pdm => write!(f, "pdm"),
            Distro::Pmg => write!(f, "pmg"),
            Distro::Pve => write!(f, "pve"),
            Distro::PveCeph => write!(f, "ceph"),
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Release {
    Trixie = 13,
    Bookworm = 12,
    Bullseye = 11,
}

impl Release {
    fn proxmox_key_path(&self) -> String {
        if self >= &Release::Bookworm {
            format!("/usr/share/keyrings/proxmox-release-{self}.gpg")
        } else {
            "/etc/apt/trusted.gpg.d/proxmox-release-bullseye.gpg".to_string()
        }
    }
}

impl Display for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Release::Trixie => write!(f, "trixie"),
            Release::Bookworm => write!(f, "bookworm"),
            Release::Bullseye => write!(f, "bullseye"),
        }
    }
}

#[derive(PartialEq, Eq)]
enum DebianVariant {
    Main,
    Security,
    Updates,
    Backports,
    Debug,
}

impl Display for DebianVariant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DebianVariant::Main => write!(f, "main"),
            DebianVariant::Security => write!(f, "security"),
            DebianVariant::Updates => write!(f, "updates"),
            DebianVariant::Backports => write!(f, "backports"),
            DebianVariant::Debug => write!(f, "debug"),
        }
    }
}

#[derive(PartialEq)]
enum ProxmoxVariant {
    Enterprise,
    NoSubscription,
    Test,
}

impl Display for ProxmoxVariant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProxmoxVariant::Enterprise => write!(f, "enterprise"),
            ProxmoxVariant::NoSubscription => write!(f, "no-subscription"),
            ProxmoxVariant::Test => write!(f, "test"),
        }
    }
}

impl ProxmoxVariant {
    fn base_url(&self) -> &str {
        match self {
            ProxmoxVariant::Enterprise => "https://enterprise.proxmox.com/debian",
            ProxmoxVariant::NoSubscription | ProxmoxVariant::Test => {
                "http://download.proxmox.com/debian"
            }
        }
    }
}

fn derive_debian_repo(
    release: &Release,
    variant: &DebianVariant,
    components: &str,
) -> Result<(String, String, String, SkipConfig), Error> {
    println!("Configure filters for Debian mirror {release} / {variant}:");
    let skip_sections = match read_string_from_tty(
        "\tEnter list of package sections to be skipped ('-' for None)",
        Some("debug,games"),
    )?
    .as_str()
    {
        "-" => None,
        list => Some(
            list.split(',')
                .map(|v| v.trim().to_owned())
                .collect::<Vec<String>>(),
        ),
    };
    let skip_packages = match read_string_from_tty(
        "\tEnter list of package names/name globs to be skipped ('-' for None)",
        None,
    )?
    .as_str()
    {
        "-" => None,
        list => Some(
            list.split(',')
                .map(|v| v.trim().to_owned())
                .collect::<Vec<String>>(),
        ),
    };
    let filters = SkipConfig {
        skip_packages,
        skip_sections,
    };
    let url = match variant {
        DebianVariant::Main => {
            format!("http://deb.debian.org/debian {release}")
        }
        DebianVariant::Security => {
            format!("http://deb.debian.org/debian-security {release}-security")
        }
        DebianVariant::Updates => {
            format!("http://deb.debian.org/debian {release}-updates")
        }
        DebianVariant::Backports => {
            format!("http://deb.debian.org/debian {release}-backports")
        }
        DebianVariant::Debug => {
            format!("http://deb.debian.org/debian-debug {release}-debug")
        }
    };

    let url = format!("{url} {components}");

    let key = match (release, variant) {
        (Release::Trixie, DebianVariant::Security) => {
            "/usr/share/keyrings/debian-archive-trixie-security-automatic.pgp"
        }
        (Release::Trixie, DebianVariant::Updates) | (Release::Trixie, DebianVariant::Backports) => {
            "/usr/share/keyrings/debian-archive-trixie-automatic.pgp"
        }
        (Release::Trixie, _) => "/usr/share/keyrings/debian-archive-trixie-stable.pgp",
        (Release::Bookworm, DebianVariant::Security) => {
            "/usr/share/keyrings/debian-archive-bookworm-security-automatic.pgp"
        }
        (Release::Bookworm, DebianVariant::Updates)
        | (Release::Bookworm, DebianVariant::Backports) => {
            "/usr/share/keyrings/debian-archive-bookworm-automatic.pgp"
        }
        (Release::Bookworm, _) => "/usr/share/keyrings/debian-archive-bookworm-stable.pgp",
        (Release::Bullseye, DebianVariant::Security) => {
            "/usr/share/keyrings/debian-archive-bullseye-security-automatic.pgp"
        }
        (Release::Bullseye, _) => "/usr/share/keyrings/debian-archive-bullseye-automatic.pgp",
    };

    let suggested_id = format!("debian_{release}_{variant}");

    Ok((url, key.to_string(), suggested_id, filters))
}

fn read_verify_mode_from_tty(query: &str) -> Result<VerifyMode, Error> {
    let choices = [
        (VerifyMode::None, "none - trust existing files"),
        (VerifyMode::Size, "size - check file sizes (recommended)"),
        (
            VerifyMode::Full,
            "full - verify the checksum of every file (reads all of them on every run)",
        ),
    ];
    Ok(*read_selection_from_tty(query, &choices, Some(1))?)
}

fn action_add_mirror(config: &SectionConfigData) -> Result<Vec<MirrorConfig>, Error> {
    let mut use_subscription = None;
    let mut extra_repos = Vec::new();

    let repository_types = &[
        (RepositoryType::Apt, "APT"),
        (RepositoryType::RpmMd, "RPM-MD"),
    ];
    let repository_type =
        *read_selection_from_tty("Select repository format", repository_types, Some(0))?;
    let allow_unsigned_metadata = if repository_type == RepositoryType::RpmMd {
        read_bool_from_tty(
            "Allow repositories without signed repomd.xml metadata",
            Some(false),
        )?
    } else {
        false
    };
    let guided =
        repository_type == RepositoryType::Apt && read_bool_from_tty("Guided Setup", Some(true))?;
    let (repository, key_path, architectures, suggested_id, skip) = if guided {
        let distros = &[
            (Distro::Pve, "Proxmox VE"),
            (Distro::Pbs, "Proxmox Backup Server"),
            (Distro::Pdm, "Proxmox Datacenter Manager"),
            (Distro::Pmg, "Proxmox Mail Gateway"),
            (Distro::PveCeph, "Proxmox Ceph"),
            (Distro::Debian, "Debian"),
        ];
        let dist = read_selection_from_tty("Select distro to mirror", distros, None)?;

        let releases = &[
            (Release::Trixie, "Trixie"),
            (Release::Bookworm, "Bookworm"),
            (Release::Bullseye, "Bullseye"),
        ];
        let release = match dist {
            // PDM (version 1.0 or higher) is only published for Trixie, so
            // there is nothing to select.
            Distro::Pdm => &Release::Trixie,
            _ => read_selection_from_tty("Select release", releases, Some(0))?,
        };

        let mut add_debian_repo = false;

        let (url, key_path, suggested_id, skip) = match dist {
            Distro::Debian => {
                let variants = &[
                    (DebianVariant::Main, "Main repository"),
                    (DebianVariant::Security, "Security"),
                    (DebianVariant::Updates, "Updates"),
                    (DebianVariant::Backports, "Backports"),
                    (DebianVariant::Debug, "Debug Information"),
                ];
                let variant =
                    read_selection_from_tty("Select repository variant", variants, Some(0))?;

                let default_components = if release >= &Release::Bookworm {
                    "main contrib non-free non-free-firmware"
                } else {
                    "main contrib non-free"
                };

                let components =
                    read_string_from_tty("Enter repository components", Some(default_components))?;

                derive_debian_repo(release, variant, &components)?
            }
            Distro::PveCeph => {
                enum CephRelease {
                    Octopus,
                    Pacific,
                    Quincy,
                    Reef,
                    Squid,
                    Tentacle,
                }

                let releases = match release {
                    Release::Trixie => vec![
                        (CephRelease::Squid, "Squid (19.x)"),
                        (CephRelease::Tentacle, "Tentacle (20.x)"),
                    ],
                    Release::Bookworm => vec![
                        (CephRelease::Quincy, "Quincy (17.x)"),
                        (CephRelease::Reef, "Reef (18.x)"),
                        (CephRelease::Squid, "Squid (19.x)"),
                    ],
                    Release::Bullseye => {
                        vec![
                            (CephRelease::Octopus, "Octopus (15.x)"),
                            (CephRelease::Pacific, "Pacific (16.x)"),
                            (CephRelease::Quincy, "Quincy (17.x)"),
                        ]
                    }
                };

                let ceph_release = read_selection_from_tty(
                    "Select Ceph release",
                    &releases,
                    Some(releases.len() - 1),
                )?;

                let (base_url, components) =
                    if matches!(release, Release::Bookworm | Release::Trixie) {
                        let variants = &[
                            (ProxmoxVariant::Enterprise, "Enterprise repository"),
                            (ProxmoxVariant::NoSubscription, "No-Subscription repository"),
                            (ProxmoxVariant::Test, "Test repository"),
                        ];

                        let variant = read_selection_from_tty(
                            "Select repository variant",
                            variants,
                            Some(0),
                        )?;

                        if variant == &ProxmoxVariant::Enterprise {
                            use_subscription = Some(ProductType::Pve);
                        }
                        (
                            format!("{url}/{dist}", url = variant.base_url()),
                            variant.to_string(),
                        )
                    } else {
                        (
                            format!(
                                "{url}/{dist}",
                                url = ProxmoxVariant::NoSubscription.base_url()
                            ),
                            read_string_from_tty("Enter repository components", Some("main test"))?,
                        )
                    };

                let key = release.proxmox_key_path();

                let ceph_release = match ceph_release {
                    CephRelease::Octopus => "octopus",
                    CephRelease::Pacific => "pacific",
                    CephRelease::Quincy => "quincy",
                    CephRelease::Reef => "reef",
                    CephRelease::Squid => "squid",
                    CephRelease::Tentacle => "tentacle",
                };

                let url = format!("{base_url}-{ceph_release} {release} {components}");
                let suggested_id = format!("ceph_{ceph_release}_{release}");

                (url, key, suggested_id, SkipConfig::default())
            }
            product => {
                let variants = &[
                    (ProxmoxVariant::Enterprise, "Enterprise repository"),
                    (ProxmoxVariant::NoSubscription, "No-Subscription repository"),
                    (ProxmoxVariant::Test, "Test repository"),
                ];

                let variant =
                    read_selection_from_tty("Select repository variant", variants, Some(0))?;

                // TODO enterprise query for key!
                let base_url = variant.base_url();
                let url = if variant == &ProxmoxVariant::Test && release < &Release::Trixie {
                    format!("{base_url}/{product} {release} {product}{variant}")
                } else {
                    format!("{base_url}/{product} {release} {product}-{variant}")
                };

                use_subscription = match (product, variant) {
                    (Distro::Pbs, &ProxmoxVariant::Enterprise) => Some(ProductType::Pbs),
                    (Distro::Pmg, &ProxmoxVariant::Enterprise) => Some(ProductType::Pmg),
                    (Distro::Pve, &ProxmoxVariant::Enterprise) => Some(ProductType::Pve),
                    (Distro::Pdm, &ProxmoxVariant::Enterprise) => {
                        // PDM has no dedicated subscription of its own; its enterprise
                        // repository is unlocked by any Basic (or higher) PVE or PBS
                        // subscription key.
                        let products = &[(ProductType::Pve, "PVE"), (ProductType::Pbs, "PBS")];
                        Some(
                            read_selection_from_tty(
                                "Select subscription (Basic or higher) to use \
                                    for the PDM enterprise repository",
                                products,
                                Some(0),
                            )?
                            .clone(),
                        )
                    }
                    _ => None,
                };

                let key = release.proxmox_key_path();

                let suggested_id = format!("{product}_{release}_{variant}");

                add_debian_repo = read_bool_from_tty(
                    "Should missing Debian mirrors for the selected product be auto-added",
                    Some(true),
                )?;

                (url, key, suggested_id, SkipConfig::default())
            }
        };

        let architectures = vec!["amd64".to_string(), "all".to_string()];

        if add_debian_repo {
            let components = if release >= &Release::Bookworm {
                "main contrib non-free-firmware"
            } else {
                "main contrib"
            };
            extra_repos.push(derive_debian_repo(
                release,
                &DebianVariant::Main,
                components,
            )?);
            extra_repos.push(derive_debian_repo(
                release,
                &DebianVariant::Updates,
                components,
            )?);
            extra_repos.push(derive_debian_repo(
                release,
                &DebianVariant::Security,
                components,
            )?);
        }
        (
            format!("deb {url}"),
            Some(key_path),
            architectures,
            Some(suggested_id),
            skip,
        )
    } else if repository_type == RepositoryType::RpmMd {
        let baseurl = read_string_from_tty("Enter RPM-MD repository base URL", None)?;
        let key_path = read_string_from_tty(
            "Enter repository signing key path ('-' if using unsigned metadata)",
            Some("-"),
        )?;
        let key_path = (key_path != "-").then_some(key_path);
        if key_path.is_none() && !allow_unsigned_metadata {
            bail!("RPM-MD mirrors without a key require allowing unsigned metadata");
        }
        let architectures = read_string_from_tty(
            "Enter RPM architectures to mirror (noarch is included automatically)",
            Some("x86_64"),
        )?;
        let architectures: Vec<String> = architectures
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter_map(|value| (!value.is_empty()).then(|| value.to_owned()))
            .collect();
        (
            baseurl,
            key_path,
            architectures,
            None,
            SkipConfig::default(),
        )
    } else {
        let repo = read_string_from_tty("Enter repository line in sources.list format", None)?;
        let key_path = read_string_from_tty("Enter (absolute) path to repository key file", None)?;
        let architectures =
            read_string_from_tty("Enter list of architectures to mirror", Some("amd64,all"))?;
        let architectures: Vec<String> = architectures
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter_map(|value| {
                if value.is_empty() {
                    None
                } else {
                    Some(value.to_owned())
                }
            })
            .collect();
        let subscription_products = &[
            (Some(ProductType::Pve), "PVE"),
            (Some(ProductType::Pbs), "PBS"),
            (Some(ProductType::Pmg), "PMG"),
            (None, "None"),
        ];
        use_subscription.clone_from(read_selection_from_tty(
            "Does this repository require a valid Proxmox subscription key",
            subscription_products,
            None,
        )?);

        (
            repo,
            Some(key_path),
            architectures,
            None,
            SkipConfig::default(),
        )
    };

    if let Some(key_path) = key_path.as_deref()
        && !Path::new(key_path).exists()
    {
        eprintln!(
            "Keyfile '{key_path}' doesn't exist - make sure to install relevant keyring packages or update config to provide correct path!"
        );
    }

    let id = loop {
        let mut id = read_string_from_tty("Enter mirror ID", suggested_id.as_deref())?;
        while let Err(err) = MIRROR_ID_SCHEMA.parse_simple_value(&id) {
            eprintln!("Not a valid mirror ID: {err}");
            id = read_string_from_tty("Enter mirror ID", None)?;
        }

        if config.sections.contains_key(&id) {
            eprintln!("Config entry '{id}' already exists!");
            continue;
        }

        break id;
    };

    let base_dir = loop {
        let path = read_string_from_tty(
            "Enter (absolute) base path where mirrored repositories will be stored",
            Some("/var/lib/proxmox-offline-mirror/mirrors/"),
        )?;
        if !path.starts_with('/') {
            eprintln!("Path must start with '/'");
        } else {
            break path;
        }
    };

    let verify = read_verify_mode_from_tty("Verification mode for already mirrored files:")?;
    let sync = read_bool_from_tty(
        "Should newly written files be written using FSYNC to ensure crash-consistency? (io-intensive!)",
        Some(true),
    )?;

    let mut configs = Vec::with_capacity(extra_repos.len() + 1);

    for (url, key_path, suggested_id, skip) in extra_repos {
        if config.sections.contains_key(&suggested_id) {
            eprintln!("config section '{suggested_id}' already exists, skipping..");
        } else {
            let repository = format!("deb {url}");

            configs.push(MirrorConfig {
                id: suggested_id,
                repository,
                repository_type: RepositoryType::Apt,
                architectures: architectures.clone(),
                key_path: Some(key_path),
                allow_unsigned_metadata: false,
                verify_mode: verify,
                sync,
                base_dir: base_dir.clone(),
                use_subscription: None,
                ignore_errors: false,
                skip,
                weak_crypto: None,
                latest_symlink: None,
                latest_symlink_name: None,
                request_timeout: None,
            });
        }
    }

    let main_config = MirrorConfig {
        id,
        repository,
        repository_type,
        architectures,
        key_path,
        allow_unsigned_metadata,
        verify_mode: verify,
        sync,
        base_dir,
        use_subscription,
        ignore_errors: false,
        skip,
        weak_crypto: None,
        latest_symlink: None,
        latest_symlink_name: None,
        request_timeout: None,
    };

    configs.push(main_config);
    Ok(configs)
}

fn action_add_medium(config: &SectionConfigData) -> Result<MediaConfig, Error> {
    let id = loop {
        let id = read_string_from_tty("Enter new medium ID", None)?;
        if let Err(err) = MEDIA_ID_SCHEMA.parse_simple_value(&id) {
            eprintln!("Not a valid medium ID: {err}");
            continue;
        }

        if config.sections.contains_key(&id) {
            eprintln!("Config entry '{id}' already exists!");
            continue;
        }

        break id;
    };

    let mountpoint = loop {
        let path = read_string_from_tty("Enter (absolute) path where medium is mounted", None)?;
        if !path.starts_with('/') {
            eprintln!("Path must start with '/'");
            continue;
        }

        let mountpoint = Path::new(&path);
        if !mountpoint.exists() {
            eprintln!("Path doesn't exist.");
        } else {
            let statefile = mountpoint.to_path_buf().join(MIRROR_STATE_FILE);
            if !statefile.exists()
                || read_bool_from_tty(
                    &format!("Found existing statefile at {statefile:?} - proceed?"),
                    Some(false),
                )?
            {
                break path;
            }
        }
    };

    let mirrors: Vec<MirrorConfig> = config.convert_to_typed_array("mirror")?;
    let mut available_mirrors: Vec<String> = Vec::new();
    for mirror_config in mirrors {
        if mirror_config.repository_type == RepositoryType::Apt {
            available_mirrors.push(mirror_config.id);
        }
    }

    let mut selected_mirrors: Vec<String> = Vec::new();

    enum Action {
        SelectMirror,
        SelectAllMirrors,
        DeselectMirror,
        DeselectAllMirrors,
        Proceed,
    }

    loop {
        println!();
        let actions = if selected_mirrors.is_empty() {
            println!("No mirrors selected for inclusion on medium so far.");
            vec![
                (Action::SelectMirror, "Add mirror to selection."),
                (Action::SelectAllMirrors, "Add all mirrors to selection."),
                (Action::Proceed, "Proceed"),
            ]
        } else {
            println!("Mirrors selected for inclusion on medium:");
            for id in &selected_mirrors {
                println!("\t- {id}");
            }
            println!();
            if available_mirrors.is_empty() {
                println!("No more mirrors available for selection!");
                vec![
                    (Action::DeselectMirror, "Remove mirror from selection."),
                    (
                        Action::DeselectAllMirrors,
                        "Remove all mirrors from selection.",
                    ),
                    (Action::Proceed, "Proceed"),
                ]
            } else {
                vec![
                    (Action::SelectMirror, "Add mirror to selection."),
                    (Action::SelectAllMirrors, "Add all mirrors to selection."),
                    (Action::DeselectMirror, "Remove mirror from selection."),
                    (
                        Action::DeselectAllMirrors,
                        "Remove all mirrors from selection.",
                    ),
                    (Action::Proceed, "Proceed"),
                ]
            }
        };

        println!();

        let action = read_selection_from_tty("Select action", &actions, Some(0))?;
        println!();

        match action {
            Action::SelectMirror => {
                if available_mirrors.is_empty() {
                    println!("No (more) unselected mirrors available.");
                    continue;
                }

                let mirrors: Vec<(&str, &str)> = available_mirrors
                    .iter()
                    .map(|v| (v.as_ref(), v.as_ref()))
                    .collect();

                let selected =
                    read_selection_from_tty("Select a mirror to add", &mirrors, None)?.to_string();
                available_mirrors.retain(|v| *v != selected);
                selected_mirrors.push(selected);
            }
            Action::SelectAllMirrors => {
                selected_mirrors.extend_from_slice(&available_mirrors);
                available_mirrors.clear();
            }
            Action::DeselectMirror => {
                if selected_mirrors.is_empty() {
                    println!("No mirrors selected (yet).");
                    continue;
                }

                let mirrors: Vec<(&str, &str)> = selected_mirrors
                    .iter()
                    .map(|v| (v.as_ref(), v.as_ref()))
                    .collect();

                let selected =
                    read_selection_from_tty("Select a mirror to remove", &mirrors, None)?
                        .to_string();
                selected_mirrors.retain(|v| *v != selected);
                available_mirrors.push(selected);
            }
            Action::DeselectAllMirrors => {
                available_mirrors.extend_from_slice(&selected_mirrors);
                selected_mirrors.clear();
            }
            Action::Proceed => {
                break;
            }
        }
    }

    let verify = read_verify_mode_from_tty("Verification mode for already synced files:")?;
    let sync = read_bool_from_tty(
        "Should newly written files be written using FSYNC to ensure crash-consistency? (io-intensive!)",
        Some(true),
    )?;

    Ok(MediaConfig {
        id,
        mountpoint,
        mirrors: selected_mirrors,
        verify_mode: verify,
        sync,
    })
}

fn action_add_key(config: &SectionConfigData) -> Result<SubscriptionKey, Error> {
    let (product, mirror_key) = if let Ok(mirror_key) =
        extract_mirror_key(&config.convert_to_typed_array("subscription")?)
    {
        let subscription_products = &[
            (ProductType::Pve, "Proxmox VE"),
            (ProductType::Pbs, "Proxmox Backup Server"),
            (ProductType::Pmg, "Proxmox Mail Gateway"),
        ];

        let product = read_selection_from_tty(
            "Select Proxmox product for which subscription key should be added",
            subscription_products,
            None,
        )?;

        (product, Some(mirror_key))
    } else {
        println!("No mirror key configured yet, forcing mirror key setup first..");
        (&ProductType::Pom, None)
    };

    let key = read_string_from_tty("Please enter subscription key", None)?;
    if config.sections.contains_key(&key) {
        bail!("Key entry for '{key}' already exists - please use 'key refresh' or 'key update'!");
    }

    let server_id = if product == &ProductType::Pom {
        let server_id_candidates = proxmox_subscription::get_hardware_address_candidates()?;
        let server_id = server_id_candidates
            .first()
            .ok_or_else(|| format_err!("Failed to generate server ID for this system."))?
            .to_string();
        println!("Server ID of this system is '{server_id}'");
        server_id
    } else {
        read_string_from_tty(
            "Please enter server ID of offline system using this subscription",
            None,
        )?
    };

    let mut data = SubscriptionKey {
        key,
        server_id,
        description: None,
        info: None,
    };

    if data.product() != *product {
        bail!(
            "Selected product and product in subscription key don't match: {} != {}",
            product,
            data.product()
        );
    }

    if read_bool_from_tty("Attempt to refresh key", Some(true))? {
        let info = if let Some(mirror_key) = mirror_key {
            if let Err(err) = refresh_mirror_key(mirror_key.clone()) {
                eprintln!("Failed to refresh mirror_key '{}' - {err}", mirror_key.key);
            }

            let mut refreshed = proxmox_offline_mirror::subscription::refresh_offline_keys(
                mirror_key,
                vec![data.clone()],
                public_key()?,
            )?;

            refreshed
                .pop()
                .ok_or_else(|| format_err!("Server did not return subscription info.."))?
        } else {
            proxmox_offline_mirror::subscription::refresh_mirror_key(data.clone())?
        };

        println!(
            "Refreshed subscription info - status: {}, message: {}",
            info.status,
            info.message.as_ref().unwrap_or(&"-".to_string())
        );

        if info.key.as_ref() == Some(&data.key) {
            data.info = Some(proxmox_base64::encode(serde_json::to_vec(&info)?));
        } else {
            bail!("Server returned subscription info for wrong key.");
        }
    }

    Ok(data)
}

#[api]
/// Interactive setup wizard.
async fn setup(_param: Value) -> Result<(), Error> {
    if !std::io::stdin().is_terminal() {
        bail!("Setup wizard can only run interactively.");
    }

    let config_file = get_config_path();

    let _lock = proxmox_offline_mirror::config::lock_config(&config_file)?;

    let (mut config, _digest) = proxmox_offline_mirror::config::config(&config_file)?;

    if config.sections.is_empty() {
        println!("Initializing new config.");
    } else {
        println!("Loaded existing config.");
    }

    enum Action {
        AddKey,
        AddMirror,
        AddMedium,
        Quit,
    }

    loop {
        println!();
        let mut mirror_defined = false;
        if !config.sections.is_empty() {
            println!("Existing config entries:");
            for (section, (section_type, _)) in config.sections.iter() {
                if section_type == "mirror" {
                    mirror_defined = true;
                }
                println!("{section_type} '{section}'");
            }
            println!();
        }

        let actions = if mirror_defined {
            vec![
                (Action::AddMirror, "Add new mirror entry"),
                (Action::AddMedium, "Add new medium entry"),
                (Action::AddKey, "Add new subscription key"),
                (Action::Quit, "Quit"),
            ]
        } else {
            vec![
                (Action::AddMirror, "Add new mirror entry"),
                (Action::AddKey, "Add new subscription key"),
                (Action::Quit, "Quit"),
            ]
        };

        match read_selection_from_tty("Select Action:", &actions, Some(0))? {
            Action::Quit => break,
            Action::AddMirror => {
                for mirror_config in action_add_mirror(&config)? {
                    let id = mirror_config.id.clone();
                    mirror::init(&mirror_config)?;
                    config.set_data(&id, "mirror", mirror_config)?;
                    save_config(&config_file, &config)?;
                    println!("Config entry '{id}' added");
                    println!(
                        "Run \"proxmox-offline-mirror mirror snapshot create --config '{config_file}' '{id}'\" to create a new mirror snapshot."
                    );
                }
            }
            Action::AddMedium => {
                let media_config = action_add_medium(&config)?;
                let id = media_config.id.clone();
                config.set_data(&id, "medium", media_config)?;
                save_config(&config_file, &config)?;
                println!("Config entry '{id}' added");
                println!(
                    "Run \"proxmox-offline-mirror medium sync --config '{config_file}' '{id}'\" to sync mirror snapshots to medium."
                );
            }
            Action::AddKey => {
                let key = action_add_key(&config)?;
                let id = key.key.clone();
                config.set_data(&id, "subscription", &key)?;
                save_config(&config_file, &config)?;
                println!("Config entry '{id}' added");
                println!(
                    "Run \"proxmox-offline-mirror key refresh\" to refresh subscription information"
                );
            }
        }
    }

    Ok(())
}

#[api]
#[derive(Default, Deserialize)]
/// Global command line options.
struct GlobalArgs {
    /// Path to mirroring config file.
    config: Option<String>,
}

fn main() {
    let cmd_def = CliCommandMap::new()
        .global_option(
            GlobalOptions::of::<GlobalArgs>().completion_cb("config", complete_file_name),
        )
        .insert("setup", CliCommand::new(&API_METHOD_SETUP))
        .insert("config", config_commands())
        .insert("key", key_commands())
        .insert("medium", medium_commands())
        .insert("mirror", mirror_commands())
        .build();

    // Use `try_run` rather than `run`: `CommandLine::run` prints the error a second time after the
    // command dispatcher already printed it, so every failure would otherwise show up twice on
    // stderr. The dispatcher's print is the single source, so just exit non-zero on error.
    let result = CommandLine::new(cmd_def)
        .with_async(|future| proxmox_async::runtime::main(future))
        .try_run(std::env::args(), |env| {
            let args: GlobalArgs = env.take_global_option().unwrap_or_default();
            set_config_path(args.config);
            Ok(())
        });
    if result.is_err() {
        std::process::exit(-1);
    }
}
