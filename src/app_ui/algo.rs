//! Algo Trading tab: the strategy library (what each does), backtests over the last one or two
//! years, and the auto-trader that trades a set amount on its own within your limits.

use super::*;
use tvscan::algo::STRATEGIES;
use tvscan::market::{qsym, Market};

impl App {
    pub(super) fn save_algo_pub(&mut self, f: impl FnOnce(&mut tvscan::config::AlgoCfg)) {
        self.save_algo(f)
    }

    fn save_algo(&mut self, f: impl FnOnce(&mut tvscan::config::AlgoCfg)) {
        let mut live = self.cfg.lock().unwrap();
        f(&mut live.algo);
        self.edit.algo = live.algo.clone();
        let _ = live.save_user();
    }

    /// The global kill switch (risk.rs): one press (and a confirm) closes everything the Algo and
    /// the Day Trader opened and stops both until re-armed; also `tvscan kill` / `tvscan rearm`.
    pub(super) fn ui_kill_switch(&mut self, ui: &mut egui::Ui, kill: Option<&tvscan::risk::KillState>) {
        let confirm_id = egui::Id::new("kill_switch_confirm");
        ui.add_space(4.0);
        match kill {
            Some(k) => {
                ui.label(RichText::new(format!("KILL SWITCH ON ({}). Both engines close what they opened and send no new trades.", k.describe())).color(RED).strong());
                if ui.button("Re-arm (lift the kill switch)").on_hover_text("New trades are allowed again once you start each engine yourself.").clicked() {
                    if let Err(e) = tvscan::risk::rearm("you, in the app") {
                        lock(&self.s).errors.push(format!("Could not re-arm: {e:#}"));
                    }
                    self.algo_kick.notify_one();
                }
            }
            None => {
                let asked = ui.data(|d| d.get_temp::<bool>(confirm_id)).unwrap_or(false);
                ui.horizontal_wrapped(|ui| {
                    if !asked {
                        if ui.button(RichText::new("KILL SWITCH: close everything and stop both engines").color(RED).strong()).on_hover_text("Closes every position the Algo and the Day Trader opened and stops both until you re-arm. Survives a restart.").clicked() {
                            ui.data_mut(|d| d.insert_temp(confirm_id, true));
                        }
                    } else {
                        ui.label(RichText::new("Close everything both engines opened and stop them?").color(RED).strong());
                        if ui.button(RichText::new("Yes, kill").color(RED).strong()).clicked() {
                            ui.data_mut(|d| d.insert_temp(confirm_id, false));
                            match tvscan::risk::kill("you, in the app", "") {
                                Ok(_) => {
                                    self.save_algo(|x| x.armed = false);
                                    lock(&self.s).algo_cmd = Some(AlgoCmd::CloseAll);
                                    self.algo_kick.notify_one();
                                }
                                Err(e) => lock(&self.s).errors.push(format!("KILL SWITCH FAILED: {e:#}. Close positions at IBKR yourself.")),
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            ui.data_mut(|d| d.insert_temp(confirm_id, false));
                        }
                    }
                });
            }
        }
    }

    /// The "ASX trading" tick box, shown on the Algo Trading and Day Trader tabs (one setting).
    pub(super) fn ui_asx_toggle(&mut self, ui: &mut egui::Ui) {
        let c = self.cfg();
        let mut on = c.asx_mode;
        ui.horizontal_wrapped(|ui| {
            let r = ui.checkbox(&mut on, RichText::new("ASX trading").strong()).on_hover_text(
                "Ticked: the Day Trader and the algo trade ASX stocks only. Tickers without an exchange (CBA) mean the ASX listing; the Day Trader scans ASX 300 movers on Sydney hours (10:00-16:00, flat by 15:50) with your A$ capital. Unticked: US stocks.",
            );
            if r.changed() {
                let mut live = self.cfg.lock().unwrap();
                live.asx_mode = on;
                self.edit.asx_mode = on;
                let _ = live.save_user();
            }
            if on {
                badge(ui, "ASX · Sydney hours · A$", AMBER);
                ui.label(RichText::new("Day Trader and algo use ASX stocks only.").small().weak());
            } else {
                ui.label(RichText::new("US stocks. Tick to trade the ASX instead.").small().weak());
            }
        });
    }

    fn run_backtest(&mut self, ctx: &egui::Context) {
        let c = self.cfg();
        let syms = algo_symbols(&c);
        if syms.is_empty() {
            lock(&self.s).algo_bt_note = "Add stocks to My stocks, or list stocks for the algo, first.".into();
            return;
        }
        let keys: Vec<String> = STRATEGIES.iter().map(|s| s.key.to_string()).collect();
        let (s, http, ctx2) = (self.s.clone(), self.sc.http().clone(), ctx.clone());
        let (years, capital) = (c.algo.years.clamp(1, 2), c.algo.capital.max(100.0));
        {
            let mut g = lock(&s);
            g.busy.backtest = true;
            g.algo_bt_note = format!("Testing {} strategies on {} stock(s) over {years} year(s)…", keys.len(), syms.len());
        }
        self.spawn(async move {
            let t0 = Instant::now();
            let res = algo::backtest_all(&http, &keys, &syms, years, capital).await;
            let rec = res.iter().filter(|r| r.recommended).count();
            let mut g = lock(&s);
            g.algo_bt_note = format!(
                "Tested on {} over {years} year(s) in {:.1}s. {}",
                syms.join(", "),
                t0.elapsed().as_secs_f64(),
                if rec > 0 {
                    format!("{rec} strateg{} passed validation and {} recommended (★).", if rec == 1 { "y" } else { "ies" }, if rec == 1 { "is" } else { "are" })
                } else {
                    "None passed validation (profitable in both the first two thirds and the last third, profit factor ≥ 1.1, enough trades): no strategy is recommended on these stocks right now.".into()
                }
            );
            g.algo_bt = res;
            g.busy.backtest = false;
            ctx2.request_repaint();
        });
    }

    pub(super) fn ui_algo(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        lock(&self.s).trade_account = self.account.clone();
        let c = self.cfg();
        let a = c.algo.clone();
        let (st, bt, bt_note, bt_busy) = {
            let g = lock(&self.s);
            (g.algo.clone(), g.algo_bt.clone(), g.algo_bt_note.clone(), g.busy.backtest)
        };
        let syms = algo_symbols(&c);
        let day = autotrade::today();
        let halted = st.halted_day == day;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            self.ui_asx_toggle(ui);
            // ── Header ──
            ui.horizontal_wrapped(|ui| {
                
                if a.armed && halted {
                    badge(ui, "STOPPED FOR TODAY", RED);
                } else if a.armed {
                    badge(ui, "RUNNING", GREEN);
                } else {
                    badge(ui, "OFF", NEUTRAL);
                }
                let (mode_txt, mode_col) = match a.mode.as_str() {
                    "live" => ("LIVE money", RED),
                    "paper" => ("Paper account", BLUE),
                    _ => ("Simulated", VIOLET),
                };
                badge(ui, mode_txt, mode_col);
                if !st.status.is_empty() {
                    ui.label(RichText::new(&st.status).weak());
                }
                if !st.last_tick.is_empty() {
                    ui.label(RichText::new(format!("checked {}", st.last_tick)).weak().small());
                }
            });
            if !st.last_check.is_empty() {
                ui.label(RichText::new(&st.last_check).color(BLUE));
            }
            ui.label(
                RichText::new(
                    "Set an amount, pick strategies (or the recommended ones after a backtest) and press Start: the algo checks your stocks every 30 seconds \
                     and opens and closes trades on its own, with a stop on every trade. Start in Simulated mode, then a broker paper account, before real money.",
                )
                .weak(),
            );
            ui.add_space(6.0);
            self.ui_algo_checklist(ui, &c, &st, &bt, &syms);
            ui.add_space(6.0);
            self.ui_algo_running(ui, &a, &st, &syms);
            ui.add_space(6.0);
            self.ui_algo_board(ui, &a, &st);
            ui.add_space(6.0);

            // ── Setup ──
            card(ui, |ui| {
                section(ui, "1 · Money and limits", "How much the algo may use, the account it trades in, and how much it may lose.");
                let mut b = a.clone();
                egui::Grid::new("algo_setup").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                    ui.label("Amount for US stocks").on_hover_text("In US dollars. IBKR buys US stocks in USD: hold USD cash in the account (convert AUD → USD in IBKR yourself), or IBKR lends it on margin and charges interest.");
                    ui.add_enabled(!a.armed, egui::DragValue::new(&mut b.capital).range(100.0..=10_000_000.0).speed(100.0).prefix("US$ "));
                    ui.end_row();
                    ui.label("Amount for ASX stocks").on_hover_text("In Australian dollars. ASX stocks trade in AUD.");
                    if b.capital_aud <= 0.0 {
                        b.capital_aud = b.capital;
                    }
                    ui.add_enabled(!a.armed, egui::DragValue::new(&mut b.capital_aud).range(100.0..=10_000_000.0).speed(100.0).prefix("A$ "));
                    ui.end_row();
                    ui.label("Mode");
                    ui.horizontal(|ui| {
                        ui.add_enabled_ui(!a.armed, |ui| {
                            ui.radio_value(&mut b.mode, "sim".to_string(), "Simulated").on_hover_text("Fills at live prices inside tvscan; no broker, no money");
                            ui.radio_value(&mut b.mode, "paper".to_string(), "Paper account").on_hover_text("Real orders to your broker's paper (practice) account");
                            ui.radio_value(&mut b.mode, "live".to_string(), "Live money").on_hover_text("Real orders with real money");
                        });
                    });
                    ui.end_row();
                    ui.label("Broker");
                    let broker = match (a.mode.as_str(), c.broker.kind.as_str()) {
                        ("sim", _) => "none needed (simulated)".to_string(),
                        (_, "alpaca") => format!("Alpaca ({}) · US stocks only", if c.broker.alpaca_paper { "paper keys" } else { "live keys" }),
                        (_, "ibkr") => format!("Interactive Brokers via IB Gateway · account {}", if self.account.is_empty() { "chosen on the Trade tab" } else { &self.account }),
                        _ => "your broker has no API here: use Alpaca or Interactive Brokers".to_string(),
                    };
                    ui.label(RichText::new(broker).weak());
                    ui.end_row();
                    ui.label("Most positions at once");
                    ui.add_enabled(!a.armed, egui::DragValue::new(&mut b.max_positions).range(1..=20)).on_hover_text("Each position gets the amount ÷ this number");
                    ui.end_row();
                    ui.label("Most to lose on one trade");
                    ui.add_enabled(!a.armed, egui::DragValue::new(&mut b.risk_pct).range(0.1..=5.0).speed(0.1).suffix("% of amount"))
                        .on_hover_text("Position size is cut so a stop-out loses no more than this");
                    ui.end_row();
                    ui.label("Stop for the day after losing");
                    ui.add_enabled(!a.armed, egui::DragValue::new(&mut b.daily_loss_pct).range(0.5..=20.0).speed(0.1).suffix("% of amount"))
                        .on_hover_text("Closes everything and stops trading until tomorrow");
                    ui.end_row();
                    ui.label("Trading hours");
                    ui.checkbox(&mut b.extended_hours, "Also pre-market (4:00–9:30 ET) and after hours (16:15–19:45 ET)").on_hover_text(
                        "US stocks only, daily strategies only. Orders outside regular hours are limit orders, and brokers do not trigger \
                         stop orders then, so tvscan watches those stops itself: keep the app open while it holds such a position.",
                    );
                    ui.end_row();
                });
                for (mk, name) in [(Market::Us, "US stocks"), (Market::Asx, "ASX stocks")] {
                    let (cap, c) = (b.capital_for(mk), mk.currency());
                    ui.label(
                        RichText::new(format!(
                            "{name}: each position up to {c}{:.0}; a stop-out loses at most {c}{:.0}; trading stops for the day after a {c}{:.0} loss.",
                            cap / b.max_positions.max(1) as f64,
                            cap * b.risk_pct / 100.0,
                            cap * b.daily_loss_pct / 100.0
                        ))
                        .weak(),
                    );
                }
                ui.label(RichText::new("Most positions at once counts US and ASX positions together.").weak().small());
                if b.mode == "live" {
                    if a.allow_live {
                        ui.label(RichText::new("Live trading is switched on: orders use real money.").color(RED).strong());
                        if ui.button("Switch live trading off").clicked() {
                            b.allow_live = false;
                        }
                    } else {
                        ui.label(
                            RichText::new("Live mode sends real orders with real money and can lose it. Backtests are no guarantee. Type LIVE to switch it on.")
                                .color(RED),
                        );
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut self.live_word).desired_width(80.0).hint_text("LIVE"));
                            if ui.add_enabled(self.live_word.trim() == "LIVE", egui::Button::new("Switch on live trading")).clicked() {
                                b.allow_live = true;
                                self.live_word.clear();
                            }
                        });
                    }
                }
                if b.capital != a.capital
                    || b.capital_aud != a.capital_for(Market::Asx)
                    || b.mode != a.mode
                    || b.max_positions != a.max_positions
                    || b.risk_pct != a.risk_pct
                    || b.daily_loss_pct != a.daily_loss_pct
                    || b.allow_live != a.allow_live
                    || b.extended_hours != a.extended_hours
                {
                    self.save_algo(|x| {
                        x.capital = b.capital;
                        x.capital_aud = b.capital_aud;
                        x.mode = b.mode.clone();
                        x.max_positions = b.max_positions;
                        x.risk_pct = b.risk_pct;
                        x.daily_loss_pct = b.daily_loss_pct;
                        x.allow_live = b.allow_live;
                        x.extended_hours = b.extended_hours;
                    });
                    self.algo_kick.notify_one();
                }

                // Stocks.
                ui.add_space(6.0);
                section(ui, "2 · Stocks", "Which stocks it watches: your own list, or My stocks.");
                ui.horizontal_wrapped(|ui| {
                    let own = !a.symbols.is_empty();
                    ui.label(if own { "Trading this list:" } else { "Trading My stocks:" });
                    for t in &syms {
                        chip(ui, &qsym(t), if Market::of(t) == Market::Asx { AMBER } else { BLUE });
                    }
                    if syms.is_empty() {
                        ui.label(RichText::new("none yet").weak());
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_enabled(
                        !a.armed,
                        egui::TextEdit::singleline(&mut self.algo_syms_input).desired_width(320.0).hint_text("own list, e.g. AAPL, MSFT, ASX:BHP (empty = My stocks)"),
                    );
                    if ui.add_enabled(!a.armed, egui::Button::new("Use this list")).clicked() {
                        let v = split_entries(&self.algo_syms_input);
                        self.save_algo(|x| x.symbols = v);
                    }
                    if !a.symbols.is_empty() && ui.add_enabled(!a.armed, egui::Button::new("Use My stocks")).clicked() {
                        self.save_algo(|x| x.symbols.clear());
                        self.algo_syms_input.clear();
                    }
                });
            });
            ui.add_space(8.0);

            // ── Strategy library ──
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("3 · Strategies").strong().size(16.5)).on_hover_text("The trading rules the algo follows; ★ marks the ones the backtest recommends");
                    let rec: Vec<String> = bt.iter().filter(|r| r.recommended).map(|r| r.key.clone()).collect();
                    if ui
                        .add_enabled(!a.armed && !rec.is_empty(), egui::Button::new("★ Use recommended"))
                        .on_hover_text("The strategies that passed validation in the latest backtest on these stocks")
                        .on_disabled_hover_text(if bt.is_empty() { "Run a backtest first (section 4)" } else { "No strategy passed validation on these stocks" })
                        .clicked()
                    {
                        self.save_algo(|x| x.strategies = rec.clone());
                    }
                    if ui.add_enabled(!a.armed && !a.strategies.is_empty(), egui::Button::new("Clear")).clicked() {
                        self.save_algo(|x| x.strategies.clear());
                    }
                    ui.label(RichText::new(format!("{} selected", a.strategies.len())).weak());
                });
                ui.label(RichText::new("Tick one or more. When several fire on the same stock, the first one takes it (one position per stock).").weak());
                for s in STRATEGIES {
                    let res = bt.iter().find(|r| r.key == s.key);
                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        let mut on = a.strategies.iter().any(|k| k == s.key);
                        if ui.add_enabled(!a.armed, egui::Checkbox::new(&mut on, RichText::new(s.name).strong())).changed() {
                            let key = s.key.to_string();
                            self.save_algo(|x| {
                                x.strategies.retain(|k| k != &key);
                                if on {
                                    x.strategies.push(key);
                                }
                            });
                        }
                        chip(ui, s.style, VIOLET);
                        chip(ui, s.tf.short(), if s.tf == algo::Tf::Hourly { AMBER } else { BLUE });
                        if let Some(r) = res {
                            if r.recommended {
                                badge(ui, "★ recommended", GREEN);
                            } else if r.validated {
                                chip(ui, "✓ validated", GREEN);
                            }
                            ui.label(
                                RichText::new(format!("{:+.1}% · {} trades · {:.0}% won · PF {:.2}", r.total_ret_pct, r.trades, r.win_rate * 100.0, r.profit_factor))
                                    .color(if r.total_ret_pct >= 0.0 { GREEN } else { RED }),
                            );
                        }
                    });
                    egui::CollapsingHeader::new(RichText::new("What it does").small()).id_salt(("strat_what", s.key)).default_open(false).show(ui, |ui| {
                        ui.label(s.what);
                        ui.label(RichText::new(format!("Rules: {}", s.rules)).weak());
                        ui.label(RichText::new(format!("Works best: {}", s.best_in)).weak());
                        ui.label(RichText::new(s.tf.label()).weak().small());
                    });
                }
            });
            ui.add_space(8.0);

            // ── Backtest ──
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    section(ui, "4 · Backtest on past data", "Test the strategies on past prices before trusting them with money.");
                    let mut y = a.years.clamp(1, 2);
                    ui.radio_value(&mut y, 1, "last 1 year");
                    ui.radio_value(&mut y, 2, "last 2 years");
                    if y != a.years {
                        self.save_algo(|x| x.years = y);
                    }
                    if ui.add_enabled(!bt_busy, egui::Button::new(RichText::new("Backtest all strategies").strong())).clicked() {
                        self.run_backtest(ctx);
                    }
                    if bt_busy {
                        ui.spinner();
                    }
                });
                ui.label(
                    RichText::new(
                        "Every strategy is replayed on these stocks with the amount split evenly, after costs (spread, slippage and brokerage). \
                         Validated = profitable in the first two thirds of the period AND in the last third (data the result could not have been tuned on), \
                         profit factor at least 1.1 and enough trades. Past results do not guarantee future ones.",
                    )
                    .weak(),
                );
                if !bt_note.is_empty() {
                    ui.label(RichText::new(&bt_note).color(if bt.iter().any(|r| r.recommended) { GREEN } else { AMBER }));
                }
                if !bt.is_empty() {
                    let mut pick: Option<String> = None;
                    egui::Grid::new("algo_bt").striped(true).spacing([12.0, 4.0]).show(ui, |ui| {
                        for h in ["Strategy", "Return", "Buy & hold", "Per year", "Trades", "Won", "Profit factor", "Max drawdown", "Sharpe", "First 2/3", "Last 1/3", ""] {
                            ui.label(RichText::new(h).strong());
                        }
                        ui.end_row();
                        for r in &bt {
                            let name = format!("{}{}", if r.recommended { "★ " } else if r.validated { "✓ " } else { "" }, r.name);
                            if ui.selectable_label(self.algo_chart.as_deref() == Some(r.key.as_str()), name).on_hover_text(r.verdict()).clicked() {
                                pick = Some(r.key.clone());
                            }
                            let pc = |v: f64| RichText::new(format!("{v:+.1}%")).color(if v >= 0.0 { GREEN } else { RED });
                            ui.label(pc(r.total_ret_pct));
                            ui.label(format!("{:+.1}%", r.buy_hold_pct));
                            ui.label(pc(r.cagr_pct));
                            ui.label(format!("{} ({}L/{}S)", r.trades, r.long_trades, r.short_trades));
                            ui.label(format!("{:.0}%", r.win_rate * 100.0));
                            ui.label(format!("{:.2}", r.profit_factor));
                            ui.label(RichText::new(format!("-{:.1}%", r.max_dd_pct)).color(RED));
                            ui.label(format!("{:.2}", r.sharpe));
                            ui.label(pc(r.first_part_pct));
                            ui.label(pc(r.last_part_pct));
                            ui.label(if r.validated { RichText::new("validated").color(GREEN) } else { RichText::new("not validated").weak() });
                            ui.end_row();
                        }
                    });
                    if let Some(k) = pick {
                        self.algo_chart = if self.algo_chart.as_deref() == Some(k.as_str()) { None } else { Some(k) };
                    }
                    let show = self.algo_chart.clone().or_else(|| bt.first().map(|r| r.key.clone()));
                    if let Some(r) = show.and_then(|k| bt.iter().find(|r| r.key == k)) {
                        ui.add_space(4.0);
                        ui.label(RichText::new(format!("{} · {} to {}", r.name, r.start, r.end)).strong());
                        ui.label(r.verdict());
                        if r.equity.len() > 2 {
                            let cap = a.capital.max(100.0);
                            let t0 = r.equity[0].0 as f64;
                            let pts: PlotPoints = r.equity.iter().map(|(t, v)| [(*t as f64 - t0) / 86_400.0, *v]).collect();
                            let col = if r.total_ret_pct >= 0.0 { GREEN } else { RED };
                            Plot::new(("algo_eq", &r.key)).height(170.0).allow_scroll(false).x_axis_label("days").y_axis_label("equity").show(ui, |p| {
                                p.hline(HLine::new(cap).color(NEUTRAL.gamma_multiply(0.6)));
                                p.line(Line::new(pts).color(col).width(1.8_f32).name("Equity"));
                            });
                        }
                        egui::CollapsingHeader::new("Per stock and latest trades").id_salt(("algo_bt_more", &r.key)).default_open(false).show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                for (sym, ret, n) in &r.per_symbol {
                                    chip(ui, &format!("{sym} {ret:+.1}% ({n})"), if *ret >= 0.0 { GREEN } else { RED });
                                }
                            });
                            for t in r.last_trades.iter().take(15) {
                                let d = |x: i64| chrono::DateTime::from_timestamp(x, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
                                ui.label(
                                    RichText::new(format!(
                                        "{} {} {} {} → {} {}  {:+.2}%  ({})",
                                        d(t.entry_t),
                                        t.symbol,
                                        if t.long { "LONG" } else { "SHORT" },
                                        quant::fmt_px(t.entry),
                                        d(t.exit_t),
                                        quant::fmt_px(t.exit),
                                        t.ret_pct,
                                        t.reason
                                    ))
                                    .monospace()
                                    .small()
                                    .color(if t.ret_pct >= 0.0 { GREEN } else { RED }),
                                );
                            }
                            for e in &r.errors {
                                ui.label(RichText::new(e).color(AMBER).small());
                            }
                        });
                    }
                }
            });
            ui.add_space(8.0);

            self.ui_algo_picker(ui, &a, &bt, &syms);
            ui.add_space(8.0);

            // ── Start / stop ──
            card(ui, |ui| {
                section(ui, "5 · Run it", "Start or stop the auto-trader. It trades only while this is on.");
                let kill = tvscan::risk::killed();
                let problem = if kill.is_some() {
                    Some("The kill switch is on: re-arm it below first.")
                } else if a.strategies.is_empty() {
                    Some("Pick at least one strategy (section 3).")
                } else if syms.is_empty() {
                    Some("No stocks to trade (section 2).")
                } else if a.mode == "live" && !a.allow_live {
                    Some("Switch on live trading first (section 1), or use Simulated / Paper.")
                } else {
                    None
                };
                ui.horizontal_wrapped(|ui| {
                    if a.armed {
                        if ui.button(RichText::new("■ Stop the algo").strong()).on_hover_text("Stops new trades. Open positions keep their stops (at the broker) until you close them.").clicked() {
                            self.save_algo(|x| x.armed = false);
                            self.algo_kick.notify_one();
                        }
                    } else {
                        let txt = match a.mode.as_str() {
                            "live" => "▶ Start trading with real money",
                            "paper" => "▶ Start on the paper account",
                            _ => "▶ Start (simulated)",
                        };
                        if ui.add_enabled(problem.is_none(), egui::Button::new(RichText::new(txt).strong())).clicked() {
                            self.save_algo(|x| x.armed = true);
                            self.algo_kick.notify_one();
                        }
                        if let Some(p) = problem {
                            ui.label(RichText::new(p).color(AMBER));
                        }
                    }
                    if ui.add_enabled(!st.positions.is_empty(), egui::Button::new("Close all algo positions")).clicked() {
                        lock(&self.s).algo_cmd = Some(AlgoCmd::CloseAll);
                        self.algo_kick.notify_one();
                    }
                });
                self.ui_kill_switch(ui, kill.as_ref());
                let names: Vec<&str> = a.strategies.iter().filter_map(|k| algo::info(k).map(|s| s.name)).collect();
                if !names.is_empty() {
                    ui.label(RichText::new(format!("Strategies: {}", names.join(", "))).weak());
                }
                ui.label(
                    RichText::new(
                        "The algo only trades while tvscan is open and the computer is awake. It never touches stocks you already hold at the broker, \
                         and only closes positions it opened. Swing positions keep their broker stop if tvscan is closed; intraday ones are closed 10 minutes before the close.",
                    )
                    .weak()
                    .small(),
                );
            });
            ui.add_space(8.0);

            // ── Positions and results ──
            card(ui, |ui| {
                let (today_us, today_asx) = (st.today_in(&day, Market::Us), st.today_in(&day, Market::Asx));
                let wins = st.trades.iter().filter(|t| t.pnl > 0.0).count();
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Positions and results").strong().size(16.5)).on_hover_text("Trades the algo has open and closed, and its profit or loss");
                    let pc = |v: f64| if v >= 0.0 { GREEN } else { RED };
                    if today_us != 0.0 || today_asx == 0.0 {
                        chip(ui, &format!("Today US {:+.2} USD", today_us), pc(today_us));
                    }
                    if today_asx != 0.0 {
                        chip(ui, &format!("Today ASX {:+.2} AUD", today_asx), pc(today_asx));
                    }
                    chip(ui, &format!("Open {:+.2}", st.unrealised()), pc(st.unrealised()));
                    chip(ui, &format!("All closed trades {:+.2}", st.total_realised()), pc(st.total_realised()));
                    if !st.trades.is_empty() {
                        chip(ui, &format!("{} trades · {:.0}% won", st.trades.len(), wins as f64 / st.trades.len() as f64 * 100.0), NEUTRAL);
                    }
                });
                if st.positions.is_empty() {
                    ui.label(RichText::new("No open positions.").weak());
                } else {
                    let mut close: Option<String> = None;
                    egui::Grid::new("algo_pos").striped(true).spacing([12.0, 4.0]).show(ui, |ui| {
                        for h in ["Stock", "Side", "Shares", "Entry", "Now", "Stop", "Target", "P&L", "Strategy", "Where", ""] {
                            ui.label(RichText::new(h).strong());
                        }
                        ui.end_row();
                        for p in &st.positions {
                            ui.label(RichText::new(&p.symbol).strong());
                            ui.label(RichText::new(if p.long { "LONG" } else { "SHORT" }).color(if p.long { GREEN } else { RED }));
                            ui.label(format!("{}", p.qty));
                            ui.label(quant::fmt_px(p.entry));
                            ui.label(quant::fmt_px(p.last));
                            ui.label(RichText::new(quant::fmt_px(p.stop)).color(RED));
                            ui.label(RichText::new(p.target.map(quant::fmt_px).unwrap_or("signal".into())).color(GREEN));
                            ui.label(RichText::new(format!("{:+.2}", p.pnl())).color(if p.pnl() >= 0.0 { GREEN } else { RED }));
                            ui.label(algo::info(&p.strategy).map(|s| s.name).unwrap_or(&p.strategy));
                            ui.label(RichText::new(&p.venue).weak());
                            if ui.small_button("Close").clicked() {
                                close = Some(p.symbol.clone());
                            }
                            ui.end_row();
                        }
                    });
                    if let Some(sym) = close {
                        lock(&self.s).algo_cmd = Some(AlgoCmd::Close(sym));
                        self.algo_kick.notify_one();
                    }
                }
                egui::CollapsingHeader::new(format!("Closed trades ({})", st.trades.len())).default_open(false).show(ui, |ui| {
                    for t in st.trades.iter().rev().take(60) {
                        let d = Market::of(&t.symbol).at(t.closed).format("%m-%d %H:%M").to_string();
                        ui.label(
                            RichText::new(format!(
                                "{d} {} {} {} {} → {}  {:+.2} ({:+.2}%)  {} · {}",
                                t.symbol,
                                if t.long { "LONG" } else { "SHORT" },
                                t.qty,
                                quant::fmt_px(t.entry),
                                quant::fmt_px(t.exit),
                                t.pnl,
                                t.pnl_pct,
                                algo::info(&t.strategy).map(|s| s.name).unwrap_or(&t.strategy),
                                t.reason
                            ))
                            .monospace()
                            .small()
                            .color(if t.pnl >= 0.0 { GREEN } else { RED }),
                        );
                    }
                });
                egui::CollapsingHeader::new("Activity log").default_open(false).show(ui, |ui| {
                    for l in st.log.iter().take(120) {
                        ui.label(RichText::new(format!("{}  {}", l.time, l.msg)).monospace().small());
                    }
                });
            });
        });
    }
}

