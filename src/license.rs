//! Licensing for tvscan, proprietary software of Rekognition Pty Ltd.
//!
//! - A **licence key** is a grant (who, which computer, until when) signed with Rekognition's
//!   private Ed25519 key. The app holds only the public key, so a key cannot be made or
//!   altered without the owner's private key, and it only works on the computer it was issued for.
//! - Every installation gets a **free trial of 4 months** from its first run. The trial start is
//!   kept in three tamper-checked files and cross-checked against the
//!   age of the app's own data, so deleting one marker does not restart it. Setting the system
//!   clock back is detected.
//! - The owner issues and extends licences with the Admin panel (Licence page) or the
//!   `tvscan-license` tool, on the computer that holds the private key.

use anyhow::{bail, Context, Result};
use base64::Engine;
use chrono::{DateTime, Months, NaiveDate, TimeZone, Utc};
use ed25519_dalek::{Signer, Verifier};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const OWNER: &str = "Rekognition Pty Ltd";
pub const PRODUCT: &str = "tvscan";
/// Free trial length from the first run.
pub const TRIAL_MONTHS: u32 = 4;
/// Rekognition's licence-signing public key (Ed25519, base64). The private half never leaves the
/// owner's keychain.
pub const PUBLIC_KEY: &str = "FjxzGzCzYtHj1gJvKiMIZ0mwqwLEphvwusidIRMrzm0";
/// Where licence requests go (set when building: REKOGNITION_LICENSE_EMAIL).
pub fn contact() -> Option<&'static str> {
    option_env!("REKOGNITION_LICENSE_EMAIL").filter(|s| !s.trim().is_empty())
}

const KC_ADMIN: &str = "io.rekognition.tvscan.admin";
const PREFIX: &str = "RKG1";
// Mixed into the trial markers' check value (with the machine code).
const SALT: &[u8] = b"rekognition/tvscan/trial/v1/3f9c1d7e";

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

/// What a licence key grants.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Grant {
    pub v: u8,
    /// Licence number, e.g. "RK-20261210-4F2A".
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub email: String,
    /// Machine code of the computer it is for.
    pub machine: String,
    /// Day issued, YYYY-MM-DD.
    pub issued: String,
    /// Last day it is valid, YYYY-MM-DD; None = no end date.
    #[serde(default)]
    pub expires: Option<String>,
}

impl Grant {
    pub fn expires_on(&self) -> Option<NaiveDate> {
        self.expires.as_deref().and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
    }
    /// Days left including today (None = no end date).
    pub fn days_left(&self, now: DateTime<Utc>) -> Option<i64> {
        self.expires_on().map(|e| (e - now.date_naive()).num_days() + 1)
    }
}

// ---------------------------------------------------------------- machine code

