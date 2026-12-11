//! Discover Claude skills on disk and run them through the Claude Code CLI.

use crate::config::ClaudeCfg;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::SystemTime;
use tokio::io::{AsyncBufReadExt, BufReader};
use walkdir::WalkDir;

#[derive(Debug, Clone, serde::Serialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    modified: SystemTime,
}

impl Skill {
    pub fn body(&self) -> Result<String> {
        std::fs::read_to_string(&self.path).with_context(|| format!("reading {}", self.path.display()))
    }
}

fn expand(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest);
        }
    }
    PathBuf::from(p)
}

fn roots(cfg: &ClaudeCfg) -> Vec<PathBuf> {
    let mut r: Vec<PathBuf> = cfg.skill_dirs.iter().map(|d| expand(d)).collect();
    if let Some(h) = dirs::home_dir() {
        r.push(h.join(".claude/skills"));
        r.push(h.join(".claude/plugins"));
        r.push(h.join("Library/Application Support/Claude/local-agent-mode-sessions"));
    }
    r.push(PathBuf::from(".claude/skills"));
    r
}

fn parse_frontmatter(text: &str) -> (Option<String>, String) {
    let mut name = None;
    let mut desc = String::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, desc);
    }
    for l in lines {
        if l.trim() == "---" {
            break;
        }
        if let Some(v) = l.strip_prefix("name:") {
            name = Some(v.trim().trim_matches('"').trim_matches('\'').to_string());
        } else if let Some(v) = l.strip_prefix("description:") {
            desc = v.trim().trim_matches('"').trim_matches('\'').to_string();
        }
    }
    (name, desc)
}

/// Find all SKILL.md files; newest copy wins when names collide.
pub fn discover(cfg: &ClaudeCfg) -> Vec<Skill> {
    let mut map: HashMap<String, Skill> = HashMap::new();
    for root in roots(cfg) {
        if !root.exists() {
            continue;
        }
        let walker = WalkDir::new(&root).max_depth(12).follow_links(true).into_iter().filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !(n == "node_modules" || n == ".git" || n == "target" || n == "vm_bundles")
        });
        for e in walker.flatten() {
            if e.file_name() != "SKILL.md" {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
            let (name, description) = parse_frontmatter(&text);
            let name = name.unwrap_or_else(|| {
                e.path().parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
            });
            let modified = e.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(SystemTime::UNIX_EPOCH);
            let s = Skill { name: name.clone(), description, path: e.path().to_path_buf(), modified };
            match map.get(&name) {
                Some(old) if old.modified >= s.modified => {}
                _ => {
                    map.insert(name, s);
                }
            }
        }
    }
    let mut v: Vec<Skill> = map.into_values().collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

pub fn find<'a>(skills: &'a [Skill], name: &str) -> Option<&'a Skill> {
    let n = name.to_ascii_lowercase();
    let n = n.rsplit(':').next().unwrap_or(&n).to_string(); // allow "plugin:skill"
    skills
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(&n))
        .or_else(|| skills.iter().find(|s| s.name.to_ascii_lowercase().contains(&n)))
}

/// Locate the `claude` CLI.
pub fn claude_bin(cfg: &ClaudeCfg) -> Option<PathBuf> {
    if !cfg.bin.is_empty() {
        let p = expand(&cfg.bin);
        return p.exists().then_some(p);
    }
    let names: &[&str] = if cfg!(windows) { &["claude.exe", "claude.cmd"] } else { &["claude"] };
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            for n in names {
                let p = d.join(n);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    let home = dirs::home_dir()?;
    for c in [".claude/local/claude", ".local/bin/claude", ".npm-global/bin/claude", ".local/bin/claude.exe", "AppData/Roaming/npm/claude.cmd"] {
        let p = home.join(c);
        if p.is_file() {
            return Some(p);
        }
    }
    for c in ["/usr/local/bin/claude", "/opt/homebrew/bin/claude"] {
        if Path::new(c).is_file() {
            return Some(PathBuf::from(c));
        }
    }
    // Claude desktop app bundles the CLI: .../claude-code/<ver>/<hash>/claude.app/Contents/MacOS/claude
    let base = home.join("Library/Application Support/Claude/claude-code");
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for e in WalkDir::new(&base).max_depth(6).into_iter().flatten() {
        if e.file_name() == "claude" && e.path().to_string_lossy().contains("Contents/MacOS") {
            let m = e.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(SystemTime::UNIX_EPOCH);
            if best.as_ref().map(|(t, _)| m > *t).unwrap_or(true) {
                best = Some((m, e.path().to_path_buf()));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Run `claude -p` with the skill's SKILL.md appended to the system prompt; stream output.
pub async fn run(cfg: &ClaudeCfg, skill: &Skill, prompt: &str, dry_run: bool) -> Result<()> {
    let bin = claude_bin(cfg).context(
        "Claude Code CLI not found. Install it (`curl -fsSL https://claude.ai/install.sh | bash`) or set [claude] bin in tvscan.toml",
    )?;
    let body = skill.body()?;
    let system = format!(
        "You are running inside tvscan, a market scanner. Apply this installed skill ({}):\n\n{}",
        skill.name, body
    );
    let mut args: Vec<String> = vec!["-p".into(), prompt.into(), "--append-system-prompt".into(), system];
    args.extend(cfg.extra_args.iter().cloned());

    if dry_run {
        println!("$ {} -p <prompt> --append-system-prompt <{}> {}", bin.display(), skill.path.display(), cfg.extra_args.join(" "));
        println!("\n--- prompt ---\n{prompt}");
        return Ok(());
    }

    let mut child = crate::platform::no_window_tokio(&mut tokio::process::Command::new(&bin))
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("starting {}", bin.display()))?;
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    while let Some(l) = lines.next_line().await? {
        println!("{l}");
    }
    let st = child.wait().await?;
    if !st.success() {
        bail!("claude exited with {st}");
    }
    Ok(())
}