impl App {
    /// "Live: what the algo is doing": market phase, next session, and every stock × strategy.
    fn ui_algo_board(&mut self, ui: &mut egui::Ui, a: &tvscan::config::AlgoCfg, st: &AlgoState) {
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Live: what the algo is doing").strong().size(16.5)).on_hover_text("Every stock and strategy the algo watches, what it sees now and what would make it trade");
                if !st.board_time.is_empty() {
                    ui.label(RichText::new(format!("updated {}", st.board_time)).weak().small());
                }
                if !a.armed {
                    badge(ui, "PREVIEW (stopped)", NEUTRAL);
                }
            });
            ui.horizontal_wrapped(|ui| {
                if !st.phase.is_empty() {
                    ui.label(RichText::new(format!("Market: {}", st.phase)).strong());
                }
                if !st.next.is_empty() {
                    ui.label(RichText::new(&st.next).color(AMBER));
                }
                ui.label(
                    RichText::new(if a.extended_hours { "Pre-market and after hours: ON" } else { "Pre-market and after hours: off (switch on in section 1)" })
                        .weak()
                        .small(),
                );
            });
            egui::CollapsingHeader::new("How and when it trades").id_salt("algo_how").show(ui, |ui| {
                for line in [
                    "Every 30 seconds it reads live prices, checks the stops and targets of open positions, then runs each strategy on each stock.",
                    "Daily strategies (EMA trend, Turtle breakout, RSI(2), Bollinger, MACD, Supertrend, IBS, Double Seven, Turn of the month) look at the last completed daily close. A signal from today's close is acted on once: after hours from 16:15 ET (when extended hours are on), otherwise from 9:35 ET the next morning, or in the pre-market from 4:00 ET.",
                    "Hourly strategies (opening-range breakout, gap and go) look at the latest completed hourly bar and trade only in the regular session, flat 10 minutes before the close.",
                    "Each signal gives a buy or short with a stop (and sometimes a target). The size is the smaller of amount ÷ most positions and the share count that loses at most your per-trade limit at the stop.",
                    "Regular hours: a bracket order (entry, stop, target) goes to the broker. Pre-market and after hours: a limit order only, and tvscan watches the stop and target itself.",
                    "It skips stocks you already hold, holds one position per stock, and stops for the day after the daily loss limit.",
                    "Most days most stocks have no signal: these strategies fire a few times a month per stock. The board below shows how close each one is.",
                ] {
                    ui.label(RichText::new(format!("• {line}")).small());
                }
            });
            ui.add_space(4.0);
            if st.board.is_empty() {
                ui.label(RichText::new("Loading prices and indicators for your stocks…").weak());
                return;
            }
            let n_sig = st.board.iter().filter(|r| r.state.ends_with("SIGNAL")).count();
            let n_in = st.board.iter().filter(|r| r.state.starts_with("IN ")).count();
            ui.label(RichText::new(format!("{} stock/strategy pairs · {n_sig} with a signal · {n_in} open position(s)", st.board.len())).weak());
            if n_sig > 0 {
                // Spell out each signal: which stock, which strategy, and what the algo does with it.
                ui.label(RichText::new("Signals now").strong().color(GREEN));
                for r in st.board.iter().filter(|r| r.state.ends_with("SIGNAL")) {
                    let side_col = match r.side.as_str() {
                        "Long" => GREEN,
                        "Short" => RED,
                        _ => NEUTRAL,
                    };
                    let fp = |v: f64| if v > 0.0 { tvscan::quant::fmt_px(v) } else { "—".into() };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&r.symbol).strong());
                        ui.label(RichText::new("·").weak());
                        ui.label(RichText::new(&r.strategy));
                        ui.label(RichText::new("·").weak());
                        ui.label(RichText::new(if r.call.is_empty() { r.state.as_str() } else { r.call.as_str() }).color(side_col).strong());
                        if !r.side.is_empty() {
                            ui.label(RichText::new(&r.side).color(side_col));
                        }
                        if r.entry > 0.0 {
                            ui.label(RichText::new(format!(
                                "entry {}{} · stop {} · target {}",
                                if r.approx { "~" } else { "" },
                                fp(r.entry),
                                fp(r.stop),
                                if r.target > 0.0 { fp(r.target) } else { "exit rule".into() }
                            )).small());
                        }
                    });
                    let why = if !r.next.is_empty() { r.next.as_str() } else { r.detail.as_str() };
                    if !why.is_empty() {
                        ui.label(RichText::new(format!("   {why}")).small().color(if r.too_small.is_empty() { BLUE } else { AMBER }));
                    }
                }
                ui.add_space(4.0);
            }
            let n_small = st.board.iter().filter(|r| !r.too_small.is_empty()).count();
            if n_small > 0 {
                let sig_small = st.board.iter().filter(|r| !r.too_small.is_empty() && r.state.ends_with("SIGNAL")).count();
                ui.label(
                    RichText::new(format!(
                        "⚠ {n_small} of {} pairs can't trade with your settings ({}, {} positions at most, {}% risk per trade){}: one share costs more than a position's slice, or the stop is further away than the risk limit allows. Raise the capital, lower the most positions, or pick cheaper stocks or tighter-stop strategies. Hover the ⚠ on a row for its numbers.",
                        st.board.len(),
                        format!("US${} / A${} capital", tvscan::quant::fmt_px(a.capital), tvscan::quant::fmt_px(a.capital_for(Market::Asx))),
                        a.max_positions.max(1),
                        a.risk_pct,
                        if sig_small > 0 { format!(", including {sig_small} with a signal now") } else { String::new() }
                    ))
                    .color(AMBER),
                );
            }
            egui::ScrollArea::both().id_salt("algo_board").max_height(360.0).show(ui, |ui| {
                egui::Grid::new("algo_board_grid").striped(true).num_columns(10).spacing([12.0, 4.0]).show(ui, |ui| {
                    for (h, tip) in [
                        ("Stock", ""),
                        ("Strategy", ""),
                        ("Price", "Live price: the pre-market or after-hours price in those hours."),
                        ("Call", "STRONG BUY / STRONG SELL: the strategy has a signal and TradingView's technical rating agrees. BUY / SELL: a signal against the rating. WAIT: no signal yet. HOLD: already in the trade."),
                        ("Can go", "Which side this strategy can take next on this stock (it depends on the trend: RSI(2) and Bollinger only buy above the 200-day average and only short below it)."),
                        ("Entry", "Signal or open position: the entry price. Otherwise the price that would trigger the next trade. ~ means about here: the trigger is an indicator, not a price."),
                        ("Stop", "Where the trade is cut for a loss."),
                        ("Target / exit", "The profit target when the strategy has one, otherwise how it gets out. Hover for the rule."),
                        ("Rating", "TradingView's technical rating for the stock (Strong Buy … Strong Sell). Hover for the analysts' consensus."),
                        ("What it sees · what happens next", ""),
                    ] {
                        let l = ui.label(RichText::new(h).strong().small());
                        if !tip.is_empty() {
                            l.on_hover_text(tip);
                        }
                    }
                    ui.end_row();
                    let fp = |v: f64| if v > 0.0 { tvscan::quant::fmt_px(v) } else { "—".into() };
                    let tone_col = |t: i8| match t {
                        1 => GREEN,
                        -1 => RED,
                        _ => NEUTRAL,
                    };
                    // Signals first, then open positions, then the rest (stable order within each group).
                    let mut rows: Vec<&autotrade::BoardRow> = st.board.iter().collect();
                    rows.sort_by_key(|r| if r.state.ends_with("SIGNAL") { 0 } else if r.state.starts_with("IN ") { 1 } else { 2 });
                    for r in rows {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&r.symbol).strong());
                            if !r.too_small.is_empty() {
                                ui.label(RichText::new("⚠").color(AMBER)).on_hover_text(&r.too_small);
                            }
                        });
                        ui.label(RichText::new(&r.strategy).small());
                        ui.label(fp(r.price)).on_hover_text(&r.phase);
                        let col = tone_col(r.tone);
                        let call_col = match r.call.as_str() {
                            "STRONG BUY" | "BUY" | "HOLD LONG" => GREEN,
                            "STRONG SELL" | "SELL" | "HOLD SHORT" => RED,
                            _ => NEUTRAL,
                        };
                        let call = if r.call.is_empty() { "—" } else { r.call.as_str() };
                        let mut txt = RichText::new(call).color(call_col).small();
                        if r.call.starts_with("STRONG") || r.call.starts_with("HOLD") || r.call == "BUY" || r.call == "SELL" {
                            txt = txt.strong();
                        }
                        ui.label(txt);
                        let side_col = match r.side.as_str() {
                            "Long" => GREEN,
                            "Short" => RED,
                            _ => NEUTRAL,
                        };
                        ui.label(RichText::new(if r.side.is_empty() { "—" } else { r.side.as_str() }).color(side_col).small());
                        ui.label(RichText::new(if r.entry > 0.0 && r.approx { format!("~{}", fp(r.entry)) } else { fp(r.entry) }).small());
                        let risk = if r.entry > 0.0 && r.stop > 0.0 { (r.entry - r.stop).abs() / r.entry * 100.0 } else { 0.0 };
                        let sl = ui.label(RichText::new(fp(r.stop)).color(RED).small());
                        if risk > 0.0 {
                            sl.on_hover_text(format!("{risk:.1}% from the entry"));
                        }
                        let tl = if r.target > 0.0 {
                            ui.label(RichText::new(fp(r.target)).color(GREEN).small())
                        } else if r.exit.is_empty() {
                            ui.label(RichText::new("—").small())
                        } else {
                            ui.label(RichText::new("exit rule").weak().small())
                        };
                        let mut tip = r.exit.clone();
                        if r.target > 0.0 && r.entry > 0.0 && r.stop > 0.0 && (r.entry - r.stop).abs() > 0.0 {
                            tip = format!("reward : risk {:.1} : 1. {tip}", (r.target - r.entry).abs() / (r.entry - r.stop).abs());
                        }
                        if !tip.is_empty() {
                            tl.on_hover_text(tip);
                        }
                        let rl = ui.label(RichText::new(if r.rating.is_empty() { "—" } else { r.rating.as_str() }).color(tone_col(r.rating_tone)).small());
                        if !r.analysts.is_empty() {
                            rl.on_hover_text(&r.analysts);
                        }
                        ui.vertical(|ui| {
                            ui.set_max_width(520.0);
                            ui.label(RichText::new(&r.state).color(col).strong().small());
                            ui.label(RichText::new(&r.detail).small());
                            if !r.next.is_empty() {
                                ui.label(RichText::new(&r.next).small().color(if r.tone != 0 { col } else { BLUE }));
                            }
                            if !r.too_small.is_empty() && !r.state.ends_with("SIGNAL") {
                                ui.label(RichText::new(format!("⚠ {}", r.too_small)).small().color(AMBER));
                            }
                        });
                        ui.end_row();
                    }
                });
            });
        });
    }
}
