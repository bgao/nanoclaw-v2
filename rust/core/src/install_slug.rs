//! Per-checkout install identifiers. Lets two NanoClaw installs coexist on
//! one host without clobbering each other's service registration or the
//! shared `nanoclaw-agent:latest` docker image tag.
//!
//! Slug is sha1(projectRoot)[:8]: deterministic per checkout path, stable
//! across re-runs, unique enough across installs.
//!
//! NANOCLAW_INSTALL_ID overrides the derivation for deployments where the
//! checkout path is not a stable identity (copied or ephemeral trees). The value
//! flows into docker labels, image names, and service unit names, hence the
//! conservative charset.
use anyhow::{Result, bail};
use sha1::{Digest, Sha1};
use std::path::Path;

fn valid_install_id(id: &str) -> bool {
    let word = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    id.len() <= 32 && id.bytes().next().is_some_and(word) && id.bytes().all(|b| word(b) || b == b'_' || b == b'-')
}

/// ts: src/install-slug.ts#getInstallSlug
pub fn install_slug(project_root: &Path) -> Result<String> {
    if let Some(id) = std::env::var("NANOCLAW_INSTALL_ID").ok().filter(|id| !id.is_empty()) {
        if !valid_install_id(&id) {
            bail!("NANOCLAW_INSTALL_ID must be 1-32 chars of [a-z0-9_-] starting alphanumeric (got '{id}')");
        }
        return Ok(id);
    }
    let digest = Sha1::digest(project_root.as_os_str().as_encoded_bytes());
    Ok(digest[..4].iter().map(|b| format!("{b:02x}")).collect())
}

/// ts: src/install-slug.ts#getLaunchdLabel
///
/// launchd Label + plist basename. e.g. `com.nanoclaw-v2-ab12cd34`.
pub fn launchd_label(project_root: &Path) -> Result<String> {
    Ok(format!("com.nanoclaw-v2-{}", install_slug(project_root)?))
}

/// ts: src/install-slug.ts#getSystemdUnit
///
/// systemd unit name (no .service suffix). e.g. `nanoclaw-v2-ab12cd34`.
pub fn systemd_unit(project_root: &Path) -> Result<String> {
    Ok(format!("nanoclaw-v2-{}", install_slug(project_root)?))
}

/// ts: src/install-slug.ts#getContainerImageBase
///
/// Docker image base (no tag). e.g. `nanoclaw-agent-v2-ab12cd34`.
pub fn container_image_base(project_root: &Path) -> Result<String> {
    Ok(format!("nanoclaw-agent-v2-{}", install_slug(project_root)?))
}

/// ts: src/install-slug.ts#getDefaultContainerImage
///
/// Default full container image reference with `:latest` tag.
pub fn default_container_image(project_root: &Path) -> Result<String> {
    Ok(format!("{}:latest", container_image_base(project_root)?))
}
