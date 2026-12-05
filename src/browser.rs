//! Find / open / read the TradingView chart in a running browser.
//!
//! Reading and switching an open chart tab uses AppleScript, so it works on macOS only. On
//! Windows tvscan opens TradingView in your default browser and uses its own live chart window.

use crate::config::BrowserCfg;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::process::Command;
use std::time::Duration;

pub const BROWSERS: &[&str] = &["Google Chrome", "Brave Browser", "Microsoft Edge", "Arc", "Safari"];

#[derive(Debug, Clone, Serialize)]
pub struct Tab {
    pub browser: String,
    pub window: usize,
    pub index: usize,
    pub url: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChartInfo {
    pub tab: Tab,
    pub symbol: Option<String>,
    pub price: Option<f64>,
    pub change_pct: Option<f64>,
    pub legend: Option<String>,
}

fn osascript(script: &str) -> Result<String> {
    if !cfg!(target_os = "macos") {
        bail!("reading the browser's chart tab works on macOS only");
    }
    let out = Command::new("osascript").arg("-e").arg(script).output().context("running osascript")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string())
}

fn is_running(app: &str) -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    Command::new("pgrep")
        .args(["-xq", app])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn is_safari(b: &str) -> bool {
    b == "Safari"
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// All tabs of all running supported browsers.
pub fn list_tabs() -> Vec<Tab> {
    let mut tabs = Vec::new();
    for &b in BROWSERS {
        if !is_running(b) {
            continue;
        }
        let title_prop = if is_safari(b) { "name" } else { "title" };
        let script = format!(
            r#"tell application "{b}"
  set out to ""
  set US to (ASCII character 31)
  set RS to (ASCII character 30)
  set wi to 0
  repeat with w in windows
    set wi to wi + 1
    set ti to 0
    repeat with t in tabs of w
      set ti to ti + 1
      set out to out & wi & US & ti & US & (URL of t) & US & ({title_prop} of t) & RS
    end repeat
  end repeat
  return out
end tell"#
        );
        match osascript(&script) {
            Ok(out) => {
                for rec in out.split('\u{1e}').filter(|r| !r.trim().is_empty()) {
                    let p: Vec<&str> = rec.split('\u{1f}').collect();
                    if p.len() >= 4 {
                        tabs.push(Tab {
                            browser: b.to_string(),
                            window: p[0].trim().parse().unwrap_or(1),
                            index: p[1].trim().parse().unwrap_or(1),
                            url: p[2].to_string(),
                            title: p[3].to_string(),
                        });
                    }
                }
            }
            Err(e) => eprintln!("  (could not read {b} tabs: {e}. Allow Automation in System Settings > Privacy & Security)"),
        }
    }
    tabs
}

pub fn find_chart_tab() -> Option<Tab> {
    list_tabs().into_iter().find(|t| t.url.contains("tradingview.com/chart"))
}

/// Open TradingView in the configured browser (or the default one).
pub fn open_chart(cfg: &BrowserCfg, symbol: Option<&str>) -> Result<()> {
    let url = chart_url(&cfg.chart_url, symbol);
    crate::platform::open_url(&url, &cfg.browser).with_context(|| format!("could not open {url}"))
}

fn chart_url(base: &str, symbol: Option<&str>) -> String {
    match symbol {
        Some(s) => {
            let sep = if base.contains('?') { '&' } else { '?' };
            format!("{base}{sep}symbol={}", s.replace(':', "%3A"))
        }
        None => base.to_string(),
    }
}

/// Find the chart; if missing and allowed, open it and wait up to ~20s for it to appear.
pub async fn ensure_chart(cfg: &BrowserCfg) -> Result<Tab> {
    if let Some(t) = find_chart_tab() {
        return Ok(t);
    }
    if !cfg.auto_open {
        bail!("no TradingView chart tab found (auto_open = false)");
    }
    eprintln!("No TradingView chart open - opening {} ...", cfg.chart_url);
    open_chart(cfg, None)?;
    if !cfg!(target_os = "macos") {
        bail!("opened TradingView in your browser; reading the chart tab back works on macOS only");
    }
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Some(t) = find_chart_tab() {
            return Ok(t);
        }
    }
    bail!("opened TradingView but could not see the tab (check Automation permission for your terminal)")
}

