//! Position review tab: every open position checked against the daily chart, the strategies,
//! the news and analysts, with a hold / take profit / tighten stop / exit verdict.
//! Advice only: the only action is filling in the order ticket, which still asks before sending.

use super::*;
use tvscan::market::tv_ticker;
use chrono::TimeZone;
use tvscan::review::{Review, Verdict};

fn verdict_color(v: Verdict) -> Color32 {
    match v {
        Verdict::Hold => GREEN,
        Verdict::TakeProfit => BLUE,
        Verdict::Tighten => AMBER,
        Verdict::Exit => RED,
    }
}

fn money(v: f64) -> String {
    format!("{}${:.2}", if v < 0.0 { "-" } else { "" }, v.abs())
}

fn pnl_text(v: f64) -> String {
    format!("{}{}", if v > 0.0 { "+" } else { "" }, money(v))
}

impl App {
    /// Review the open positions in the background. With IB Gateway, positions are read live each
    /// time (connecting if needed), so the review never works from a stale or failed read.
    /// Other brokers use the positions the app last loaded; with none, the algo's own record.
    pub(crate) fn run_review(&mut self, ctx: &egui::Context) {
        let (s, http, ctx2) = (self.s.clone(), self.sc.http().clone(), ctx.clone());
        let c = self.cfg();
        let tws_mode = c.broker.kind == "ibkr" && c.ibkr.mode == "tws";
        let snapshot = {
            let mut g = lock(&s);
            g.busy.review = true;
            if g.ib_positions.is_empty() {
                None
            } else {
                Some(g.ib_positions.clone())
            }
        };
        self.spawn(async move {
            let (holdings, source, live) = if tws_mode {
                let existing = lock(&s).tws.clone().filter(|t| t.is_connected());
                let t = match existing {
                    Some(t) => Ok(t),
                    None => Tws::connect(&c.ibkr).await.map(Arc::new).inspect(|t| lock(&s).tws = Some(t.clone())),
                };
                match t {
                    Ok(t) => match tvscan::review::tws_positions(&t, &c.ibkr.account).await {
                        Ok((acct, pos)) => (
                            tvscan::review::from_broker(&pos),
                            format!("IBKR {} {acct}, read live from IB Gateway", if tvscan::ibkr::is_paper(&acct) { "paper" } else { "LIVE" }),
                            true,
                        ),
                        Err(e) => (tvscan::review::from_algo_state(), format!("tvscan's algo record only: could not read your positions from IB Gateway ({e:#}), so positions opened outside tvscan are missing. Re-check in a moment"), false),
                    },
                    Err(e) => (tvscan::review::from_algo_state(), format!("tvscan's algo record only: IB Gateway is not reachable ({e:#}), so positions opened outside tvscan are missing. Start IB Gateway, log in, then Re-check"), false),
                }
            } else {
                match snapshot {
                    Some(p) => (tvscan::review::from_broker(&p), "your broker account".to_string(), true),
                    None => (tvscan::review::from_algo_state(), "tvscan's algo record: the broker is not connected in this app, so positions opened outside tvscan are not shown".to_string(), false),
                }
            };
            let r = tvscan::review::run(&http, &holdings).await;
            let mut g = lock(&s);
            g.review = Some(ReviewRun { at: chrono::Local::now().timestamp(), source, live, reviews: r });
            g.busy.review = false;
            ctx2.request_repaint();
        });
    }

