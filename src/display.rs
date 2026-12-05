use crate::browser::ChartInfo;
use crate::news::NewsItem;
use crate::scanner::Row;
use colored::Colorize;
use comfy_table::{presets::UTF8_FULL_CONDENSED, Cell, CellAlignment, Color, ContentArrangement, Table};
use std::collections::HashSet;

pub fn num(v: Option<f64>, dp: usize) -> String {
    v.map(|x| format!("{x:.dp$}")).unwrap_or_else(|| "-".into())
}

pub fn human(v: Option<f64>) -> String {
    match v {
        None => "-".into(),
        Some(x) if x.abs() >= 1e12 => format!("{:.2}T", x / 1e12),
        Some(x) if x.abs() >= 1e9 => format!("{:.2}B", x / 1e9),
        Some(x) if x.abs() >= 1e6 => format!("{:.1}M", x / 1e6),
        Some(x) if x.abs() >= 1e3 => format!("{:.0}K", x / 1e3),
        Some(x) => format!("{x:.0}"),
    }
}

pub fn rating_label(r: Option<f64>) -> (&'static str, Color) {
    match r {
        Some(x) if x >= 0.5 => ("Strong Buy", Color::Green),
        Some(x) if x >= 0.1 => ("Buy", Color::Green),
        Some(x) if x > -0.1 => ("Neutral", Color::Grey),
        Some(x) if x > -0.5 => ("Sell", Color::Red),
        Some(_) => ("Strong Sell", Color::Red),
        None => ("-", Color::Grey),
    }
}

pub fn earnings_str(ts: Option<i64>) -> String {
    let Some(ts) = ts else { return "-".into() };
    let Some(dt) = chrono::DateTime::from_timestamp(ts, 0) else { return "-".into() };
    let days = (ts - chrono::Utc::now().timestamp()) as f64 / 86_400.0;
    if (-1.0..=14.0).contains(&days) {
        format!("{} ({:+.0}d)", dt.format("%b %d"), days.ceil())
    } else {
        dt.format("%b %d").to_string()
    }
}

pub struct Flags<'a> {
    pub new: &'a HashSet<String>,
    pub news: &'a HashSet<String>,
}

/// Usable terminal width: $TVSCAN_WIDTH, then the real terminal, then $COLUMNS, else wide.
pub fn term_width() -> usize {
    if let Some(w) = std::env::var("TVSCAN_WIDTH").ok().and_then(|v| v.parse().ok()) {
        return w;
    }
    if let Some(w) = Table::new().width() {
        return w as usize;
    }
    std::env::var("COLUMNS").ok().and_then(|v| v.parse().ok()).unwrap_or(200)
}

struct Col {
    name: String,
    prio: u8, // lower = more important, kept first when space is short
    cells: Vec<Cell>,
    width: usize,
}

impl Col {
    fn new(name: &str, prio: u8) -> Self {
        Col { name: name.into(), prio, cells: vec![], width: name.chars().count() }
    }
    fn push(&mut self, text: String, color: Option<Color>, right: bool) {
        self.width = self.width.max(text.chars().count());
        let mut c = Cell::new(text);
        if right {
            c = c.set_alignment(CellAlignment::Right);
        }
        if let Some(col) = color {
            c = c.fg(col);
        }
        self.cells.push(c);
    }
}

fn pct_color(v: Option<f64>) -> Option<Color> {
    match v {
        Some(x) if x > 0.0 => Some(Color::Green),
        Some(x) if x < 0.0 => Some(Color::Red),
        _ => None,
    }
}

fn pct_str(v: Option<f64>) -> String {
    v.map(|x| format!("{x:+.2}%")).unwrap_or_else(|| "-".into())
}