fn raw_machine_id() -> String {
    #[cfg(target_os = "macos")]
    {
        if let Ok(o) = std::process::Command::new("/usr/sbin/ioreg").args(["-rd1", "-c", "IOPlatformExpertDevice"]).output() {
            let s = String::from_utf8_lossy(&o.stdout);
            if let Some(l) = s.lines().find(|l| l.contains("IOPlatformUUID")) {
                if let Some(v) = l.split('"').nth(3) {
                    return v.to_string();
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let mut c = std::process::Command::new("reg");
        c.args(["query", r"HKLM\SOFTWARE\Microsoft\Cryptography", "/v", "MachineGuid"]);
        crate::platform::no_window(&mut c);
        if let Ok(o) = c.output() {
            let s = String::from_utf8_lossy(&o.stdout);
            if let Some(v) = s.split_whitespace().last() {
                return v.to_string();
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/etc/machine-id") {
            return s.trim().to_string();
        }
    }
    String::new()
}

/// This computer's code, e.g. "7F3A-91C2-0B5E-D418": what a licence is issued for.
pub fn machine_code() -> String {
    use sha2::Digest;
    static CODE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CODE.get_or_init(|| {
        let raw = raw_machine_id();
        let h = sha2::Sha256::digest(format!("rekognition-tvscan:{}", raw.to_lowercase()).as_bytes());
        let hex: String = h.iter().take(8).map(|b| format!("{b:02X}")).collect();
        format!("{}-{}-{}-{}", &hex[0..4], &hex[4..8], &hex[8..12], &hex[12..16])
    })
    .clone()
}

/// Normalise a machine code typed or pasted by a person.
pub fn clean_code(s: &str) -> String {
    let h: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect::<String>().to_uppercase();
    if h.len() != 16 {
        return s.trim().to_uppercase();
    }
    format!("{}-{}-{}-{}", &h[0..4], &h[4..8], &h[8..12], &h[12..16])
}

// ---------------------------------------------------------------- keys

fn public_key() -> Result<ed25519_dalek::VerifyingKey> {
    let b = b64().decode(PUBLIC_KEY).context("licence public key missing from this build")?;
    let arr: [u8; 32] = b.try_into().map_err(|_| anyhow::anyhow!("bad licence public key"))?;
    Ok(ed25519_dalek::VerifyingKey::from_bytes(&arr)?)
}

/// Make a licence key from a grant with the owner's signing key.
pub fn sign(g: &Grant, key: &ed25519_dalek::SigningKey) -> Result<String> {
    let body = serde_json::to_vec(g)?;
    let sig = key.sign(&body);
    Ok(format!("{PREFIX}.{}.{}", b64().encode(&body), b64().encode(sig.to_bytes())))
}

/// Check a licence key's signature (any computer). Returns its grant.
pub fn verify(key: &str) -> Result<Grant> {
    let key: String = key.split_whitespace().collect();
    let mut it = key.splitn(3, '.');
    let (p, body, sig) = (it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""));
    if p != PREFIX || body.is_empty() || sig.is_empty() {
        bail!("that is not a tvscan licence key (it starts with {PREFIX}.)");
    }
    let body = b64().decode(body).context("licence key is damaged")?;
    let sig = b64().decode(sig).context("licence key is damaged")?;
    let sig = ed25519_dalek::Signature::from_slice(&sig).context("licence key is damaged")?;
    public_key()?.verify(&body, &sig).map_err(|_| anyhow::anyhow!("licence key is not genuine (signature check failed)"))?;
    let g: Grant = serde_json::from_slice(&body).context("licence key is damaged")?;
    Ok(g)
}

/// The owner's signing key, if this computer holds it.
pub fn admin_key() -> Option<ed25519_dalek::SigningKey> {
    let s = keyring::Entry::new(KC_ADMIN, "signing-key").ok()?.get_password().ok()?;
    let b = b64().decode(s.trim()).ok()?;
    let arr: [u8; 32] = b.try_into().ok()?;
    let k = ed25519_dalek::SigningKey::from_bytes(&arr);
    // Only the key that matches this build counts.
    (b64().encode(k.verifying_key().to_bytes()) == PUBLIC_KEY).then_some(k)
}

/// Non-secret marker that this computer is the owner's (so the app shows the Admin panel
/// without touching the keychain until a licence is issued).
fn admin_marker() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".config").join("rekognition").join("tvscan-admin"))
}

fn mark_admin() {
    if let Some(p) = admin_marker() {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, PUBLIC_KEY);
    }
}

/// This computer has been set up as the owner's (Admin panel shown).
pub fn is_admin() -> bool {
    admin_marker().and_then(|p| std::fs::read_to_string(p).ok()).map(|s| s.trim() == PUBLIC_KEY).unwrap_or(false)
}

/// Create the owner's signing key (once) in the keychain. Returns the public key (base64).
pub fn admin_keygen() -> Result<String> {
    let e = keyring::Entry::new(KC_ADMIN, "signing-key")?;
    if let Ok(s) = e.get_password() {
        mark_admin();
        let b = b64().decode(s.trim())?;
        let arr: [u8; 32] = b.try_into().map_err(|_| anyhow::anyhow!("stored key is damaged"))?;
        return Ok(b64().encode(ed25519_dalek::SigningKey::from_bytes(&arr).verifying_key().to_bytes()));
    }
    let k = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
    e.set_password(&b64().encode(k.to_bytes()))?;
    mark_admin();
    Ok(b64().encode(k.verifying_key().to_bytes()))
}

