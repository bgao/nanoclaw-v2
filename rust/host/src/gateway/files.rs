//! Files the gateway wants inside a container, kept under a name made from their content: a
//! container that is running keeps the file it started with, whatever later ones get.
use anyhow::{Context, Result, bail};
use nanoclaw_core::id;
use rustix::fs::OFlags;
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const SYSTEM_CA_PATHS: [&str; 3] =
    ["/etc/ssl/cert.pem", "/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt"];

#[derive(Clone, Copy)]
pub enum Kind {
    Certificate,
    Bundle,
    /// A stand-in for a login file. Readable by us alone, like the real one would be.
    Stub,
}

/// ts: src/gateway-providers/onecli-files.ts#combinedCaBundle
///
/// The machine's certificates and the gateway's, for programs that read only one file.
pub fn combined_ca_bundle(certificate: &str) -> Result<Option<String>> {
    for path in SYSTEM_CA_PATHS {
        match fs::read(path) {
            Ok(system) => {
                let system = String::from_utf8_lossy(&system);
                return Ok(Some(format!("{}\n{}\n", system.trim_end(), certificate.trim_end())));
            }
            Err(_) => continue,
        }
    }
    Ok(None)
}

/// ts: src/gateway-providers/onecli-files.ts#stageOnecliFile
pub fn stage(data_dir: &Path, kind: Kind, content: &str) -> Result<PathBuf> {
    let folder = data_dir.join("onecli");
    DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
    let owner = rustix::process::getuid().as_raw();
    let found = fs::symlink_metadata(&folder)?;
    if !found.is_dir() || found.uid() != owner || found.mode() & 0o777 != 0o700 {
        bail!("OneCLI file directory must be owned by the current user with mode 0700");
    }
    let digest = id::hex(&Sha256::digest(content));
    let (name, mode) = match kind {
        Kind::Certificate => (format!("ca-{digest}.pem"), 0o644),
        Kind::Bundle => (format!("combined-{digest}.pem"), 0o644),
        Kind::Stub => (format!("stub-{digest}"), 0o600),
    };
    let path = folder.join(name);
    if is_staged(&path, content, mode, owner)? {
        return Ok(path);
    }
    let temporary = folder.join(format!(".pending-{}", id::random_uuid()));
    let write = || -> Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(mode).open(&temporary)?;
        file.write_all(content.as_bytes())?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&temporary, &path)
            .with_context(|| format!("Could not publish OneCLI staged file: {}", path.display()))
    };
    write().inspect_err(|_| drop(fs::remove_file(&temporary)))?;
    if !is_staged(&path, content, mode, owner)? {
        bail!("OneCLI staged file validation failed after publish: {}", path.display());
    }
    Ok(path)
}

fn is_staged(path: &Path, content: &str, mode: u32, owner: u32) -> Result<bool> {
    let found = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        found => found?,
    };
    if !found.is_file() || found.uid() != owner {
        bail!("OneCLI staged file has an unexpected type or owner: {}", path.display());
    }
    let mut text = Vec::new();
    let nofollow = OFlags::NOFOLLOW.bits() as i32;
    OpenOptions::new().read(true).custom_flags(nofollow).open(path)?.read_to_end(&mut text)?;
    Ok(found.mode() & 0o777 == mode && text == content.as_bytes())
}