/// Point the chart tab at another symbol.
pub fn set_symbol(cfg: &BrowserCfg, tab: &Tab, symbol: &str) -> Result<()> {
    let base = tab.url.split('?').next().unwrap_or(&cfg.chart_url);
    let url = chart_url(base, Some(symbol));
    if !cfg!(target_os = "macos") {
        return crate::platform::open_url(&url, &cfg.browser).context("could not open the chart");
    }
    let script = format!(
        r#"tell application "{}" to set URL of tab {} of window {} to "{}""#,
        tab.browser,
        tab.index,
        tab.window,
        esc(&url)
    );
    osascript(&script).map(|_| ())
}

const LEGEND_JS: &str = r#"(function(){var o=[];document.querySelectorAll('[data-name="legend-series-item"],[data-name="legend-source-item"]').forEach(function(e){var t=e.innerText.replace(/\s+/g,' ').trim();if(t)o.push(t)});return o.join(' | ');})()"#;

fn read_legend(tab: &Tab) -> Result<String> {
    let script = if is_safari(&tab.browser) {
        format!(
            r#"tell application "Safari" to do JavaScript "{}" in tab {} of window {}"#,
            esc(LEGEND_JS),
            tab.index,
            tab.window
        )
    } else {
        format!(
            r#"tell application "{}" to execute tab {} of window {} javascript "{}""#,
            tab.browser,
            tab.index,
            tab.window,
            esc(LEGEND_JS)
        )
    };
    osascript(&script)
}

pub fn read_chart(cfg: &BrowserCfg, tab: Tab) -> ChartInfo {
    let (t_sym, price, change_pct) = parse_title(&tab.title);
    // The title follows the symbol shown; the URL's ?symbol= can be stale.
    let symbol = t_sym.or_else(|| url_symbol(&tab.url));
    let legend = if cfg.read_js { read_legend(&tab).ok().filter(|s| !s.is_empty()) } else { None };
    ChartInfo { tab, symbol, price, change_pct, legend }
}

fn url_symbol(url: &str) -> Option<String> {
    let q = url.split('?').nth(1)?;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == "symbol").then(|| pct_decode(v))
    })
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// TradingView titles look like: "NVDA 150.57 ▼ −0.76% Unnamed".
pub fn parse_title(title: &str) -> (Option<String>, Option<f64>, Option<f64>) {
    let mut tokens = title.split_whitespace();
    let sym = tokens
        .next()
        .filter(|t| t.chars().any(|c| c.is_ascii_alphabetic()) && t.len() <= 24)
        .map(|t| t.trim_matches(',').to_string());
    let mut price = None;
    let mut chg = None;
    let mut exchange = None;
    let mut after_pct = false;
    for t in title.split_whitespace().skip(1) {
        let norm = t.replace('−', "-").replace(',', "");
        if chg.is_none() && norm.ends_with('%') {
            chg = norm.trim_end_matches('%').trim_start_matches('+').parse().ok();
            after_pct = true;
        } else if after_pct {
            // Newer titles end with the exchange: "SNDK 101.12 ▲ +12.27% NASDAQ"
            if t.len() >= 2 && t.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
                exchange = Some(t.to_string());
            }
            break;
        } else if price.is_none() {
            price = norm.parse::<f64>().ok();
        }
    }
    let sym = match (sym, exchange) {
        (Some(s), Some(e)) if !s.contains(':') => Some(format!("{e}:{s}")),
        (s, _) => s,
    };
    (sym, price, chg)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn title() {
        let (s, p, c) = parse_title("NVDA 150.57 ▼ −0.76% Unnamed");
        assert_eq!(s.as_deref(), Some("NVDA"));
        assert_eq!(p, Some(150.57));
        assert_eq!(c, Some(-0.76));
        let (s, p, c) = parse_title("AAPL 1,346.85 ▲ +1.25% My layout");
        assert_eq!(s.as_deref(), Some("AAPL"));
        assert_eq!(p, Some(1346.85));
        assert_eq!(c, Some(1.25));
        let (s, _, _) = parse_title("SNDK 101.12 ▲ +12.27% NASDAQ");
        assert_eq!(s.as_deref(), Some("NASDAQ:SNDK"));
    }
    #[test]
    fn url() {
        assert_eq!(
            url_symbol("https://www.tradingview.com/chart/abc/?symbol=NASDAQ%3AAAPL").as_deref(),
            Some("NASDAQ:AAPL")
        );
        assert_eq!(url_symbol("https://x/chart/?symbol=CME_MINI%3ANQ1%21").as_deref(), Some("CME_MINI:NQ1!"));
    }
}
