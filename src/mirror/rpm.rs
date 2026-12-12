use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};

use anyhow::{Error, bail, format_err};
use flate2::read::GzDecoder;
use globset::{Glob, GlobSetBuilder};
use openssl::sha::sha256;
use proxmox_apt::deb822::CheckSums;
use proxmox_http::{HttpClient, ProxyConfig};
use proxmox_schema::{ApiType, Schema};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::config::{MirrorConfig, WeakCryptoConfig};
use crate::helpers::{self, http};
use crate::pool::{Pool, PoolLockGuard, VerifiedFile, verify_all_checksums};
use crate::types::VerifyMode;

use super::{FetchResult, MirrorProgress, mirror_dir, pool};

const MAX_METADATA_SIZE: usize = 1024 * 1024 * 1024;
const MAX_REPOMD_SIZE: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) struct Package {
    pub name: String,
    pub architecture: String,
    pub evr: String,
    pub size: usize,
    pub href: String,
    pub checksums: CheckSums,
}

#[derive(Default)]
struct RepoData {
    kind: Option<String>,
    checksum: Option<CheckSums>,
    open_checksum: Option<CheckSums>,
    href: Option<String>,
    size: Option<usize>,
    open_size: Option<usize>,
}

struct Metadata {
    kind: String,
    href: String,
    checksum: CheckSums,
    open_checksum: Option<CheckSums>,
    size: Option<usize>,
    open_size: Option<usize>,
}

fn xml_name(event: &BytesStart<'_>) -> String {
    String::from_utf8_lossy(event.local_name().as_ref()).into_owned()
}

fn attribute(
    event: &BytesStart<'_>,
    name: &[u8],
    reader: &Reader<impl Read>,
) -> Result<Option<String>, Error> {
    for attribute in event.attributes() {
        let attribute = attribute?;
        if attribute.key.local_name().as_ref() == name {
            return Ok(Some(
                attribute
                    .decode_and_unescape_value(reader.decoder())?
                    .into_owned(),
            ));
        }
    }
    Ok(None)
}

fn xml_text(bytes: &[u8]) -> Result<String, Error> {
    let decoded = std::str::from_utf8(bytes)?;
    Ok(quick_xml::escape::unescape(decoded)?.into_owned())
}

fn parse_checksum(algorithm: &str, value: &str) -> Result<CheckSums, Error> {
    let decoded = hex::decode(value.trim())?;
    match algorithm.to_ascii_lowercase().as_str() {
        "sha256" if decoded.len() == 32 => {
            let mut checksum = [0; 32];
            checksum.copy_from_slice(&decoded);
            Ok(CheckSums {
                sha256: Some(checksum),
                ..Default::default()
            })
        }
        "sha512" if decoded.len() == 64 => {
            let mut checksum = [0; 64];
            checksum.copy_from_slice(&decoded);
            Ok(CheckSums {
                sha512: Some(checksum),
                ..Default::default()
            })
        }
        "sha256" | "sha512" => bail!("invalid {algorithm} checksum length"),
        _ => bail!("unsupported or insecure checksum algorithm '{algorithm}'"),
    }
}

