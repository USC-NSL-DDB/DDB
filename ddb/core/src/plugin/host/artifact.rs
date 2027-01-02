//! A single, explicitly pinned executable per package. Run the verified
//! bytes from a private directory so replacing the source cannot change them.
use std::{
    fs::{self, File, Permissions},
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

const MAX_PACKAGE_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn verified(source: &Path, digest: &str) -> Result<Vec<u8>> {
    ensure!(
        fs::metadata(source)?.is_file(),
        "plugin must be a regular file"
    );
    let mut bytes = Vec::new();
    File::open(source)?
        .take(MAX_PACKAGE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= MAX_PACKAGE_BYTES,
        "invalid plugin size"
    );
    ensure!(
        digest == format!("{:x}", Sha256::digest(&bytes)),
        "plugin SHA-256 mismatch"
    );
    Ok(bytes)
}

pub(crate) fn install(source: &Path, digest: &str, dir: &Path) -> Result<PathBuf> {
    ensure!(dir.is_absolute(), "plugin directory must be absolute");
    let bytes = verified(source, digest)?;
    fs::create_dir_all(dir)?;
    let destination = dir.join(digest);
    let mut staged = NamedTempFile::new_in(dir)?;
    staged.write_all(&bytes)?;
    staged
        .as_file()
        .set_permissions(Permissions::from_mode(0o500))?;
    staged
        .persist(&destination)
        .context("installing verified plugin")?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_only_publishes_verified_bytes() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::write(&source, b"version one").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"version one"));
        let dest = install(&source, &digest, root.path()).unwrap();
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o500
        );
        fs::write(&source, b"version two").unwrap();
        assert!(install(&source, &digest, root.path()).is_err());
        assert_eq!(fs::read(dest).unwrap(), b"version one");
    }
}
