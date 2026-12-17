//! AI Agent tab: pick a market (NASDAQ 100, S&P 500, ASX 200, ASX 300) or search any US or ASX stock, choose
//! a stock, and the agent reads it (price, EMAs, RSI, MACD, ADX, chop, Bollinger, ATR, volume,
//! news, analysts) into a signal and a trade plan. Ask the AI anything about that stock, and let
//! the agent keep watching it. It never places orders.

use super::*;

/// Markets the stock picker can list: (label, scanner universe).
pub(crate) const MARKETS: [(&str, &str); 4] = [("NASDAQ 100", "ndx100"), ("S&P 500", "sp500"), ("ASX 200", "asx200"), ("ASX 300", "asx300")];

#[derive(Default)]
pub(crate) struct ListState {
    pub universe: String,
    pub rows: Vec<Row>,
    pub loading: bool,
    pub error: String,
}

pub(crate) struct ChatTurn {
    pub q: String,
    pub a: Option<Result<AiReport, String>>,
}

#[derive(Default)]
pub(crate) struct PickState {
    pub ticker: String,
    pub research: Option<Research>,
    pub loading: bool,
    pub error: String,
    pub chat: Vec<ChatTurn>,
}

/// TradingView symbol search for what's in the search box: every US and ASX stock, not just
/// the market list on screen.
#[derive(Default)]
pub(crate) struct SearchState {
    pub query: String,
    pub hits: Vec<tvscan::scanner::SymbolHit>,
    pub loading: bool,
    pub error: String,
}

#[derive(Default)]
pub(crate) struct AgentDesk {
    pub market: usize,
    pub filter: String,
    /// When the search box last changed, so the online search waits until typing pauses.
    pub filter_edited: Option<std::time::Instant>,
    pub search: Arc<Mutex<SearchState>>,
    pub input: String,
    pub list: Arc<Mutex<ListState>>,
    pub pick: Arc<Mutex<PickState>>,
}

impl App {
    fn agent_load_list(&mut self, ctx: &egui::Context) {
        let u = MARKETS[self.agent_desk.market].1.to_string();
        {
            let mut l = self.agent_desk.list.lock().unwrap();
            if l.loading && l.universe == u {
                return;
            }
            l.loading = true;
            l.error.clear();
            l.universe = u.clone();
        }
        let (sc, list, ctx) = (self.sc.clone(), self.agent_desk.list.clone(), ctx.clone());
        self.spawn(async move {
            let p = tvscan::config::Profile {
                universe: vec![u.clone()],
                sort_by: Some("market_cap".into()),
                sort_desc: Some(true),
                limit: Some(600),
                ..Default::default()
            };
            let r = sc.scan(&p).await;
            let mut l = list.lock().unwrap();
            // A newer market was picked while this one loaded: drop this result.
            if l.universe != u {
                return;
            }
            l.loading = false;
            match r {
                Ok((_, rows)) => l.rows = rows,
                Err(e) => {
                    l.rows.clear();
                    l.error = format!("{e:#}");
                }
            }
            ctx.request_repaint();
        });
    }

    /// Search all US and ASX stocks for the box's text once typing pauses for 350 ms.
    fn agent_search(&mut self, ctx: &egui::Context) {
        let q = self.agent_desk.filter.trim().to_string();
        let Some(t) = self.agent_desk.filter_edited else { return };
        if t.elapsed() < std::time::Duration::from_millis(350) {
            ctx.request_repaint_after(std::time::Duration::from_millis(360) - t.elapsed());
            return;
        }
        self.agent_desk.filter_edited = None;
        {
            let mut s = self.agent_desk.search.lock().unwrap();
            if s.query == q {
                return;
            }
            s.query = q.clone();
            s.hits.clear();
            s.error.clear();
            s.loading = !q.is_empty();
        }
        if q.is_empty() {
            return;
        }
        let (sc, search, ctx) = (self.sc.clone(), self.agent_desk.search.clone(), ctx.clone());
        self.spawn(async move {
            let r = sc.search(&q).await;
            let mut s = search.lock().unwrap();
            if s.query != q {
                return;
            }
            s.loading = false;
            match r {
                Ok(h) => s.hits = h.into_iter().take(25).collect(),
                Err(e) => s.error = format!("{e:#}"),
            }
            ctx.request_repaint();
        });
    }

