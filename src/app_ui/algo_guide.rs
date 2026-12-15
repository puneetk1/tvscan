//! Algo Trading helpers:
//! - a step-by-step checklist of everything the auto-trader needs, each step green (done),
//!   yellow (works, but check it) or red (blocks trading), with what to do next;
//! - "why no trades yet": what the last checks found and the algo's own recent decisions;
//! - which strategies are running, on which stocks, and what each sees now;
//! - a per-stock strategy picker from the backtest, so each stock can trade only with the
//!   strategy that worked on it. The AI can explain results; it never changes rules or trades.

use super::*;
use std::collections::BTreeMap;
use tvscan::algo::{BtResult, STRATEGIES};
use tvscan::market::{qsym, Market};

const MIN_TRADES: usize = 3;

#[derive(Clone, Copy, PartialEq)]
enum Tick {
    Done,
    Check,
    Blocked,
}

fn step(ui: &mut egui::Ui, n: usize, t: Tick, title: &str, detail: &str) {
    let (mark, col) = match t {
        Tick::Done => ("✔", GREEN),
        Tick::Check => ("!", AMBER),
        Tick::Blocked => ("✖", RED),
    };
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
        ui.painter().circle_filled(r.center(), 10.0, col);
        ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, mark, egui::FontId::proportional(12.0), Color32::WHITE);
        ui.vertical(|ui| {
            ui.label(RichText::new(format!("{n}. {title}")).strong());
            ui.label(RichText::new(detail).color(if t == Tick::Blocked { RED } else { ui.visuals().weak_text_color() }));
        });
    });
}

/// Best strategy per stock from the backtest: (stock, strategy key, return %, trades).
/// Only strategies that made money with at least MIN_TRADES trades on that stock count.
pub(crate) fn best_pairs(bt: &[BtResult]) -> Vec<(String, String, f64, usize)> {
    let mut best: BTreeMap<String, (String, f64, usize)> = BTreeMap::new();
    for r in bt {
        for (sym, ret, n) in &r.per_symbol {
            if *n < MIN_TRADES || *ret <= 0.0 {
                continue;
            }
            let k = qsym(sym);
            if best.get(&k).map(|b| *ret > b.1).unwrap_or(true) {
                best.insert(k, (r.key.clone(), *ret, *n));
            }
        }
    }
    best.into_iter().map(|(s, (k, r, n))| (s, k, r, n)).collect()
}

/// About how many trades a week the chosen setup made in the backtest.
fn trades_per_week(bt: &[BtResult], a: &tvscan::config::AlgoCfg) -> Option<f64> {
    let mut total = 0usize;
    let mut years = 0u32;
    for r in bt.iter().filter(|r| a.strategies.contains(&r.key)) {
        years = years.max(r.years.max(1));
        total += r.per_symbol.iter().filter(|(s, _, _)| a.allows(s, &r.key)).map(|(_, _, n)| *n).sum::<usize>();
    }
    (years > 0).then(|| total as f64 / (years as f64 * 52.0))
}