/// The raw signing key text for a backup (owner only).
pub fn admin_export() -> Result<String> {
    Ok(keyring::Entry::new(KC_ADMIN, "signing-key")?.get_password().context("no signing key on this computer")?)
}

/// Put a backed-up signing key into this computer's keychain.
pub fn admin_import(text: &str) -> Result<()> {
    let b = b64().decode(text.trim()).context("not a signing key")?;
    let arr: [u8; 32] = b.try_into().map_err(|_| anyhow::anyhow!("not a signing key"))?;
    let k = ed25519_dalek::SigningKey::from_bytes(&arr);
    if b64().encode(k.verifying_key().to_bytes()) != PUBLIC_KEY {
        bail!("that key does not match this build's public key");
    }
    keyring::Entry::new(KC_ADMIN, "signing-key")?.set_password(text.trim())?;
    mark_admin();
    Ok(())
}

/// Build a grant for `months` (None = no end date) from today.
pub fn new_grant(name: &str, email: &str, machine: &str, months: Option<u32>, now: DateTime<Utc>) -> Grant {
    use rand::Rng;
    let today = now.date_naive();
    let expires = months.and_then(|m| today.checked_add_months(Months::new(m))).map(|d| d.format("%Y-%m-%d").to_string());
    Grant {
        v: 1,
        id: format!("RK-{}-{:04X}", today.format("%Y%m%d"), rand::thread_rng().gen::<u16>()),
        name: name.trim().to_string(),
        email: email.trim().to_string(),
        machine: clean_code(machine),
        issued: today.format("%Y-%m-%d").to_string(),
        expires,
    }
}

// ---------------------------------------------------------------- storage

fn cfg_dir() -> Option<PathBuf> {
    crate::config::Config::user_path().and_then(|p| p.parent().map(|p| p.to_path_buf()))
}

fn license_file() -> Option<PathBuf> {
    cfg_dir().map(|d| d.join("license.key"))
}

// Licence and trial records are plain files (signed or check-summed), not keychain items, so
// the app, the command-line tool and future updates read them without keychain prompts.
fn license_files() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = license_file().into_iter().collect();
    if let Some(d) = dirs::data_dir() {
        v.push(d.join("Rekognition").join("tvscan.license"));
    }
    v
}

/// The best valid licence for this computer among the stored ones.
pub fn installed() -> Option<Grant> {
    let keys: Vec<String> = license_files().iter().filter_map(|p| std::fs::read_to_string(p).ok()).collect();
    let me = machine_code();
    keys.iter()
        .filter_map(|k| verify(k).ok())
        .filter(|g| g.machine == me)
        .max_by_key(|g| g.expires_on().unwrap_or(NaiveDate::MAX))
}

/// Check and keep a licence key for this computer.
pub fn activate(key: &str) -> Result<Grant> {
    let g = verify(key)?;
    if g.machine != machine_code() {
        bail!("this licence is for another computer (machine code {}); this one is {}", g.machine, machine_code());
    }
    if let Some(d) = g.days_left(Utc::now()) {
        if d <= 0 {
            bail!("this licence ended on {}", g.expires.clone().unwrap_or_default());
        }
    }
    let key: String = key.split_whitespace().collect();
    let mut saved = false;
    for p in license_files() {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        saved |= std::fs::write(&p, &key).is_ok();
    }
    if !saved {
        bail!("could not save the licence");
    }
    Ok(g)
}

// ---------------------------------------------------------------- trial

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
struct Marker {
    /// First run (unix seconds).
    start: i64,
    /// Latest time seen (unix seconds): catches a clock set back.
    seen: i64,
}

