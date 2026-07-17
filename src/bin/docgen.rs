use anyhow::{Error, bail};
use proxmox_offline_mirror::config;
use proxmox_offline_mirror::types::{
    GcSummary, LatestSymlinkEntry, MirrorGcSummary, MirrorPruneSummary, MirrorSnapshotList,
    PackageDelta, PackageDiff, PoolVerifySummary, PruneEntry, PruneSummary,
    SnapshotChangedFileEntry, SnapshotFileDiff, SnapshotFileEntry, SnapshotListSummary,
    SnapshotNameEntry, SnapshotPackageDiff, SnapshotRemovalSummary, VerifySummary,
};

use proxmox_schema::{ApiType, Schema};
use proxmox_section_config::dump_section_config;

fn get_args() -> (String, Vec<String>) {
    let mut args = std::env::args();
    let prefix = args.next().unwrap();
    let prefix = prefix.rsplit('/').next().unwrap().to_string(); // without path
    let args: Vec<String> = args.collect();

    (prefix, args)
}

/// Name a schema uses in a JSON document.
///
/// `proxmox-schema`'s own formatters render for the CLI and configuration files, where an array
/// is a repeatable argument and prints as `<object>` plus a "can be specified more than once"
/// note. Neither is true of a JSON document, so spell the JSON types out here instead.
fn json_type_text(schema: &Schema) -> String {
    match schema {
        Schema::Null => "null".to_string(),
        Schema::Boolean(_) => "boolean".to_string(),
        Schema::Integer(_) => "integer".to_string(),
        Schema::Number(_) => "number".to_string(),
        Schema::String(_) => "string".to_string(),
        Schema::Object(_) | Schema::AllOf(_) | Schema::OneOf(_) => "object".to_string(),
        Schema::Array(array) => format!("array of {}", json_type_text(array.items)),
    }
}

/// The description of any schema variant, for the one-line property summary.
fn description_of(schema: &Schema) -> &'static str {
    match schema {
        Schema::Null => "",
        Schema::Boolean(s) => s.description,
        Schema::Integer(s) => s.description,
        Schema::Number(s) => s.description,
        Schema::String(s) => s.description,
        Schema::Object(s) => s.description,
        Schema::Array(s) => s.description,
        Schema::AllOf(s) => s.description,
        Schema::OneOf(s) => s.description,
    }
}

/// Render one document type as a ReST definition list.
///
/// Array-valued properties describe their element type inline; the element object itself gets its
/// own section, as this does not recurse.
fn dump_document(schema: &Schema) -> String {
    let mut out = String::new();
    let object = schema.unwrap_any_object_schema();

    if !object.description().is_empty() {
        out.push_str(object.description());
        out.push_str("\n\n");
    }

    for (name, optional, property) in object.properties() {
        let optional = if *optional { ", optional" } else { "" };
        // a description spanning several lines has to stay indented, or it ends the definition
        let description = description_of(property).replace('\n', "\n  ");
        out.push_str(&format!(
            "``{name}`` : ``{}``{optional}\n  {description}\n",
            json_type_text(property),
        ));
    }

    out
}

/// Dump the output schemas of the commands supporting `--output-format json` as a ReST
/// fragment, meant to be included from a static documentation page. Nested object types get
/// their own section, as [`dump_document`] does not recurse into array items.
fn dump_output_schemas() -> String {
    let sections: &[(&str, &Schema)] = &[
        ("``mirror snapshot list``", &SnapshotListSummary::API_SCHEMA),
        (
            "``mirror snapshot list``: entries of ``mirrors``",
            &MirrorSnapshotList::API_SCHEMA,
        ),
        (
            "``mirror snapshot list``: entries of ``names``",
            &SnapshotNameEntry::API_SCHEMA,
        ),
        (
            "``mirror snapshot list``: ``latest-symlink``",
            &LatestSymlinkEntry::API_SCHEMA,
        ),
        (
            "``mirror snapshot remove``",
            &SnapshotRemovalSummary::API_SCHEMA,
        ),
        (
            "``mirror snapshot prune`` and ``prune-all``",
            &PruneSummary::API_SCHEMA,
        ),
        (
            "``mirror snapshot prune``: entries of ``mirrors``",
            &MirrorPruneSummary::API_SCHEMA,
        ),
        (
            "``mirror snapshot prune``: entries of ``snapshots``",
            &PruneEntry::API_SCHEMA,
        ),
        ("``mirror gc``", &GcSummary::API_SCHEMA),
        (
            "``mirror gc``: entries of ``mirrors``",
            &MirrorGcSummary::API_SCHEMA,
        ),
        ("``mirror verify``", &VerifySummary::API_SCHEMA),
        (
            "``mirror verify``: entries of ``pools``",
            &PoolVerifySummary::API_SCHEMA,
        ),
        ("``mirror snapshot diff``", &SnapshotFileDiff::API_SCHEMA),
        (
            "``mirror snapshot diff``: entries of ``added`` and ``removed``",
            &SnapshotFileEntry::API_SCHEMA,
        ),
        (
            "``mirror snapshot diff``: entries of ``changed``",
            &SnapshotChangedFileEntry::API_SCHEMA,
        ),
        (
            "``mirror snapshot diff --packages``",
            &SnapshotPackageDiff::API_SCHEMA,
        ),
        (
            "``mirror snapshot diff --packages``: ``binary`` and ``source``",
            &PackageDiff::API_SCHEMA,
        ),
        (
            "``mirror snapshot diff --packages``: package list entries",
            &PackageDelta::API_SCHEMA,
        ),
    ];

    let mut out = String::new();
    for (title, schema) in sections {
        out.push_str(&format!(".. rubric:: {title}\n\n"));
        out.push_str(&dump_document(schema));
        out.push('\n');
    }
    out
}

fn main() -> Result<(), Error> {
    let (_prefix, args) = get_args();

    if args.is_empty() {
        bail!("missing arguments");
    }

    for arg in args.iter() {
        let text = match arg.as_ref() {
            "mirror.cfg" => dump_section_config(&config::CONFIG),
            "output-schemas.rst" => dump_output_schemas(),
            _ => bail!("docgen: got unknown type"),
        };
        println!("{}", text);
    }

    Ok(())
}
