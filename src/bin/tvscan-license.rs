//! tvscan-license: Rekognition Pty Ltd's owner tool for tvscan licences.
//!
//!   tvscan-license keygen                 create the signing key (once) and print the public key
//!   tvscan-license issue --name N --email E --machine CODE [--months M | --forever]
//!   tvscan-license verify KEY             show what a licence key grants
//!   tvscan-license machine                this computer's machine code
//!   tvscan-license export-key             print the signing key for a safe offline backup
//!   tvscan-license import-key KEY         restore the signing key from a backup

use clap::{Parser, Subcommand};
use tvscan::license;

#[derive(Parser)]
#[command(name = "tvscan-license", about = "Issue and check tvscan licences (Rekognition Pty Ltd)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the signing key in this Mac's keychain (once) and print the public key.
    Keygen,
    /// Issue a licence key.
    Issue {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "")]
        email: String,
        /// The user's machine code (shown on their Licence page).
        #[arg(long)]
        machine: String,
        /// Months from today (default 12).
        #[arg(long, default_value_t = 12)]
        months: u32,
        /// No end date.
        #[arg(long)]
        forever: bool,
    },
    /// Read a licence request email (from a file, or stdin with "-") and print the new
    /// licence as JSON: name, email, machine, id, expires, key. Extensions run on from the
    /// end of the current licence when it is later than today.
    FromRequest {
        file: String,
        /// Months to grant (default 12).
        #[arg(long, default_value_t = 12)]
        months: u32,
    },
    /// Show what a licence key grants and whether it is genuine.
    Verify { key: String },
    /// This computer's machine code.
    Machine,
    /// Print the signing key for an offline backup. Keep it secret.
    ExportKey,
    /// Restore the signing key from a backup.
    ImportKey { key: String },
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().cmd {
        Cmd::Keygen => println!("{}", license::admin_keygen()?),
        Cmd::Issue { name, email, machine, months, forever } => {
            let k = license::admin_key().ok_or_else(|| anyhow::anyhow!("no signing key matching this build on this computer"))?;
            let g = license::new_grant(&name, &email, &machine, (!forever).then_some(months), chrono::Utc::now());
            eprintln!("Licence {} for {} ({}) on {} until {}", g.id, g.name, g.email, g.machine, g.expires.clone().unwrap_or_else(|| "no end date".into()));
            println!("{}", license::sign(&g, &k)?);
        }
        Cmd::FromRequest { file, months } => {
            let text = if file == "-" {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
                s
            } else {
                std::fs::read_to_string(&file)?
            };
            let (name, email, machine) = license::parse_request(&text);
            if machine.len() != 19 || !machine.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
                anyhow::bail!("no valid machine code in the request");
            }
            if name.is_empty() {
                anyhow::bail!("no name in the request");
            }
            // Extension: start from the current licence's end if that is later than today.
            let now = chrono::Utc::now();
            let current_end = text
                .lines()
                .find(|l| l.trim().starts_with("Current licence:"))
                .and_then(|l| l.split("ends ").nth(1))
                .and_then(|r| chrono::NaiveDate::parse_from_str(r.trim_end_matches(')').trim(), "%Y-%m-%d").ok());
            let start = match current_end {
                Some(d) if d > now.date_naive() => d.and_hms_opt(0, 0, 0).unwrap().and_utc(),
                _ => now,
            };
            let k = license::admin_key().ok_or_else(|| anyhow::anyhow!("no signing key matching this build on this computer"))?;
            let mut g = license::new_grant(&name, &email, &machine, Some(months), start);
            g.issued = now.date_naive().format("%Y-%m-%d").to_string();
            let key = license::sign(&g, &k)?;
            println!(
                "{}",
                serde_json::json!({"name": g.name, "email": g.email, "machine": g.machine, "id": g.id, "expires": g.expires, "extension": current_end.is_some(), "key": key})
            );
        }
        Cmd::Verify { key } => {
            let g = license::verify(&key)?;
            println!("{}", serde_json::to_string_pretty(&g)?);
        }
        Cmd::Machine => println!("{}", license::machine_code()),
        Cmd::ExportKey => println!("{}", license::admin_export()?),
        Cmd::ImportKey { key } => {
            license::admin_import(&key)?;
            println!("Signing key restored.");
        }
    }
    Ok(())
}
