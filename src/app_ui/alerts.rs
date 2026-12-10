//! Alerts tab: ask about any stock (LONG / SHORT / NO TRADE with the evidence), and every trade
//! alert from the Quant Lab, chart breakouts, the agent pool and the auto-trader.

use super::*;
use tvscan::alerts::Evidence;
use tvscan::market::tv_ticker;

fn side_color(long: bool) -> Color32 {
    if long { GREEN } else { RED }
}

fn tone_mark(ui: &mut egui::Ui, e: &Evidence) {
    let (m, c) = match e.tone {
        1 => ("▲", GREEN),
        -1 => ("▼", RED),
        _ => ("•", NEUTRAL),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(m).color(c));
        ui.label(RichText::new(&e.kind).strong().size(12.0));
        ui.label(&e.text);
    });
}

/// Entry / stop / target / R:R / confidence in one row of big numbers.
fn levels_row(ui: &mut egui::Ui, a: &Alert) {
    ui.horizontal_wrapped(|ui| {
        let cell = |ui: &mut egui::Ui, label: &str, val: String, col: Color32| {
            ui.vertical(|ui| {
                ui.label(RichText::new(label).weak().size(11.0));
                ui.label(RichText::new(val).strong().size(17.0).color(col));
            });
            ui.add_space(14.0);
        };
        let cur = a.market().currency();
        cell(ui, "ENTRY", format!("{cur}{}", quant::fmt_px(a.entry)), BLUE);
        cell(ui, "STOP", format!("{cur}{}", quant::fmt_px(a.stop)), RED);
        cell(ui, "TARGET", format!("{cur}{}", quant::fmt_px(a.target)), GREEN);
        cell(ui, "REWARD : RISK", format!("{:.1} : 1", a.rr()), VIOLET);
        cell(ui, "CONFIDENCE", format!("{}%", a.confidence), if a.confidence >= 65 { GREEN } else if a.confidence >= 50 { AMBER } else { NEUTRAL });
    });
}

enum AlertAct {
    Ticket(Alert),
    Analyze(String),
    Dismiss(String),
}

impl App {
    fn ask_idea(&mut self, ctx: &egui::Context, symbol: String) {
        let symbol = symbol.trim().to_string();
        if symbol.is_empty() {
            return;
        }
        let (s, sc, cfg, ctx2) = (self.s.clone(), self.sc.clone(), self.cfg.clone(), ctx.clone());
        {
            let mut g = lock(&s);
            g.busy.idea = true;
            g.idea_err = None;
            g.idea_ai = None;
        }
        self.spawn(async move {
            let c = cfg.lock().unwrap().clone();
            let r = alerts::idea(&sc, &c.news_sources, &symbol).await;
            let alert = match r {
                Ok(i) => {
                    let a = i.alert.clone();
                    let mut g = lock(&s);
                    g.idea = Some(Arc::new(i));
                    a
                }
                Err(e) => {
                    lock(&s).idea_err = Some(format!("{e:#}"));
                    None
                }
            };
            if let Some(a) = alert {
                push_alerts(&s, &c, vec![a]);
            } else if c.alerts.notify {
                if let Some(i) = lock(&s).idea.clone() {
                    notify(&format!("{} · trade idea", i.symbol), &format!("NO TRADE: {}", i.summary));
                }
            }
            lock(&s).busy.idea = false;
            ctx2.request_repaint();
        });
    }

    fn ask_idea_claude(&mut self, ctx: &egui::Context, i: Arc<Idea>) {
        let (s, http, opts, ctx2) = (self.s.clone(), self.sc.http().clone(), self.ai_opts(), ctx.clone());
        lock(&s).busy.ai = true;
        self.spawn(async move {
            let mut context = i.research.context();
            context["tvscan_trade_idea"] = serde_json::json!({
                "verdict": i.verdict,
                "summary": i.summary,
                "levels": i.alert.as_ref().map(|a| serde_json::json!({"side": a.side(), "entry": a.entry, "stop": a.stop, "target": a.target, "exit": a.exit, "track_record": a.track_record})),
                "evidence": i.evidence.iter().map(|e| format!("[{}] {}", e.kind, e.text)).collect::<Vec<_>>(),
                "strategy_tests_2y": i.backtests.iter().map(|b| serde_json::json!({"strategy": b.name, "return_pct": b.total_ret_pct, "trades": b.trades, "win_rate": b.win_rate, "profit_factor": b.profit_factor, "validated": b.validated})).collect::<Vec<_>>(),
            });
            let q = format!(
                "tvscan's trade-idea engine says {} on {} ({}). Check the evidence and give a second opinion: agree or disagree, the single biggest risk, and whether the entry, stop and target make sense.",
                i.verdict, i.symbol, i.summary
            );
            let r = ai::analyze(&http, &opts, None, &context, &q).await.map_err(|e| format!("{e:#}"));
            let mut g = lock(&s);
            g.idea_ai = Some(r);
            g.busy.ai = false;
            ctx2.request_repaint();
        });
    }

