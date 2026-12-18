use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use bytes::Bytes;
use color_eyre::eyre::{self, Context as _};
use harmonia_store_path::{StoreDir, StorePath};

use crate::util::CloneBytes;

pub fn containing_store_path(store_dir: &StoreDir, path: &Path) -> Option<StorePath> {
    let mut components = path.strip_prefix(store_dir.to_path()).ok()?.components();

    let std::path::Component::Normal(part) = components.next()? else {
        return None;
    };
    let store_path = StorePath::from_base_path(part.to_str()?).ok()?;
    Some(store_path)
}

#[derive(Debug, Clone)]
pub struct Tool {
    pub store_path: StorePath,
    pub real_path: PathBuf,
}

impl Tool {
    fn find(store_dir: &StoreDir, tool_name: &str, fallback: Option<&str>) -> eyre::Result<Self> {
        let var_name = tool_name.to_uppercase().replace('-', "_");
        let real_path = if let Some(discovered) = std::env::var_os(var_name) {
            which::which(&discovered).wrap_err_with(|| {
                format!(
                    "could not find tool {}, tried {}",
                    tool_name,
                    discovered.display()
                )
            })?
        } else if let Some(fallback) = fallback {
            fallback.into()
        } else {
            which::which(tool_name)
                .wrap_err_with(|| format!("could not find tool {}", tool_name))?
        };

        let store_path = containing_store_path(store_dir, &real_path)
            .ok_or_else(|| eyre::eyre!("tool {} is not in the Nix store", tool_name))?;

        Ok(Self {
            store_path,
            real_path,
        })
    }

    pub fn path_entry(&self) -> Vec<u8> {
        // any binary in the nix store should have a parent, it cannot be `/`
        crate::util::path_bytes(self.real_path.parent().unwrap())
    }
}

pub struct Tools {
    pub rustc: Tool,
    pub rustdoc: Tool,
    pub cargo: Tool,
    pub target_cc: Tool,
    pub host_cc: Tool,
    pub target_cxx: Tool,
    pub host_cxx: Tool,
    pub env_wrap: Tool,
    pub build_wrap: Tool,
    pub target_env: Tool,
    pub ln: Tool,
    // only needed by packages with system-deps metadata
    pub pkg_config: Option<Tool>,
}

impl Tools {
    pub fn find(store_dir: &StoreDir) -> eyre::Result<Self> {
        let cc = Tool::find(store_dir, "cc", None)?;
        // This is really CC_FOR_BUILD, but this is what Rust calls it
        let host_cc = Tool::find(store_dir, "host-cc", None).unwrap_or_else(|_| cc.clone());
        let cxx = Tool::find(store_dir, "cxx", None)?;
        // This is really CC_FOR_BUILD, but this is what Rust calls it
        let host_cxx = Tool::find(store_dir, "host-cxx", None).unwrap_or_else(|_| cc.clone());

        Ok(Self {
            rustc: Tool::find(store_dir, "rustc", None)?,
            rustdoc: Tool::find(store_dir, "rustdoc", None)?,
            cargo: Tool::find(store_dir, "cargo", None)?,
            target_cc: cc,
            host_cc,
            target_cxx: cxx,
            host_cxx,
            env_wrap: Tool::find(store_dir, "env-wrap", option_env!("ENV_WRAP"))?,
            build_wrap: Tool::find(store_dir, "build-wrap", option_env!("BUILD_WRAP"))?,
            target_env: Tool::find(store_dir, "target-env", option_env!("TARGET_ENV"))?,
            ln: Tool::find(store_dir, "ln", option_env!("LN"))?,
            pkg_config: Tool::find(store_dir, "pkg-config", None).ok(),
        })
    }

    pub fn base_environment(&self) -> BTreeMap<Bytes, Bytes> {
        let mut env = BTreeMap::from([("RUSTC".into(), self.rustc.real_path.clone_bytes())]);
        // rustc inherits it from cargo's environment, which is how a stable rustc builds
        // the standard library (`-Zbuild-std`)
        if let Ok(value) = std::env::var("RUSTC_BOOTSTRAP") {
            env.insert("RUSTC_BOOTSTRAP".into(), value.into());
        }
        env
    }
}

/// The store paths `text` mentions (`<store dir>/<hash>-<name>`, up to the
/// next `/` or a character no store path name has) that exist here.
pub fn store_paths_in(store_dir: &StoreDir, text: &str) -> Vec<StorePath> {
    // as derivations spell paths (`/` for `\` on Windows)
    let dir = crate::util::path_bytes(store_dir.to_path());
    let prefix = format!("{}/", String::from_utf8_lossy(&dir));
    let text = if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.to_owned()
    };
    let mut found = Vec::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find(&prefix) {
        let after = &rest[start + prefix.len()..];
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || "+-._?=".contains(c)))
            .unwrap_or(after.len());
        if let Ok(path) = StorePath::from_base_path(&after[..end])
            && Path::new(&format!("{}{}", prefix, &after[..end])).exists()
        {
            found.push(path);
        }
        rest = &after[end..];
    }
    found
}

/// Variables of this environment to set in every derivation as they are
/// here (`CARGO_DYNDRV_PASS_ENV`, space-separated names), for what the tools
/// read beyond their arguments (a compiler wrapper's flags), with the store
/// paths their values mention as inputs.
pub fn pass_env(store_dir: &StoreDir) -> (BTreeMap<Bytes, Bytes>, Vec<StorePath>) {
    let names = std::env::var("CARGO_DYNDRV_PASS_ENV").unwrap_or_default();
    let mut env = BTreeMap::new();
    let mut inputs = Vec::new();
    for name in names.split_whitespace() {
        if let Ok(value) = std::env::var(name) {
            inputs.extend(store_paths_in(store_dir, &value));
            env.insert(Bytes::from(name.to_owned()), Bytes::from(value));
        }
    }
    (env, inputs)
}

/// The flags cargo would give rustc from the environment
/// (`CARGO_ENCODED_RUSTFLAGS`, else `RUSTFLAGS`), with the store paths they
/// mention.
pub fn env_rustflags(store_dir: &StoreDir) -> (Vec<String>, Vec<StorePath>) {
    let flags: Vec<String> = if let Ok(encoded) = std::env::var("CARGO_ENCODED_RUSTFLAGS") {
        encoded
            .split('\x1f')
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect()
    } else if let Ok(plain) = std::env::var("RUSTFLAGS") {
        plain.split_whitespace().map(str::to_owned).collect()
    } else {
        Vec::new()
    };
    let inputs = flags
        .iter()
        .flat_map(|f| store_paths_in(store_dir, f))
        .collect();
    (flags, inputs)
}
