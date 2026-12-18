use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    str::FromStr,
    sync::{Arc, LazyLock, OnceLock},
};

use color_eyre::eyre::{self, Context};
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::{
    derivation::{Derivation, DerivationOutput},
    derived_path::{OutputName, SingleDerivedPath},
    placeholder::Placeholder,
};
use harmonia_store_path::{StoreDir, StorePath, StorePathName};
use harmonia_store_remote::{DaemonStore, HandshakeDaemonStore as _};
use harmonia_utils_hash::Algorithm::SHA256;
use tokio::sync::Mutex;

use crate::{
    tools::{Tool, Tools},
    util::{CloneBytes, IntoBytes},
};

// TODO: won't work on all platforms, perhaps could be truly static
pub static PLATFORM: LazyLock<bytes::Bytes> =
    LazyLock::new(|| format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS).into());

pub static OUTPUT_OUT: LazyLock<OutputName> = LazyLock::new(OutputName::default);
pub static OUTPUT_FLAGS: LazyLock<OutputName> =
    LazyLock::new(|| OutputName::from_str("flags").unwrap());

pub fn is_in_derivation() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| std::env::var_os("CARGO_DYNDRV_IN_DRV").is_some())
}

pub fn daemon_path() -> PathBuf {
    // Windows Nix: a Windows path is no unix:// URL, so the socket comes in its own variable
    if std::env::var("NIX_REMOTE").as_deref() == Ok("daemon")
        && let Some(path) = std::env::var_os("NIX_DAEMON_SOCKET_PATH")
    {
        return path.into();
    }
    if let Ok(from_env) = std::env::var("NIX_REMOTE") {
        from_env
            .strip_prefix("unix://")
            .map(ToString::to_string)
            .unwrap_or(from_env)
            .into()
    } else {
        "/nix/var/nix/daemon-socket/socket".into()
    }
}

pub async fn add_to_store_nar<T: DaemonStore>(
    store: &mut T,
    real_path: PathBuf,
    name: &str,
) -> eyre::Result<StorePath> {
    static CACHE_MUTEX: Mutex<Option<HashMap<PathBuf, StorePath>>> = Mutex::const_new(None);
    let mut guard = CACHE_MUTEX.lock().await;
    let cache = guard.get_or_insert_default();

    if let Some(store_path) = cache.get(&real_path) {
        Ok(store_path.clone())
    } else {
        // TODO: Don't put the entire nar in memory
        let mut encoder = nix_nar::Encoder::new(&real_path)?;
        let mut buf = Vec::new();
        std::io::copy(&mut encoder, &mut buf)?;
        let store_path = store
            .add_ca_to_store(
                name,
                ContentAddressMethodAlgorithm::NixArchive(SHA256),
                &Default::default(),
                false,
                buf.as_slice(),
            )
            .await?
            .path;
        cache.insert(real_path, store_path.clone());
        Ok(store_path)
    }
}

pub async fn add_drv_to_store<T: DaemonStore>(
    store: &mut T,
    store_dir: &StoreDir,
    drv: Derivation,
    drv_name: &str,
) -> eyre::Result<StorePath> {
    let refs = drv.inputs.iter().map(|p| p.root_path().clone()).collect();
    let buf = harmonia_store_aterm::print_derivation_aterm(store_dir, &drv.into_full());
    Ok(store
        .add_ca_to_store(
            &format!("{}.drv", drv_name),
            ContentAddressMethodAlgorithm::Text,
            &refs,
            false,
            buf.as_slice(),
        )
        .await?
        .path)
}

pub async fn submit_wrapper<T: DaemonStore>(
    store: &mut T,
    store_dir: &StoreDir,
    ln: &Tool,
    unit_name: &str,
    base_drv: &StorePath,
) -> eyre::Result<()> {
    // We're only allowed to submit if the name is correct.
    // The easiest way to do this without breaking the inner loop is a symlink
    // If we're running in nixpkgs, we'll get a $name environment variable with the
    // derivation name. outputs should be named "$name-$output_name.drv"
    let base_name = std::env::var("name")
        .wrap_err("could not read derivation name, is this in nixpkgs stdenv?")?;

    let output_name = format!("{}.drv", unit_name);
    let drv_name = format!("{}-{}", base_name, unit_name);

    let wrapper_drv = Derivation {
        name: StorePathName::from_str(&drv_name)?,
        outputs: BTreeMap::from([(
            OUTPUT_OUT.clone(),
            DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(SHA256)),
        )]),
        inputs: BTreeSet::from([
            SingleDerivedPath::Built {
                drv_path: Arc::new(SingleDerivedPath::Opaque(base_drv.clone())),
                output: OUTPUT_OUT.clone(),
            },
            SingleDerivedPath::Opaque(ln.store_path.clone()),
        ]),
        platform: PLATFORM.clone(),
        builder: ln.real_path.clone_bytes(),
        args: Vec::from([
            "-s".into(),
            Placeholder::ca_output(base_drv, &OUTPUT_OUT)
                .render()
                .into_bytes(),
            Placeholder::standard_output(&OUTPUT_OUT)
                .render()
                .into_bytes(),
        ]),

        env: BTreeMap::new(),
        structured_attrs: None,
    };

    let wrapper_drv_path = add_drv_to_store(store, store_dir, wrapper_drv, &drv_name).await?;

    store
        .submit_output(
            &SingleDerivedPath::Opaque(wrapper_drv_path),
            &OutputName::from_str(&output_name)?,
        )
        .await?;

    Ok(())
}

