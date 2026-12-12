use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Error, bail};
use serde::{Deserialize, Serialize};

use proxmox_schema::{ApiStringFormat, ApiType, Schema, StringSchema, Updater, api};
use proxmox_section_config::{SectionConfig, SectionConfigData, SectionConfigPlugin};
use proxmox_subscription::ProductType;
use proxmox_subscription::SubscriptionInfo;
use proxmox_subscription::sign::ServerBlob;
use proxmox_sys::fs::{CreateOptions, replace_file};

use crate::types::{
    DEFAULT_LATEST_SYMLINK_NAME, LATEST_SYMLINK_NAME_SCHEMA, MEDIA_ID_SCHEMA, MIRROR_ID_SCHEMA,
    PROXMOX_SERVER_ID_SCHEMA, PROXMOX_SUBSCRIPTION_KEY_SCHEMA, VerifyMode,
};

// A field of type `ProductType` gets that type's schema, whose description only names the type,
// and the api macro takes no other description for it.
const USE_SUBSCRIPTION_SCHEMA: Schema = StringSchema::new(
    "Access the repository with the active subscription key of this product (required for \
     Proxmox enterprise repositories).",
)
.format(
    ProductType::API_SCHEMA
        .unwrap_string_schema()
        .unwrap_format(),
)
.schema();

/// Skip Configuration
#[api(
    properties: {
        "skip-sections": {
            type: Array,
            optional: true,
            items: {
                type: String,
                description: "Section name",
            },
        },
        "skip-packages": {
            type: Array,
            optional: true,
            items: {
                type: String,
                description: "Package name",
            },
        },
    },
)]
#[derive(Default, Serialize, Deserialize, Updater, Clone, Debug)]
#[serde(rename_all = "kebab-case")]
pub struct SkipConfig {
    /// Sections which should be skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_sections: Option<Vec<String>>,
    /// Package names to skip. Supports glob patterns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_packages: Option<Vec<String>>,
}

#[api(
    properties: {
        "allow-sha1": {
            type: bool,
            default: false,
            optional: true,
        },
        "min-dsa-key-size": {
            type: u64,
            optional: true,
        },
        "min-rsa-key-size": {
            type: u64,
            optional: true,
        },
    },
)]
#[derive(Default, Serialize, Deserialize, Updater, Clone, Debug)]
#[serde(rename_all = "kebab-case")]
/// Weak Cryptography Configuration
pub struct WeakCryptoConfig {
    /// Whether to allow SHA-1 based signatures
    #[serde(default)]
    pub allow_sha1: bool,
    /// Whether to lower the key size cutoff for DSA-based signatures
    #[serde(default)]
    pub min_dsa_key_size: Option<u64>,
    /// Whether to lower the key size cutoff for RSA-based signatures
    #[serde(default)]
    pub min_rsa_key_size: Option<u64>,
}

#[api(
    type: String,
)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Updater)]
#[serde(rename_all = "kebab-case")]
/// Repository metadata format.
pub enum RepositoryType {
    /// Debian/APT repository with a sources.list definition.
    #[default]
    Apt,
    /// RPM-MD repository.
    RpmMd,
}

impl std::fmt::Display for RepositoryType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Apt => "apt",
            Self::RpmMd => "rpm-md",
        })
    }
}

impl std::str::FromStr for RepositoryType {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "apt" => Ok(Self::Apt),
            "rpm-md" => Ok(Self::RpmMd),
            _ => bail!("unknown repository type '{value}' (expected apt or rpm-md)"),
        }
    }
}

