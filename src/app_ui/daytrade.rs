//! Day Trader tab: what the web service's Day Trader is doing (movers it reads, today's trades,
//! the daily limits, the backtest gate), with its controls: Start, Stop, Flatten all, Close on
//! each trade, and your own tickers. The web service runs the trader (also when this app is
//! closed); the buttons here send it commands, so there is one trader and one record.

use super::*;
use chrono::TimeZone;
use tvscan::daytrade::{capital, DayState, DayTrader};

fn money(v: f64) -> String {
    format!("{}${:.2}", if v < 0.0 { "-" } else { "" }, v.abs())
}

fn pnl(v: f64) -> String {
    format!("{}{}", if v > 0.0 { "+" } else { "" }, money(v))
}

fn tone(v: f64) -> Color32 {
    if v > 0.0 {
        GREEN
    } else if v < 0.0 {
        RED
    } else {
        Color32::GRAY
    }
}

fn setup_name(k: &str) -> &str {
    tvscan::daytrade::Setup::from_key(k).map(|s| s.label()).unwrap_or(k)
}

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

impl App {
    fn day_cmd(&mut self, cmd: &str, symbol: &str, ctx: &egui::Context) {
        let who = std::env::var("USER").unwrap_or_else(|_| "desktop".into());
        match tvscan::daytrade::queue_cmd(cmd, symbol, &who) {
            Ok(()) => {
                let what = match cmd {
                    "start" => "Starting: the web service picks it up within 5 seconds.".to_string(),
                    "stop" => "Stopping…".to_string(),
                    "flatten" => "Flattening all and stopping…".to_string(),
                    _ => format!("Closing {symbol}…"),
                };
                self.day_note = Some((now_ts(), what));
            }
            Err(e) => err(&self.s, ctx, format!("could not send the command: {e:#}")),
        }
    }

    fn set_day_watch(&mut self, list: Vec<String>, only: bool, ctx: &egui::Context) {
        let c = {
            let mut live = self.cfg.lock().unwrap();
            live.daytrade.watch = list.clone();
            live.daytrade.only_watch = only;
            live.clone()
        };
        self.edit.daytrade.watch = list;
        self.edit.daytrade.only_watch = only;
        match c.save_user() {
            Ok(_) => self.day_note = Some((now_ts(), "Tickers saved: read from the next scan (within a minute).".into())),
            Err(e) => err(&self.s, ctx, format!("could not save your tickers: {e:#}")),
        }
    }

    fn set_day_money(&mut self, e: &tvscan::daytrade::DayCfg, ctx: &egui::Context) {
        if tvscan::daytrade::DayState::load().running {
            err(&self.s, ctx, "Stop the Day Trader first: its settings are locked while it runs.");
            return;
        }
        let c = {
            let mut live = self.cfg.lock().unwrap();
            let d = &mut live.daytrade;
            d.capital = e.capital.max(0.0);
            d.risk_pct = e.risk_pct.clamp(0.05, 1.0);
            d.daily_target_pct = e.daily_target_pct.clamp(0.2, 5.0);
            d.daily_loss_pct = e.daily_loss_pct.clamp(0.5, 5.0);
            d.max_position_pct = e.max_position_pct.clamp(5.0, 50.0);
            d.max_open = e.max_open.clamp(1, 5);
            d.max_trades = e.max_trades.clamp(1, 20);
            d.max_losers_in_row = e.max_losers_in_row.clamp(1, 10);
            d.allow_short = e.allow_short;
            d.after_hours = e.after_hours;
            d.ah_min_move_pct = e.ah_min_move_pct.clamp(2.0, 20.0);
            d.ah_risk_scale = e.ah_risk_scale.clamp(0.1, 1.0);
            live.clone()
        };
        self.edit.daytrade = c.daytrade.clone();
        match c.save_user() {
            Ok(_) => self.day_note = Some((now_ts(), "Money and risk saved.".into())),
            Err(e) => err(&self.s, ctx, format!("could not save: {e:#}")),
        }
    }