/// Build the results table. Columns that don't fit the terminal are hidden
/// (least important first) instead of wrapping cells.
pub fn rows_table(rows: &[Row], flags: Option<Flags>) -> Table {
    let mut idx = Col::new("#", 0);
    let mut sym = Col::new("Symbol", 0);
    let mut price = Col::new("Price", 0);
    let mut chg = Col::new("Chg%", 0);
    let mut flg = Col::new("Flags", 1);
    let mut relv = Col::new("RelVol", 2);
    let mut vol = Col::new("Volume", 3);
    let mut rsi = Col::new("RSI", 4);
    let mut rating = Col::new("Rating", 5);
    let mut gap = Col::new("Gap%", 6);
    let mut mcap = Col::new("MCap", 7);
    let mut earn = Col::new("Earnings", 8);
    let mut sector = Col::new("Sector", 10);
    let extra_names: Vec<String> = rows.first().map(|r| r.extra.iter().map(|(k, _)| k.clone()).collect()).unwrap_or_default();
    let mut extras: Vec<Col> = extra_names.iter().map(|n| Col::new(n, 9)).collect();

    for (i, r) in rows.iter().enumerate() {
        let (rl, rc) = rating_label(r.rating);
        let mut fl = Vec::new();
        if let Some(f) = &flags {
            if f.new.contains(&r.ticker) {
                fl.push("NEW");
            }
            if f.news.contains(&r.ticker) {
                fl.push("NEWS");
            }
        }
        if let Some(ts) = r.earnings_ts {
            let d = (ts - chrono::Utc::now().timestamp()) / 86_400;
            if (0..=7).contains(&d) {
                fl.push("EARN");
            }
        }
        if let (Some(c), Some(h)) = (r.close, r.high_52w) {
            if c >= h * 0.98 {
                fl.push("52wH");
            }
        }
        idx.push((i + 1).to_string(), None, true);
        sym.push(r.symbol.clone(), Some(Color::White), false);
        price.push(num(r.close, 2), None, true);
        chg.push(pct_str(r.change_pct), pct_color(r.change_pct), true);
        flg.push(fl.join(" "), Some(Color::Yellow), false);
        relv.push(num(r.rel_volume, 2), (r.rel_volume.unwrap_or(0.0) >= 2.0).then_some(Color::Yellow), true);
        vol.push(human(r.volume), None, true);
        let rsi_c = match r.rsi {
            Some(x) if x >= 70.0 => Some(Color::Magenta),
            Some(x) if x <= 30.0 => Some(Color::Cyan),
            _ => None,
        };
        rsi.push(num(r.rsi, 1), rsi_c, true);
        rating.push(rl.to_string(), Some(rc), false);
        gap.push(pct_str(r.gap_pct), pct_color(r.gap_pct), true);
        mcap.push(human(r.market_cap), None, true);
        earn.push(earnings_str(r.earnings_ts), None, false);
        sector.push(truncate(&r.sector, 22), None, false);
        for (c, (_, v)) in extras.iter_mut().zip(&r.extra) {
            c.push(
                match v {
                    serde_json::Value::Number(n) => format!("{:.2}", n.as_f64().unwrap_or(0.0)),
                    serde_json::Value::Null => "-".into(),
                    other => other.to_string().trim_matches('"').to_string(),
                },
                None,
                true,
            );
        }
    }

    // Display order.
    let mut cols = vec![idx, sym, price, chg, gap, vol, relv, mcap, rsi, rating, earn, sector];
    cols.extend(extras);
    cols.push(flg);

    // Keep the most important columns that fit: each column costs its width + 3 (padding + border).
    let avail = term_width().saturating_sub(1);
    let mut order: Vec<usize> = (0..cols.len()).collect();
    order.sort_by_key(|&i| (cols[i].prio, i));
    let mut keep = vec![false; cols.len()];
    let mut used = 0;
    for i in order {
        let w = cols[i].width + 3;
        if cols[i].prio == 0 || used + w <= avail {
            keep[i] = true;
            used += w;
        }
    }

    let mut t = Table::new();
    t.load_preset(UTF8_FULL_CONDENSED).set_content_arrangement(ContentArrangement::Disabled);
    let kept: Vec<Col> = cols.into_iter().zip(keep).filter_map(|(c, k)| k.then_some(c)).collect();
    t.set_header(kept.iter().map(|c| c.name.clone()).collect::<Vec<_>>());
    for r in 0..rows.len() {
        t.add_row(kept.iter().map(|c| c.cells[r].clone()).collect::<Vec<_>>());
    }
    t
}

pub fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

pub fn print_news(items: &[NewsItem], limit: usize, links: bool) {
    for n in items.iter().take(limit) {
        let age = n.age_min();
        let age_s = if age < 60 { format!("{age}m") } else if age < 1440 { format!("{}h", age / 60) } else { format!("{}d", age / 1440) };
        let syms: Vec<String> = n.symbols().iter().take(4).map(|s| crate::scanner::bare(s)).collect();
        let head = format!("{:>4} {:<12}", age_s, truncate(&n.source, 12));
        let syms_s = if syms.is_empty() { String::new() } else { format!("[{}]", syms.join(",")) };
        let room = term_width().saturating_sub(19 + syms_s.chars().count() + 1).max(20);
        let plain = truncate(&n.title, room);
        let title = if n.urgency <= 1 { plain.red().bold().to_string() } else { plain };
        println!("{} {} {}", head.dimmed(), title, syms_s.cyan());
        if links {
            println!("      {}", n.url().dimmed());
        }
    }
}

pub fn print_chart(c: &ChartInfo, snap: Option<&Row>) {
    let sym = c.symbol.clone().unwrap_or_else(|| "?".into());
    let chg = c.change_pct.map(|x| {
        let s = format!("{x:+.2}%");
        if x >= 0.0 { s.green().to_string() } else { s.red().to_string() }
    });
    println!(
        "{} {} {} {}  {}",
        "CHART".black().on_yellow().bold(),
        sym.bold(),
        num(c.price, 2),
        chg.unwrap_or_default(),
        format!("({} w{} t{})", c.tab.browser, c.tab.window, c.tab.index).dimmed()
    );
    if let Some(r) = snap {
        let (rl, _) = rating_label(r.rating);
        println!(
            "      vol {}  relvol {}  RSI {}  SMA50 {}  SMA200 {}  52wH {}  ATR {}  rating {}  earnings {}",
            human(r.volume),
            num(r.rel_volume, 2),
            num(r.rsi, 1),
            num(r.sma50, 2),
            num(r.sma200, 2),
            num(r.high_52w, 2),
            num(r.atr, 2),
            rl,
            earnings_str(r.earnings_ts)
        );
    }
    if let Some(l) = &c.legend {
        println!("      legend: {}", truncate(l, 200).dimmed());
    }
}

/// macOS notification banner (best effort).
pub fn notify(title: &str, msg: &str) {
    let clean = |s: &str| s.replace('\\', "").replace('"', "'");
    let _ = std::process::Command::new("osascript")
        .arg("-e")
        .arg(format!(r#"display notification "{}" with title "{}""#, clean(msg), clean(title)))
        .spawn();
}
