//! Daily "stocks that can move today" scan: earnings, deals, news and unusual activity
//! across the S&P 500 + NASDAQ-100, with investor mood for each.

use crate::config::Profile;
use crate::feeds::{self, Source};
use crate::news::{self, NewsItem};
use crate::scanner::{bare, Row, Scanner};
use crate::sentiment::{self, Analyst, Catalyst, Mood};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Headline {
    pub title: String,
    pub source: String,
    pub url: String,
    pub minutes_ago: i64,
    pub catalyst: Catalyst,
    pub tone: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mover {
    pub row: Row,
    pub score: f64,
    pub primary: Catalyst,
    pub catalysts: Vec<Catalyst>,
    pub why: Vec<String>,
    pub headlines: Vec<Headline>,
    pub analyst: Option<Analyst>,
    pub mood: Mood,
    /// One of "My stocks" (always reported, even when quiet).
    #[serde(default)]
    pub mine: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MoversReport {
    pub generated: i64,
    pub movers: Vec<Mover>,
    pub source_errors: Vec<String>,
}

pub struct Options {
    pub universe: Vec<String>,
    pub max_results: usize,
    pub news_hours: i64,
    /// Tickers always included (My stocks), from any exchange.
    pub always: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self { universe: vec!["sp500".into(), "ndx100".into()], max_results: 30, news_hours: 18, always: vec![] }
    }
}

fn days_until(ts: Option<i64>) -> Option<f64> {
    ts.map(|t| (t - chrono::Utc::now().timestamp()) as f64 / 86_400.0)
}

pub async fn scan(sc: &Scanner, sources: &[Source], opt: &Options) -> Result<MoversReport> {
    let profile = Profile { universe: opt.universe.clone(), limit: Some(1000), sort_by: Some("volume".into()), ..Default::default() };
    let (_, mut rows) = sc.scan(&profile).await?;
    // My stocks may be outside the index universe: fetch them too. US stocks only: this scan
    // reads US pre-market data and US news, and an ASX code would match a US namesake.
    let always: Vec<String> = opt.always.iter().filter(|t| crate::market::Market::of(t) == crate::market::Market::Us).cloned().collect();
    let mine: HashSet<String> = always.iter().map(|t| bare(t)).collect();
    let missing: Vec<String> = always.iter().filter(|t| !rows.iter().any(|r| r.symbol == bare(t))).cloned().collect();
    if !missing.is_empty() {
        rows.extend(sc.quotes(&missing).await.unwrap_or_default());
    }
    let known: HashSet<String> = rows.iter().map(|r| r.symbol.clone()).collect();
    let by_sym: HashMap<String, &Row> = rows.iter().map(|r| (r.symbol.clone(), r)).collect();

    // Market-wide headlines from every enabled source.
    let (market, source_errors) = feeds::gather(sc.http(), sources, None, &known).await;
    let cutoff = opt.news_hours * 60;
    let mut mentioned: HashMap<String, Vec<&NewsItem>> = HashMap::new();
    for n in market.iter().filter(|n| n.age_min() <= cutoff) {
        for s in n.symbols() {
            let b = bare(&s);
            if known.contains(&b) {
                mentioned.entry(b).or_default().push(n);
            }
        }
    }

    // Preliminary score from market data alone to pick candidates.
    let mut prelim: Vec<(f64, &Row)> = rows
        .iter()
        .map(|r| {
            let mut s = 0.0;
            if let Some(d) = days_until(r.earnings_ts) {
                if (-1.2..=1.5).contains(&d) {
                    s += 40.0;
                }
            }
            let mv = r.premarket_change_pct.unwrap_or(0.0).abs().max(r.gap_pct.unwrap_or(0.0).abs()).max(r.change_pct.unwrap_or(0.0).abs());
            s += (mv * 4.0).min(30.0);
            s += ((r.rel_volume.unwrap_or(0.0) - 1.0).max(0.0) * 8.0).min(15.0);
            if mentioned.contains_key(&r.symbol) {
                s += 15.0;
            }
            (s, r)
        })
        .filter(|(s, r)| *s >= 15.0 || mine.contains(&r.symbol))
        .collect();
    prelim.sort_by(|a, b| {
        let (ma, mb) = (mine.contains(&a.1.symbol), mine.contains(&b.1.symbol));
        mb.cmp(&ma).then(b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal))
    });
    prelim.truncate((opt.max_results * 2).max(20) + mine.len());

    // Per-symbol TradingView headlines + analyst consensus for the candidates.
    let tickers: Vec<String> = prelim.iter().map(|(_, r)| r.ticker.clone()).collect();
    let (sym_news, analysts) = tokio::join!(news::for_symbols(sc.http(), &tickers), sentiment::analysts(sc.http(), &tickers));
    let analysts: HashMap<String, Analyst> = analysts.unwrap_or_default().into_iter().map(|(t, a)| (bare(&t), a)).collect();
    let mut per_sym: HashMap<String, Vec<&NewsItem>> = mentioned.clone();
    for n in sym_news.iter().filter(|n| n.age_min() <= cutoff) {
        for s in n.symbols() {
            let b = bare(&s);
            if by_sym.contains_key(&b) {
                let v = per_sym.entry(b).or_default();
                if !v.iter().any(|x| x.title == n.title) {
                    v.push(n);
                }
            }
        }
    }

    let mut movers = vec![];
    for (_, r) in prelim {
        let items: Vec<&NewsItem> = per_sym.get(&r.symbol).cloned().unwrap_or_default();
        let mut headlines: Vec<Headline> = items
            .iter()
            .map(|n| Headline {
                title: n.title.clone(),
                source: n.source.clone(),
                url: n.url(),
                minutes_ago: n.age_min(),
                catalyst: sentiment::classify(&n.title),
                tone: sentiment::tone(&n.title),
            })
            .collect();
        headlines.sort_by_key(|h| h.minutes_ago);
        headlines.truncate(8);

        let mut why = vec![];
        let mut cats: Vec<Catalyst> = vec![];
        if let Some(d) = days_until(r.earnings_ts) {
            if (-1.2..=1.5).contains(&d) {
                cats.push(Catalyst::Earnings);
                why.push(if d < 0.0 { "Reported earnings in the last day".to_string() } else { format!("Earnings in {:.0}h", d * 24.0) });
            }
        }
        let all_cats: Vec<Catalyst> = headlines.iter().map(|h| h.catalyst).collect();
        let dom = sentiment::dominant(&all_cats);
        if let Some(d) = dom {
            if !cats.contains(&d) {
                cats.push(d);
            }
        }
        for h in &headlines {
            if !cats.contains(&h.catalyst) && h.catalyst != Catalyst::Other {
                cats.push(h.catalyst);
            }
        }
        if let Some(p) = r.premarket_change_pct.filter(|p| p.abs() >= 1.0) {
            why.push(format!("Pre-market {p:+.1}%"));
        }
        if let Some(g) = r.gap_pct.filter(|g| g.abs() >= 2.0) {
            why.push(format!("Gap {g:+.1}%"));
        }
        if let Some(c) = r.change_pct.filter(|c| c.abs() >= 3.0) {
            why.push(format!("Moving {c:+.1}% today"));
        }
        if let Some(v) = r.rel_volume.filter(|v| *v >= 1.5) {
            why.push(format!("Volume {v:.1}x normal"));
        }
        if !headlines.is_empty() {
            why.push(format!("{} headline(s) in the last {}h", headlines.len(), opt.news_hours));
        }
        // Earnings window wins; otherwise the dominant headline theme.
        let primary = if cats.first() == Some(&Catalyst::Earnings) { Catalyst::Earnings } else { dom.unwrap_or(Catalyst::Other) };

        let cat_score = primary.weight() * 40.0;
        let mv = r.premarket_change_pct.unwrap_or(0.0).abs().max(r.gap_pct.unwrap_or(0.0).abs()).max(r.change_pct.unwrap_or(0.0).abs());
        let fresh = headlines.iter().filter(|h| h.minutes_ago <= 360).count() as f64;
        let score = cat_score
            + (mv * 4.0).min(30.0)
            + ((r.rel_volume.unwrap_or(0.0) - 1.0).max(0.0) * 8.0).min(15.0)
            + (fresh * 5.0).min(15.0);

        let an = analysts.get(&r.symbol).cloned();
        let mood = sentiment::mood(&items, an.as_ref(), r.premarket_change_pct.filter(|p| p.abs() > 0.0).or(r.change_pct));
        let is_mine = mine.contains(&r.symbol);
        if is_mine && why.is_empty() {
            why.push("Quiet today: no catalyst, gap or unusual volume".into());
        }
        movers.push(Mover { row: r.clone(), score: score.round(), primary, catalysts: cats, why, headlines, analyst: an, mood, mine: is_mine });
    }
    movers.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    // Keep every one of My stocks, plus the top market movers.
    let (mut keep, rest): (Vec<Mover>, Vec<Mover>) = movers.into_iter().partition(|m| m.mine);
    keep.extend(rest.into_iter().take(opt.max_results));
    let movers = keep;
    Ok(MoversReport { generated: chrono::Utc::now().timestamp(), movers, source_errors })
}