    fn day_confirm_window(&mut self, ctx: &egui::Context, cap: f64, dc: &tvscan::daytrade::DayCfg) {
        let Some((cmd, sym)) = self.day_confirm.clone() else { return };
        let text = match cmd.as_str() {
            "start" => format!(
                "Start the Day Trader with REAL orders on IBKR?\n\nRisk {} a trade · no new trades after +{} · flatten and stop at -{} · at most {} open, {} a day · flat by {} New York.\n\nIt keeps running in the web service until someone presses Stop.",
                money(cap * dc.risk_pct / 100.0),
                money(cap * dc.daily_target_pct / 100.0),
                money(cap * dc.daily_loss_pct / 100.0),
                dc.max_open,
                dc.max_trades,
                dc.flat_by
            ),
            "flatten" => "Close every Day Trader position now and stop the Day Trader?".into(),
            _ => format!("Close the Day Trader's {sym} trade now? Its stop and target are cancelled, then what it holds is closed."),
        };
        let mut open = true;
        let mut decided: Option<bool> = None;
        egui::Window::new("Day Trader").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).open(&mut open).show(ctx, |ui| {
            ui.label(text);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let yes = match cmd.as_str() {
                    "start" => "Start",
                    "flatten" => "Flatten all",
                    _ => "Close it",
                };
                if ui.button(RichText::new(yes).strong()).clicked() {
                    decided = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    decided = Some(false);
                }
            });
        });
        if !open || decided.is_some() {
            self.day_confirm = None;
        }
        if decided == Some(true) {
            self.day_cmd(&cmd, &sym, ctx);
        }
    }

    pub(crate) fn ui_daytrade(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ctx.request_repaint_after(std::time::Duration::from_secs(5));
        let st = DayState::load();
        let c = self.cfg();
        let dc = &c.daytrade;
        let cap = capital(&c);
        let live = DayTrader::live_setups(dc, &st);
        self.day_confirm_window(ctx, cap, dc);
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            self.ui_asx_toggle(ui);
            if st.trades.iter().any(|t| t.open && (tvscan::market::Market::of(&t.symbol) == tvscan::market::Market::Asx) != c.asx_mode) {
                ui.label(RichText::new("Open trades from the other market are managed first; the ASX setting takes effect once they are closed.").color(AMBER).small());
            }
            ui.horizontal_wrapped(|ui| {
                if st.running {
                    ui.label(RichText::new("● RUNNING").color(GREEN).strong());
                } else {
                    ui.label(RichText::new("■ STOPPED").weak().strong());
                }
                ui.label(RichText::new("LIVE MONEY").color(RED).strong());
                if live.is_empty() {
                    ui.label(RichText::new("no setup passed the backtest").color(AMBER));
                }
                for s in &live {
                    ui.label(RichText::new(s.label()).color(PURPLE));
                }
            });
            ui.label(if st.status.is_empty() { "Waiting for the web service's first pass…" } else { st.status.as_str() });
            if !st.halted.is_empty() {
                ui.label(RichText::new(format!("No new trades today: {}", st.halted)).color(AMBER));
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let has_open = st.trades.iter().any(|t| t.open);
                if st.running {
                    if ui.add(egui::Button::new(RichText::new("■ Stop").strong()).fill(Color32::from_rgb(120, 40, 40))).on_hover_text("No new trades. Unfilled entries are cancelled; open trades keep their stop and target at IBKR.").clicked() {
                        self.day_cmd("stop", "", ctx);
                    }
                } else if ui
                    .add(egui::Button::new(RichText::new("▶ Start automated trading").strong()).fill(Color32::from_rgb(20, 100, 70)))
                    .on_hover_text(format!(
                        "Real orders on IBKR. Risk {} a trade, no new trades after +{}, flatten and stop at -{}, at most {} open, flat by {} New York.",
                        money(cap * dc.risk_pct / 100.0),
                        money(cap * dc.daily_target_pct / 100.0),
                        money(cap * dc.daily_loss_pct / 100.0),
                        dc.max_open,
                        dc.flat_by
                    ))
                    .clicked()
                {
                    self.day_confirm = Some(("start".into(), String::new()));
                }
                if ui.add_enabled(has_open, egui::Button::new(RichText::new("Flatten all").color(RED))).on_hover_text("Close every Day Trader position now and stop").clicked() {
                    self.day_confirm = Some(("flatten".into(), String::new()));
                }
                if let Some((t, msg)) = &self.day_note {
                    if now_ts() - *t < 15 {
                        ui.label(RichText::new(msg).color(GREEN));
                    }
                }
            });
            // The kill switch for both engines (also on the Algo Trading tab).
            self.ui_kill_switch(ui, tvscan::risk::killed().as_ref());
            // Your tickers.
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("Your tickers:");
                let id = egui::Id::new("dt_watch_edit");
                let mut text: String = ui.data_mut(|d| d.get_temp::<String>(id)).unwrap_or_else(|| dc.watch.join(", "));
                let r = ui.add(egui::TextEdit::singleline(&mut text).hint_text("e.g. NVDA, TSLA, AMD").desired_width(320.0));
                ui.data_mut(|d| d.insert_temp(id, text.clone()));
                let mut only = dc.only_watch;
                let changed_only = ui.checkbox(&mut only, "Trade only these").on_hover_text("Off: your tickers plus the movers it finds. On: only your tickers.").changed();
                let list: Vec<String> = text.split(|c: char| c == ',' || c.is_whitespace() || c == ';').map(|x| x.trim().to_ascii_uppercase()).filter(|x| !x.is_empty()).collect();
                let dirty = list != dc.watch;
                if (ui.add_enabled(dirty, egui::Button::new("Save tickers")).clicked() || (dirty && r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))) || changed_only {
                    self.set_day_watch(list, only, ctx);
                }
            });
            ui.label(RichText::new("It runs in the tvscan web service, also when this app is closed. The same controls are on the web app's Day Trader page.").weak().size(11.0));
            ui.add_space(6.0);
            // Money and risk.
            egui::CollapsingHeader::new(RichText::new(format!(
                "Money and risk: {} amount · risk {} a trade · stop new trades at +{} · flatten at -{}",
                money(cap),
                money(cap * dc.risk_pct / 100.0),
                money(cap * dc.daily_target_pct / 100.0),
                money(cap * dc.daily_loss_pct / 100.0)
            )).strong())
            .id_salt("dt_money")
            .default_open(true)
            .show(ui, |ui| {
                let id = egui::Id::new("dt_cfg_edit");
                let mut e: tvscan::daytrade::DayCfg = ui.data_mut(|d| d.get_temp::<tvscan::daytrade::DayCfg>(id)).unwrap_or_else(|| dc.clone());
                if st.running {
                    ui.label(RichText::new("Locked while the Day Trader runs: press Stop to change these.").color(AMBER));
                }
                ui.add_enabled_ui(!st.running, |ui| {
                    egui::Grid::new("dt_money_grid").num_columns(3).spacing([12.0, 6.0]).show(ui, |ui| {
                        let algo_cap = c.algo.capital;
                        ui.label("Amount to trade ($)");
                        ui.add(egui::DragValue::new(&mut e.capital).range(0.0..=10_000_000.0).speed(500.0).prefix("$"));
                        ui.label(RichText::new(format!("0 = use the algo's amount ({})", money(algo_cap))).weak());
                        ui.end_row();
                        let amt = if e.capital > 0.0 { e.capital } else { algo_cap };
                        ui.label("Risk a trade (%)");
                        ui.add(egui::DragValue::new(&mut e.risk_pct).range(0.05..=1.0).speed(0.05).suffix("%"));
                        ui.label(RichText::new(format!("{} lost if the stop is hit · 0.25% is half size, 0.5% full size", money(amt * e.risk_pct / 100.0))).weak());
                        ui.end_row();
                        ui.label("Daily profit lock (%)");
                        ui.add(egui::DragValue::new(&mut e.daily_target_pct).range(0.2..=5.0).speed(0.1).suffix("%"));
                        ui.label(RichText::new(format!("no new trades once the day is up {}", money(amt * e.daily_target_pct / 100.0))).weak());
                        ui.end_row();
                        ui.label("Daily loss stop (%)");
                        ui.add(egui::DragValue::new(&mut e.daily_loss_pct).range(0.5..=5.0).speed(0.1).suffix("%"));
                        ui.label(RichText::new(format!("flatten everything and stop at -{}", money(amt * e.daily_loss_pct / 100.0))).weak());
                        ui.end_row();
                        ui.label("Largest position (%)");
                        ui.add(egui::DragValue::new(&mut e.max_position_pct).range(5.0..=50.0).speed(1.0).suffix("%"));
                        ui.label(RichText::new(format!("at most {} in one stock", money(amt * e.max_position_pct / 100.0))).weak());
                        ui.end_row();
                        ui.label("Most open at once");
                        ui.add(egui::DragValue::new(&mut e.max_open).range(1..=5));
                        ui.label("");
                        ui.end_row();
                        ui.label("Most trades a day");
                        ui.add(egui::DragValue::new(&mut e.max_trades).range(1..=20));
                        ui.label("");
                        ui.end_row();
                        ui.label("Stop after losers in a row");
                        ui.add(egui::DragValue::new(&mut e.max_losers_in_row).range(1..=10));
                        ui.label("");
                        ui.end_row();
                        ui.label("Allow short sales");
                        ui.checkbox(&mut e.allow_short, "");
                        ui.label("");
                        ui.end_row();
                        ui.label("Trade after hours too");
                        ui.checkbox(&mut e.after_hours, "");
                        ui.label(RichText::new(format!("earnings movers, 4:30 to {} New York (8:30am Sydney on); not backtest-proven", e.ah_flat_by)).weak());
                        ui.end_row();
                        ui.label("After hours: smallest move (%)");
                        ui.add_enabled(e.after_hours, egui::DragValue::new(&mut e.ah_min_move_pct).range(2.0..=20.0).speed(0.5).suffix("%"));
                        ui.label(RichText::new("move from the regular close after the earnings release").weak());
                        ui.end_row();
                        ui.label("After hours: share of risk");
                        ui.add_enabled(e.after_hours, egui::DragValue::new(&mut e.ah_risk_scale).range(0.1..=1.0).speed(0.05));
                        ui.label(RichText::new(format!("{} lost if the stop is hit · stop-limit orders, which can miss on a jump", money(amt * e.risk_pct / 100.0 * e.ah_risk_scale))).weak());
                        ui.end_row();
                    });
                    let changed = e.capital != dc.capital
                        || e.risk_pct != dc.risk_pct
                        || e.daily_target_pct != dc.daily_target_pct
                        || e.daily_loss_pct != dc.daily_loss_pct
                        || e.max_position_pct != dc.max_position_pct
                        || e.max_open != dc.max_open
                        || e.max_trades != dc.max_trades
                        || e.max_losers_in_row != dc.max_losers_in_row
                        || e.allow_short != dc.allow_short
                        || e.after_hours != dc.after_hours
                        || e.ah_min_move_pct != dc.ah_min_move_pct
                        || e.ah_risk_scale != dc.ah_risk_scale;
                    ui.horizontal(|ui| {
                        if ui.add_enabled(changed, egui::Button::new(RichText::new("Save money and risk").strong())).clicked() {
                            self.set_day_money(&e, ctx);
                            ui.data_mut(|d| d.remove::<tvscan::daytrade::DayCfg>(id));
                            return;
                        }
                        if ui.add_enabled(changed, egui::Button::new("Undo")).clicked() {
                            e = dc.clone();
                        }
                        ui.data_mut(|d| d.insert_temp(id, e.clone()));
                    });
                });
            });
            ui.add_space(6.0);

            let (real, open) = (st.realised(), st.open_pnl());
            let target = cap * dc.daily_target_pct / 100.0;
            ui.horizontal_wrapped(|ui| {
                let cell = |ui: &mut egui::Ui, k: &str, v: String, col: Color32| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(k).weak().size(11.0));
                        ui.label(RichText::new(v).color(col).strong().size(16.0));
                    });
                    ui.add_space(18.0);
                };
                cell(ui, "Today, closed", pnl(real), tone(real));
                cell(ui, "Open P&L", pnl(open), tone(open));
                cell(ui, "Daily target", format!("{} ({:.0}%)", money(target), if target > 0.0 { (real / target * 100.0).clamp(0.0, 100.0) } else { 0.0 }), Color32::GRAY);
                cell(ui, "Loss stop", format!("-{}", money(cap * dc.daily_loss_pct / 100.0)), RED);
                cell(ui, "Risk a trade", money(cap * dc.risk_pct / 100.0), Color32::GRAY);
                cell(ui, "Losers in a row", st.losers_in_row.to_string(), Color32::GRAY);
            });
            ui.add_space(8.0);

            section(ui, "Trades today", "Each trade goes to IBKR as a bracket: the entry with its stop and target attached at the broker.");
            let trades: Vec<_> = st.trades.iter().filter(|t| !t.id.is_empty()).rev().collect();
            if trades.is_empty() {
                ui.label(RichText::new("No trades yet today.").weak());
            } else {
                egui::Grid::new("dt_trades").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                    for h in ["Stock", "Setup", "Side", "Qty", "Entry", "Stop", "Target", "Now / exit", "P&L", "State", ""] {
                        ui.label(RichText::new(h).weak());
                    }
                    ui.end_row();
                    for t in trades {
                        ui.label(RichText::new(&t.symbol).strong());
                        ui.label(setup_name(&t.setup));
                        ui.label(RichText::new(if t.long { "LONG" } else { "SHORT" }).color(if t.long { GREEN } else { RED }));
                        ui.label(format!("{:.0}", t.qty));
                        ui.label(format!("{:.2}", t.entry));
                        ui.label(format!("{:.2}", t.stop));
                        ui.label(format!("{:.2}", t.target));
                        ui.label(format!("{:.2}", if t.open { t.mark } else { t.exit }));
                        if t.open {
                            ui.label(RichText::new(pnl(t.open_pnl())).color(tone(t.open_pnl())));
                        } else if t.filled {
                            ui.label(RichText::new(format!("{} ({:+.2}R)", pnl(t.pnl), t.r)).color(tone(t.pnl)));
                        } else {
                            ui.label("–");
                        }
                        ui.label(if t.open { if t.closing { "closing…".to_string() } else if t.filled { "open".into() } else { "entry working".into() } } else { t.reason.clone() });
                        if t.open && !t.closing {
                            if ui.small_button("Close").on_hover_text("Cancel its stop and target, then close what it holds").clicked() {
                                self.day_confirm = Some(("close".into(), t.symbol.clone()));
                            }
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    }
                });
            }
            ui.add_space(8.0);

            section(ui, "Movers it is reading", "Every minute from 9:30am to 3:15pm New York: stocks moving 3%+ on 2x+ volume, with their chart signal and news. ● = in play (the Scout's pick); hover a stock for its key levels.");
            if !st.regime.is_empty() {
                ui.label(RichText::new(format!("Market regime: {}", st.regime)).weak());
            }
            if st.candidates.is_empty() {
                ui.label(RichText::new("Movers appear once the US session opens (1:30am Sydney).").weak());
            } else {
                egui::Grid::new("dt_cands").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                    for h in ["Stock", "Price", "Move", "Rel. vol", "Signal", "News"] {
                        ui.label(RichText::new(h).weak());
                    }
                    ui.end_row();
                    for m in &st.candidates {
                        let name = if m.in_play { format!("{} ●", m.symbol) } else { m.symbol.clone() };
                        let r = ui.label(RichText::new(name).strong());
                        let mut tip = String::new();
                        if m.in_play {
                            tip.push_str("In play: picked by the Stocks-in-Play Scout (opening relative volume × ATR%).\n");
                        }
                        if !m.levels.is_empty() {
                            tip.push_str(&format!("Key levels: {}", m.levels));
                        }
                        if !tip.is_empty() {
                            r.on_hover_text(tip);
                        }
                        ui.label(format!("{:.2}", m.price));
                        ui.label(RichText::new(format!("{:+.1}%", m.change_pct)).color(tone(m.change_pct)));
                        ui.label(format!("{:.1}x", m.rel_volume));
                        if m.signal.is_empty() {
                            ui.label(RichText::new(&m.note).weak());
                        } else {
                            ui.label(RichText::new(&m.signal).color(GREEN));
                        }
                        let n: String = m.news.chars().take(90).collect();
                        ui.label(RichText::new(if n.is_empty() { "no fresh news".to_string() } else { n }).weak());
                        ui.end_row();
                    }
                });
            }
            ui.add_space(8.0);

            section(ui, "Backtest gate", "A setup trades live only after it backtests positive: 60 days of 5-minute bars on in-play days, after slippage and commission, at least 50 trades.");
            if st.backtest.is_empty() {
                ui.label(RichText::new("The backtest runs at the web service's first pass of the day.").weak());
            } else {
                egui::Grid::new("dt_bt").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                    for h in ["Setup", "Trades", "Win rate", "Avg R a trade", "Profit factor", "Max drawdown", "Live?"] {
                        ui.label(RichText::new(h).weak());
                    }
                    ui.end_row();
                    for b in &st.backtest {
                        ui.label(setup_name(&b.setup));
                        ui.label(b.trades.to_string());
                        ui.label(if b.trades > 0 { format!("{:.0}%", 100.0 * b.wins as f64 / b.trades as f64) } else { "–".into() });
                        ui.label(RichText::new(format!("{:+.3}", b.exp_r)).color(tone(b.exp_r)));
                        ui.label(format!("{:.2}", b.profit_factor));
                        ui.label(format!("{:.1}R", b.max_dd_r));
                        ui.label(if b.passed { RichText::new("PASS").color(GREEN) } else { RichText::new("off").weak() });
                        ui.end_row();
                    }
                });
            }
            ui.add_space(8.0);

            section(ui, "Log", "");
            for l in st.log.iter().take(80) {
                let t = chrono::Local.timestamp_opt(l.t, 0).single().map(|d| d.format("%m-%d %H:%M:%S").to_string()).unwrap_or_default();
                ui.label(RichText::new(format!("{t}  {}", l.msg)).monospace().size(11.0));
            }
        });
    }
}
