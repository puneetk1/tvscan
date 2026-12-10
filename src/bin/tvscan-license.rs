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
