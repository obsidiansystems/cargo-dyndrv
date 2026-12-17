use std::path::{Path, PathBuf};

use harmonia_store_derivation::placeholder::Placeholder;

/// What separates `PATH`-like lists here.
pub const PATH_SEP: &[u8] = if cfg!(windows) { b";" } else { b":" };

pub trait CloneBytes {
    fn clone_bytes(&self) -> bytes::Bytes;
}

pub trait IntoBytes {
    fn into_bytes(self) -> bytes::Bytes;
}

/// A path as derivations spell it: its bytes on Unix; on Windows its UTF-8
/// with `/` for `\`, which Windows takes alike and which needs no escaping.
pub fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_owned()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

impl IntoBytes for PathBuf {
    fn into_bytes(self) -> bytes::Bytes {
        path_bytes(&self).into()
    }
}

impl IntoBytes for Placeholder {
    fn into_bytes(self) -> bytes::Bytes {
        self.render().into_bytes()
    }
}

impl<T> CloneBytes for T
where
    T: AsRef<Path>,
{
    fn clone_bytes(&self) -> bytes::Bytes {
        path_bytes(self.as_ref()).into()
    }
}