    fn agent_pick(&mut self, ctx: &egui::Context, ticker: String) {
        {
            let mut p = self.agent_desk.pick.lock().unwrap();
            if p.ticker != ticker {
                p.chat.clear();
            }
            p.ticker = ticker.clone();
            p.loading = true;
            p.error.clear();
            p.research = None;
        }
        let (sc, pick, ctx, sources) = (self.sc.clone(), self.agent_desk.pick.clone(), ctx.clone(), self.cfg().news_sources);
        self.spawn(async move {
            let r = research::run(&sc, &sources, &ticker, Timeframe::Daily).await;
            let mut p = pick.lock().unwrap();
            if p.ticker != ticker {
                return;
            }
            p.loading = false;
            match r {
                Ok(r) => p.research = Some(r),
                Err(e) => p.error = format!("{e:#}"),
            }
            ctx.request_repaint();
        });
    }

    fn agent_ask(&mut self, ctx: &egui::Context, q: String) {
        let opts = AiOptions::from_cfg(&self.cfg().ai);
        let (context, history, ticker) = {
            let mut p = self.agent_desk.pick.lock().unwrap();
            let Some(r) = &p.research else { return };
            let context = r.context();
            let history: Vec<(String, String)> = p
                .chat
                .iter()
                .rev()
                .take(4)
                .rev()
                .filter_map(|t| match &t.a {
                    Some(Ok(a)) => Some((t.q.clone(), a.text.clone())),
                    _ => None,
                })
                .collect();
            let ticker = r.ticker.clone();
            p.chat.push(ChatTurn { q: q.clone(), a: None });
            (context, history, ticker)
        };
        let (http, pick, ctx) = (self.sc.http().clone(), self.agent_desk.pick.clone(), ctx.clone());
        self.spawn(async move {
            let mut question = String::new();
            if !history.is_empty() {
                question.push_str("Earlier in this conversation:\n");
                for (a, b) in &history {
                    question.push_str(&format!("Q: {a}\nA: {}\n\n", b.chars().take(1500).collect::<String>()));
                }
            }
            question.push_str(&format!("Question about {ticker}: {q}"));
            let r = ai::analyze(&http, &opts, None, &context, &question).await.map_err(|e| format!("{e:#}"));
            let mut p = pick.lock().unwrap();
            if p.ticker == ticker || p.research.as_ref().map(|x| x.ticker == ticker).unwrap_or(false) {
                if let Some(t) = p.chat.iter_mut().rev().find(|t| t.q == q && t.a.is_none()) {
                    t.a = Some(r);
                }
            }
            ctx.request_repaint();
        });
    }

    /// Let the background agent watch this stock (instead of the TradingView chart).
    fn agent_watch(&mut self, ticker: Option<String>) {
        lock(&self.s).agent_pick = ticker.clone();
        if ticker.is_some() {
            let mut c = self.cfg();
            if !c.ai.auto_agent {
                c.ai.auto_agent = true;
                self.edit.ai = c.ai.clone();
                *self.cfg.lock().unwrap() = c.clone();
                let _ = c.save_user();
            }
        }
    }