fn mac(m: &Marker) -> String {
    use hmac::Mac;
    let mut h = <hmac::Hmac<sha2::Sha256>>::new_from_slice(&[SALT, machine_code().as_bytes()].concat()).unwrap();
    h.update(format!("{}:{}", m.start, m.seen).as_bytes());
    h.finalize().into_bytes().iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn encode_marker(m: &Marker) -> String {
    format!("{}.{}.{}", m.start, m.seen, mac(m))
}

/// Ok(None) = absent, Err = present but altered.
fn decode_marker(s: Option<String>) -> Result<Option<Marker>, ()> {
    let Some(s) = s else { return Ok(None) };
    let p: Vec<&str> = s.trim().split('.').collect();
    if p.len() != 3 {
        return Err(());
    }
    let m = Marker { start: p[0].parse().map_err(|_| ())?, seen: p[1].parse().map_err(|_| ())? };
    if mac(&m) != p[2] {
        return Err(());
    }
    Ok(Some(m))
}

fn marker_files() -> Vec<PathBuf> {
    let mut v = vec![];
    if let Some(d) = dirs::data_dir() {
        v.push(d.join("Rekognition").join(".tvscan-install"));
    }
    if let Some(d) = cfg_dir() {
        v.push(d.join(".install"));
    }
    if let Some(d) = dirs::preference_dir() {
        v.push(d.join(".io.rekognition.tvscan"));
    }
    v
}

/// Earliest creation time of the app's own data: a floor for the install date.
fn data_age() -> Option<i64> {
    let d = cfg_dir()?;
    let mut best: Option<i64> = None;
    for e in std::fs::read_dir(&d).ok()?.flatten() {
        if let Ok(md) = e.metadata() {
            if let Ok(t) = md.created().or_else(|_| md.modified()) {
                if let Ok(x) = t.duration_since(std::time::UNIX_EPOCH) {
                    let s = x.as_secs() as i64;
                    best = Some(best.map_or(s, |b: i64| b.min(s)));
                }
            }
        }
    }
    best
}

/// Where this installation stands.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub enum Status {
    Licensed { grant: Grant, days_left: Option<i64> },
    Trial { started: NaiveDate, ends: NaiveDate, days_left: i64 },
    /// Trial over or licence ended / invalid: the app is locked until a licence is added.
    Locked { reason: String, started: Option<NaiveDate> },
}

impl Status {
    pub fn usable(&self) -> bool {
        !matches!(self, Status::Locked { .. })
    }
    pub fn short(&self) -> String {
        match self {
            Status::Licensed { grant, days_left: None } => format!("Licensed to {}", grant.name),
            Status::Licensed { grant, days_left: Some(d) } => format!("Licensed to {} · {d} days left", grant.name),
            Status::Trial { days_left, .. } => format!("Free trial · {days_left} days left"),
            Status::Locked { .. } => "Licence needed".into(),
        }
    }
}

/// Trial window from the markers (creating them on first run), or why it is not allowed.
fn trial(now: i64) -> Result<(NaiveDate, NaiveDate), String> {
    let all: Vec<Result<Option<Marker>, ()>> = marker_files().iter().map(|p| decode_marker(std::fs::read_to_string(p).ok())).collect();
    if all.iter().any(|r| r.is_err()) {
        return Err("The trial record on this computer was altered, so the free trial has ended.".into());
    }
    let found: Vec<Marker> = all.into_iter().flatten().flatten().collect();
    let mut start = found.iter().map(|m| m.start).min().unwrap_or(now);
    if let Some(a) = data_age() {
        start = start.min(a);
    }
    let seen = found.iter().map(|m| m.seen).max().unwrap_or(now);
    if now + 86_400 < seen {
        return Err("The computer's clock is earlier than when tvscan last ran. Set the correct date and time.".into());
    }
    let m = Marker { start, seen: seen.max(now) };
    let enc = encode_marker(&m);
    for p in marker_files() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(&p, &enc);
    }
    let s = Utc.timestamp_opt(start, 0).single().unwrap_or_else(Utc::now).date_naive();
    let end = s.checked_add_months(Months::new(TRIAL_MONTHS)).unwrap_or(s);
    Ok((s, end))
}

