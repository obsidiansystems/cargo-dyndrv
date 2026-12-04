//! pkg-config dependencies declared the way the system-deps crate reads them
//! (https://github.com/gdesmott/system-deps), resolved through a map that the
//! caller provides.
//!
//! A package's own `[package.metadata.system-deps]` table wins. Packages
//! without one can be described from the outside, in the same format, under
//! `[workspace.metadata.system-deps.<package name>]`, so that crates whose
//! build scripts run pkg-config by hand are handled the same way.

use std::collections::{BTreeMap, BTreeSet};

use color_eyre::eyre::{self, Context as _};
use serde_json::Value;

/// pkg-config module name to the `pkgconfig` directories that provide its
/// `.pc` file and those of everything it requires.
pub type PkgConfigMap = BTreeMap<String, Vec<String>>;

/// Reads the map from the file named by `PKG_CONFIG_MAP`, if set.
pub fn load_map() -> eyre::Result<PkgConfigMap> {
    let Some(path) = std::env::var_os("PKG_CONFIG_MAP") else {
        return Ok(Default::default());
    };
    let content = std::fs::read_to_string(&path)
        .wrap_err_with(|| format!("reading pkg-config map {}", path.display()))?;
    serde_json::from_str(&content).wrap_err("Could not parse pkg-config map")
}

/// The pkg-config modules a package declares, or that the workspace declares
/// for it.
pub fn modules(package: &cargo_metadata::Package, workspace_metadata: &Value) -> Vec<String> {
    let table = package
        .metadata
        .get("system-deps")
        .or_else(|| workspace_metadata.get("system-deps")?.get(package.name.as_str()));
    let Some(Value::Object(entries)) = table else {
        return Vec::new();
    };
    entries
        .iter()
        .map(|(key, entry)| {
            // `key = "1.2"` names the module by its key; a table may rename it
            entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(key)
                .to_owned()
        })
        .collect()
}

/// The `pkgconfig` directories for `modules`; modules the map does not know
/// are left for the build script to report.
pub fn search_path<'a>(map: &'a PkgConfigMap, modules: &[String]) -> BTreeSet<&'a str> {
    let mut dirs = BTreeSet::new();
    for module in modules {
        match map.get(module) {
            Some(found) => dirs.extend(found.iter().map(String::as_str)),
            None => eprintln!("pkg-config module {module} is not in the pkg-config map"),
        }
    }
    dirs
}