fn parse_repomd(data: &[u8]) -> Result<Vec<Metadata>, Error> {
    let mut reader = Reader::from_reader(data);
    reader.config_mut().trim_text(true);
    let mut buffer = Vec::new();
    let mut entries = Vec::new();
    let mut current: Option<RepoData> = None;
    let mut field: Option<(String, String)> = None;
    let mut text = String::new();

    loop {
        match reader.read_event_into(&mut buffer)? {
            Event::Start(event) => {
                let name = xml_name(&event);
                match name.as_str() {
                    "data" => {
                        current = Some(RepoData {
                            kind: attribute(&event, b"type", &reader)?,
                            ..Default::default()
                        });
                    }
                    "checksum" | "open-checksum" => {
                        let algorithm = attribute(&event, b"type", &reader)?
                            .ok_or_else(|| format_err!("repomd checksum has no type"))?;
                        field = Some((name, algorithm));
                        text.clear();
                    }
                    "location" => {
                        if let Some(current) = current.as_mut() {
                            current.href = attribute(&event, b"href", &reader)?;
                        }
                    }
                    "size" | "open-size" => {
                        field = Some((name, String::new()));
                        text.clear();
                    }
                    _ => {}
                }
            }
            Event::Empty(event) => {
                let name = xml_name(&event);
                match name.as_str() {
                    "location" => {
                        if let Some(current) = current.as_mut() {
                            current.href = attribute(&event, b"href", &reader)?;
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(event) if field.is_some() => {
                text.push_str(&xml_text(event.as_ref())?);
            }
            Event::End(event) => {
                let name = String::from_utf8_lossy(event.local_name().as_ref()).into_owned();
                if let Some((field_name, algorithm)) = field.as_ref()
                    && name == *field_name
                {
                    if let Some(current) = current.as_mut() {
                        match field_name.as_str() {
                            "checksum" => {
                                current.checksum = Some(parse_checksum(algorithm, &text)?)
                            }
                            "open-checksum" => {
                                current.open_checksum = Some(parse_checksum(algorithm, &text)?)
                            }
                            "size" => current.size = Some(text.trim().parse()?),
                            "open-size" => current.open_size = Some(text.trim().parse()?),
                            _ => unreachable!(),
                        }
                    }
                    field = None;
                }
                if name == "data"
                    && let Some(data) = current.take()
                {
                    entries.push(Metadata {
                        kind: data.kind.unwrap_or_default(),
                        href: data
                            .href
                            .ok_or_else(|| format_err!("repomd data entry has no location"))?,
                        checksum: data
                            .checksum
                            .ok_or_else(|| format_err!("repomd data entry has no checksum"))?,
                        open_checksum: data.open_checksum,
                        size: data.size,
                        open_size: data.open_size,
                    });
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }

    Ok(entries)
}

fn metadata_kind(metadata: &Metadata) -> (&str, &str) {
    (&metadata.kind, &metadata.href)
}

fn parse_primary(data: &[u8]) -> Result<Vec<Package>, Error> {
    let mut reader = Reader::from_reader(data);
    reader.config_mut().trim_text(true);
    let mut buffer = Vec::new();
    let mut packages = Vec::new();
    let mut current: Option<Package> = None;
    let mut text_field: Option<String> = None;
    let mut text = String::new();
    let mut version: Option<(String, String, String)> = None;
    let mut checksum_algorithm: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buffer)? {
            Event::Start(event) => {
                let name = xml_name(&event);
                match name.as_str() {
                    "package" => {
                        current = Some(Package {
                            name: String::new(),
                            architecture: String::new(),
                            evr: String::new(),
                            size: 0,
                            href: String::new(),
                            checksums: CheckSums::default(),
                        });
                    }
                    "name" | "arch" => {
                        text_field = Some(name);
                        text.clear();
                    }
                    "version" => {
                        version = Some((
                            attribute(&event, b"epoch", &reader)?.unwrap_or_default(),
                            attribute(&event, b"ver", &reader)?.unwrap_or_default(),
                            attribute(&event, b"rel", &reader)?.unwrap_or_default(),
                        ));
                    }
                    "checksum" => {
                        checksum_algorithm = Some(
                            attribute(&event, b"type", &reader)?
                                .ok_or_else(|| format_err!("RPM package checksum has no type"))?,
                        );
                        text_field = Some(name);
                        text.clear();
                    }
                    "location" => {
                        if let Some(current) = current.as_mut() {
                            current.href = attribute(&event, b"href", &reader)?
                                .ok_or_else(|| format_err!("RPM package has no location"))?;
                        }
                    }
                    "size" => {
                        if let Some(current) = current.as_mut() {
                            current.size = attribute(&event, b"package", &reader)?
                                .ok_or_else(|| format_err!("RPM package has no size"))?
                                .parse()?;
                        }
                    }
                    _ => {}
                }
            }
            Event::Empty(event) => match xml_name(&event).as_str() {
                "version" => {
                    version = Some((
                        attribute(&event, b"epoch", &reader)?.unwrap_or_default(),
                        attribute(&event, b"ver", &reader)?.unwrap_or_default(),
                        attribute(&event, b"rel", &reader)?.unwrap_or_default(),
                    ));
                }
                "location" => {
                    if let Some(current) = current.as_mut() {
                        current.href = attribute(&event, b"href", &reader)?
                            .ok_or_else(|| format_err!("RPM package has no location"))?;
                    }
                }
                "size" => {
                    if let Some(current) = current.as_mut() {
                        current.size = attribute(&event, b"package", &reader)?
                            .ok_or_else(|| format_err!("RPM package has no size"))?
                            .parse()?;
                    }
                }
                _ => {}
            },
            Event::Text(event) if text_field.is_some() => {
                text.push_str(&xml_text(event.as_ref())?);
            }
            Event::End(event) => {
                let name = String::from_utf8_lossy(event.local_name().as_ref()).into_owned();
                if name == "name" {
                    if let Some(current) = current.as_mut() {
                        current.name = text.clone();
                    }
                    text_field = None;
                } else if name == "arch" {
                    if let Some(current) = current.as_mut() {
                        current.architecture = text.clone();
                    }
                    text_field = None;
                } else if name == "checksum" {
                    if let Some(current) = current.as_mut() {
                        current.checksums = parse_checksum(
                            checksum_algorithm.as_deref().unwrap_or_default(),
                            &text,
                        )?;
                    }
                    checksum_algorithm = None;
                    text_field = None;
                } else if name == "package"
                    && let Some(mut package) = current.take()
                {
                    let (epoch, ver, rel) = version
                        .take()
                        .ok_or_else(|| format_err!("RPM package has no version"))?;
                    if package.name.is_empty()
                        || package.architecture.is_empty()
                        || ver.is_empty()
                        || rel.is_empty()
                        || package.href.is_empty()
                        || package.size == 0
                    {
                        bail!("RPM package primary record is incomplete");
                    }
                    package.evr = if epoch.is_empty() || epoch == "0" {
                        format!("{ver}-{rel}")
                    } else {
                        format!("{epoch}:{ver}-{rel}")
                    };
                    validate_relative_path(&package.href)?;
                    packages.push(package);
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }

    Ok(packages)
}

fn validate_relative_path(path: &str) -> Result<(), Error> {
    if path.is_empty() || path.contains('\\') || path.contains('?') || path.contains('#') {
        bail!("invalid repository-relative path '{path}'");
    }
    let parsed = Path::new(path);
    if parsed.is_absolute()
        || parsed
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("repository path '{path}' is not a safe relative path");
    }
    Ok(())
}

fn weak_crypto(config: &MirrorConfig) -> Result<WeakCryptoConfig, Error> {
    match config.weak_crypto.as_deref() {
        Some(value) => {
            let value = (WeakCryptoConfig::API_SCHEMA as Schema).parse_property_string(value)?;
            Ok(serde_json::from_value(value)?)
        }
        None => Ok(WeakCryptoConfig::default()),
    }
}

fn checksums_for_bytes(data: &[u8]) -> CheckSums {
    CheckSums {
        sha256: Some(sha256(data)),
        ..Default::default()
    }
}

fn baseurl(config: &MirrorConfig) -> Result<String, Error> {
    let value = config.repository.trim_end_matches('/');
    if !(value.starts_with("http://") || value.starts_with("https://")) {
        bail!("RPM-MD base URL must use http:// or https://");
    }
    if value.contains('?') || value.contains('#') {
        bail!("RPM-MD base URL must not contain a query or fragment");
    }
    Ok(value.to_string())
}

fn request(
    uri: &str,
    size: Option<usize>,
    config: &MirrorConfig,
    auth: Option<&str>,
) -> Result<Box<dyn Read>, Error> {
    let proxy = ProxyConfig::from_proxy_env()?;
    let client = http::repository_client(proxy, size, config.request_timeout);
    let headers = auth.map(|auth| {
        let mut headers = HashMap::new();
        headers.insert("Authorization".to_string(), auth.to_string());
        headers
    });
    let response = client.get(uri, headers.as_ref())?;
    let status = response.status();
    if !status.is_success() {
        bail!("GET '{uri}' returned HTTP status {status}");
    }
    let reader: Box<dyn Read> = response.into_body();
    Ok(reader)
}

fn fetch_bytes(
    uri: &str,
    expected_size: Option<usize>,
    max_size: usize,
    config: &MirrorConfig,
    auth: Option<&str>,
) -> Result<(Vec<u8>, usize), Error> {
    let reader = request(uri, expected_size, config, auth)?;
    let mut reader = reader.take(max_size as u64 + 1);
    let mut data = Vec::new();
    reader.read_to_end(&mut data)?;
    if data.len() > max_size {
        bail!("'{uri}' exceeds the {max_size}-byte metadata limit");
    }
    if let Some(expected_size) = expected_size
        && data.len() != expected_size
    {
        bail!(
            "'{uri}' has size {}, but metadata declares {expected_size}",
            data.len()
        );
    }
    let fetched = data.len();
    Ok((data, fetched))
}

fn fetch_signature(
    uri: &str,
    config: &MirrorConfig,
    auth: Option<&str>,
) -> Result<Option<Vec<u8>>, Error> {
    let proxy = ProxyConfig::from_proxy_env()?;
    let client = http::repository_client(proxy, None, config.request_timeout)
        .with_http_status_as_error(false);
    let headers = auth.map(|auth| {
        let mut headers = HashMap::new();
        headers.insert("Authorization".to_string(), auth.to_string());
        headers
    });
    let response = client.get(uri, headers.as_ref())?;
    if response.status().as_u16() == 404 {
        return Ok(None);
    }
    if !response.status().is_success() {
        bail!("GET '{uri}' returned HTTP status {}", response.status());
    }
    let reader: Box<dyn Read> = response.into_body();
    let mut reader = reader.take(1024 * 1024 + 1);
    let mut signature = Vec::new();
    reader.read_to_end(&mut signature)?;
    if signature.len() > 1024 * 1024 {
        bail!("'{uri}' exceeds the 1 MiB signature limit");
    }
    Ok(Some(signature))
}

fn verify_repomd(
    config: &MirrorConfig,
    repomd: &[u8],
    signature: Option<&[u8]>,
) -> Result<(), Error> {
    match signature {
        Some(signature) => {
            let key_path = config
                .key_path
                .as_deref()
                .ok_or_else(|| format_err!("signed RPM-MD repositories require 'key-path'"))?;
            let key = proxmox_sys::fs::file_get_contents(Path::new(key_path))?;
            helpers::verify_signature(repomd, &key, Some(signature), &weak_crypto(config)?)?;
            println!("Verified repomd.xml signature");
        }
        None if config.allow_unsigned_metadata => {
            eprintln!("Warning: accepting unsigned RPM-MD metadata by configuration");
        }
        None => bail!(
            "RPM-MD repository has no repomd.xml.asc signature; set allow-unsigned-metadata \
             only if this repository is trusted by other means"
        ),
    }
    Ok(())
}

fn decode_metadata(path: &str, compressed: &[u8]) -> Result<Vec<u8>, Error> {
    let reader: Box<dyn Read + '_> = if path.ends_with(".gz") {
        Box::new(GzDecoder::new(compressed))
    } else if path.ends_with(".xz") || path.ends_with(".lzma") {
        Box::new(xz2::read::XzDecoder::new_multi_decoder(compressed))
    } else if path.ends_with(".bz2") {
        Box::new(bzip2::read::BzDecoder::new(compressed))
    } else if path.ends_with(".zst") || path.ends_with(".zstd") {
        Box::new(zstd::stream::read::Decoder::new(compressed)?)
    } else if path.ends_with(".zck") {
        bail!("zchunk-compressed RPM metadata is not supported");
    } else {
        Box::new(compressed)
    };
    let mut data = Vec::new();
    reader
        .take(MAX_METADATA_SIZE as u64 + 1)
        .read_to_end(&mut data)?;
    if data.len() > MAX_METADATA_SIZE {
        bail!("decompressed metadata exceeds the configured size limit");
    }
    Ok(data)
}

fn cached_metadata(
    pool: &Pool,
    checksum: &CheckSums,
    expected_size: Option<usize>,
    relative_path: &Path,
    dry_run: bool,
) -> Result<Option<Vec<u8>>, Error> {
    let lock = pool.lock_shared()?;
    if !lock.contains_verified(checksum)? {
        return Ok(None);
    }
    let data = pool.get_contents(checksum, true)?;
    if expected_size.is_some_and(|size| size != data.len()) {
        eprintln!(
            "Warning: cached metadata at {relative_path:?} has a different size; checksum is valid"
        );
    }
    if !dry_run {
        lock.link_file(checksum, relative_path)?;
    }
    Ok(Some(data))
}

fn store_metadata(
    pool: &Pool,
    checksum: &CheckSums,
    relative_path: &Path,
    data: &[u8],
    config: &MirrorConfig,
    dry_run: bool,
) -> Result<(), Error> {
    if dry_run {
        return Ok(());
    }
    let lock = pool.lock_shared()?;
    lock.add_file(data, checksum, config.sync)?;
    lock.link_file(checksum, relative_path)?;
    Ok(())
}

fn package_checksums(
    pool_lock: &PoolLockGuard<'_>,
    config: &MirrorConfig,
    pkg: &Package,
) -> Result<bool, Error> {
    match config.verify_mode {
        VerifyMode::Full => pool_lock.contains_verified(&pkg.checksums),
        VerifyMode::Size => pool_lock.contains_with_size(&pkg.checksums, pkg.size),
        VerifyMode::None => Ok(pool_lock.contains(&pkg.checksums)),
    }
}

fn package_path(prefix: &Path, href: &str) -> PathBuf {
    prefix.join(href)
}

fn select_packages(
    config: &MirrorConfig,
    packages: Vec<Package>,
    progress: &mut MirrorProgress,
) -> Result<Vec<Package>, Error> {
    let skip_globs = if let Some(patterns) = &config.skip.skip_packages {
        let mut builder = GlobSetBuilder::new();
        for pattern in patterns {
            builder.add(Glob::new(pattern)?);
        }
        Some(builder.build()?)
    } else {
        None
    };

    let mut selected = Vec::new();
    for package in packages {
        if package.architecture != "noarch" && !config.architectures.contains(&package.architecture)
        {
            continue;
        }
        if skip_globs
            .as_ref()
            .is_some_and(|globs| globs.is_match(&package.name))
        {
            progress.skip_count += 1;
            progress.skip_bytes += package.size;
            continue;
        }
        validate_relative_path(&package.href)?;
        selected.push(package);
    }
    Ok(selected)
}

fn fetch_package(
    config: &MirrorConfig,
    auth: Option<&str>,
    baseurl: &str,
    package: &Package,
    download_dir: &Path,
) -> Result<VerifiedFile, Error> {
    let uri = format!("{baseurl}/{}", package.href);
    let reader = request(&uri, Some(package.size), config, auth)?;
    let mut reader = reader.take(package.size as u64 + 1);
    let verified = VerifiedFile::write(&mut reader, &package.checksums, download_dir, config.sync)?;
    if verified.len() != package.size as u64 {
        bail!(
            "'{uri}' has size {}, but primary metadata declares {}",
            verified.len(),
            package.size
        );
    }
    Ok(verified)
}

fn download_missing(
    config: &MirrorConfig,
    auth: Option<&str>,
    baseurl: &str,
    packages: &[Package],
    prefix: &Path,
    download_dir: &Path,
    max_downloads: usize,
    progress: &mut MirrorProgress,
) -> Result<(), Error> {
    let count = packages.len();
    if count == 0 {
        return Ok(());
    }
    let next = AtomicUsize::new(0);
    let workers = max_downloads.clamp(1, 4).min(count);
    let (tx, rx) = mpsc::channel();
    let (token_tx, token_rx) = mpsc::sync_channel::<()>(workers);
    for _ in 0..workers {
        token_tx.send(())?;
    }
    let tokens = Mutex::new(token_rx);
    let pool = pool(config)?;
    let mut failure = None;
    std::thread::scope(|scope| -> Result<(), Error> {
        let token_tx = token_tx;
        for _ in 0..workers {
            let tx = tx.clone();
            let next = &next;
            let tokens = &tokens;
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(package) = packages.get(index) else {
                        break;
                    };
                    let token = match tokens.lock() {
                        Ok(tokens) => tokens.recv(),
                        Err(_) => break,
                    };
                    if token.is_err() {
                        break;
                    }
                    let result = fetch_package(config, auth, baseurl, package, download_dir);
                    if tx.send((index, result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (index, result) in rx {
            match result {
                Ok(file) => {
                    let package = &packages[index];
                    let lock = pool.lock_shared()?;
                    lock.add_verified_file(&file, &package.checksums, config.sync)?;
                    lock.link_file(&package.checksums, &package_path(prefix, &package.href))?;
                    progress.total.update(&FetchResult {
                        data: Vec::new(),
                        fetched: package.size,
                    });
                }
                Err(err) if config.ignore_errors => {
                    let msg = format!(
                        "Failed to fetch RPM package '{}' - {err}",
                        packages[index].href
                    );
                    eprintln!("{msg}");
                    progress.warnings.push(msg);
                }
                Err(err) => {
                    if failure.is_none() {
                        failure = Some((index, err));
                    }
                }
            }
            let _ = token_tx.send(());
        }
        Ok(())
    })?;
    if let Some((index, err)) = failure {
        return Err(format_err!(
            "failed to fetch RPM package '{}' - {err}",
            packages[index].href
        ));
    }
    Ok(())
}

pub(super) fn create_snapshot(
    config: &MirrorConfig,
    prefix: &Path,
    dry_run: bool,
    auth: Option<&str>,
    max_downloads: usize,
    progress: &mut MirrorProgress,
) -> Result<(), Error> {
    validate_config(config)?;
    let baseurl = baseurl(config)?;
    let pool = pool(config)?;
    let repodata_path = Path::new(prefix).join("repodata");
    let repomd_url = format!("{baseurl}/repodata/repomd.xml");
    let (repomd, fetched) = fetch_bytes(&repomd_url, None, MAX_REPOMD_SIZE, config, auth)?;
    progress.total.update(&FetchResult {
        data: Vec::new(),
        fetched,
    });
    let signature = fetch_signature(&format!("{baseurl}/repodata/repomd.xml.asc"), config, auth)?;
    verify_repomd(config, &repomd, signature.as_deref())?;

    let repomd_checksums = checksums_for_bytes(&repomd);
    store_metadata(
        &pool,
        &repomd_checksums,
        &repodata_path.join("repomd.xml"),
        &repomd,
        config,
        dry_run,
    )?;
    if let Some(signature) = signature {
        let checksum = checksums_for_bytes(&signature);
        store_metadata(
            &pool,
            &checksum,
            &repodata_path.join("repomd.xml.asc"),
            &signature,
            config,
            dry_run,
        )?;
    }

    let metadata = parse_repomd(&repomd)?;
    let mut seen = BTreeMap::<String, CheckSums>::new();
    let mut packages = Vec::new();
    let mut primary_found = false;
    for metadata in metadata {
        let (kind, href) = metadata_kind(&metadata);
        validate_relative_path(href)?;
        if let Some(existing) = seen.get(href) {
            if existing != &metadata.checksum {
                bail!("repomd references '{href}' with conflicting checksums");
            }
        } else {
            seen.insert(href.to_string(), metadata.checksum.clone());
        }
        let relative_path = prefix.join(href);
        let uri = format!("{baseurl}/{href}");
        let compressed = if let Some(data) = cached_metadata(
            &pool,
            &metadata.checksum,
            metadata.size,
            &relative_path,
            dry_run,
        )? {
            data
        } else {
            let (data, fetched) =
                fetch_bytes(&uri, metadata.size, MAX_METADATA_SIZE, config, auth)?;
            verify_all_checksums(&metadata.checksum, &data)
                .map_err(|err| format_err!("metadata '{href}' checksum mismatch - {err}"))?;
            store_metadata(
                &pool,
                &metadata.checksum,
                &relative_path,
                &data,
                config,
                dry_run,
            )?;
            progress.total.update(&FetchResult {
                data: Vec::new(),
                fetched,
            });
            data
        };
        if kind == "primary" {
            if primary_found {
                bail!("repomd contains more than one primary metadata entry");
            }
            primary_found = true;
            let open = decode_metadata(href, &compressed)?;
            if let Some(checksum) = &metadata.open_checksum {
                verify_all_checksums(checksum, &open).map_err(|err| {
                    format_err!("primary metadata open checksum mismatch - {err}")
                })?;
            }
            if metadata.open_size.is_some_and(|size| size != open.len()) {
                bail!("primary metadata open size does not match repomd");
            }
            packages = parse_primary(&open)?;
        }
    }
    if !primary_found {
        bail!("repomd does not reference primary metadata");
    }

    let selected = select_packages(config, packages, progress)?;
    println!(
        "RPM-MD primary metadata: {} package(s) for configured architectures",
        selected.len()
    );

    let mut missing = Vec::new();
    for package in selected {
        let full_path = package_path(prefix, &package.href);
        let lock = pool.lock_shared()?;
        let cached = package_checksums(&lock, config, &package).unwrap_or_else(|err| {
            eprintln!(
                "Warning: cached RPM '{}' is unusable, fetching it again - {err}",
                package.href
            );
            false
        });
        if cached {
            if !dry_run {
                lock.link_file(&package.checksums, &full_path)?;
            }
            progress.total.update(&FetchResult {
                data: Vec::new(),
                fetched: 0,
            });
        } else if dry_run {
            println!(
                "(dry-run) GET missing '{}/{}' ({} bytes)",
                baseurl, package.href, package.size
            );
            progress.dry_run.update(&FetchResult {
                data: Vec::new(),
                fetched: package.size,
            });
        } else {
            missing.push(package);
        }
    }
    if !dry_run && !missing.is_empty() {
        println!(
            "Downloading {} RPM package(s) using up to {} thread(s)",
            missing.len(),
            max_downloads.clamp(1, 4)
        );
        download_missing(
            config,
            auth,
            &baseurl,
            &missing,
            prefix,
            &mirror_dir(config).join(super::DOWNLOAD_DIR),
            max_downloads,
            progress,
        )?;
    }
    Ok(())
}

pub(super) fn validate_config(config: &MirrorConfig) -> Result<(), Error> {
    baseurl(config)?;
    if !config.allow_unsigned_metadata && config.key_path.is_none() {
        bail!("RPM-MD mirrors require 'key-path' unless unsigned metadata is explicitly allowed");
    }
    if config
        .skip
        .skip_sections
        .as_ref()
        .is_some_and(|sections| !sections.is_empty())
    {
        bail!("skip-sections is not supported for RPM-MD repositories; use skip-packages");
    }
    weak_crypto(config)?;
    Ok(())
}

pub(super) fn collect_packages(
    snapshot_dir: &Path,
    source: bool,
) -> Result<BTreeMap<String, std::collections::BTreeSet<String>>, Error> {
    let repomd = snapshot_dir.join("repodata/repomd.xml");
    let data = std::fs::read(&repomd)
        .map_err(|err| format_err!("failed to read RPM-MD metadata {repomd:?} - {err}"))?;
    let metadata = parse_repomd(&data)?;
    let primary = metadata
        .iter()
        .find(|metadata| metadata_kind(metadata).0 == "primary")
        .ok_or_else(|| format_err!("repomd has no primary metadata"))?;
    let (_, href) = metadata_kind(primary);
    validate_relative_path(href)?;
    let path = snapshot_dir.join(href);
    let compressed = std::fs::read(&path)?;
    verify_all_checksums(&primary.checksum, &compressed)?;
    let open = decode_metadata(href, &compressed)?;
    if let Some(checksum) = &primary.open_checksum {
        verify_all_checksums(checksum, &open)?;
    }
    let mut packages = BTreeMap::new();
    for package in parse_primary(&open)? {
        let is_source = matches!(package.architecture.as_str(), "src" | "nosrc");
        if source != is_source {
            continue;
        }
        let name = if is_source {
            package.name
        } else {
            format!("{}:{}", package.name, package.architecture)
        };
        packages
            .entry(name)
            .or_insert_with(std::collections::BTreeSet::new)
            .insert(package.evr);
    }
    Ok(packages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RepositoryType, SkipConfig};

    fn checksums(data: &[u8]) -> String {
        hex::encode(sha256(data))
    }

    #[test]
    fn parse_repomd_reads_primary_reference_and_checksums() {
        let xml = format!(
            r#"<repomd><data type="primary"><checksum type="sha256">{}</checksum><open-checksum type="sha256">{}</open-checksum><location href="repodata/primary.xml.gz"/><size>12</size><open-size>34</open-size></data></repomd>"#,
            checksums(b"compressed"),
            checksums(b"plain")
        );
        let parsed = parse_repomd(xml.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            metadata_kind(&parsed[0]),
            ("primary", "repodata/primary.xml.gz")
        );
        assert_eq!(parsed[0].size, Some(12));
        assert_eq!(parsed[0].open_size, Some(34));
    }

    #[test]
    fn parse_repomd_rejects_invalid_sizes_and_allows_missing_sizes() {
        let entry = format!(
            r#"<repomd><data type="primary"><checksum type="sha256">{}</checksum><location href="repodata/primary.xml.gz"/>{{}}</data></repomd>"#,
            checksums(b"compressed")
        );
        let xml = entry.replace("{}", "");
        let parsed = parse_repomd(xml.as_bytes()).unwrap();
        assert_eq!(parsed[0].size, None);
        assert_eq!(parsed[0].open_size, None);
        for size in ["<size>invalid</size>", "<open-size>-1</open-size>"] {
            assert!(parse_repomd(entry.replace("{}", size).as_bytes()).is_err());
        }
    }

    #[test]
    fn parse_primary_reads_evr_architecture_and_package_checksum() {
        let rpm = b"rpm payload";
        let xml = format!(
            r#"<metadata><package type="rpm"><name>demo</name><arch>x86_64</arch><version epoch="1" ver="2.4" rel="3"/><checksum type="sha256">{}</checksum><location href="Packages/d/demo.rpm"/><size package="{}"/></package></metadata>"#,
            checksums(rpm),
            rpm.len()
        );
        let parsed = parse_primary(xml.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].evr, "1:2.4-3");
        assert_eq!(parsed[0].architecture, "x86_64");
        assert_eq!(parsed[0].size, rpm.len());
        verify_all_checksums(&parsed[0].checksums, rpm).unwrap();
    }

    #[test]
    fn rejects_unsafe_package_paths_and_weak_checksums() {
        assert!(validate_relative_path("../outside.rpm").is_err());
        assert!(parse_checksum("sha1", &"0".repeat(40)).is_err());
    }

    fn mirror_config(allow_unsigned_metadata: bool) -> MirrorConfig {
        MirrorConfig {
            id: "rpm-test".to_string(),
            repository: "https://example.invalid/repo".to_string(),
            repository_type: RepositoryType::RpmMd,
            architectures: vec!["x86_64".to_string()],
            base_dir: "/tmp".to_string(),
            key_path: None,
            allow_unsigned_metadata,
            verify_mode: VerifyMode::None,
            sync: false,
            use_subscription: None,
            ignore_errors: false,
            skip: SkipConfig::default(),
            weak_crypto: None,
            latest_symlink: None,
            latest_symlink_name: None,
            request_timeout: None,
        }
    }

    #[test]
    fn unsigned_metadata_requires_explicit_opt_in() {
        let config = mirror_config(true);
        verify_repomd(&config, b"<repomd/>", None).unwrap();

        let config = mirror_config(false);
        assert!(verify_repomd(&config, b"<repomd/>", None).is_err());
    }

    #[test]
    fn architecture_selection_excludes_unconfigured_rpms() {
        let xml = format!(
            r#"<metadata><package type="rpm"><name>demo</name><arch>x86_64</arch><version epoch="0" ver="1" rel="1"/><checksum type="sha256">{}</checksum><location href="Packages/demo-x86_64.rpm"/><size package="1"/></package><package type="rpm"><name>demo</name><arch>noarch</arch><version epoch="0" ver="1" rel="1"/><checksum type="sha256">{}</checksum><location href="Packages/demo-noarch.rpm"/><size package="1"/></package><package type="rpm"><name>demo</name><arch>aarch64</arch><version epoch="0" ver="1" rel="1"/><checksum type="sha256">{}</checksum><location href="Packages/demo-aarch64.rpm"/><size package="1"/></package></metadata>"#,
            checksums(b"x"),
            checksums(b"x"),
            checksums(b"x"),
        );
        let config = mirror_config(false);
        let mut progress = MirrorProgress {
            warnings: Vec::new(),
            dry_run: crate::Progress::new(),
            total: crate::Progress::new(),
            skip_count: 0,
            skip_bytes: 0,
        };
        let selected = select_packages(
            &config,
            parse_primary(xml.as_bytes()).unwrap(),
            &mut progress,
        )
        .unwrap();
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].architecture, "x86_64");
        assert_eq!(selected[1].architecture, "noarch");
    }
}