    pub(crate) fn ui_agent(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        about(
            ui,
            "Pick a market and a stock (or type any ticker). The agent reads its daily chart (EMA 20/50/200, RSI, MACD, ADX, Choppiness, Bollinger Bands, ATR, volume), \
             the news and the analysts, and gives a signal and a multi-day (swing) trade plan: hold up to 10 trading days. Ask the AI anything about it below. Press Watch \
             to let the agent re-check it every few minutes and log BUY / SELL changes. It never trades on its own. For intraday bars (1H, 15m, 5m) use Full chart analysis.",
        );
        // ── Agent settings ──
        let mut c = self.cfg();
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            changed |= ui.checkbox(&mut c.ai.auto_agent, "Agent on").changed();
            ui.label("check every");
            changed |= ui.add(egui::DragValue::new(&mut c.ai.agent_interval_min).range(1..=60).suffix(" min")).changed();
            changed |= ui.checkbox(&mut c.ai.agent_uses_claude, "Ask the AI to confirm BUY/SELL signals").changed();
        });
        if changed {
            self.edit.ai = c.ai.clone();
            *self.cfg.lock().unwrap() = c.clone();
            let _ = c.save_user();
        }
        let (watch_pick, watching, chart_open) = {
            let g = lock(&self.s);
            (g.agent_pick.clone(), g.agent_symbol.clone(), g.chart.as_ref().and_then(|x| x.symbol.clone()))
        };
        ui.horizontal_wrapped(|ui| {
            match (&watch_pick, &chart_open) {
                (Some(t), _) => {
                    ui.label(RichText::new(format!("Agent is watching {t}")).color(GREEN));
                    let label = if chart_open.is_some() { "Follow the TradingView chart instead" } else { "Stop watching" };
                    if ui.small_button(label).clicked() {
                        self.agent_watch(None);
                    }
                }
                (None, Some(t)) => {
                    ui.label(RichText::new(format!("Agent is following your TradingView chart: {t}")).color(BLUE));
                }
                (None, None) => {
                    ui.label(RichText::new("Agent is not watching a stock yet: pick one below and press Watch (or open a chart on tradingview.com).").color(AMBER));
                }
            }
            if !c.ai.auto_agent {
                ui.label(RichText::new("· Agent is off").color(AMBER));
            } else if !watching.is_empty() {
                ui.label(RichText::new(format!("· last check: {watching}")).weak());
            }
        });
        ui.separator();

        // ── Left: market + stock list. Right: the stock, its plan and the chat. ──
        let avail = ui.available_height();
        let mut pick: Option<String> = None;
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(egui::vec2(330.0, avail), egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.set_width(330.0);
                ui.horizontal_wrapped(|ui| {
                    for (k, (label, _)) in MARKETS.iter().enumerate() {
                        if ui.selectable_label(self.agent_desk.market == k, *label).clicked() && self.agent_desk.market != k {
                            self.agent_desk.market = k;
                            self.agent_desk.list.lock().unwrap().rows.clear();
                            self.agent_load_list(ctx);
                        }
                    }
                });
                let need = {
                    let l = self.agent_desk.list.lock().unwrap();
                    (!l.loading && l.rows.is_empty() && l.error.is_empty()) || (!l.loading && l.universe != MARKETS[self.agent_desk.market].1)
                };
                if need {
                    self.agent_load_list(ctx);
                }
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.agent_desk.filter)
                        .hint_text("search any stock: ticker or name (AAPL, Anthropic, ASX:BHP)")
                        .desired_width(320.0),
                );
                if r.changed() {
                    self.agent_desk.filter_edited = Some(std::time::Instant::now());
                }
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.agent_desk.filter.trim().is_empty();
                self.agent_search(ctx);
                let l = self.agent_desk.list.lock().unwrap();
                if l.loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new(format!("Loading {}…", MARKETS[self.agent_desk.market].0)).weak());
                    });
                } else if !l.error.is_empty() {
                    ui.label(RichText::new(format!("Could not load the list: {}", l.error)).color(RED));
                }
                let f = self.agent_desk.filter.trim().to_ascii_uppercase();
                let cur = self.agent_desk.pick.lock().unwrap().ticker.clone();
                let rows: Vec<&Row> = l.rows.iter().filter(|r| f.is_empty() || r.symbol.to_ascii_uppercase().contains(&f) || r.name.to_ascii_uppercase().contains(&f)).collect();
                let search = self.agent_desk.search.lock().unwrap();
                let searching = !f.is_empty() && search.query.eq_ignore_ascii_case(self.agent_desk.filter.trim());
                let others: Vec<&tvscan::scanner::SymbolHit> =
                    if searching { search.hits.iter().filter(|h| !l.rows.iter().any(|r| r.ticker == h.ticker)).collect() } else { vec![] };
                if enter {
                    // Enter: an exact ticker in the list, else the top match, else look up the text as typed.
                    let typed = self.agent_desk.filter.trim().to_string();
                    let exact = l.rows.iter().find(|r| r.symbol.eq_ignore_ascii_case(&typed)).map(|r| r.ticker.clone());
                    let hit = search.hits.iter().find(|h| h.symbol.eq_ignore_ascii_case(&typed)).map(|h| h.ticker.clone());
                    pick = Some(exact.or(hit).unwrap_or(typed));
                }
                if f.is_empty() {
                    ui.label(RichText::new(format!("{} stocks, largest first · click one", rows.len())).weak().small());
                } else {
                    ui.label(RichText::new(format!("{} in {} · press Enter to open what you typed", rows.len(), MARKETS[self.agent_desk.market].0)).weak().small());
                }
                egui::ScrollArea::vertical().id_salt("agent_list").auto_shrink([false, false]).max_height(ui.available_height()).show(ui, |ui| {
                    if !f.is_empty() {
                        ui.label(RichText::new("All US and ASX stocks").strong().small());
                        if search.loading || (!searching && self.agent_desk.filter_edited.is_some()) {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new("Searching…").weak().small());
                            });
                        } else if !search.error.is_empty() {
                            ui.label(RichText::new(format!("Search failed: {} (press Enter to look it up anyway)", search.error)).color(RED).small());
                        } else if searching && others.is_empty() {
                            ui.label(RichText::new("No other matches").weak().small());
                        }
                        egui::Grid::new("agent_search_grid").striped(true).num_columns(3).spacing([8.0, 3.0]).show(ui, |ui| {
                            for h in &others {
                                let sel = cur == h.ticker;
                                if ui.selectable_label(sel, RichText::new(&h.symbol).strong()).on_hover_text(&h.ticker).clicked() {
                                    pick = Some(h.ticker.clone());
                                }
                                ui.label(RichText::new(h.name.chars().take(22).collect::<String>()).small().weak());
                                ui.label(RichText::new(h.ticker.split(':').next().unwrap_or("")).small().weak());
                                ui.end_row();
                            }
                        });
                        ui.add_space(6.0);
                        ui.label(RichText::new(format!("In {}", MARKETS[self.agent_desk.market].0)).strong().small());
                    }
                    egui::Grid::new("agent_list_grid").striped(true).num_columns(4).spacing([8.0, 3.0]).show(ui, |ui| {
                        for r in rows {
                            let sel = cur == r.ticker;
                            let resp = ui.selectable_label(sel, RichText::new(&r.symbol).strong());
                            if resp.on_hover_text(&r.name).clicked() {
                                pick = Some(r.ticker.clone());
                            }
                            ui.label(RichText::new(r.name.chars().take(18).collect::<String>()).small().weak());
                            ui.label(num(r.close, 2));
                            pct(ui, r.change_pct);
                            ui.end_row();
                        }
                    });
                });
            });
            ui.separator();
            ui.vertical(|ui| {
                self.ui_agent_stock(ui, ctx);
            });
        });
        if let Some(t) = pick {
            self.agent_pick(ctx, t);
        }
    }

    fn ui_agent_stock(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut ask: Option<String> = None;
        let mut watch: Option<String> = None;
        let mut refresh: Option<String> = None;
        let mut open: Option<String> = None;
        let watching = lock(&self.s).agent_pick.clone();
        let has_ai = ai::has_credentials(&AiOptions::from_cfg(&self.cfg().ai));
        let n_events = lock(&self.s).agent_events.len();
        let reserve = if n_events > 0 { 72.0 } else { 40.0 };
        egui::ScrollArea::vertical().id_salt("agent_right").auto_shrink([false, false]).max_height((ui.available_height() - reserve).max(120.0)).stick_to_bottom(true).show(ui, |ui| {
            let p = self.agent_desk.pick.lock().unwrap();
            if p.ticker.is_empty() {
                ui.add_space(20.0);
                ui.label(RichText::new("Choose a stock on the left (or type a ticker and press Enter).").weak().size(15.0));
                return;
            }
            if p.loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("The agent is reading {}: chart, indicators, news, analysts…", p.ticker));
                });
                return;
            }
            if !p.error.is_empty() {
                ui.label(RichText::new(format!("{}: {}", p.ticker, p.error)).color(RED));
                return;
            }
            let Some(r) = &p.research else { return };
            let sig = &r.signal;
            let earnings = r.row.as_ref().and_then(|x| x.earnings_ts);
            let pl = plan::from_signal(sig, earnings, &signals::Params::default());
            // Header
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(&r.ticker).strong().size(18.0));
                ui.label(RichText::new(&r.company).weak());
                ui.label(RichText::new(num(Some(sig.ind.close), 2)).strong());
                pct(ui, Some(sig.ind.change_pct));
                badge(ui, sig.action.label(), action_color(sig.action));
                ui.label(format!("score {:.0}", sig.score));
                let rating = r.row.as_ref().and_then(|x| x.rating);
                let (call, col) = plan_call(Some(&pl), rating);
                ui.label(RichText::new(call).color(col).strong()).on_hover_text("Strong Buy … Strong Sell: a confirmed breakout or breakdown, strong when TradingView's technical rating agrees; otherwise the technical rating.");
            });
            ui.horizontal_wrapped(|ui| {
                let is_watched = watching.as_deref() == Some(r.ticker.as_str());
                if is_watched {
                    badge(ui, "WATCHING", GREEN);
                } else if ui.button("👁 Watch with the agent").on_hover_text("The agent re-checks this stock every few minutes and logs BUY / SELL changes below.").clicked() {
                    watch = Some(r.ticker.clone());
                }
                if ui.button("⟳ Refresh").clicked() {
                    refresh = Some(r.ticker.clone());
                }
                if ui.button("🔎 Full analysis").on_hover_text("Open it on the Analyze tab").clicked() {
                    open = Some(r.ticker.clone());
                }
            });
            // Plan
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Trade plan");
                    badge(ui, pl.stance.label(), stance_color(pl.stance));
                    if !pl.side.is_empty() {
                        ui.label(RichText::new(format!("can go: {}", pl.side)).weak());
                    }
                });
                ui.label(RichText::new(&pl.headline).color(stance_color(pl.stance)));
                let (lv, col) = side_levels(&pl);
                ui.label(RichText::new(lv).color(col));
                ui.label(RichText::new(format!("Holders: exit on a close below {:.2}", pl.exit_below)).weak());
                if pl.side != "None" {
                    ui.horizontal_wrapped(|ui| {
                        chip(ui, &format!("SWING · up to {} days", plan::SWING_MAX_DAYS), PURPLE);
                        ui.label(RichText::new(&pl.hold).small().weak());
                    });
                }
            });
            // What the agent sees
            card(ui, |ui| {
                ui.strong("What the agent sees");
                let i = &sig.ind;
                ui.label(
                    RichText::new(format!(
                        "RSI {:.0} · ADX {:.0} · Chop {:.0} · ATR {:.2} · EMA20 {:.2} · EMA50 {:.2} · EMA200 {} · breakout {:.2} · breakdown {:.2}",
                        i.rsi,
                        i.adx,
                        i.chop,
                        i.atr,
                        i.ema20,
                        i.ema50,
                        if i.ema200.is_finite() { format!("{:.2}", i.ema200) } else { "—".into() },
                        sig.breakout_level,
                        sig.breakdown_level
                    ))
                    .small(),
                );
                for w in sig.reasons.iter().take(5) {
                    ui.label(RichText::new(format!("✔ {w}")).small().color(GREEN));
                }
                for w in sig.warnings.iter().take(5) {
                    ui.label(RichText::new(format!("⚠ {w}")).small().color(AMBER));
                }
                if let Some(a) = &r.analyst {
                    let mut t = format!("Analysts: {} buy · {} hold · {} sell", a.buy, a.hold, a.sell);
                    if let Some(m) = a.mark {
                        t.push_str(&format!(" ({})", tvscan::scanner::analyst_label(m)));
                    }
                    if let Some(x) = a.target_avg {
                        t.push_str(&format!(" · average target {x:.2}"));
                    }
                    ui.label(RichText::new(t).small().weak());
                }
                if !r.news.is_empty() {
                    ui.label(RichText::new("Latest news").small().strong());
                    for n in r.news.iter().take(4) {
                        ui.label(RichText::new(format!("• {} ({})", n.title, n.source)).small());
                    }
                }
            });
            // Chat
            ui.add_space(6.0);
            ui.strong(format!("Ask the AI about {}", r.ticker));
            if !has_ai {
                ui.label(RichText::new("No AI is set up: add your Anthropic (or other) API key in Settings › AI, or log in to the Claude Code CLI.").color(AMBER));
            }
            ui.horizontal_wrapped(|ui| {
                for s in ["Should I buy, short or wait?", "Where are the entry, stop and target?", "What could go wrong?", "Summarise the news"] {
                    if ui.small_button(s).clicked() {
                        ask = Some(s.to_string());
                    }
                }
            });
            for t in &p.chat {
                card(ui, |ui| {
                    ui.label(RichText::new(format!("You: {}", t.q)).strong());
                    match &t.a {
                        None => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new("thinking…").weak());
                            });
                        }
                        Some(Ok(a)) => {
                            if !a.verdict.is_empty() {
                                ui.label(RichText::new(&a.verdict).color(BLUE).strong());
                            }
                            markdown(ui, &a.text);
                        }
                        Some(Err(e)) => {
                            ui.label(RichText::new(e).color(RED));
                        }
                    }
                });
            }
        });
        ui.horizontal(|ui| {
            let ready = self.agent_desk.pick.lock().unwrap().research.is_some();
            let r = ui.add_enabled(ready, egui::TextEdit::singleline(&mut self.agent_desk.input).hint_text("Ask anything about this stock…").desired_width(ui.available_width() - 70.0));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.add_enabled(ready, egui::Button::new("Ask")).clicked() || enter) && !self.agent_desk.input.trim().is_empty() {
                ask = Some(self.agent_desk.input.trim().to_string());
                self.agent_desk.input.clear();
            }
        });
        // Agent signal log (BUY / SELL changes from watching).
        let events: Vec<AgentEvent> = lock(&self.s).agent_events.iter().take(30).cloned().collect();
        if !events.is_empty() {
            egui::CollapsingHeader::new(format!("Agent signal log ({})", events.len())).id_salt("agent_log").show(ui, |ui| {
                for (i, e) in events.iter().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&e.time).weak());
                        if ui.link(RichText::new(&e.symbol).strong()).clicked() {
                            refresh = Some(e.symbol.clone());
                        }
                        badge(ui, e.action.label(), action_color(e.action));
                        ui.label(format!("score {:.0}", e.score));
                        ui.label(RichText::new(&e.note).weak().small());
                    });
                    if let Some(a) = &e.ai {
                        egui::CollapsingHeader::new(format!("AI: {}", a.verdict)).id_salt(format!("agl{i}")).show(ui, |ui| markdown(ui, &a.text));
                    }
                }
            });
        }
        if let Some(t) = watch {
            self.agent_watch(Some(t));
        }
        if let Some(t) = refresh {
            self.agent_pick(ctx, t);
        }
        if let Some(q) = ask {
            self.agent_ask(ctx, q);
        }
        if let Some(t) = open {
            self.analyze(ctx, t);
        }
    }
}