#[api(
    properties: {
        id: {
            schema: MIRROR_ID_SCHEMA,
        },
        "repository-type": {
            type: RepositoryType,
            optional: true,
            default: "apt",
            description: "Metadata format for the repository. Older entries default to APT.",
        },
        repository: {
            type: String,
            description: "APT sources.list line or RPM-MD base URL, according to repository-type.",
        },
        architectures: {
            type: Array,
            items: {
                type: String,
                description: "Architecture specifier.",
            },
        },
        "base-dir": {
            type: String,
        },
        "key-path": {
            type: String,
            optional: true,
            description: "Public key used to verify signed repository metadata.",
        },
        "allow-unsigned-metadata": {
            type: bool,
            optional: true,
            default: false,
            description: "Allow RPM-MD repositories without a repomd.xml signature.",
        },
        "verify-mode": {
            type: String,
            description: "How to check files already in the pool: none, size, or full (checksum). Also accepts true (full) and false (none) for compatibility.",
        },
        verify: { alias: "verify-mode" },
        sync: {
            type: bool,
        },
        "use-subscription": {
            schema: USE_SUBSCRIPTION_SCHEMA,
            optional: true,
        },
        "ignore-errors": {
            type: bool,
            optional: true,
            default: false,
        },
        "skip": {
            type: SkipConfig,
        },
        "weak-crypto": {
            type: String,
            optional: true,
            format: &ApiStringFormat::PropertyString(&WeakCryptoConfig::API_SCHEMA),
        },
        "latest-symlink": {
            type: bool,
            optional: true,
            default: true,
        },
        "latest-symlink-name": {
            schema: LATEST_SYMLINK_NAME_SCHEMA,
            optional: true,
        },
        "request-timeout": {
            type: Integer,
            optional: true,
            minimum: 0,
            maximum: 604800,
        },
    }
)]
#[derive(Clone, Debug, Serialize, Deserialize, Updater)]
#[serde(rename_all = "kebab-case")]
/// Configuration entry for a mirrored repository.
pub struct MirrorConfig {
    #[updater(skip)]
    /// Identifier for this entry.
    pub id: String,
    /// APT sources.list line or RPM-MD base URL, according to `repository_type`.
    pub repository: String,
    /// Repository metadata format. Older configuration entries default to APT.
    #[serde(default)]
    pub repository_type: RepositoryType,
    /// List of architectures that should be mirrored.
    pub architectures: Vec<String>,
    /// Path to directory containing mirrored repository pool. Can be shared by multiple mirrors.
    pub base_dir: String,
    /// Path to public key file for verifying repository metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
    /// Allow an RPM-MD repository without a valid repomd.xml signature.
    #[serde(default)]
    pub allow_unsigned_metadata: bool,
    /// Verification mode for cached files (none, size, full).
    pub verify_mode: VerifyMode,
    /// Whether to write new files using FSYNC.
    pub sync: bool,
    /// Use subscription key to access (required for Proxmox Enterprise repositories).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_subscription: Option<ProductType>,
    /// Whether to downgrade download errors to warnings.
    #[serde(default)]
    pub ignore_errors: bool,
    /// Skip package files using these criteria
    #[serde(default, flatten)]
    pub skip: SkipConfig,
    /// Whether to allow using weak cryptography algorithms or parameters, deviating from the default policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weak_crypto: Option<String>,
    /// Whether to maintain a symlink pointing to the last successful snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_symlink: Option<bool>,
    /// Name of the latest-snapshot symlink.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_symlink_name: Option<String>,
    /// Maximum duration of a repository request in seconds, or 0 for no limit. By default, allow
    /// 15 minutes plus the transfer time at 64 KiB/s when the expected file size is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_timeout: Option<u64>,
}

#[api]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
/// Optional mirror properties `config mirror update` can reset to their default.
pub enum DeletableMirrorProperty {
    /// Reset `repository-type` to APT.
    RepositoryType,
    /// Remove the repository verification key path.
    KeyPath,
    /// Disallow unsigned RPM-MD metadata.
    AllowUnsignedMetadata,
    /// Reset `use-subscription`.
    UseSubscription,
    /// Reset `ignore-errors`.
    IgnoreErrors,
    /// Reset `skip-packages`.
    SkipPackages,
    /// Reset `skip-sections`.
    SkipSections,
    /// Reset `weak-crypto`.
    WeakCrypto,
    /// Reset `latest-symlink`.
    LatestSymlink,
    /// Reset `latest-symlink-name`.
    LatestSymlinkName,
    /// Reset `request-timeout`.
    RequestTimeout,
}

impl MirrorConfig {
    /// Returns the symlink name if the latest-symlink feature is enabled, or None if disabled.
    ///
    /// The feature is enabled by default (None is treated as true).
    pub fn get_latest_symlink_name(&self) -> Option<&str> {
        if self.latest_symlink.unwrap_or(true) {
            Some(
                self.latest_symlink_name
                    .as_deref()
                    .unwrap_or(DEFAULT_LATEST_SYMLINK_NAME),
            )
        } else {
            None
        }
    }
}

#[api(
    properties: {
        id: {
            schema: MEDIA_ID_SCHEMA,
        },
        mountpoint: {
            type: String,
        },
        "verify-mode": {
            type: String,
            description: "How to check files already in the pool: none, size, or full (checksum). Also accepts true (full) and false (none) for compatibility.",
        },
        verify: { alias: "verify-mode" },
        sync: {
            type: bool,
        },
        mirrors: {
            type: Array,
            items: {
                schema: MIRROR_ID_SCHEMA,
            },
        },
    }
)]
#[derive(Debug, Serialize, Deserialize, Updater)]
#[serde(rename_all = "kebab-case")]
/// Configuration entry for an external medium.
pub struct MediaConfig {
    #[updater(skip)]
    /// Identifier for this entry.
    pub id: String,
    /// Mountpoint where medium is available on mirroring system.
    pub mountpoint: String,
    /// IDs of the mirrors to sync to the medium.
    pub mirrors: Vec<String>,
    /// Verification mode for cached files (none, size, full).
    pub verify_mode: VerifyMode,
    /// Whether to write new files using FSYNC.
    pub sync: bool,
}

