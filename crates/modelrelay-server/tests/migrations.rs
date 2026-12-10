//! The migrations as files, checked without a database.

use std::collections::BTreeMap;

/// Each migration is known to a database by the number its file name starts
/// with. Two files with one number cannot both be recorded as applied, so a
/// database that reaches them stops there and the program does not start.
#[test]
fn every_migration_has_a_version_of_its_own() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
    let mut by_version: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in std::fs::read_dir(dir).expect("read the migrations directory") {
        let path = entry.expect("read a directory entry").path();
        if path.extension().is_none_or(|ext| ext != "sql") {
            continue;
        }
        let name = path
            .file_name()
            .expect("a migration has a file name")
            .to_string_lossy()
            .into_owned();
        let (version, _) = name
            .split_once('_')
            .unwrap_or_else(|| panic!("{name} does not start with a version"));
        assert!(
            version.len() == 14 && version.bytes().all(|b| b.is_ascii_digit()),
            "{name} does not start with a 14-digit version"
        );
        by_version.entry(version.to_owned()).or_default().push(name);
    }
    assert!(!by_version.is_empty(), "no migrations found in {dir}");
    let shared: Vec<_> = by_version
        .values()
        .filter(|names| names.len() > 1)
        .collect();
    assert!(shared.is_empty(), "migrations share a version: {shared:?}");
}