    pub(super) fn ui_alerts(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let c = self.cfg();
        let (busy, idea, idea_err, idea_ai, ai_busy, list) = {
            let g = lock(&self.s);
            (g.busy.idea, g.idea.clone(), g.idea_err.clone(), g.idea_ai.clone(), g.busy.ai, g.alerts.alerts.clone())
        };
        let mut act: Option<AlertAct> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                
                let n_new = list.iter().filter(|a| !a.seen).count();
                if n_new > 0 {
                    badge(ui, &format!("{n_new} new"), AMBER);
                }
                ui.label(
                    RichText::new(if c.alerts.notify { "Alerts also pop up in the notification area." } else { "Notifications are off (Alert settings below)." })
                        .weak(),
                );
            });
            ui.label(
                RichText::new(
                    "Each alert says LONG or SHORT, where to get in, where the stop and target are, how to get out, and why: the chart, \
                     strategy tests on the stock's own history, the Quant Lab's intraday study, news, earnings, analysts and volume. \
                     Alerts are research, not advice: nothing is ordered unless you place it (or switch on the Algo Trading tab).",
                )
                .weak(),
            );
            ui.add_space(6.0);

            // ── Ask about a stock ──
            card(ui, |ui| {
                ui.label(RichText::new("Ask about a stock: should I trade it long or short?").strong().size(16.5));
                ui.horizontal(|ui| {
                    let resp = ui.add(egui::TextEdit::singleline(&mut self.idea_input).desired_width(260.0).hint_text("🔍 ticker or company (NVDA, Tesla, ASX:BHP)"));
                    let typed = self.idea_input.clone();
                    let picked = self.suggestions(ui, ctx, "idea", &typed, &resp);
                    let enter = picked.is_none() && resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if let Some(h) = picked {
                        self.idea_input = h.ticker.clone();
                        self.ask_idea(ctx, h.ticker);
                    }
                    if ui.add_enabled(!busy, egui::Button::new(RichText::new("Get trade idea").strong())).clicked() || (enter && !busy) {
                        let t = self.idea_input.clone();
                        self.ask_idea(ctx, t);
                    }
                    if busy {
                        ui.spinner();
                        ui.label(RichText::new("chart, 2 years of strategy tests, 60 days of intraday bars, news, earnings, analysts…").weak());
                    }
                });
                if let Some(e) = &idea_err {
                    ui.label(RichText::new(e).color(RED));
                }
                let Some(i) = idea.clone() else { return };
                ui.add_space(6.0);
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    let col = match i.verdict.as_str() {
                        "LONG" => GREEN,
                        "SHORT" => RED,
                        _ => NEUTRAL,
                    };
                    badge(ui, &i.verdict, col);
                    ui.label(RichText::new(format!("{} {}", i.symbol, i.company)).strong().size(17.0));
                    ui.label(RichText::new(format!("{}{}", tvscan::market::Market::of(&i.symbol).currency(), quant::fmt_px(i.price))).size(16.0));
                    if i.confidence > 0 {
                        chip(ui, &format!("{}% confidence", i.confidence), col);
                    }
                });
                ui.label(RichText::new(&i.summary).size(14.0));
                if let Some(a) = &i.alert {
                    ui.add_space(4.0);
                    ui.label(RichText::new(&a.action).strong().color(side_color(a.long)));
                    levels_row(ui, a);
                    ui.label(format!("Exit: {}", a.exit));
                    if !a.track_record.is_empty() {
                        ui.label(RichText::new(format!("Track record: {}", a.track_record)).color(VIOLET));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Open order ticket").on_hover_text("Fill in the Trade tab with these levels; you review and place it").clicked() {
                            act = Some(AlertAct::Ticket(a.clone()));
                        }
                        if ui.button("Chart & analysis").clicked() {
                            act = Some(AlertAct::Analyze(tv_ticker(&i.symbol)));
                        }
                    });
                } else if ui.button("Chart & analysis").clicked() {
                    act = Some(AlertAct::Analyze(tv_ticker(&i.symbol)));
                }
                ui.add_space(4.0);
                ui.label(RichText::new("Why: the evidence").strong());
                let mut kinds: Vec<&str> = vec![];
                for e in &i.evidence {
                    if !kinds.contains(&e.kind.as_str()) {
                        kinds.push(&e.kind);
                    }
                }
                for k in kinds {
                    let items: Vec<&Evidence> = i.evidence.iter().filter(|e| e.kind == k).collect();
                    let up = items.iter().filter(|e| e.tone > 0).count();
                    let dn = items.iter().filter(|e| e.tone < 0).count();
                    egui::CollapsingHeader::new(format!("{k}  ▲{up} ▼{dn}")).id_salt(("idea_ev", k)).default_open(k == "Chart" || k == "Strategy test").show(ui, |ui| {
                        for e in items {
                            tone_mark(ui, e);
                        }
                    });
                }
                egui::CollapsingHeader::new("Every strategy on this stock: last 2 years").id_salt("idea_bt").default_open(false).show(ui, |ui| {
                    egui::Grid::new("idea_bt_grid").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                        for h in ["Strategy", "Now", "Return", "Buy & hold", "Trades", "Win rate", "Profit factor", "Max DD", "Validated"] {
                            ui.label(RichText::new(h).strong());
                        }
                        ui.end_row();
                        for b in &i.backtests {
                            let now = i.strategy_now.iter().find(|x| x.0 == b.name).map(|x| x.1.clone()).unwrap_or_default();
                            ui.label(format!("{}{}", if b.recommended { "★ " } else { "" }, b.name));
                            let nc = if now.contains("LONG") || now.contains("long") { GREEN } else if now.contains("SHORT") || now.contains("short") { RED } else { NEUTRAL };
                            ui.label(RichText::new(now).color(nc));
                            ui.label(RichText::new(format!("{:+.1}%", b.total_ret_pct)).color(if b.total_ret_pct >= 0.0 { GREEN } else { RED }));
                            ui.label(format!("{:+.1}%", b.buy_hold_pct));
                            ui.label(b.trades.to_string());
                            ui.label(format!("{:.0}%", b.win_rate * 100.0));
                            ui.label(format!("{:.2}", b.profit_factor));
                            ui.label(format!("{:.1}%", b.max_dd_pct));
                            ui.label(if b.validated { RichText::new("✓ yes").color(GREEN) } else { RichText::new("no").weak() });
                            ui.end_row();
                        }
                    });
                });
                ui.horizontal(|ui| {
                    if ui.add_enabled(self.has_key && !ai_busy, egui::Button::new("Ask Claude for a second opinion")).on_disabled_hover_text("Add an AI provider key in Settings").clicked() {
                        self.ask_idea_claude(ctx, i.clone());
                    }
                    if ai_busy {
                        ui.spinner();
                    }
                });
                match &idea_ai {
                    Some(Ok(r)) => {
                        ui.label(RichText::new(format!("Second opinion · {}", r.verdict)).strong());
                        markdown(ui, &r.text);
                    }
                    Some(Err(e)) => {
                        ui.label(RichText::new(e).color(RED));
                    }
                    None => {}
                }
            });
            ui.add_space(8.0);

            // ── Settings ──
            egui::CollapsingHeader::new("Alert settings").default_open(false).show(ui, |ui| {
                let mut a = c.alerts.clone();
                ui.checkbox(&mut a.notify, "Show alerts in the notification area (macOS Notification Centre / Windows notifications)");
                ui.horizontal_wrapped(|ui| {
                    ui.label("Alert me about:");
                    ui.checkbox(&mut a.from_quant, "Quant Lab plans");
                    ui.checkbox(&mut a.from_plans, "Daily breakouts in My stocks");
                    ui.checkbox(&mut a.from_pool, "Agent pool proposals");
                    ui.checkbox(&mut a.from_algo, "Auto-trader trades");
                });
                ui.horizontal(|ui| {
                    ui.label("Only when confidence is at least");
                    ui.add(egui::Slider::new(&mut a.min_confidence, 0..=90).suffix("%"));
                });
                ui.horizontal(|ui| {
                    if ui.button("Send a test notification").clicked() {
                        notify("LONG TEST · tvscan", "BUY now: entry 100.00 · stop 98.00 · target 104.00 (2.0R) · 60% confidence");
                    }
                    ui.label(RichText::new("If nothing shows on macOS: System Settings › Notifications › Script Editor (or tvscan) › Allow.").weak().small());
                });
                if a.notify != c.alerts.notify
                    || a.from_quant != c.alerts.from_quant
                    || a.from_plans != c.alerts.from_plans
                    || a.from_pool != c.alerts.from_pool
                    || a.from_algo != c.alerts.from_algo
                    || a.min_confidence != c.alerts.min_confidence
                {
                    let mut live = self.cfg.lock().unwrap();
                    live.alerts = a.clone();
                    self.edit.alerts = a;
                    let _ = live.save_user();
                }
            });
            ui.add_space(6.0);

            // ── Feed ──
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Alert feed").strong().size(16.5)).on_hover_text("Newest first. Filter by side or by where the idea came from");
                for (k, name) in [(0u8, "All"), (1, "Long"), (2, "Short"), (3, "Quant Lab"), (4, "Chart breakout"), (5, "Agent pool"), (6, "Algo"), (7, "Trade idea")] {
                    if ui.selectable_label(self.alert_filter == k, name).clicked() {
                        self.alert_filter = k;
                    }
                }
                if !list.is_empty() && ui.button("Clear all").clicked() {
                    let mut g = lock(&self.s);
                    g.alerts.alerts.clear();
                    let _ = g.alerts.save();
                }
            });
            let shown: Vec<&Alert> = list
                .iter()
                .filter(|a| match self.alert_filter {
                    1 => a.long,
                    2 => !a.long,
                    3 => a.source == "Quant Lab",
                    4 => a.source == "Chart breakout",
                    5 => a.source == "Agent pool",
                    6 => a.source == "Algo",
                    7 => a.source == "Trade idea",
                    _ => true,
                })
                .collect();
            if shown.is_empty() {
                ui.label(
                    RichText::new("No alerts yet. They arrive when the Quant Lab finds a tested plan, a stock in My stocks breaks out, the agent pool proposes a trade, the auto-trader trades, or you ask about a stock above.")
                        .weak(),
                );
            }
            for a in shown {
                card(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        badge(ui, a.side(), side_color(a.long));
                        ui.label(RichText::new(&a.symbol).strong().size(16.0));
                        ui.label(RichText::new(&a.action).color(side_color(a.long)).strong());
                        chip(ui, &a.source, VIOLET);
                        if chrono::Utc::now().timestamp() - a.created < 900 {
                            chip(ui, "new", AMBER);
                        }
                        ui.label(RichText::new(&a.time).weak());
                    });
                    levels_row(ui, a);
                    if !a.exit.is_empty() {
                        ui.label(format!("Exit: {}", a.exit));
                    }
                    if !a.track_record.is_empty() {
                        ui.label(RichText::new(format!("Track record: {}", a.track_record)).color(VIOLET));
                    }
                    if !a.evidence.is_empty() {
                        egui::CollapsingHeader::new(format!("Why ({} points)", a.evidence.len())).id_salt(("al_ev", &a.id)).default_open(false).show(ui, |ui| {
                            for e in &a.evidence {
                                tone_mark(ui, e);
                            }
                        });
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Open order ticket").on_hover_text("Fill in the Trade tab; you review and place it").clicked() {
                            act = Some(AlertAct::Ticket(a.clone()));
                        }
                        if ui.button("Chart & analysis").clicked() {
                            act = Some(AlertAct::Analyze(tv_ticker(&a.symbol)));
                        }
                        if ui.button("Dismiss").clicked() {
                            act = Some(AlertAct::Dismiss(a.id.clone()));
                        }
                    });
                });
                ui.add_space(4.0);
            }
        });
        // Everything on screen has been seen.
        {
            let mut g = lock(&self.s);
            if g.alerts.alerts.iter().any(|a| !a.seen) {
                for a in g.alerts.alerts.iter_mut() {
                    a.seen = true;
                }
                let _ = g.alerts.save();
            }
        }
        match act {
            Some(AlertAct::Ticket(a)) => {
                self.ticket.symbol = tv_ticker(&a.symbol);
                self.ticket.side = if a.long { Side::Buy } else { Side::Sell };
                self.ticket.order_type = OrderType::Limit;
                self.ticket.limit_price = Some(a.entry);
                self.ticket.stop_loss = Some(a.stop);
                self.ticket.take_profit = Some(a.target);
                self.use_stop = true;
                self.use_target = true;
                self.tab = Tab::Trade;
            }
            Some(AlertAct::Analyze(t)) => self.analyze(ctx, t),
            Some(AlertAct::Dismiss(id)) => {
                let mut g = lock(&self.s);
                g.alerts.alerts.retain(|x| x.id != id);
                let _ = g.alerts.save();
            }
            None => {}
        }
    }
}
