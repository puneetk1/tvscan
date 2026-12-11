//! `tvscan backup` / `tvscan restore`: the whole data folder in one encrypted file.
//!
//! The backup is a gzipped tar of the data folder (settings, history database, models, agent
//! memory, journals), encrypted with a passphrase (age format, scrypt). The history database is
//! copied with SQLite's online backup, so a backup is consistent even while tvscan is trading.
//! With `--with-keys`, the API keys and broker sign-ins tvscan keeps in the Keychain go inside
//! the encrypted file too, and `restore` puts them back into the new computer's Keychain.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use age::secrecy::SecretString;

const KEYCHAIN_SERVICE: &str = "tvscan";
const MANIFEST: &str = "backup-manifest.json";
const KEYS_FILE: &str = "keychain.json";
/// Files in the data folder never copied as is: the live database (snapshotted instead).
const SKIP: &[&str] = &[crate::store::DB_FILE, "tvscan.db-wal", "tvscan.db-shm", "tvscan.db-journal"];

#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub tvscan_version: String,
    pub created: String,
    pub files: usize,
    pub bytes: u64,
    pub with_keys: bool,
    pub keys: Vec<String>,
}

/// Every Keychain item tvscan creates (service "tvscan"). The licence signing key is never
/// included: it belongs to the vendor, not to a tvscan installation.
pub fn keychain_accounts() -> Vec<String> {
    let mut v = vec!["anthropic-api-key".to_string(), "tiger-private-key".into(), "tipranks-api-key".into()];
    for p in crate::ai::PROVIDERS.iter().filter(|p| p.id != "anthropic") {
        v.push(format!("ai-key-{}", p.id));
    }
    for mode in ["paper", "live"] {
        for w in ["key-id", "secret"] {
            v.push(format!("alpaca-{mode}-{w}"));
        }
    }
    for who in ["saxo-live", "saxo-sim", "moomoo"] {
        v.push(format!("{who}-tokens"));
    }
    v
}

fn read_keychain() -> BTreeMap<String, String> {
    keychain_accounts()
        .into_iter()
        .filter_map(|a| {
            let s = keyring::Entry::new(KEYCHAIN_SERVICE, &a).ok()?.get_password().ok()?;
            (!s.is_empty()).then_some((a, s))
        })
        .collect()
}

fn data_dir() -> Result<PathBuf> {
    crate::config::Config::data_dir().context("no home directory")
}

/// Default folder for backups: ~/tvscan-backups.
pub fn default_out_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join("tvscan-backups"))
}

/// Write an encrypted backup of the data folder into `out_dir`; returns its path and manifest.
pub fn backup(out_dir: &Path, passphrase: &str, with_keys: bool) -> Result<(PathBuf, Manifest)> {
    if passphrase.chars().count() < 8 {
        bail!("use a passphrase of at least 8 characters");
    }
    let dir = data_dir()?;
    if !dir.is_dir() {
        bail!("no data folder at {}", dir.display());
    }
    std::fs::create_dir_all(out_dir)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let out = out_dir.join(format!("tvscan-backup-{stamp}.age"));
    let part = out.with_extension("age.part");

    // Consistent copy of the live history database.
    let snap = std::env::temp_dir().join(format!("tvscan-snapshot-{}-{stamp}.db", std::process::id()));
    let have_db = crate::store::db_path().is_some_and(|p| p.exists());
    if have_db {
        crate::store::snapshot_to(&snap)?;
    }
    let keys = if with_keys { read_keychain() } else { BTreeMap::new() };

    let file = std::fs::File::create(&part).with_context(|| format!("could not write {}", part.display()))?;
    let enc = age::Encryptor::with_user_passphrase(SecretString::from(passphrase.to_string()));
    let aw = enc.wrap_output(std::io::BufWriter::new(file))?;
    let gz = flate2::write::GzEncoder::new(aw, flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    tar.follow_symlinks(false);

    let (mut files, mut bytes) = (0usize, 0u64);
    for e in walkdir::WalkDir::new(&dir).follow_links(false) {
        let e = e?;
        if !e.file_type().is_file() {
            continue;
        }
        let rel = e.path().strip_prefix(&dir)?;
        let name = rel.to_string_lossy().to_string();
        if SKIP.contains(&name.as_str()) || name.ends_with(".part") || name == KEYS_FILE || name == MANIFEST {
            continue;
        }
        tar.append_path_with_name(e.path(), rel)?;
        files += 1;
        bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
    }
    if have_db {
        tar.append_path_with_name(&snap, crate::store::DB_FILE)?;
        files += 1;
        bytes += std::fs::metadata(&snap).map(|m| m.len()).unwrap_or(0);
    }
    let manifest = Manifest {
        format: 1,
        tvscan_version: env!("CARGO_PKG_VERSION").into(),
        created: chrono::Local::now().to_rfc3339(),
        files,
        bytes,
        with_keys,
        keys: keys.keys().cloned().collect(),
    };
    let mut add = |name: &str, data: &[u8]| -> Result<()> {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o600);
        h.set_mtime(chrono::Utc::now().timestamp() as u64);
        h.set_cksum();
        tar.append_data(&mut h, name, data)?;
        Ok(())
    };
    if with_keys {
        add(KEYS_FILE, &serde_json::to_vec(&keys)?)?;
    }
    add(MANIFEST, &serde_json::to_vec_pretty(&manifest)?)?;
    let gz = tar.into_inner()?;
    let aw = gz.finish()?;
    let mut w = aw.finish()?;
    w.flush()?;
    drop(w);
    let _ = std::fs::remove_file(&snap);
    std::fs::rename(&part, &out)?;
    Ok((out, manifest))
}

