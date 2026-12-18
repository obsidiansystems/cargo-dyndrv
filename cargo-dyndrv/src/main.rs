use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fmt::Display,
    hash::{Hash, Hasher},
    path::Path,
    str::FromStr,
    sync::Arc,
};

use cargo_metadata::MetadataCommand;
use color_eyre::eyre::{self, ContextCompat, OptionExt as _, WrapErr as _};
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::{
    derivation::{Derivation, DerivationOutput},
    derived_path::SingleDerivedPath,
    placeholder::Placeholder,
};
use harmonia_store_path::{FromStoreDirStr, StoreDir, StorePath, StorePathName};
use harmonia_utils_hash::Algorithm::SHA256;

use crate::{
    store::{OUTPUT_FLAGS, OUTPUT_OUT, PLATFORM},
    unit_graph::{CompileMode, Unit, UnitGraph},
    util::{CloneBytes as _, IntoBytes as _, PATH_SEP},
};

mod store;
mod system_deps;
mod tools;
mod unit_graph;
mod util;

const SCRIPT_IMMEDIATE_ARGS: &str = "args-immediate";
const SCRIPT_TRANSITIVE_ARGS: &str = "args-transitive";
const SCRIPT_IMMEDIATE_ENV: &str = "env";
const SCRIPT_METADATA_ENV: &str = "metadata";

#[derive(Debug, Clone, Default)]
struct UnitCacheMeta {
    pub base_name: Option<String>,
    pub custom_output: bool,
    pub has_links: bool,
}
#[derive(Debug, Clone)]
struct UnitCache {
    pub drv_path: StorePath,
    pub meta: UnitCacheMeta,
}

#[derive(Debug, serde::Deserialize)]
struct ExternConfig {
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub path: Vec<String>,
    /// Build script output lines (`cargo::rustc-link-search=...`) added to
    /// what the build script prints.
    #[serde(default)]
    pub output: Vec<String>,
}

fn order_units(
    all_transitive_deps: &mut HashMap<usize, BTreeSet<usize>>,
    ordered_units: &mut Vec<usize>,
    all_units: &[Unit],
    idx: usize,
) {
    if all_transitive_deps.contains_key(&idx) {
        return;
    }

    let mut transitive_deps = BTreeSet::new();
    let unit = &all_units[idx];
    for dep in &unit.dependencies {
        order_units(all_transitive_deps, ordered_units, all_units, dep.index);
        // Must not attempt to link dependencies of a build.rs
        transitive_deps.append(&mut all_transitive_deps[&dep.index].clone());
        transitive_deps.insert(dep.index);
    }

    all_transitive_deps.insert(idx, transitive_deps);

    ordered_units.push(idx);
}

fn add_long<T: Display>(args: &mut VecDeque<bytes::Bytes>, option: &str, value: &T) {
    args.push_back(format!("--{}={}", option, value).into());
}

fn add_codegen<T: Display>(args: &mut VecDeque<bytes::Bytes>, option: &str, value: &T) {
    args.push_back("-C".into());
    args.push_back(format!("{}={}", option, value).into());
}

fn add_feature(args: &mut VecDeque<bytes::Bytes>, feature: &str) {
    args.push_back("--cfg".into());
    args.push_back(format!("feature=\"{}\"", feature).into());
}

fn add_metadata_env(
    env: &mut BTreeMap<bytes::Bytes, bytes::Bytes>,
    meta: &cargo_metadata::Package,
) {
    env.insert("CARGO_PKG_VERSION".into(), meta.version.to_string().into());
    env.insert(
        "CARGO_PKG_VERSION_MAJOR".into(),
        meta.version.major.to_string().into(),
    );
    env.insert(
        "CARGO_PKG_VERSION_MINOR".into(),
        meta.version.minor.to_string().into(),
    );
    env.insert(
        "CARGO_PKG_VERSION_PATCH".into(),
        meta.version.patch.to_string().into(),
    );
    env.insert(
        "CARGO_PKG_VERSION_PRE".into(),
        meta.version.pre.as_str().to_owned().into(),
    );

    env.insert("CARGO_PKG_NAME".into(), meta.name.to_string().into());
    env.insert("CARGO_PKG_AUTHORS".into(), meta.authors.join(":").into());
    // cargo sets these to the empty string when the manifest leaves them out
    let optional = [
        ("CARGO_PKG_DESCRIPTION", meta.description.clone()),
        ("CARGO_PKG_HOMEPAGE", meta.homepage.clone()),
        ("CARGO_PKG_REPOSITORY", meta.repository.clone()),
        ("CARGO_PKG_LICENSE", meta.license.clone()),
        (
            "CARGO_PKG_LICENSE_FILE",
            meta.license_file.as_ref().map(|p| p.to_string()),
        ),
        (
            "CARGO_PKG_RUST_VERSION",
            meta.rust_version.as_ref().map(|v| v.to_string()),
        ),
        ("CARGO_PKG_README", meta.readme.as_ref().map(|p| p.to_string())),
    ];
    for (var, value) in optional {
        env.insert(var.into(), value.unwrap_or_default().into());
    }
}

