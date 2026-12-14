//! This machine's identity: an Ed25519 key. The public half is the iroh endpoint id.

use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path};

use anyhow::{Context, Result, bail};
use iroh::SecretKey;

pub fn load_or_create(home: &Path) -> Result<SecretKey> {
    let path = home.join("secret.key");
    if path.exists() {
        let hex_str = fs::read_to_string(&path)?;
        let bytes = hex::decode(hex_str.trim()).context("secret.key is not hex")?;
        let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice()) else {
            bail!("secret.key must be 32 bytes");
        };
        return Ok(SecretKey::from_bytes(&arr));
    }
    let key = SecretKey::generate();
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("create {}", path.display()))?;
    writeln!(f, "{}", hex::encode(key.to_bytes()))?;
    Ok(key)
}