    pub(crate) fn ui_review(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (run, busy) = {
            let g = lock(&self.s);
            (g.review.clone(), g.busy.review)
        };
        if run.is_none() && !busy {
            self.run_review(ctx);
        }
        let mut ticket: Option<(Review, f64)> = None;
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.add_enabled(!busy, egui::Button::new("⟳ Re-check now")).clicked() {
                    self.run_review(ctx);
                }
                if busy {
                    ui.spinner();
                    ui.label(RichText::new("Reviewing positions: charts, strategies and news…").weak());
                } else if let Some(r) = &run {
                    let t = chrono::Local.timestamp_opt(r.at, 0).single().map(|d| d.format("%H:%M").to_string()).unwrap_or_default();
                    ui.label(RichText::new(format!("updated {t}")).weak());
                }
            });
            let Some(r) = run else { return };
            let rv = &r.reviews;
            let total: f64 = rv.iter().map(|x| x.pnl).sum();
            let count = |v: Verdict| rv.iter().filter(|x| x.verdict == v).count();
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let cell = |ui: &mut egui::Ui, k: &str, v: String, c: Color32| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(k).weak().size(11.0));
                        ui.label(RichText::new(v).strong().size(17.0).color(c));
                    });
                    ui.add_space(16.0);
                };
                cell(ui, "POSITIONS", rv.len().to_string(), BLUE);
                cell(ui, "OPEN P&L", pnl_text(total), if total >= 0.0 { GREEN } else { RED });
                cell(ui, "HOLD", count(Verdict::Hold).to_string(), GREEN);
                cell(ui, "TAKE PROFIT", count(Verdict::TakeProfit).to_string(), BLUE);
                cell(ui, "TIGHTEN", count(Verdict::Tighten).to_string(), AMBER);
                cell(ui, "EXIT", count(Verdict::Exit).to_string(), RED);
            });
            ui.label(RichText::new(format!("Positions from {}.", r.source)).color(if r.live { NEUTRAL } else { AMBER }).size(12.0));
            ui.label(RichText::new("Advice from rules on public data, not a guarantee. Nothing is sent to the broker from this page: use Orders & positions to act.").weak().size(12.0));
            ui.add_space(8.0);
            if rv.is_empty() {
                ui.label(if r.live { "No open positions." } else { "Nothing to review from tvscan's algo record: see the note above." });
                return;
            }
            let mut sorted: Vec<&Review> = rv.iter().collect();
            let rank = |v: Verdict| match v {
                Verdict::Exit => 0,
                Verdict::TakeProfit => 1,
                Verdict::Tighten => 2,
                Verdict::Hold => 3,
            };
            sorted.sort_by(|a, b| rank(a.verdict).cmp(&rank(b.verdict)).then(a.pnl.total_cmp(&b.pnl)));
            for x in sorted {
                egui::Frame::group(ui.style()).inner_margin(10.0).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&x.symbol).strong().size(16.0));
                        ui.label(RichText::new(x.side.to_uppercase()).strong().color(if x.side == "long" { GREEN } else { RED }));
                        ui.label(RichText::new(&x.verdict_label).strong().size(15.0).color(verdict_color(x.verdict)));
                        ui.label(RichText::new(format!("{}% confidence", x.confidence)).weak());
                        ui.label(RichText::new(format!("{} ({:+.1}%)", pnl_text(x.pnl), x.pnl_pct)).strong().color(if x.pnl >= 0.0 { GREEN } else { RED }));
                    });
                    ui.label(RichText::new(&x.advice).strong());
                    ui.add_space(4.0);
                    egui::Grid::new(format!("review-{}", x.symbol)).num_columns(2).spacing([14.0, 3.0]).show(ui, |ui| {
                        let row = |ui: &mut egui::Ui, k: &str, v: String| {
                            ui.label(RichText::new(k).weak());
                            ui.label(v);
                            ui.end_row();
                        };
                        row(ui, "Position", format!("{} @ {:.2} → {:.2} ({})", x.qty, x.avg_cost, x.last, money(x.value)));
                        row(
                            ui,
                            "Move",
                            x.pnl_atr.map(|a| format!("{a:+.1} ATR {} (ATR {:.2})", if a >= 0.0 { "in your favour" } else { "against you" }, x.atr.unwrap_or(0.0))).unwrap_or_else(|| "–".into()),
                        );
                        row(ui, "Daily chart", format!("{} · {}{}", x.chart, x.trend, x.rsi.map(|r| format!(" · RSI {r:.0}")).unwrap_or_default()));
                        row(
                            ui,
                            "Strategies",
                            format!("{} agree · {} against · {} flat{}", x.agree, x.against, x.strategies.len() - x.agree - x.against, x.strategy.as_ref().map(|s| format!(" · opened by {s}")).unwrap_or_default()),
                        );
                        row(
                            ui,
                            "News & analysts",
                            format!("{} ({:+.0}) · analysts {}{}", x.mood.label, x.mood.score, x.analyst, x.analyst_upside.map(|u| format!(" (target {u:+.0}%)")).unwrap_or_default()),
                        );
                        row(ui, "Earnings", x.earnings_days.map(|d| if d <= 0.0 { "today".to_string() } else { format!("in {d:.0} day(s)") }).unwrap_or_else(|| "–".into()));
                        row(
                            ui,
                            "Suggested stop",
                            x.stop.map(|s| format!("{s:.2} · {}{}", x.stop_why, x.algo_stop.map(|a| format!(" (algo stop {a:.2})")).unwrap_or_default())).unwrap_or_else(|| "–".into()),
                        );
                        row(ui, "Target", x.target.map(|t| format!("{t:.2} · {}", x.target_why)).unwrap_or_else(|| "–".into()));
                    });
                    ui.add_space(4.0);
                    for reason in &x.reasons {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("•");
                            ui.label(reason);
                        });
                    }
                    for risk in &x.risks {
                        ui.label(RichText::new(format!("! {risk}")).color(AMBER));
                    }
                    egui::CollapsingHeader::new("Each strategy").id_salt(format!("rv-strat-{}", x.symbol)).show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for v in &x.strategies {
                                let (word, c) = match v.state {
                                    1 => ("long", if v.agrees { GREEN } else { RED }),
                                    -1 => ("short", if v.agrees { GREEN } else { RED }),
                                    _ => ("flat", NEUTRAL),
                                };
                                ui.label(RichText::new(format!("{}: {word}", v.name)).color(c));
                                ui.add_space(8.0);
                            }
                        });
                    });
                    if !x.headlines.is_empty() {
                        egui::CollapsingHeader::new(format!("Recent headlines ({})", x.headlines.len())).id_salt(format!("rv-news-{}", x.symbol)).show(ui, |ui| {
                            for n in &x.headlines {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new("●").color(if n.tone > 0.2 { GREEN } else if n.tone < -0.2 { RED } else { NEUTRAL }));
                                    ui.hyperlink_to(&n.title, &n.url);
                                    ui.label(RichText::new(format!("{} · {}h ago", n.source, n.age_min / 60)).weak());
                                });
                            }
                        });
                    }
                    if let Some(e) = &x.error {
                        ui.label(RichText::new(format!("Partial review: {e}")).weak());
                    }
                    // Exit / take profit only: a tighter stop is changed on the existing stop order at
                    // the broker, never sent as a new limit order (a sell limit below the price fills at once).
                    if matches!(x.verdict, Verdict::Exit | Verdict::TakeProfit) {
                        ui.horizontal(|ui| {
                            let partial = x.verdict == Verdict::TakeProfit;
                            if ui.button(if partial { "Prepare partial close…" } else { "Prepare close order…" }).clicked() {
                                let q = if partial { (x.qty / 3.0).floor().max(1.0) } else { x.qty };
                                ticket = Some((x.clone(), q));
                            }
                            ui.label(RichText::new("Fills in the order ticket: nothing is sent until you review and confirm there.").weak().size(12.0));
                        });
                    }
                });
                ui.add_space(8.0);
            }
        });
        if let Some((x, q)) = ticket {
            self.ticket.symbol = tv_ticker(&x.symbol);
            self.ticket.side = if x.side == "long" { Side::Sell } else { Side::Buy };
            self.ticket.quantity = q;
            self.ticket.order_type = OrderType::Limit;
            self.ticket.limit_price = Some(x.last);
            self.ticket.stop_loss = None;
            self.ticket.take_profit = None;
            self.use_stop = false;
            self.use_target = false;
            self.tab = Tab::Trade;
        }
    }
}