#[api(
    properties: {
        key: {
            schema: PROXMOX_SUBSCRIPTION_KEY_SCHEMA,
        },
        "server-id": {
            schema: PROXMOX_SERVER_ID_SCHEMA,
        },
        description: {
            type: String,
            optional: true,
        },
        info: {
            type: String,
            description: "base64 encoded subscription info - update with 'refresh' command.",
            optional: true,
        },
    },
)]
#[derive(Clone, Debug, Serialize, Deserialize, Updater)]
#[serde(rename_all = "kebab-case")]
/// Subscription key used for accessing enterprise repositories and for offline subscription activation/renewal.
pub struct SubscriptionKey {
    /// Subscription key
    #[updater(skip)]
    pub key: String,
    /// Server ID for this subscription key
    pub server_id: String,
    /// Description, e.g. which system this key is deployed on
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Last Subscription Key state
    #[serde(skip_serializing_if = "Option::is_none")]
    #[updater(skip)]
    pub info: Option<String>,
}

impl From<SubscriptionKey> for ServerBlob {
    fn from(key: SubscriptionKey) -> Self {
        Self {
            key: key.key,
            serverid: key.server_id,
        }
    }
}

impl SubscriptionKey {
    pub fn product(&self) -> ProductType {
        match &self.key[..3] {
            "pve" => ProductType::Pve,
            "pmg" => ProductType::Pmg,
            "pbs" => ProductType::Pbs,
            "pom" => ProductType::Pom,
            _ => unimplemented!(),
        }
    }

    pub fn info(&self) -> Result<Option<SubscriptionInfo>, Error> {
        match self.info.as_ref() {
            Some(info) => {
                let info = proxmox_base64::decode(info)?;
                let info = serde_json::from_slice(&info)?;
                Ok(Some(info))
            }
            None => Ok(None),
        }
    }
}

pub static CONFIG: LazyLock<SectionConfig> = LazyLock::new(init);

fn init() -> SectionConfig {
    let mut config = SectionConfig::new(&MIRROR_ID_SCHEMA);

    let mirror_plugin = SectionConfigPlugin::new(
        "mirror".to_string(),
        Some(String::from("id")),
        const { MirrorConfig::API_SCHEMA.unwrap_any_object_schema() },
    );
    config.register_plugin(mirror_plugin);

    let media_plugin = SectionConfigPlugin::new(
        "medium".to_string(),
        Some(String::from("id")),
        const { MediaConfig::API_SCHEMA.unwrap_any_object_schema() },
    );
    config.register_plugin(media_plugin);

    let key_plugin = SectionConfigPlugin::new(
        "subscription".to_string(),
        Some(String::from("key")),
        const { SubscriptionKey::API_SCHEMA.unwrap_any_object_schema() },
    );
    config.register_plugin(key_plugin);

    config
}

/// Lock guard for guarding modifications of config file.
///
/// Obtained via [lock_config], should only be dropped once config file should no longer be locked.
#[allow(dead_code)]
pub struct ConfigLockGuard(std::fs::File);

/// Get exclusive lock for config file (in order to make or protect against modifications).
pub fn lock_config(path: &str) -> Result<ConfigLockGuard, Error> {
    let path = Path::new(path);

    let (mut path, file) = match (path.parent(), path.file_name()) {
        (Some(parent), Some(file)) => (parent.to_path_buf(), file.to_string_lossy()),
        _ => bail!("Unable to derive lock file name for {path:?}"),
    };
    path.push(format!(".{file}.lock"));

    let file = proxmox_sys::fs::open_file_locked(
        &path,
        std::time::Duration::new(10, 0),
        true,
        CreateOptions::default(),
    )?;
    Ok(ConfigLockGuard(file))
}

/// Read config
pub fn config(path: &str) -> Result<(SectionConfigData, [u8; 32]), Error> {
    let content = proxmox_sys::fs::file_read_optional_string(path)?.unwrap_or_default();

    let digest = openssl::sha::sha256(content.as_bytes());
    let mut data = CONFIG.parse(path, &content)?;
    normalize_verify_mode(&mut data);
    Ok((data, digest))
}

/// Store `verify-mode` under its mode name.
///
/// The `verify` alias of older configuration files renames the key but keeps its boolean value,
/// which the typed entry maps to a mode. Left as it is, it would be written back unchanged by the
/// next update of any entry, and the raw and the typed view of the same entry would disagree.
fn normalize_verify_mode(data: &mut SectionConfigData) {
    for (section_type, value) in data.sections.values_mut() {
        if matches!(section_type.as_str(), "mirror" | "medium")
            && let Some(mode) = value
                .get("verify-mode")
                .and_then(|mode| mode.as_str())
                .and_then(|mode| mode.parse::<VerifyMode>().ok())
        {
            value["verify-mode"] = mode.to_string().into();
        }
    }
}

/// Write config (and verify data matches schema!)
pub fn save_config(path: &str, data: &SectionConfigData) -> Result<(), Error> {
    let raw = CONFIG.write(path, data)?;
    replace_file(path, raw.as_bytes(), CreateOptions::default(), true)
}