pub async fn target_env_drv<T: DaemonStore>(
    store: &mut T,
    store_dir: &StoreDir,
    tools: &Tools,
    target: &Option<String>,
) -> eyre::Result<StorePath> {
    static CACHE_MUTEX: Mutex<Option<HashMap<Option<String>, StorePath>>> = Mutex::const_new(None);
    let mut guard = CACHE_MUTEX.lock().await;
    let cache = guard.get_or_insert_default();
    if let Some(cached) = cache.get(target) {
        return Ok(cached.clone());
    }

    let name = StorePathName::from_str(&format!(
        "cargo-cfg-{}",
        target.as_deref().unwrap_or("host")
    ))?;
    let drv = Derivation {
        name: name.clone(),
        outputs: BTreeMap::from([(
            OUTPUT_OUT.clone(),
            DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::Flat(SHA256)),
        )]),
        inputs: BTreeSet::from([
            SingleDerivedPath::Opaque(tools.rustc.store_path.clone()),
            SingleDerivedPath::Opaque(tools.target_env.store_path.clone()),
        ]),
        platform: PLATFORM.clone(),
        builder: tools.target_env.real_path.clone_bytes(),
        args: Vec::from([
            tools.rustc.real_path.clone_bytes(),
            target.clone().unwrap_or_default().into(),
            Placeholder::standard_output(&OUTPUT_OUT)
                .render()
                .clone_bytes(),
        ]),
        // cargo asks rustc with its own environment: `RUSTC_BOOTSTRAP` adds the unstable cfgs
        // (`target_has_reliable_f16`), which compiler-builtins' build script reads
        env: std::env::var("RUSTC_BOOTSTRAP")
            .map(|v| BTreeMap::from([("RUSTC_BOOTSTRAP".into(), v.into())]))
            .unwrap_or_default(),
        structured_attrs: None,
    };

    add_drv_to_store(store, store_dir, drv, &name).await
}

#[cfg(unix)]
pub type Client = harmonia_store_remote::DaemonClient<
    tokio::net::unix::OwnedReadHalf,
    tokio::net::unix::OwnedWriteHalf,
>;

/// The daemon (or, in a derivation, the builder's socket) at `daemon_path`.
#[cfg(unix)]
pub async fn connect(store_dir: &StoreDir) -> eyre::Result<Client> {
    Ok(harmonia_store_remote::DaemonClientBuilder::new()
        .set_store_dir(store_dir)
        .build_unix(daemon_path())
        .await?
        .handshake()
        .await?)
}

#[cfg(windows)]
pub type Client = harmonia_store_remote::DaemonClient<
    tokio::io::ReadHalf<tokio::io::DuplexStream>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
>;

/// The daemon (or, in a derivation, the builder's socket) at `daemon_path`.
/// Neither std nor tokio opens an AF_UNIX socket on Windows: socket2 does,
/// blocking, and two threads carry its bytes to and from an in-memory pipe
/// the client reads and writes.
#[cfg(windows)]
pub async fn connect(store_dir: &StoreDir) -> eyre::Result<Client> {
    use std::io::{Read as _, Write as _};

    use socket2::{Domain, SockAddr, Socket, Type};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let path = daemon_path();
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket
        .connect(&SockAddr::unix(&path)?)
        .wrap_err_with(|| format!("connecting to {}", path.display()))?;
    let mut from_daemon = socket.try_clone()?;
    let mut to_daemon = socket;

    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (mut pipe_read, mut pipe_write) = tokio::io::split(theirs);
    let handle = tokio::runtime::Handle::current();
    let handle2 = handle.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n) = from_daemon.read(&mut buf) {
            if n == 0 || handle.block_on(pipe_write.write_all(&buf[..n])).is_err() {
                break;
            }
        }
        let _ = handle.block_on(pipe_write.shutdown());
    });
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n) = handle2.block_on(pipe_read.read(&mut buf)) {
            if n == 0 || to_daemon.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        let _ = to_daemon.shutdown(std::net::Shutdown::Write);
    });

    let (reader, writer) = tokio::io::split(ours);
    Ok(harmonia_store_remote::DaemonClientBuilder::new()
        .set_store_dir(store_dir)
        .build(reader, writer)
        .handshake()
        .await?)
}
