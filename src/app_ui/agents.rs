//! Agents tab: what the agents see and say, in one place. The regime and session clock per
//! market, stocks in play, catalyst tags, the agents' recent verdicts, the risk state, research
//! proposals and blocked strategies, the daily reports and today's AI spend.
//!
//! Everything is read in the background every few seconds (`tvscan::agents::view::load`) and
//! cached here, so the UI thread never touches the network, files or the database. The only
//! buttons that change anything are the kill switch (shared with the Algo tab), approve /
//! reject a research proposal (its status only) and enable a blocked strategy. Nothing here
//! places or cancels an order.

use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use tvscan::agents::view::{self, Snapshot};

/// How often the tab re-reads while it is open.
const REFRESH: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct AgentsTab {
    snap: Arc<Mutex<Option<Arc<Snapshot>>>>,
    loading: Arc<AtomicBool>,
    last: Option<Instant>,
    /// The report being read, and its text once loaded.
    report: Arc<Mutex<Option<(PathBuf, Option<String>)>>>,
    /// The outcome of the last button (approve / reject / enable / open folder).
    msg: Arc<Mutex<Option<(bool, String)>>>,
    /// The blocked strategy whose Enable is waiting for its confirm click.
    confirm_enable: Option<String>,
}

fn hhmm(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono::Local).format("%a %H:%M").to_string()).unwrap_or_default()
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(10.0);
    ui.label(RichText::new(title).strong().size(16.0));
    ui.add_space(2.0);
}

fn empty(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).weak().italics());
}

fn yes_no(ui: &mut egui::Ui, ok: bool) {
    ui.label(RichText::new(if ok { "yes" } else { "no" }).color(if ok { GREEN } else { NEUTRAL }));
}