impl App {
    /// Step-by-step: is everything set for the algo to trade, and if not, what to do.
    pub(super) fn ui_algo_checklist(&mut self, ui: &mut egui::Ui, c: &Config, st: &AlgoState, bt: &[BtResult], syms: &[String]) {
        let a = &c.algo;
        card(ui, |ui| {
            section(ui, "Step by step: is it ready to trade?", "Green = done, yellow = works but check it, red = this stops the algo from trading.");
            let mut n = 0;
            let mut next = |ui: &mut egui::Ui, t: Tick, title: &str, d: &str| {
                n += 1;
                step(ui, n, t, title, d);
            };
            // 1. Money
            next(
                ui,
                if a.capital >= 100.0 { Tick::Done } else { Tick::Blocked },
                "Money and limits",
                &[tvscan::market::Market::Us, tvscan::market::Market::Asx]
                    .iter()
                    .map(|mk| {
                        let (cap, c) = (a.capital_for(*mk), mk.currency());
                        format!(
                            "{}: {c}{:.0}, up to {} positions of {c}{:.0}, at most {c}{:.0} lost per trade, stops for the day after -{c}{:.0}.",
                            if *mk == tvscan::market::Market::Asx { "ASX" } else { "US" },
                            cap,
                            a.max_positions,
                            cap / a.max_positions.max(1) as f64,
                            cap * a.risk_pct / 100.0,
                            cap * a.daily_loss_pct / 100.0
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            // 2. Mode and broker
            let venue = algo_venue(c, &self.s, self.sc.http());
            let (t, d) = match (a.mode.as_str(), &venue) {
                ("sim", _) => (Tick::Done, "Simulated: fills at live prices inside tvscan, no broker and no money. Best for a first run.".to_string()),
                ("live", _) if !a.allow_live => (Tick::Blocked, "Live money is chosen but not switched on: type LIVE in section 1, or pick Simulated / Paper.".to_string()),
                (_, Err(e)) => (Tick::Blocked, e.clone()),
                ("paper", Ok(v)) if !v.paper() => (Tick::Blocked, format!("Paper mode, but {} is a live account: choose the paper account on Orders & positions.", v.name())),
                ("live", Ok(v)) if v.paper() => (Tick::Check, format!("Live mode, but {} is a paper account: no real money will be used.", v.name())),
                ("live", Ok(v)) => (Tick::Check, format!("LIVE money through {}. Every order is real. Make sure you tried it in Simulated or Paper first.", v.name())),
                (_, Ok(v)) => (Tick::Done, format!("Paper account through {}.", v.name())),
            };
            next(ui, t, "Mode and broker", &d);
            // 3. Stocks
            next(
                ui,
                if syms.is_empty() { Tick::Blocked } else { Tick::Done },
                "Stocks",
                &if syms.is_empty() {
                    "No stocks: add some to My stocks or list them in section 2.".to_string()
                } else {
                    format!("{} stock(s): {}.", syms.len(), syms.iter().map(|s| qsym(s)).collect::<Vec<_>>().join(", "))
                },
            );
            // 4. Strategies
            let chosen: Vec<&BtResult> = bt.iter().filter(|r| a.strategies.contains(&r.key)).collect();
            let losers: Vec<&str> = chosen.iter().filter(|r| r.total_ret_pct < 0.0).map(|r| r.name.as_str()).collect();
            let (t, d) = if a.strategies.is_empty() {
                (Tick::Blocked, "No strategy chosen: tick at least one in section 3, or use the picker below.".to_string())
            } else if bt.is_empty() {
                (Tick::Check, format!("{} chosen, but not backtested on these stocks yet: run the backtest in section 4.", a.strategies.len()))
            } else if !losers.is_empty() {
                (Tick::Check, format!("{} lost money in the backtest on these stocks: consider dropping {}.", losers.join(", "), if losers.len() == 1 { "it" } else { "them" }))
            } else {
                (Tick::Done, format!("{} chosen; all made money in the backtest{}.", a.strategies.len(), if a.pairs.is_empty() { "" } else { ", each stock paired with its best strategy" }))
            };
            next(ui, t, "Strategies", &d);
            // 5. Expected activity
            match trades_per_week(bt, a) {
                Some(w) if w > 0.0 => {
                    let d = if w >= 1.0 {
                        format!("In the backtest this setup traded about {w:.1} times a week. Days without a trade are normal.")
                    } else {
                        format!("In the backtest this setup traded only about once every {:.0} week(s): expect long quiet spells. More stocks or more strategies trade more often.", 1.0 / w)
                    };
                    next(ui, if w >= 0.5 { Tick::Done } else { Tick::Check }, "How often it should trade", &d);
                }
                Some(_) => next(ui, Tick::Check, "How often it should trade", "This setup made no trades in the backtest: it may never trade. Pick other strategies or stocks."),
                None => next(ui, Tick::Check, "How often it should trade", "Run the backtest (section 4) to see how often this setup trades."),
            }
            // 6. Running
            next(
                ui,
                if a.armed { Tick::Done } else { Tick::Blocked },
                "Started",
                if a.armed { "Running: it checks every 30 seconds and acts on its own within your limits." } else { "Off: press Start in section 5. Nothing trades until you do." },
            );
            // 7. Market hours
            let now = chrono::Utc::now().timestamp();
            let markets: Vec<Market> = {
                let mut m: Vec<Market> = syms.iter().map(|s| Market::of(s)).collect();
                m.sort();
                m.dedup();
                m
            };
            let open: Vec<&str> = markets.iter().filter(|mk| tvscan::algo::phase(**mk, now) == tvscan::algo::Phase::Regular).map(|mk| mk.name()).collect();
            let daily = a.strategies.iter().any(|k| tvscan::algo::info(k).map(|i| i.tf == tvscan::algo::Tf::Daily).unwrap_or(false));
            let timing = if daily {
                " Daily strategies decide once a day, on the previous day's close, from 5 minutes after the open."
            } else {
                " Hourly strategies decide on each finished hourly bar and are flat 10 minutes before the close."
            };
            if open.is_empty() {
                next(ui, Tick::Check, "Market hours", &format!("Markets closed now. {}{timing}", if st.next.is_empty() { String::new() } else { st.next.clone() }));
            } else {
                next(ui, Tick::Done, "Market hours", &format!("{} open now.{timing}", open.join(" and ")));
            }
            // 8. App open
            next(ui, Tick::Check, "Keep tvscan open", "The algo only works while tvscan is open and the Mac is awake. A daily signal missed for 4 days is dropped.");

            // Why nothing happened.
            ui.add_space(6.0);
            egui::CollapsingHeader::new(RichText::new("Why no trades yet? What the algo saw and decided").strong()).id_salt("algo_why").default_open(st.trades.is_empty() && st.positions.is_empty()).show(ui, |ui| {
                if !st.last_check.is_empty() {
                    ui.label(RichText::new(format!("Latest check: {}", st.last_check)).color(BLUE));
                }
                if !st.status.is_empty() {
                    ui.label(format!("Now: {}", st.status));
                }
                let lines: Vec<&autotrade::LogLine> = st.log.iter().take(12).collect();
                if lines.is_empty() {
                    ui.label(RichText::new("No decisions logged yet. The log fills in once it is started and a market is open.").weak());
                }
                for l in lines {
                    let m = &l.msg;
                    let col = if m.contains("skipped") || m.contains("rejected") || m.contains("not trading") || m.contains("No broker") {
                        AMBER
                    } else if m.starts_with("Opened") || m.starts_with("Sent") {
                        GREEN
                    } else {
                        ui.visuals().text_color()
                    };
                    ui.label(RichText::new(format!("{}  {m}", l.time)).small().color(col));
                }
                ui.label(
                    RichText::new(
                        "Common reasons: no stock met a strategy's rule on the latest bar (most common: these strategies wait for specific setups), \
                         the algo was off or tvscan was closed when the bar came, the broker was not connected, the position limit was full, \
                         or you already hold the stock at the broker (the algo never touches your own positions).",
                    )
                    .small()
                    .weak(),
                );
            });
        });
    }

    /// Which strategies are running, on which stocks, and what they see right now.
    pub(super) fn ui_algo_running(&mut self, ui: &mut egui::Ui, a: &tvscan::config::AlgoCfg, st: &AlgoState, syms: &[String]) {
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Strategies in use").strong().size(16.5));
                if a.armed {
                    badge(ui, "RUNNING", GREEN);
                } else {
                    badge(ui, "OFF · preview only", NEUTRAL);
                }
                if !a.pairs.is_empty() {
                    chip(ui, "each stock: its best strategy only", PURPLE);
                }
            });
            if a.strategies.is_empty() {
                ui.label(RichText::new("None chosen yet.").weak());
                return;
            }
            egui::Grid::new("algo_running").striped(true).spacing([14.0, 5.0]).show(ui, |ui| {
                for h in ["Strategy", "Bars", "Stocks it trades", "Signals now", "In a trade", "Closest to a signal"] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for k in &a.strategies {
                    let Some(info) = tvscan::algo::info(k) else { continue };
                    let stocks: Vec<String> = syms.iter().filter(|s| a.allows(s, k)).map(|s| qsym(s)).collect();
                    let rows: Vec<&autotrade::BoardRow> = st.board.iter().filter(|r| r.strategy == info.name).collect();
                    let signals = rows.iter().filter(|r| r.state.contains("SIGNAL")).count();
                    let held = rows.iter().filter(|r| r.state.starts_with("IN ")).count();
                    let closest = rows.iter().find(|r| r.tone != 0 && !r.state.starts_with("IN ")).or(rows.first()).map(|r| format!("{}: {}", r.symbol, r.detail)).unwrap_or_default();
                    ui.label(RichText::new(info.name).strong()).on_hover_text(info.what);
                    chip(ui, info.tf.short(), if info.tf == tvscan::algo::Tf::Hourly { AMBER } else { BLUE });
                    ui.label(if stocks.is_empty() { "none".to_string() } else { stocks.join(", ") });
                    if signals > 0 {
                        // Name the stocks with a signal, not just how many.
                        let names: Vec<String> = rows
                            .iter()
                            .filter(|r| r.state.contains("SIGNAL"))
                            .map(|r| if r.side.is_empty() { r.symbol.clone() } else { format!("{} ({})", r.symbol, r.side) })
                            .collect();
                        let tip: Vec<String> = rows
                            .iter()
                            .filter(|r| r.state.contains("SIGNAL"))
                            .map(|r| format!("{} · {} · {}: {}", r.symbol, info.name, if r.call.is_empty() { &r.state } else { &r.call }, if r.next.is_empty() { &r.detail } else { &r.next }))
                            .collect();
                        ui.label(RichText::new(format!("{signals} · {}", names.join(", "))).color(GREEN).strong()).on_hover_text(tip.join("\n"));
                    } else {
                        ui.label(RichText::new("0").color(ui.visuals().text_color()));
                    }
                    ui.label(held.to_string());
                    ui.add(egui::Label::new(RichText::new(closest).small().weak()).truncate());
                    ui.end_row();
                }
            });
        });
    }

