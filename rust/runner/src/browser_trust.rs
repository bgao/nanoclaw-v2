//! Makes Chromium trust the credential gateway.
//!
//! Chromium on Linux ignores `NODE_EXTRA_CA_CERTS` and `SSL_CERT_FILE`. It trusts only the
//! system roots and `~/.pki/nssdb`, so the CA of a gateway that inspects TLS must be imported
//! there or every agent-browser page fails. HOME is new for every container, so the database
//! always matches the mounted CA.
use anyhow::{Result, bail};
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::Command;

const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";

fn certificates(pem: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(BEGIN) {
        let Some(end) = rest[start..].find(END) else { break };
        found.push(&rest[start..start + end + END.len()]);
        rest = &rest[start + end + END.len()..];
    }
    found
}

/// ts: container/agent-runner/src/browser-trust.ts#trustGatewayCaForChromium
///
/// How many certificates were added. Never fatal: the agent still runs, only the browser's
/// HTTPS through the gateway fails.
pub fn trust_gateway_ca(
    ca: Option<&Path>,
    home: &Path,
    run: impl Fn(&[&str]) -> Result<()>,
    log: impl Fn(&str),
) -> usize {
    let Some(ca) = ca.filter(|ca| ca.exists()) else { return 0 };
    match import(ca, home, run) {
        Ok(0) => 0,
        Ok(count) => {
            log(&format!("Trusted {count} gateway CA certificate(s) for Chromium"));
            count
        }
        Err(error) => {
            log(&format!("Could not add gateway CA to Chromium trust: {error}"));
            0
        }
    }
}

fn import(ca: &Path, home: &Path, run: impl Fn(&[&str]) -> Result<()>) -> Result<usize> {
    let pem = String::from_utf8_lossy(&std::fs::read(ca)?).into_owned();
    let certificates = certificates(&pem);
    if certificates.is_empty() {
        return Ok(0);
    }
    let folder = home.join(".pki/nssdb");
    DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
    let database = format!("sql:{}", folder.display());
    if !folder.join("cert9.db").exists() {
        run(&["-N", "-d", &database, "--empty-password"])?;
    }
    let file = std::env::temp_dir().join(format!("gateway-ca-{}.pem", nanoclaw_core::id::random_uuid()));
    let added = certificates.iter().enumerate().try_for_each(|(at, pem)| {
        std::fs::write(&file, format!("{pem}\n"))?;
        let name = format!("nanoclaw-gateway-ca-{at}");
        run(&["-A", "-d", &database, "-n", &name, "-t", "C,,", "-i", &file.to_string_lossy()])
    });
    let _ = std::fs::remove_file(&file);
    added.map(|()| certificates.len())
}

pub fn certutil(args: &[&str]) -> Result<()> {
    let output = Command::new("certutil").args(args).output()?;
    if !output.status.success() {
        bail!("Command failed: certutil {}\n{}", args.join(" "), String::from_utf8_lossy(&output.stderr));
    }
    Ok(())
}