fn extern_declaration(
    needs_rlib: bool,
    extern_crate_name: &str,
    out_path: &Path,
    dep_base_name: &str,
    dep: &Unit,
) -> eyre::Result<String> {
    let dep_crate_type = dep.target.crate_type().ok_or_else(|| {
        eyre::eyre!(
            "unit {} has unexpected crate types, {:?}",
            dep.pkg_id,
            dep.target.crate_types
        )
    })?;
    let file = if dep_crate_type == "lib" || dep_crate_type == "rlib" {
        format!("{dep_base_name}{}", if needs_rlib { ".rlib" } else { ".rmeta" })
    } else if dep_crate_type == "dylib" || dep_crate_type == "proc-macro" {
        // a shared library as this platform names it (`foo.dll`, `libfoo.so`): proc
        // macros are for the build machine, and dylibs are only built natively
        let crate_name = dep_base_name.strip_prefix("lib").unwrap_or(dep_base_name);
        let (prefix, suffix) = (std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX);
        format!("{prefix}{crate_name}{suffix}")
    } else {
        dep_base_name.to_owned()
    };
    Ok(format!(
        "{}={}/{}",
        extern_crate_name,
        out_path.to_str().wrap_err("path not valid utf-8")?,
        file,
    ))
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    color_eyre::install()?;

    // `NIX_STORE` as Nix sets it in a builder (Windows has no `/nix/store`)
    let store_dir = match std::env::var("NIX_STORE") {
        Ok(dir) => StoreDir::new(dir).map_err(|e| eyre::eyre!("NIX_STORE: {e}"))?,
        Err(_) => StoreDir::default(),
    };
    let mut store = store::connect(&store_dir).await?;

    let tools = tools::Tools::find(&store_dir)?;

    // TODO: accept this via some argument

    let all_extern_config: BTreeMap<String, ExternConfig> = {
        let extern_path = std::env::var("EXTERN_PATH").unwrap_or("extern.json".to_string());

        if let Ok(content) = std::fs::read_to_string(extern_path) {
            serde_json::from_str(&content).context("Could not parse extern configuration")?
        } else {
            Default::default()
        }
    };

    let pkg_config_map = system_deps::load_map()?;

    // Shelling out to `cargo` since the cargo crate does not provide what we need
    let sys_args: Vec<_> = std::env::args().collect();

    let unit_graph = UnitGraph::discover(&tools.cargo.real_path, &sys_args[1..])?;

    // The unit graph doesn't give us everything we want,
    // but the remainder can come from the packages in `cargo metadata`
    // The package ids match the unit graph, so we can index on them
    let (package_metadata, workspace_metadata, workspace_root): (HashMap<_, _>, _, _) = {
        let mut command = MetadataCommand::new();
        command.cargo_path(tools.cargo.real_path.clone());
        let mut idx = 1;
        loop {
            if idx >= sys_args.len() - 1 {
                break;
            }
            // TODO: flags
            if &sys_args[idx] == "-m" || &sys_args[idx] == "--manifest-path" {
                command.manifest_path(sys_args[idx + 1].clone());
                idx += 1;
            }
            idx += 1;
        }
        let metadata = command.exec()?;
        (
            metadata
                .packages
                .into_iter()
                .map(|package| (package.id.repr.clone(), package))
                .collect(),
            metadata.workspace_metadata,
            metadata.workspace_root,
        )
    };

    if unit_graph.version != 1 {
        eyre::bail!("Unsupported unit graph version {}", unit_graph.version);
    }

    // TODO: parse Cargo.toml and make registry to cache packages in store.
    // Would be useful to map package IDs to store paths persistently
    // TODO: improve sorting
    let (ordered_units, transitive_deps) = {
        let mut transitive_deps = HashMap::with_capacity(unit_graph.units.len());
        let mut units = Vec::with_capacity(unit_graph.units.len());
        for root in &unit_graph.roots {
            order_units(&mut transitive_deps, &mut units, &unit_graph.units, *root);
        }
        (units, transitive_deps)
    };

    let base_env = tools.base_environment();
    let (pass_env, pass_inputs) = tools::pass_env(&store_dir);
    let (rustflags, rustflags_inputs) = tools::env_rustflags(&store_dir);
    // As in cargo: with `--target`, the flags are for the target's units only, not
    // build scripts and proc macros; without, for all
    let target_mode = unit_graph.units.iter().any(|u| u.platform.is_some());

    // TODO: find some way of caching this on disk for interactive builds
    let mut drv_cache: Vec<Option<UnitCache>> = vec![None; unit_graph.units.len()];

    for unit_idx in ordered_units {
        // TODO: wrap rustc so we can get additional args from
        // build.rs outputs
        let unit = &unit_graph.units[unit_idx];
        let unit_meta = &package_metadata[&unit.pkg_id];
        let crate_root = unit_meta
            .manifest_path
            .parent()
            .ok_or_eyre("unit does not have a source path")?;

        // The package, not its directory: a workspace member's directory can be
        // called anything (`source` when the workspace is the unpacked tarball)
        let drv_name = &format!("{}-{}", unit_meta.name, unit_meta.version);

        // A local package'"'"'s source is the workspace it is in: its crate may reach outside its
        // directory (`#[path = "../../stdarch/..."]`, `include_str!`), as cargo lets it; a
        // registry or vendored package'"'"'s directory is all of it
        let in_workspace =
            unit.pkg_id.starts_with("path+") && crate_root.starts_with(&workspace_root);
        let (upload, upload_name, relative) = if in_workspace {
            (
                workspace_root.as_std_path(),
                "workspace-src".to_string(),
                crate_root.strip_prefix(&workspace_root)?.as_std_path(),
            )
        } else {
            (crate_root.as_std_path(), format!("{}-src", drv_name), std::path::Path::new(""))
        };
        let src_path =
            store::add_to_store_nar(&mut store, upload.to_path_buf(), &upload_name).await?;
        let src_root = src_path.to_absolute_path(&store_dir);
        let crate_dir = if relative.as_os_str().is_empty() {
            src_root.clone()
        } else {
            src_root.join(relative)
        };

        let mut path = bytes::BytesMut::from(&tools.rustc.path_entry()[..]);

        let mut env = base_env.clone();
        add_metadata_env(&mut env, unit_meta);

        env.insert(
            "CARGO_MANIFEST_DIR".into(),
            crate_dir.clone().into_bytes(),
        );
        env.insert("CARGO_MANIFEST_PATH".into(), {
            let mut manifest = crate_dir.clone();
            manifest.push("Cargo.toml");
            manifest.into_bytes()
        });
        env.insert(
            "CARGO_CRATE_NAME".into(),
            unit.target.name.replace("-", "_").into(),
        );
        if unit.target.kind.iter().any(|k| k == "bin") {
            env.insert("CARGO_BIN_NAME".into(), unit.target.name.clone().into());
        }

        let mut inputs = BTreeSet::from([
            SingleDerivedPath::Opaque(tools.rustc.store_path.clone()),
            SingleDerivedPath::Opaque(src_path.clone()),
        ]);
        env.extend(pass_env.clone());
        inputs.extend(pass_inputs.iter().cloned().map(SingleDerivedPath::Opaque));
        let gets_rustflags = !target_mode || unit.platform.is_some();

        let (drv, meta) = if unit.mode == CompileMode::RunCustomBuild {
            // running build scripts always get HOST_CC/HOST_CXX, but if the target is local
            // (e.g. a build script for a dependency of a build script) its CC will be HOST_CC,
            // not the target CC
            inputs.insert(SingleDerivedPath::Opaque(tools.host_cc.store_path.clone()));
            inputs.insert(SingleDerivedPath::Opaque(tools.host_cxx.store_path.clone()));
            env.insert("HOST_CC".into(), tools.host_cc.real_path.clone_bytes());
            env.insert("HOST_CXX".into(), tools.host_cxx.real_path.clone_bytes());

            // some build scripts won't work if it can't find the CC in PATH
            path.extend_from_slice(PATH_SEP);
            path.extend_from_slice(&tools.host_cc.path_entry());

            // unit graph uses an empty platform to mean native
            if unit.platform.is_some() {
                inputs.insert(SingleDerivedPath::Opaque(
                    tools.target_cc.store_path.clone(),
                ));
                inputs.insert(SingleDerivedPath::Opaque(
                    tools.target_cxx.store_path.clone(),
                ));
                env.insert("CC".into(), tools.target_cc.real_path.clone_bytes());
                env.insert("CXX".into(), tools.target_cxx.real_path.clone_bytes());
                path.extend_from_slice(PATH_SEP);
                path.extend_from_slice(&tools.target_cc.path_entry());
            } else {
                env.insert("CC".into(), tools.host_cc.real_path.clone_bytes());
                env.insert("CXX".into(), tools.host_cxx.real_path.clone_bytes());
            }

            // TODO cfg flags set by dependencies, perhaps it could go through the same
            // path as metadata
            inputs.insert(SingleDerivedPath::Opaque(
                tools.build_wrap.store_path.clone(),
            ));
            inputs.insert(SingleDerivedPath::Opaque(tools.env_wrap.store_path.clone()));

            let mut args = Vec::new();

            // args that need rustc to calculate (e.g. CARGO_CFG_TARGET_OS, HOST, TARGET)
            {
                let target_env_drv =
                    store::target_env_drv(&mut store, &store_dir, &tools, &unit.platform).await?;
                args.push(
                    Placeholder::ca_output(&target_env_drv, &OUTPUT_OUT)
                        .render()
                        .into_bytes(),
                );
                inputs.insert(SingleDerivedPath::Built {
                    drv_path: Arc::new(SingleDerivedPath::Opaque(target_env_drv)),
                    output: OUTPUT_OUT.clone(),
                });
            }

            let mut executable_dep = None;
            // cargo gives us a few dependencies.
            // one has the actual built executable, the others are build script
            // executions of dependencies that set metadata
            for dep in &unit.dependencies {
                let dep_cache = drv_cache[dep.index].as_ref().expect("units out of order");
                let dep_unit = &unit_graph.units[dep.index];
                if dep_unit.mode == CompileMode::Build {
                    executable_dep = Some(dep);
                } else if dep_cache.meta.has_links {
                    inputs.insert(SingleDerivedPath::Built {
                        drv_path: Arc::new(SingleDerivedPath::Opaque(dep_cache.drv_path.clone())),
                        output: OUTPUT_FLAGS.clone(),
                    });
                    let flags = Placeholder::ca_output(&dep_cache.drv_path, &OUTPUT_FLAGS);
                    args.push(flags.render().join(SCRIPT_METADATA_ENV).into_bytes());
                }
            }

            let Some(executable_dep) = executable_dep else {
                eyre::bail!("build script execution did not specify what to run");
            };

            let executable_cache = drv_cache[executable_dep.index]
                .as_ref()
                .expect("units out of order");
            inputs.insert(SingleDerivedPath::Built {
                drv_path: Arc::new(SingleDerivedPath::Opaque(executable_cache.drv_path.clone())),
                output: OUTPUT_OUT.clone(),
            });

            // terminate env-wrap args
            args.push("--".into());
            // build-wrap executable (running inside env-wrap)
            args.push(tools.build_wrap.real_path.clone_bytes());
            // cwd (directory for build.rs exeuction)
            args.push(crate_dir.clone().into_bytes());
            // links_key
            args.push(unit_meta.links.clone().unwrap_or_default().into());
            // flags_dir
            args.push(Placeholder::standard_output(&OUTPUT_FLAGS).into_bytes());
            // out_dir
            args.push(Placeholder::standard_output(&OUTPUT_OUT).into_bytes());
            // script
            args.push({
                let mut script =
                    Placeholder::ca_output(&executable_cache.drv_path, &OUTPUT_OUT).render();
                script.push(&executable_dep.extern_crate_name);
                script.into_bytes()
            });

            // pkg-config modules from system-deps metadata; `extern` below can
            // still override the variables set here
            let modules = system_deps::modules(unit_meta, &workspace_metadata);
            if !modules.is_empty() {
                let pkg_config = tools.pkg_config.as_ref().ok_or_else(|| {
                    eyre::eyre!("{} needs pkg-config, which was not found", unit.pkg_id)
                })?;
                inputs.insert(SingleDerivedPath::Opaque(pkg_config.store_path.clone()));
                env.insert("PKG_CONFIG".into(), pkg_config.real_path.clone_bytes());
                path.extend_from_slice(PATH_SEP);
                path.extend_from_slice(&pkg_config.path_entry());

                let dirs = system_deps::search_path(&pkg_config_map, &modules);
                for dir in &dirs {
                    let store_path = tools::containing_store_path(&store_dir, dir.as_ref())
                        .ok_or_else(|| eyre::eyre!("{dir} is not in the Nix store"))?;
                    inputs.insert(SingleDerivedPath::Opaque(store_path));
                }
                let joined: Vec<&str> = dirs.into_iter().collect();
                let sep = if cfg!(windows) { ";" } else { ":" };
                env.insert("PKG_CONFIG_PATH".into(), joined.join(sep).into());
            }

            if let Some(extern_config) = all_extern_config.get(&unit.pkg_id) {
                eprintln!("Handling external config for {}", unit.pkg_id);
                for extra_input in &extern_config.inputs {
                    let store_path = StorePath::from_store_dir_str(&store_dir, extra_input)
                        .wrap_err("Invalid store path in extra")?;
                    inputs.insert(SingleDerivedPath::Opaque(store_path));
                }

                for (var, value) in &extern_config.env {
                    env.insert(var.clone().into(), value.clone().into());
                }

                for item in &extern_config.path {
                    path.extend_from_slice(PATH_SEP);
                    path.extend_from_slice(item.as_bytes());
                }

                if !extern_config.output.is_empty() {
                    env.insert(
                        "CARGO_DYNDRV_EXTRA_OUTPUT".into(),
                        extern_config.output.join("\n").into(),
                    );
                }
            }

            for feature in &unit.features {
                let feature_name = feature.to_uppercase().replace("-", "_");
                env.insert(format!("CARGO_FEATURE_{}", feature_name).into(), "".into());
            }
            // the same, as cargo also gives it (nushell's build script reads it)
            env.insert("CARGO_CFG_FEATURE".into(), unit.features.join(",").into());

            env.insert("OPT_LEVEL".into(), unit.profile.opt_level.clone().into());
            // cargo only distinguishes the two built-in profiles here
            let profile = if unit.profile.name == "dev" || unit.profile.name == "test" {
                "debug"
            } else {
                "release"
            };
            env.insert("PROFILE".into(), profile.into());
            env.insert(
                "DEBUG".into(),
                (unit.profile.debuginfo != 0).to_string().into(),
            );
            // a constant rather than the builder's core count, which would make
            // the derivation differ between machines
            env.insert("NUM_JOBS".into(), "1".into());
            inputs.insert(SingleDerivedPath::Opaque(tools.rustdoc.store_path.clone()));
            env.insert("RUSTDOC".into(), tools.rustdoc.real_path.clone_bytes());
            // what the units of the platform the script builds for get
            let encoded = if gets_rustflags { rustflags.join("\x1f") } else { String::new() };
            env.insert("CARGO_ENCODED_RUSTFLAGS".into(), encoded.into());
            if let Some(links) = &unit_meta.links {
                env.insert("CARGO_MANIFEST_LINKS".into(), links.clone().into());
            }
            env.insert("PATH".into(), path.into());
            (
                Derivation {
                    name: StorePathName::from_str(&format!("{}-run", drv_name))
                        .wrap_err("invalid derivation name")?,
                    outputs: BTreeMap::from([
                        (
                            OUTPUT_OUT.clone(),
                            DerivationOutput::CAFloating(
                                ContentAddressMethodAlgorithm::NixArchive(SHA256),
                            ),
                        ),
                        (
                            OUTPUT_FLAGS.clone(),
                            DerivationOutput::CAFloating(
                                ContentAddressMethodAlgorithm::NixArchive(SHA256),
                            ),
                        ),
                    ]),
                    inputs,
                    platform: PLATFORM.clone(),
                    builder: tools.env_wrap.real_path.clone_bytes(),
                    args,
                    // TODO: cargo build script environment variables
                    // (https://doc.rust-lang.org/cargo/reference/environment-variables.html#environment-variables-cargo-sets-for-build-scripts)
                    env,
                    structured_attrs: None,
                },
                UnitCacheMeta {
                    custom_output: true,
                    has_links: unit_meta.links.is_some(),
                    ..Default::default()
                },
            )
        } else {
            let Some(crate_type) = unit.target.crate_type() else {
                eyre::bail!(
                    "unit {} has unexpected crate types, {:?}",
                    unit.pkg_id,
                    unit.target.crate_types
                );
            };

            // nix derivation args start at argv[1], but we put rustc in here anyway.
            // It's easier to add the wrapper if needed
            let mut args = VecDeque::from([tools.rustc.real_path.clone_bytes()]);
            {
                // rustc handles finding other source files for us
                let crate_relative = unit
                    .target
                    .src_path
                    .strip_prefix(crate_root)
                    .wrap_err("internal: crate main is not in crate root???")?;
                let mut path = crate_dir.clone();
                path.push(crate_relative);
                args.push_back(path.into_bytes())
            }

            add_long(
                &mut args,
                "out-dir",
                &Placeholder::standard_output(&OUTPUT_OUT).render().display(),
            );

            add_long(&mut args, "crate-name", &unit.target.name.replace("-", "_"));
            add_long(&mut args, "edition", &unit.target.edition);
            // Panic locations and debug info name the source; as the store path it
            // would be a reference from the output to the whole crate source. Map
            // it to `<name>-<version>`, as cargo's `trim-paths` does for dependencies
            // the workspace first: rustc takes the last of several matching prefixes
            if in_workspace {
                let remap = format!("{}=workspace", src_root.display());
                add_long(&mut args, "remap-path-prefix", &remap);
            }
            let remap = format!("{}={}", crate_dir.display(), drv_name);
            add_long(&mut args, "remap-path-prefix", &remap);
            // a test harness is an executable whatever the target's crate type;
            // rustc builds it from `--test`, as cargo does, without `--crate-type`
            let is_test = unit.mode == CompileMode::Test;
            if is_test {
                args.push_back("--test".into());
            } else {
                // every type the target declares, in one compile as cargo does (a
                // cdylib beside the rlib dependents link); `crate_type` is how they link
                for crate_type in &unit.target.crate_types {
                    add_long(&mut args, "crate-type", crate_type);
                }
            }

            // like cargo, only local (path) packages report their lints; a newer
            // rustc must not turn a dependency's warnings into errors
            if !unit.pkg_id.starts_with("path+") {
                add_long(&mut args, "cap-lints", &"allow");
            }

            if unit.mode == CompileMode::Check {
                add_long(&mut args, "emit", &"metadata");
            } else if is_test {
                add_long(&mut args, "emit", &"link");
            } else if unit.mode == CompileMode::Build {
                if crate_type == "lib" || crate_type == "rlib" {
                    add_long(&mut args, "emit", &"metadata,link");
                } else {
                    add_long(&mut args, "emit", &"link");
                }
            }

            add_codegen(&mut args, "debuginfo", &unit.profile.debuginfo);

            add_codegen(&mut args, "opt-level", &unit.profile.opt_level);

            if let Some(units) = unit.profile.codegen_units {
                add_codegen(&mut args, "codegen-units", &units);
            }
            let on_off = |b: bool| if b { "on" } else { "off" };
            add_codegen(&mut args, "debug-assertions", &on_off(unit.profile.debug_assertions));
            add_codegen(&mut args, "overflow-checks", &on_off(unit.profile.overflow_checks));
            // as cargo: a test harness unwinds whatever the profile says
            if unit.profile.panic != "unwind" && !is_test {
                add_codegen(&mut args, "panic", &unit.profile.panic);
            }
            // LTO and stripping where something is linked; dependencies keep rustc's
            // default of embedding bitcode, which LTO reads
            let linked = is_test
                || unit.target.crate_types.iter().any(|t| {
                    ["bin", "cdylib", "dylib", "staticlib"].contains(&t.as_str())
                });
            // as cargo's `can_lto`: every type must be one rustc runs LTO for (a library that is
            // also an rlib or dylib gets none)
            let can_lto = is_test
                || unit.target.crate_types.iter().all(|t| {
                    ["bin", "cdylib", "staticlib"].contains(&t.as_str())
                });
            if can_lto {
                match unit.profile.lto.as_str() {
                    "true" | "fat" => args.push_back("-Clto".into()),
                    "thin" => add_codegen(&mut args, "lto", &"thin"),
                    "off" => add_codegen(&mut args, "lto", &"off"),
                    _ => {}
                }
            }
            if linked {
                let strip = unit.profile.strip.as_ref().and_then(|s| {
                    s.pointer("/resolved/Named").and_then(|n| n.as_str())
                });
                if let Some(strip) = strip
                    && strip != "none"
                {
                    add_codegen(&mut args, "strip", &strip);
                }
            }
            for flag in &unit.profile.rustflags {
                args.push_back(flag.clone().into());
            }
            // TODO: embed-bitcode
            // TODO: check-cfg
            // TODO: improve hash calculation
            let dep_hash = {
                let mut hasher = std::hash::DefaultHasher::new();
                for direct_dep in &unit.dependencies {
                    let dep = drv_cache[direct_dep.index].as_ref().unwrap();
                    Hash::hash(&dep.drv_path, &mut hasher);
                }
                unit.hash(&mut hasher);

                hasher.finish()
            };
            // Notice that there is metadata but no extra-filename.
            // Since every crate goes in its own derivation with its own output directory,
            // there is no chance filenames will ever conflict.
            // Symbol names, on the other hand, are linked into the same binary,
            // so metadata is required to prevent linking conflicts.
            add_codegen(&mut args, "metadata", &format_args!("{:016x}", dep_hash));
            let base_name = if crate_type == "lib" || crate_type == "rlib" || crate_type == "proc-macro"
            {
                // cargo uses rustc outputs to learn rmeta locations.
                // we don't have that luxury, but the default path is documented.
                Some(format!("lib{}", unit.target.name))
            } else {
                None
            };

            for feature in &unit.features {
                add_feature(&mut args, feature);
            }

            for transitive_dep in &transitive_deps[&unit_idx] {
                let dep = drv_cache[*transitive_dep].as_ref().unwrap();
                // Needed for either library deps or OUT_PATH
                inputs.insert(SingleDerivedPath::Built {
                    drv_path: Arc::new(SingleDerivedPath::Opaque(dep.drv_path.clone())),
                    output: OUTPUT_OUT.clone(),
                });

                if dep.meta.custom_output {
                    inputs.insert(SingleDerivedPath::Built {
                        drv_path: Arc::new(SingleDerivedPath::Opaque(dep.drv_path.clone())),
                        output: OUTPUT_FLAGS.clone(),
                    });

                    let flags = Placeholder::ca_output(&dep.drv_path, &OUTPUT_FLAGS).render();

                    args.push_back(
                        format!("@{}", flags.join(SCRIPT_TRANSITIVE_ARGS).display()).into(),
                    );
                } else {
                    let placeholder = Placeholder::ca_output(&dep.drv_path, &OUTPUT_OUT).render();
                    args.push_back("-L".into());
                    args.push_back(format!("dependency={}", placeholder.display()).into());
                }
            }

            for direct_dep in &unit.dependencies {
                // no need to add inputs here, they're already handled from transitive deps
                let dep = drv_cache[direct_dep.index].as_ref().unwrap();

                let out = Placeholder::ca_output(&dep.drv_path, &OUTPUT_OUT).render();

                if let Some(dep_base_name) = dep.meta.base_name.as_ref() {
                    args.push_back("--extern".into());
                    args.push_back(
                        extern_declaration(
                            // what links (a harness too) needs the code, not the metadata
                            is_test
                                || unit.target.crate_types.iter().any(|t| {
                                    ["bin", "proc-macro", "dylib", "cdylib", "staticlib"]
                                        .contains(&t.as_str())
                                }),
                            &direct_dep.extern_crate_name,
                            &out,
                            dep_base_name,
                            &unit_graph.units[direct_dep.index],
                        )?
                        .into(),
                    );
                }
                if dep.meta.custom_output {
                    inputs.insert(SingleDerivedPath::Opaque(tools.env_wrap.store_path.clone()));
                    env.insert("OUT_DIR".into(), out.into_bytes());
                    let flags = Placeholder::ca_output(&dep.drv_path, &OUTPUT_FLAGS).render();

                    // reversed since we're pushing from the front
                    args.push_front("--".into());
                    args.push_front(flags.join(SCRIPT_IMMEDIATE_ENV).into_bytes());
                    args.push_front(tools.env_wrap.real_path.clone_bytes());

                    args.push_back(
                        format!("@{}", flags.join(SCRIPT_IMMEDIATE_ARGS).display()).into(),
                    );
                }
            }

            if let Some(ref target) = unit.platform {
                add_long(&mut args, "target", target);
            }

            {
                // rustc doesn't respect CC environment variable
                // unix-like platforms use cc as linker
                // this won't work for wasm, though.
                let cc = if unit.platform.is_some() {
                    &tools.target_cc
                } else {
                    &tools.host_cc
                };

                inputs.insert(SingleDerivedPath::Opaque(cc.store_path.clone()));
                add_codegen(&mut args, "linker", &cc.real_path.display());
            }
            // after the linker, as cargo puts them last: `-C linker` among them wins
            if gets_rustflags {
                args.extend(rustflags.iter().map(|f| bytes::Bytes::from(f.clone())));
                inputs.extend(rustflags_inputs.iter().cloned().map(SingleDerivedPath::Opaque));
            }
            // internal to rustc, but required
            if crate_type == "proc-macro" {
                args.push_back("--extern".into());
                args.push_back("proc_macro".into());
            }

            env.insert("PATH".into(), path.into());
            let builder = args.pop_front().unwrap();
            (
                Derivation {
                    name: StorePathName::from_str(drv_name).wrap_err("invalid derivation name")?,
                    outputs: BTreeMap::from([(
                        OUTPUT_OUT.clone(),
                        DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(
                            SHA256,
                        )),
                    )]),
                    inputs,
                    platform: PLATFORM.clone(),
                    builder,
                    args: args.into(),
                    // TODO: cargo crate environment variables
                    // (https://doc.rust-lang.org/cargo/reference/environment-variables.html)
                    env,
                    structured_attrs: None,
                },
                UnitCacheMeta {
                    base_name,
                    ..Default::default()
                },
            )
        };

        let drv_path = store::add_drv_to_store(&mut store, &store_dir, drv, drv_name).await?;
        drv_cache[unit_idx] = Some(UnitCache { drv_path, meta });
    }

    // The outputs the derivation declares (`$outputs`, as nixpkgs' stdenv
    // sets it). Building a whole workspace makes every member's targets
    // roots, but only these may be submitted; the rest are still printed.
    let declared_outputs: Option<BTreeSet<String>> = std::env::var("outputs")
        .ok()
        .map(|outputs| outputs.split_whitespace().map(str::to_owned).collect());

    for unit_idx in unit_graph.roots {
        let drv_path = &drv_cache[unit_idx].as_ref().unwrap().drv_path;
        println!("{}", store_dir.display(drv_path));

        if store::is_in_derivation() {
            // TODO: need more handling if there is both a lib and a bin of the same crate
            let name = unit_graph.units[unit_idx].target.name.as_str();
            if declared_outputs
                .as_ref()
                .is_some_and(|declared| !declared.contains(&format!("{name}.drv")))
            {
                continue;
            }
            store::submit_wrapper(&mut store, &store_dir, &tools.ln, name, drv_path).await?;
        }
    }

    // TODO: run the build if we are outside a derivation,
    // attach to output if we are inside a derivation.

    Ok(())
}
