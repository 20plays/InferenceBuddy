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

/// The person this machine belongs to. The person key is created on a person's first
/// machine and stays there: it signs the roster, the list of all their machines. Other
/// machines (linked with `ibd device link`) only carry the signed roster, so a lost
/// machine can be removed by signing a roster without it.
pub fn person_key(home: &Path) -> Option<SecretKey> {
    let hex_str = fs::read_to_string(home.join("person.key")).ok()?;
    let bytes = hex::decode(hex_str.trim()).ok()?;
    Some(SecretKey::from_bytes(&<[u8; 32]>::try_from(bytes.as_slice()).ok()?))
}

pub fn write_private(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// The secret that programs on this machine show ibd to use its /ib/ control routes
/// (control.token, mode 0600: only this user can read it). Made once.
pub fn control_token(home: &Path) -> Result<String> {
    let path = home.join("control.token");
    if let Ok(t) = fs::read_to_string(&path)
        && t.trim().len() >= 32
    {
        return Ok(t.trim().to_string());
    }
    let t = crate::sandbox::random_hex(32);
    write_private(&path, &t)?;
    Ok(t)
}

pub const TOKEN_HEADER: &str = "x-ibd-token";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Device {
    /// iroh endpoint id.
    pub id: String,
    pub name: String,
}

/// A person's machines, signed by their person key. The highest valid version wins.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Roster {
    pub person: String,
    pub version: u64,
    pub devices: Vec<Device>,
    /// Hex Ed25519 signature over `signed_bytes`.
    pub sig: String,
}

impl Roster {
    fn signed_bytes(person: &str, version: u64, devices: &[Device]) -> Vec<u8> {
        let body = serde_json::to_vec(&(person, version, devices)).unwrap_or_default();
        [b"inferencebuddy roster v1\0".as_slice(), &body].concat()
    }

    pub fn sign(key: &SecretKey, version: u64, devices: Vec<Device>) -> Self {
        let person = key.public().to_string();
        let sig = key.sign(&Self::signed_bytes(&person, version, &devices));
        Self { person, version, devices, sig: hex::encode(sig.to_bytes()) }
    }

    /// The signature is valid for the person it names.
    pub fn verify(&self) -> bool {
        let Ok(pk) = self.person.parse::<iroh::PublicKey>() else { return false };
        let Ok(bytes) = hex::decode(&self.sig) else { return false };
        let Ok(arr) = <[u8; 64]>::try_from(bytes.as_slice()) else { return false };
        let sig = iroh::Signature::from_bytes(&arr);
        pk.verify(&Self::signed_bytes(&self.person, self.version, &self.devices), &sig).is_ok()
    }

    pub fn has(&self, id: &iroh::EndpointId) -> bool {
        let s = id.to_string();
        self.devices.iter().any(|d| d.id == s)
    }
}

pub fn load_roster(home: &Path) -> Option<Roster> {
    let r: Roster = serde_json::from_slice(&fs::read(home.join("roster.json")).ok()?).ok()?;
    r.verify().then_some(r)
}

pub fn save_roster(home: &Path, r: &Roster) -> Result<()> {
    write_private(&home.join("roster.json"), &serde_json::to_string_pretty(r)?)
}

/// Make sure this machine has a person: on a fresh install, create a person key and a
/// roster with just this machine.
pub fn ensure_person(home: &Path, device: &SecretKey) -> Result<Roster> {
    if let Some(r) = load_roster(home) {
        if r.has(&device.public()) {
            return Ok(r);
        }
        bail!("roster.json doesn't list this machine; it was removed from its person's machines");
    }
    let key = match person_key(home) {
        Some(k) => k,
        None => {
            let k = SecretKey::generate();
            write_private(&home.join("person.key"), &format!("{}\n", hex::encode(k.to_bytes())))?;
            k
        }
    };
    let r = Roster::sign(&key, 1, vec![Device { id: device.public().to_string(), name: hostname() }]);
    save_roster(home, &r)?;
    Ok(r)
}

/// Adopt another person's roster (this machine was linked to them). Drops this
/// machine's own person key.
pub fn adopt_roster(home: &Path, r: &Roster) -> Result<()> {
    save_roster(home, r)?;
    let _ = fs::remove_file(home.join("person.key"));
    Ok(())
}

pub fn hostname() -> String {
    // IBD_MACHINE_NAME names this machine instead (several test daemons on one PC).
    if let Ok(n) = std::env::var("IBD_MACHINE_NAME")
        && !n.trim().is_empty()
    {
        return n.trim().to_string();
    }
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "this machine".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roster_signature() {
        let k = SecretKey::generate();
        let d = Device { id: SecretKey::generate().public().to_string(), name: "pc".into() };
        let r = Roster::sign(&k, 3, vec![d.clone()]);
        assert!(r.verify());
        let mut forged = r.clone();
        forged.devices.push(Device { id: SecretKey::generate().public().to_string(), name: "evil".into() });
        assert!(!forged.verify());
        let mut other = Roster::sign(&SecretKey::generate(), 3, vec![d]);
        other.person = r.person.clone();
        assert!(!other.verify());
    }
}