impl App {
    /// Start a background read when the cache is older than [`REFRESH`] (or `force`).
    fn agents_refresh(&mut self, ctx: &egui::Context, force: bool) {
        let t = &mut self.agents_tab;
        if t.loading.load(Ordering::Relaxed) || (!force && t.last.is_some_and(|l| l.elapsed() < REFRESH)) {
            return;
        }
        t.loading.store(true, Ordering::Relaxed);
        t.last = Some(Instant::now());
        let (slot, loading, ctx) = (t.snap.clone(), t.loading.clone(), ctx.clone());
        let algo = lock(&self.s).algo.clone();
        let budget = self.cfg.lock().map(|c| c.ai.daily_budget_usd).unwrap_or(0.0);
        self.rt.spawn_blocking(move || {
            let s = view::load(Some(&algo), budget, chrono::Utc::now().timestamp());
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(s));
            loading.store(false, Ordering::Relaxed);
            ctx.request_repaint();
        });
    }

    /// Run a blocking action off the UI thread, show its message, then re-read.
    fn agents_action(&mut self, f: impl FnOnce() -> anyhow::Result<String> + Send + 'static) {
        let msg = self.agents_tab.msg.clone();
        self.agents_tab.last = None;
        self.rt.spawn_blocking(move || {
            let m = match f() {
                Ok(t) => (true, t),
                Err(e) => (false, format!("{e:#}")),
            };
            *msg.lock().unwrap_or_else(|e| e.into_inner()) = Some(m);
        });
    }

    /// What the "Ask AI" panel sees of this tab (from the cache; never reads anything itself).
    pub(crate) fn agents_tab_context(&self) -> Option<serde_json::Value> {
        let s = self.agents_tab.snap.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
        Some(serde_json::json!({
            "markets": s.markets.iter().map(|m| serde_json::json!({
                "market": m.market.key(), "regime": m.regime.describe(), "plain": m.plain, "phase": m.phase.label(),
                "entries_allowed_now": m.entries.iter().map(|(k, ok)| (view::kind_label(*k).to_string(), *ok)).collect::<Vec<_>>(),
                "halted": m.halted,
            })).collect::<Vec<_>>(),
            "macro_blackout": s.blackout.map(|e| e.kind.label()),
            "next_macro": s.next_macro.map(|e| format!("{} {}", e.kind.label(), e.date)),
            "stocks_in_play": s.in_play.iter().take(20).map(|x| serde_json::json!({"symbol": x.symbol, "rvol": x.rvol, "atr_pct": x.atr_pct})).collect::<Vec<_>>(),
            "catalyst_tags": s.tags.iter().take(30).map(|t| serde_json::json!({"symbol": t.symbol, "kind": t.kind, "quality": t.quality, "origin": t.origin, "headline": t.headline})).collect::<Vec<_>>(),
            "recent_verdicts": s.events.iter().take(30).map(|e| format!("{} {} {}", hhmm(e.ts), e.symbol, e.text)).collect::<Vec<_>>(),
            "kill_switch_on": s.kill.is_some(), "entries_today": s.entries_today,
            "pending_proposals": s.proposals.iter().filter(|p| p.status == "pending").map(|p| serde_json::json!({"id": p.id, "strategy": p.strategy, "change": p.change})).collect::<Vec<_>>(),
            "blocked_strategies": s.blocked.iter().map(|(k, _, r)| format!("{k}: {r}")).collect::<Vec<_>>(),
            "ai_spend_today_usd": s.ai_spent, "ai_budget_usd": s.ai_budget,
        }))
    }

    pub(crate) fn ui_agents(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.agents_refresh(ctx, false);
        ctx.request_repaint_after(REFRESH);
        ui.label(
            RichText::new(
                "The agents read the market regime, the session clock, catalysts and each strategy's live record, and review entries the engines are about to send. \
                 They can only skip a trade or shrink its size: they never open a trade, move a stop or raise a size. Code computes every number.",
            )
            .weak(),
        );
        let snap = self.agents_tab.snap.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(snap) = snap else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading the agents' state…");
            });
            return;
        };
        let msg = self.agents_tab.msg.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("Updated {}", hhmm(snap.at))).small().weak());
            if self.agents_tab.loading.load(Ordering::Relaxed) {
                ui.spinner();
            }
            if ui.small_button("Refresh").clicked() {
                self.agents_tab.last = None;
            }
            if let Some((ok, m)) = &msg {
                ui.label(RichText::new(m).color(if *ok { GREEN } else { RED }));
                if ui.small_button("✕").clicked() {
                    *self.agents_tab.msg.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
            }
        });
        for p in &snap.problems {
            ui.label(RichText::new(format!("Could not read {p}")).color(AMBER).small());
        }
        egui::ScrollArea::vertical().id_salt("agents_tab_scroll").auto_shrink([false, false]).show(ui, |ui| {
            self.agents_regime_clock(ui, &snap);
            self.agents_in_play(ui, &snap);
            self.agents_tags(ui, &snap);
            self.agents_verdicts(ui, &snap);
            self.agents_risk(ui, &snap);
            self.agents_proposals(ui, &snap);
            self.agents_reports(ui, &snap);
            self.agents_llm(ui, &snap);
        });
    }

    fn agents_regime_clock(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        section(ui, "Market regime and session clock");
        ui.columns(snap.markets.len().max(1), |cols| {
            for (ui, m) in cols.iter_mut().zip(&snap.markets) {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let col = match m.regime.label {
                        tvscan::regime::RegimeLabel::Trend => GREEN,
                        tvscan::regime::RegimeLabel::Chop => AMBER,
                        tvscan::regime::RegimeLabel::Stress => RED,
                        tvscan::regime::RegimeLabel::Unknown => NEUTRAL,
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(m.market.name()).strong());
                        ui.label(RichText::new(m.regime.label.key().to_uppercase()).color(col).strong());
                        ui.label(format!("size ×{:.2}", tvscan::regime::clamp_mult(m.regime.size_mult)));
                    });
                    ui.label(&m.plain);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Momentum ok:");
                        yes_no(ui, m.regime.momentum_ok);
                        ui.label("Mean reversion ok:");
                        yes_no(ui, m.regime.mean_rev_ok);
                    });
                    if !m.regime.reasons.is_empty() {
                        ui.label(RichText::new(m.regime.reasons.join("; ")).small().weak());
                    }
                    if m.regime.at > 0 {
                        ui.label(RichText::new(format!("Read {}", hhmm(m.regime.at))).small().weak());
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label("Session phase:");
                        ui.label(RichText::new(m.phase.label()).strong());
                    });
                    if let Some(h) = &m.halted {
                        ui.label(RichText::new(format!("Halted for the day: {h}")).color(RED));
                    }
                    egui::Grid::new(("agents_entries", m.market.key())).num_columns(2).spacing([12.0, 2.0]).show(ui, |ui| {
                        for (k, ok) in &m.entries {
                            ui.label(view::kind_label(*k));
                            ui.label(RichText::new(if *ok { "entries allowed now" } else { "no new entries" }).color(if *ok { GREEN } else { NEUTRAL }));
                            ui.end_row();
                        }
                    });
                });
            }
        });
        ui.horizontal_wrapped(|ui| {
            match &snap.blackout {
                Some(e) => {
                    ui.label(RichText::new(format!("MACRO BLACKOUT: {} at {} (no entries ±15 min)", e.kind.label(), hhmm(e.at))).color(RED).strong());
                }
                None => {
                    ui.label(RichText::new("No macro blackout now.").color(GREEN));
                }
            }
            match &snap.next_macro {
                Some(e) => {
                    ui.label(format!("Next: {} {} ({}, {}).", e.kind.label(), e.date.format("%a %d %b"), hhmm(e.at), view::until(e.at - snap.at)));
                }
                None => {
                    ui.label(RichText::new("No FOMC or CPI date left in the calendar.").weak());
                }
            }
        });
    }

    fn agents_in_play(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        section(ui, &format!("Stocks in play ({} New York)", snap.in_play_day));
        if snap.in_play.is_empty() {
            empty(ui, "No stocks in play yet today: the scout ranks the US universe from 9:35 to 10:00 New York.");
            return;
        }
        egui::Grid::new("agents_in_play").striped(true).num_columns(5).spacing([16.0, 3.0]).show(ui, |ui| {
            for h in ["#", "Symbol", "Rel. volume", "ATR %", "Price"] {
                ui.label(RichText::new(h).strong());
            }
            ui.end_row();
            for (i, x) in snap.in_play.iter().enumerate() {
                ui.label(format!("{}", i + 1));
                if ui.link(&x.symbol).on_hover_text("Open in Analyze").clicked() {
                    self.pending_open = Some(x.symbol.clone());
                }
                ui.label(format!("{:.1}×", x.rvol));
                ui.label(format!("{:.2}%", x.atr_pct));
                ui.label(format!("{:.2}", x.price));
                ui.end_row();
            }
        });
    }

    fn agents_tags(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        section(ui, "Catalyst tags today");
        if snap.tags.is_empty() {
            empty(ui, "No catalyst tags yet today.");
            return;
        }
        egui::Grid::new("agents_tags").striped(true).num_columns(6).spacing([14.0, 3.0]).show(ui, |ui| {
            for h in ["Time", "Symbol", "Kind", "Quality", "Source", "Item"] {
                ui.label(RichText::new(h).strong());
            }
            ui.end_row();
            for t in &snap.tags {
                ui.label(hhmm(t.ts));
                ui.label(RichText::new(&t.symbol).strong());
                let col = match t.kind.as_str() {
                    "offering_dilution" | "earnings_miss" | "guidance_down" | "analyst_down" | "legal_regulatory" => RED,
                    "none" | "other" => NEUTRAL,
                    _ => GREEN,
                };
                ui.label(RichText::new(t.kind.replace('_', " ")).color(col));
                ui.label(format!("{:.2}", t.quality));
                ui.label(format!("{} · {}", t.origin, t.source));
                ui.add(egui::Label::new(&t.headline).truncate()).on_hover_text(&t.headline);
                ui.end_row();
            }
        });
    }

    fn agents_verdicts(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        section(ui, "Agent verdicts, blocks, errors and halts (last 50)");
        if snap.events.is_empty() {
            empty(ui, "No agent verdicts yet: they appear when an agent skips or shrinks an entry, blocks a strategy, fails or halts.");
            return;
        }
        egui::Grid::new("agents_events").striped(true).num_columns(3).spacing([14.0, 3.0]).show(ui, |ui| {
            for e in &snap.events {
                ui.label(RichText::new(hhmm(e.ts)).weak());
                ui.label(RichText::new(if e.symbol.is_empty() { "—" } else { &e.symbol }).strong());
                ui.label(RichText::new(&e.text).color(if e.severe { RED } else { AMBER }));
                ui.end_row();
            }
        });
    }

    fn agents_risk(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        section(ui, "Risk state");
        ui.horizontal_wrapped(|ui| {
            ui.label("Kill switch:");
            match &snap.kill {
                Some(_) => ui.label(RichText::new("ON").color(RED).strong()),
                None => ui.label(RichText::new("off").color(GREEN)),
            };
            for m in &snap.markets {
                ui.separator();
                ui.label(format!("{}:", m.market.key().to_uppercase()));
                match &m.halted {
                    Some(h) => ui.label(RichText::new(format!("halted ({h})")).color(RED)),
                    None => ui.label(RichText::new("trading allowed").color(GREEN)),
                };
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("Entries sent today (both engines): {}", snap.entries_today));
            if let Some(p) = snap.day_pnl {
                ui.separator();
                ui.label("P&L today by the engines' own books:");
                ui.label(RichText::new(format!("{}{:.2}", if p > 0.0 { "+" } else { "" }, p)).color(if p < 0.0 { RED } else if p > 0.0 { GREEN } else { NEUTRAL }).strong());
                ui.label(RichText::new("(USD and AUD added at par)").small().weak());
            }
        });
        let kill = snap.kill.clone();
        let r = ui.scope(|ui| self.ui_kill_switch(ui, kill.as_ref())).response;
        if ui.input(|i| i.pointer.any_click()) && ui.rect_contains_pointer(r.rect) {
            // A kill-switch button was pressed: read again now rather than in 5 seconds.
            self.agents_tab.last = None;
        }
    }

    fn agents_proposals(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        section(ui, "Research proposals");
        ui.label(RichText::new("The overnight research suggests changes; approving only marks one approved. tvscan never edits your settings: make the change shown yourself.").small().weak());
        if snap.proposals.is_empty() {
            empty(ui, "No research proposals yet (the overnight research writes them).");
        }
        for p in snap.proposals.iter().take(40) {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("#{}", p.id)).weak());
                    let col = match p.status.as_str() {
                        "approved" => GREEN,
                        "rejected" => NEUTRAL,
                        _ => AMBER,
                    };
                    ui.label(RichText::new(p.status.to_uppercase()).color(col).strong());
                    ui.label(RichText::new(&p.strategy).strong());
                    ui.label(RichText::new(format!("({}) {}", p.kind, hhmm(p.ts))).weak());
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Config change:");
                    ui.label(RichText::new(&p.change).monospace());
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(p.change.clone());
                    }
                });
                if !p.rationale.is_empty() {
                    ui.label(RichText::new(&p.rationale).small());
                }
                if p.status == "pending" {
                    ui.horizontal(|ui| {
                        let id = p.id;
                        if ui.button(RichText::new("Approve").color(GREEN)).on_hover_text("Marks it approved and shows the change to make yourself. Nothing is applied.").clicked() {
                            self.agents_action(move || view::decide(id, true));
                        }
                        if ui.button("Reject").clicked() {
                            self.agents_action(move || view::decide(id, false));
                        }
                    });
                }
            });
        }
        if snap.proposals.len() > 40 {
            ui.label(RichText::new(format!("… and {} older (tvscan proposals list)", snap.proposals.len() - 40)).weak());
        }

        section(ui, "Blocked strategies");
        if snap.blocked.is_empty() {
            empty(ui, "No strategy is blocked by the live kill rule.");
            return;
        }
        for (k, since, why) in &snap.blocked {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(k).strong().color(RED));
                ui.label(RichText::new(format!("since {}", hhmm(*since))).weak());
                ui.label(why);
                if self.agents_tab.confirm_enable.as_deref() == Some(k.as_str()) {
                    ui.label(RichText::new("Let it take new entries again?").color(AMBER).strong());
                    if ui.button(RichText::new("Yes, enable").color(AMBER)).clicked() {
                        self.agents_tab.confirm_enable = None;
                        let k = k.clone();
                        self.agents_action(move || view::enable(&k));
                    }
                    if ui.button("Cancel").clicked() {
                        self.agents_tab.confirm_enable = None;
                    }
                } else if ui.button("Enable…").on_hover_text("Same as `tvscan proposals enable`: the kill rule then judges only its trades from now on.").clicked() {
                    self.agents_tab.confirm_enable = Some(k.clone());
                }
            });
        }
    }

    fn agents_reports(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        section(ui, "Daily reports");
        ui.horizontal_wrapped(|ui| {
            if let Some(d) = &snap.reports_dir {
                ui.label(RichText::new(d.display().to_string()).small().weak());
                if ui.small_button(if cfg!(target_os = "macos") { "Open in Finder" } else { "Open folder" }).clicked() {
                    let d = d.clone();
                    self.agents_action(move || {
                        std::fs::create_dir_all(&d)?;
                        tvscan::platform::open_url(&d.to_string_lossy(), "auto")?;
                        Ok(format!("Opened {}", d.display()))
                    });
                }
            }
        });
        if snap.reports.is_empty() {
            empty(ui, "No daily reports yet: the post-mortem writes one after the US close.");
            return;
        }
        let open = self.agents_tab.report.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ui.horizontal_wrapped(|ui| {
            for p in snap.reports.iter().take(30) {
                let name = p.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let on = open.as_ref().is_some_and(|(o, _)| o == p);
                if ui.selectable_label(on, name).clicked() {
                    if on {
                        *self.agents_tab.report.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    } else {
                        let (slot, p, ctx) = (self.agents_tab.report.clone(), p.clone(), ui.ctx().clone());
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((p.clone(), None));
                        self.rt.spawn_blocking(move || {
                            let text = std::fs::read_to_string(&p).unwrap_or_else(|e| format!("Could not read {}: {e}", p.display()));
                            let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
                            if g.as_ref().is_some_and(|(o, _)| *o == p) {
                                *g = Some((p, Some(text)));
                            }
                            ctx.request_repaint();
                        });
                    }
                }
            }
        });
        if let Some((_, text)) = open {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                match text {
                    Some(t) => {
                        egui::ScrollArea::vertical().id_salt("agents_report_text").max_height(420.0).show(ui, |ui| markdown(ui, &t));
                    }
                    None => {
                        ui.spinner();
                    }
                }
            });
        }
    }

    fn agents_llm(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        section(ui, "LLM usage today");
        ui.horizontal_wrapped(|ui| {
            ui.label("AI spend (estimated):");
            let over = snap.ai_budget > 0.0 && snap.ai_spent >= snap.ai_budget;
            ui.label(RichText::new(view::budget_line(snap.ai_spent, snap.ai_budget)).strong().color(if over { RED } else { ui.visuals().text_color() }));
            ui.label(RichText::new(format!("· {} calls (cache hits not counted)", snap.ai_calls)).weak());
        });
        if snap.ai_budget > 0.0 {
            ui.add(egui::ProgressBar::new((snap.ai_spent / snap.ai_budget).clamp(0.0, 1.0) as f32).desired_width(320.0));
            ui.label(RichText::new("Background agents pause once the budget is reached; questions you ask yourself still go through.").small().weak());
        }
        if snap.ai_by_purpose.is_empty() {
            empty(ui, "No AI calls yet today.");
            return;
        }
        egui::Grid::new("agents_ai_purpose").striped(true).num_columns(3).spacing([16.0, 3.0]).show(ui, |ui| {
            for h in ["Purpose", "Calls", "US$"] {
                ui.label(RichText::new(h).strong());
            }
            ui.end_row();
            for (p, n, usd) in &snap.ai_by_purpose {
                ui.label(if p.is_empty() { "(unnamed)" } else { p });
                ui.label(n.to_string());
                ui.label(format!("{usd:.3}"));
                ui.end_row();
            }
        });
    }
}