/// Current licence status (reads the keychain and files; call it now and then, not every frame).
pub fn status() -> Status {
    let now = Utc::now();
    let tr = trial(now.timestamp());
    if let Err(reason) = &tr {
        if reason.contains("clock") {
            return Status::Locked { reason: reason.clone(), started: None };
        }
    }
    if let Some(g) = installed() {
        let d = g.days_left(now);
        if d.map_or(true, |d| d > 0) {
            return Status::Licensed { grant: g, days_left: d };
        }
    }
    match tr {
        Ok((s, e)) => {
            let left = (e - now.date_naive()).num_days();
            if left > 0 {
                Status::Trial { started: s, ends: e, days_left: left }
            } else {
                Status::Locked { reason: format!("The free {TRIAL_MONTHS}-month trial ended on {}.", e.format("%-d %b %Y")), started: Some(s) }
            }
        }
        Err(reason) => Status::Locked { reason, started: None },
    }
}

/// Text of a licence (or extension) request to email to Rekognition.
pub fn request_text(name: &str, email: &str, st: &Status) -> String {
    let state = match st {
        Status::Licensed { grant, .. } => format!("Current licence: {} (ends {})", grant.id, grant.expires.clone().unwrap_or_else(|| "never".into())),
        Status::Trial { started, ends, .. } => format!("Free trial: {} to {}", started, ends),
        Status::Locked { reason, .. } => format!("Locked: {reason}"),
    };
    format!(
        "Hello Rekognition,\n\nPlease issue or extend my tvscan licence.\n\nName: {}\nEmail: {}\nMachine code: {}\n{}\nVersion: {}\n\nThank you.",
        name.trim(),
        email.trim(),
        machine_code(),
        state,
        env!("CARGO_PKG_VERSION")
    )
}

/// Pull (name, email, machine code) out of a pasted request email.
pub fn parse_request(text: &str) -> (String, String, String) {
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(k).map(|v| v.trim().to_string()))
            .unwrap_or_default()
    };
    (get("Name:"), get("Email:"), clean_code(&get("Machine code:")))
}

/// mailto: link with subject and body.
pub fn mailto(to: &str, subject: &str, body: &str) -> String {
    format!("mailto:{to}?subject={}&body={}", crate::oauth::url_encode(subject), crate::oauth::url_encode(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_round_trip_with_test_key() {
        let k = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let g = new_grant("Pat", "pat@example.com", "7f3a91c20b5ed418", Some(4), Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap());
        assert_eq!(g.machine, "7F3A-91C2-0B5E-D418");
        assert_eq!(g.expires.as_deref(), Some("2027-04-10"));
        let key = sign(&g, &k).unwrap();
        // Verify against the test key directly (the build's key is different).
        let mut it = key.splitn(3, '.');
        let _ = it.next();
        let body = b64().decode(it.next().unwrap()).unwrap();
        let sig = ed25519_dalek::Signature::from_slice(&b64().decode(it.next().unwrap()).unwrap()).unwrap();
        assert!(k.verifying_key().verify(&body, &sig).is_ok());
        // A changed body fails.
        let mut bad = body.clone();
        bad[5] ^= 1;
        assert!(k.verifying_key().verify(&bad, &sig).is_err());
        // Not genuine for this build's key.
        assert!(verify(&key).is_err());
    }

    #[test]
    fn markers_and_requests() {
        let m = Marker { start: 100, seen: 200 };
        assert_eq!(decode_marker(Some(encode_marker(&m))).unwrap(), Some(m));
        let tampered = encode_marker(&m).replacen("100", "999", 1);
        assert!(decode_marker(Some(tampered)).is_err());
        let st = Status::Trial { started: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(), ends: NaiveDate::from_ymd_opt(2027, 4, 1).unwrap(), days_left: 100 };
        let r = request_text("Pat Lee", "pat@example.com", &st);
        let (n, e, c) = parse_request(&r);
        assert_eq!((n.as_str(), e.as_str()), ("Pat Lee", "pat@example.com"));
        assert_eq!(c, machine_code());
    }
}