/// Open a backup and list what is in it (checks the passphrase too).
pub fn inspect(file: &Path, passphrase: &str) -> Result<Manifest> {
    let mut found = None;
    with_entries(file, passphrase, |name, r| {
        if name == MANIFEST {
            let mut s = String::new();
            r.read_to_string(&mut s)?;
            found = Some(serde_json::from_str(&s)?);
        }
        Ok(())
    })?;
    found.context("not a tvscan backup (no manifest inside)")
}

fn with_entries(file: &Path, passphrase: &str, mut f: impl FnMut(&str, &mut dyn Read) -> Result<()>) -> Result<()> {
    let r = BufReader::new(std::fs::File::open(file).with_context(|| format!("could not open {}", file.display()))?);
    let dec = age::Decryptor::new_buffered(r).context("not an encrypted tvscan backup")?;
    let id = age::scrypt::Identity::new(SecretString::from(passphrase.to_string()));
    let plain = dec.decrypt(std::iter::once(&id as &dyn age::Identity)).map_err(|e| anyhow::anyhow!("could not decrypt the backup ({e}); is the passphrase right?"))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(plain));
    for e in tar.entries()? {
        let mut e = e?;
        let name = e.path()?.to_string_lossy().to_string();
        f(&name, &mut e)?;
    }
    Ok(())
}

/// What `restore` did.
#[derive(Debug, Default)]
pub struct Restored {
    pub data_dir: PathBuf,
    pub previous: Option<PathBuf>,
    pub files: usize,
    pub keys: usize,
    pub manifest: Option<Manifest>,
}

/// Rebuild the data folder from a backup. An existing data folder is never deleted: it is
/// renamed to `<folder>.before-restore-<time>`.
pub fn restore(file: &Path, passphrase: &str) -> Result<Restored> {
    let dir = data_dir()?;
    let parent = dir.parent().context("data folder has no parent")?.to_path_buf();
    std::fs::create_dir_all(&parent)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let staging = parent.join(format!(".tvscan-restore-{stamp}"));
    std::fs::create_dir_all(&staging)?;

    let mut out = Restored { data_dir: dir.clone(), ..Default::default() };
    let mut keys: BTreeMap<String, String> = BTreeMap::new();
    let res = with_entries(file, passphrase, |name, r| {
        // Only plain relative paths: never write outside the staging folder.
        let rel = Path::new(name);
        if rel.is_absolute() || rel.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
            bail!("unsafe path in backup: {name}");
        }
        let mut buf = vec![];
        r.read_to_end(&mut buf)?;
        match name {
            KEYS_FILE => keys = serde_json::from_slice(&buf)?,
            MANIFEST => out.manifest = Some(serde_json::from_slice(&buf)?),
            _ => {
                let p = staging.join(rel);
                if let Some(d) = p.parent() {
                    std::fs::create_dir_all(d)?;
                }
                std::fs::write(&p, &buf)?;
                out.files += 1;
            }
        }
        Ok(())
    });
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    if out.manifest.is_none() {
        let _ = std::fs::remove_dir_all(&staging);
        bail!("not a tvscan backup (no manifest inside)");
    }
    if dir.exists() {
        let prev = parent.join(format!("{}.before-restore-{stamp}", dir.file_name().and_then(|s| s.to_str()).unwrap_or("tvscan")));
        std::fs::rename(&dir, &prev).with_context(|| format!("could not move the current data folder aside to {}", prev.display()))?;
        out.previous = Some(prev);
    }
    std::fs::rename(&staging, &dir)?;
    for (a, v) in &keys {
        if keychain_accounts().contains(a) {
            keyring::Entry::new(KEYCHAIN_SERVICE, a)?.set_password(v).with_context(|| format!("could not save {a} in the Keychain"))?;
            out.keys += 1;
        }
    }
    Ok(out)
}

/// Was the algo state saved in the last `secs` seconds (tvscan probably running)?
pub fn app_recently_active(secs: u64) -> bool {
    data_dir()
        .ok()
        .and_then(|d| std::fs::metadata(d.join("algo_state.json")).ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|e| e.as_secs() < secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_and_restore_round_trip() {
        let root = std::env::temp_dir().join(format!("tvscan-bk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("data");
        std::fs::create_dir_all(home.join("models/history")).unwrap();
        std::fs::write(home.join("config.toml"), "x = 1\n").unwrap();
        std::fs::write(home.join("models/history/daily-1.json"), "{}").unwrap();
        std::env::set_var("TVSCAN_HOME", &home);
        crate::store::open_at(&home.join(crate::store::DB_FILE)).unwrap().execute("INSERT INTO events (ts, kind, data) VALUES (1, 'k', '{}')", []).unwrap();

        let (file, m) = backup(&root.join("out"), "correct horse", false).unwrap();
        assert!(m.files >= 3, "{m:?}");
        assert!(inspect(&file, "wrong passphrase").is_err());
        assert_eq!(inspect(&file, "correct horse").unwrap().files, m.files);

        std::fs::write(home.join("config.toml"), "changed").unwrap();
        let r = restore(&file, "correct horse").unwrap();
        assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap(), "x = 1\n");
        assert!(home.join("models/history/daily-1.json").exists());
        let n: i64 = crate::store::open_at(&home.join(crate::store::DB_FILE)).unwrap().query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert!(r.previous.unwrap().join("config.toml").exists(), "old folder kept");
        std::env::remove_var("TVSCAN_HOME");
        let _ = std::fs::remove_dir_all(&root);
    }
}