    /// Which strategy worked on which stock in the backtest, and one-click setups from it.
    pub(super) fn ui_algo_picker(&mut self, ui: &mut egui::Ui, a: &tvscan::config::AlgoCfg, bt: &[BtResult], syms: &[String]) {
        card(ui, |ui| {
            section(
                ui,
                "Which strategy works where",
                &format!("Backtest return per stock and strategy (number of trades in brackets). ★ = the best strategy for that stock: made money with at least {MIN_TRADES} trades."),
            );
            if bt.is_empty() {
                ui.label(RichText::new("Run the backtest (section 4) to fill this in.").color(AMBER));
                return;
            }
            let best = best_pairs(bt);
            let stocks: Vec<String> = syms.iter().map(|s| qsym(s)).collect();
            egui::ScrollArea::horizontal().id_salt("picker_scroll").show(ui, |ui| {
                egui::Grid::new("algo_picker").striped(true).spacing([12.0, 4.0]).show(ui, |ui| {
                    ui.label(RichText::new("Stock").strong());
                    for r in bt {
                        ui.label(RichText::new(r.name.split(" (").next().unwrap_or(&r.name)).strong()).on_hover_text(&r.name);
                    }
                    ui.label(RichText::new("Best").strong());
                    ui.end_row();
                    for s in &stocks {
                        ui.label(RichText::new(s).strong());
                        let b = best.iter().find(|x| &x.0 == s);
                        for r in bt {
                            match r.per_symbol.iter().find(|(x, _, _)| &qsym(x) == s) {
                                Some((_, ret, n)) => {
                                    let star = b.map(|x| x.1 == r.key).unwrap_or(false);
                                    let t = format!("{}{ret:+.1}% ({n})", if star { "★ " } else { "" });
                                    let mut txt = RichText::new(t).color(if *ret >= 0.0 { GREEN } else { RED });
                                    if star {
                                        txt = txt.strong();
                                    }
                                    ui.label(txt);
                                }
                                None => {
                                    ui.label(RichText::new("–").weak());
                                }
                            }
                        }
                        match b {
                            Some((_, k, _, _)) => ui.label(RichText::new(tvscan::algo::info(k).map(|i| i.name).unwrap_or(k)).color(GREEN)),
                            None => ui.label(RichText::new("none worked: skip this stock").color(AMBER)),
                        };
                        ui.end_row();
                    }
                });
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let pairs: Vec<String> = best.iter().map(|(s, k, _, _)| format!("{s}|{k}")).collect();
                let keys: Vec<String> = {
                    let mut v: Vec<String> = Vec::new();
                    for (_, k, _, _) in &best {
                        if !v.contains(k) {
                            v.push(k.clone());
                        }
                    }
                    // Keep the library's order.
                    STRATEGIES.iter().map(|s| s.key.to_string()).filter(|k| v.contains(k)).collect()
                };
                let on = !a.pairs.is_empty();
                if ui
                    .add_enabled(!a.armed && !pairs.is_empty(), egui::Button::new(RichText::new("★ Trade each stock with its best strategy").strong()))
                    .on_hover_text("Chooses the ★ strategies and pairs each stock with its own best one. Stocks where nothing worked are not traded. Your limits stay the same.")
                    .on_disabled_hover_text(if a.armed { "Stop the algo first" } else { "No strategy made money on any stock" })
                    .clicked()
                {
                    self.save_algo_pub(move |x| {
                        x.strategies = keys;
                        x.pairs = pairs;
                    });
                }
                if on && ui.add_enabled(!a.armed, egui::Button::new("Run every chosen strategy on every stock")).clicked() {
                    self.save_algo_pub(|x| x.pairs.clear());
                }
                if ui.button("Ask AI to explain these results").on_hover_text("The AI reads the backtests and your setup and explains them. It can't change settings or place trades.").clicked() {
                    self.assist.open = true;
                    self.assist.queued = Some(
                        "Using the backtest results on this tab, which strategy suits which of my stocks and why? Is my current selection sensible, \
                         and how often should I expect it to trade? Stay within the algo's fixed rules (stop on every trade, my risk and daily-loss limits, \
                         no change to position sizing); do not suggest removing stops or limits."
                            .into(),
                    );
                }
                ui.label(RichText::new(if on { format!("Now: each stock trades only with its paired strategy ({} pairs).", a.pairs.len()) } else { "Now: every chosen strategy runs on every stock.".to_string() }).weak());
            });
            ui.label(
                RichText::new("Small samples mislead: a stock with only a few trades can look great by luck. Past results do not guarantee future ones; the stops and limits always apply.")
                    .small()
                    .weak(),
            );
        });
    }
}
