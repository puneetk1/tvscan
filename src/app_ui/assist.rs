//! "Ask AI" side panel, available on every tab. It sends Claude a snapshot of the tab you are on
//! plus a summary of your setup (My stocks, broker, algo trading, alerts, Quant Lab, AI), so you
//! can ask "why didn't the auto-trader trade?" or "what does this plan mean?" wherever you are.
//! TipRanks data, API keys and account numbers are never included.

use super::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// One question and its answer (or error) in the panel's conversation.
pub(crate) struct Turn {
    pub tab: &'static str,
    pub q: String,
    pub a: Option<Result<AiReport, String>>,
}

#[derive(Default)]
pub(crate) struct Assist {
    pub open: bool,
    pub input: String,
    /// A question another part of the app asks on your behalf (sent on the next frame).
    pub queued: Option<String>,
    pub turns: Arc<Mutex<Vec<Turn>>>,
}

fn tab_name(t: Tab) -> &'static str {
    match t {
        Tab::Dashboard => "Dashboard",
        Tab::Targets => "Today's Targets",
        Tab::Quant => "Quant Lab",
        Tab::Flow => "Order flow",
        Tab::Movers => "Today's Movers",
        Tab::Ideas => "Stock Ideas",
        Tab::Analyze => "Analyze",
        Tab::News => "News",
        Tab::Agent => "AI Agent",
        Tab::Pool => "Agent Pool",
        Tab::Learning => "Learning",
        Tab::Agents => "Agents desk",
        Tab::Trade => "Trade",
        Tab::Alerts => "Alerts",
        Tab::Review => "Position review",
        Tab::Algo => "Algo Trading",
        Tab::DayTrade => "Day Trader",
        Tab::Settings => "Settings",
        Tab::License => "Licence",
    }
}

/// Keeps the snapshot small: arrays cut to `n` items, long strings shortened, bulky series dropped.
fn slim(v: Value, n: usize) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.into_iter().take(n).map(|x| slim(x, n)).collect()),
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(k, _)| !matches!(k.as_str(), "equity" | "curve" | "bars" | "candles" | "series" | "closes" | "equity_curve"))
                .filter(|(k, _)| !k.to_lowercase().contains("tipranks"))
                .map(|(k, x)| (k, slim(x, n)))
                .collect(),
        ),
        Value::String(s) if s.chars().count() > 1200 => Value::String(s.chars().take(1200).collect::<String>() + "…"),
        x => x,
    }
}

fn val<T: serde::Serialize>(x: &T, n: usize) -> Value {
    slim(serde_json::to_value(x).unwrap_or(Value::Null), n)
}

fn bt_row(b: &BtResult) -> Value {
    json!({
        "strategy": b.name, "years": b.years, "trades": b.trades, "win_rate": b.win_rate,
        "profit_factor": b.profit_factor, "total_return_pct": b.total_ret_pct, "buy_hold_pct": b.buy_hold_pct,
        "max_drawdown_pct": b.max_dd_pct, "sharpe": b.sharpe, "first_part_pct": b.first_part_pct,
        "last_part_pct": b.last_part_pct, "validated": b.validated, "recommended": b.recommended,
        "per_stock": b.per_symbol.iter().map(|(s, r, n)| json!({"stock": s, "return_pct": r, "trades": n})).collect::<Vec<_>>(),
    })
}

impl App {
    /// Your setup, the same on every tab. No keys, no account numbers.
    fn setup_context(&self) -> Value {
        let c = self.cfg();
        let a = &c.algo;
        json!({
            "now_local": chrono::Local::now().format("%a %Y-%m-%d %H:%M").to_string(),
            "my_stocks": c.my_stocks(),
            "scanner_profile": *self.profile.lock().unwrap(),
            "broker": {
                "kind": c.broker.kind,
                "alpaca_paper": c.broker.alpaca_paper,
                "ibkr_mode": c.ibkr.mode,
                "ib_gateway_port": c.ibkr.tws_port,
            },
            "algo_trading": {
                "running": a.armed, "mode": a.mode, "allow_live": a.allow_live, "capital_usd_for_us_stocks": a.capital, "capital_aud_for_asx_stocks": a.capital_for(tvscan::market::Market::Asx),
                "strategies": a.strategies, "stocks": a.symbols, "max_positions": a.max_positions,
                "risk_pct_per_trade": a.risk_pct, "daily_loss_limit_pct": a.daily_loss_pct, "backtest_years": a.years,
            },
            "alerts": val(&c.alerts, 20),
            "quant_lab": val(&c.quant, 20),
            "ai": { "provider": c.ai.provider, "model": c.ai.model, "credentials_found": ai::has_credentials(&self.ai_opts()) },
        })
    }

    /// What is on the tab you are looking at.
    fn tab_context(&self, tab: Tab) -> Value {
        let g = lock(&self.s);
        match tab {
            Tab::Dashboard => json!({
                "scan_time": g.scan_time, "rows_matched": g.scan_matched,
                "scan_rows": val(&g.scan, 40),
                "trade_plans": val(&g.plans.iter().take(40).collect::<BTreeMap<_, _>>(), 40),
                "chart_open": g.chart.as_ref().map(|c| json!({"symbol": c.symbol, "price": c.price})),
            }),
            Tab::Targets => json!({ "targets": val(&g.targets, 40) }),
            Tab::Flow => {
                drop(g);
                let r = self.flow_read();
                json!({
                    "order_flow_summary": r.as_ref().map(tvscan::orderflow::summary),
                    "order_flow": r.as_ref().map(flow_json),
                    "note": "Footprint is estimated from 1-minute / 1-hour bars (no bid/ask tape). On the chart: ▲ = long set-up, ▼ = short set-up, green/red box right of the last candle = current plan's profit/loss zone.",
                })
            }
            Tab::Quant => json!({ "quant_report": val(&g.quant, 30), "open_stock": self.quant_open }),
            Tab::Movers => json!({ "movers": val(&g.movers, 30) }),
            Tab::Ideas => json!({ "list": self.ideas_list, "category": format!("{:?}", self.ideas_cat), "scan_rows": val(&g.scan, 30) }),
            Tab::Analyze => json!({
                "research": g.research.as_ref().map(|r| slim(r.context(), 30)),
                "last_ai_read": g.ai.as_ref().map(|r| json!({"verdict": r.verdict, "text": slim(Value::String(r.text.clone()), 1)})),
            }),
            Tab::News => json!({
                "symbol": self.news_symbol,
                "headlines": g.news.iter().take(40).map(|n| json!({"title": n.title, "source": n.source, "age_min": n.age_min()})).collect::<Vec<_>>(),
                "feed_errors": g.news_errors,
            }),
            Tab::Agent => json!({
                "market_list": tvscan_agent_market(self),
                "picked_stock": self.agent_desk.pick.lock().unwrap().research.as_ref().map(|r| r.context()),
                "agent_watching_pick": g.agent_pick,
                "watching": g.agent_symbol,
                "signal": val(&g.agent_signal, 20),
                "events": g.agent_events.iter().rev().take(30).map(|e| json!({
                    "time": e.time, "symbol": e.symbol, "action": format!("{:?}", e.action), "score": e.score, "note": e.note,
                    "ai_verdict": e.ai.as_ref().map(|a| a.verdict.clone()),
                })).collect::<Vec<_>>(),
            }),
            Tab::Pool | Tab::Learning => {
                drop(g);
                let st = self.pool.state.lock().unwrap().clone();
                let j = self.pool.journal.lock().unwrap();
                json!({
                    "agents": st.agents.iter().map(|a| json!({"role": a.role.label(), "busy": a.busy, "status": a.status, "jobs": a.jobs, "errors": a.errors})).collect::<Vec<_>>(),
                    "cycle_running": st.cycle_running, "training": st.training,
                    "recent_activity": st.activity.iter().take(40).map(|a| format!("[{}] {}: {}", a.role.label(), a.kind, a.text)).collect::<Vec<_>>(),
                    "role_weights": val(&j.weights, 20), "role_stats": val(&j.stats, 20),
                    "recent_entries": val(&j.entries.iter().rev().take(25).collect::<Vec<_>>(), 25),
                    "skill_history": val(&j.skill.iter().rev().take(10).collect::<Vec<_>>(), 10),
                })
            }
            Tab::Trade => json!({
                "broker_status": g.ib_status.as_ref().map(|s| format!("{s:?}")),
                "positions": val(&g.ib_positions, 40),
                "open_orders": val(&g.ib_orders, 40),
                "message": g.ib_msg,
                "order_ticket": { "symbol": self.ticket.symbol, "side": format!("{:?}", self.ticket.side), "type": format!("{:?}", self.ticket.order_type),
                    "qty": self.ticket.quantity, "limit": self.ticket.limit_price, "stop_loss": self.ticket.stop_loss, "take_profit": self.ticket.take_profit },
            }),
            Tab::Agents => match self.agents_tab_context() {
                Some(v) => v,
                None => json!({ "note": "Agents desk: still loading." }),
            },
            Tab::Review => json!({
                "review": g.review.as_ref().map(|r| json!({ "source": r.source, "reviews": val(&r.reviews, 40) })),
            }),
            Tab::Alerts => json!({
                "idea": g.idea.as_ref().map(|i| json!({
                    "symbol": i.symbol, "company": i.company, "price": i.price, "verdict": i.verdict, "confidence": i.confidence,
                    "summary": i.summary, "levels": val(&i.alert, 10),
                    "evidence": i.evidence.iter().map(|e| format!("[{}] {}", e.kind, e.text)).collect::<Vec<_>>(),
                    "backtests": i.backtests.iter().map(bt_row).collect::<Vec<_>>(),
                    "strategies_now": i.strategy_now,
                })),
                "alerts": val(&g.alerts, 30),
            }),
            Tab::Algo => json!({
                "engine_state": val(&g.algo, 30),
                "backtests": g.algo_bt.iter().map(bt_row).collect::<Vec<_>>(),
                "backtest_note": g.algo_bt_note,
                "strategy_library": tvscan::algo::STRATEGIES.iter().map(|s| json!({"key": s.key, "name": s.name, "what": s.what, "rules": s.rules, "best_in": s.best_in})).collect::<Vec<_>>(),
            }),
            Tab::DayTrade => {
                let d = tvscan::daytrade::DayState::load();
                json!({ "status": d.status, "running": d.running, "halted": d.halted, "realised": d.realised(), "open_pnl": d.open_pnl(), "trades": d.trades.iter().filter(|t| !t.id.is_empty()).collect::<Vec<_>>(), "candidates": d.candidates, "backtest": d.backtest, "log": d.log.iter().take(30).collect::<Vec<_>>() })
            }
            Tab::Settings => json!({ "note": "Settings tab: AI provider and key, broker connection, news sources, alerts, Quant Lab. Keys are never shown here." }),
            Tab::License => json!({ "note": "Licence page: tvscan is proprietary software of Rekognition Pty Ltd. Free 4-month trial, then a licence key issued by Rekognition for this computer.", "status": g.license.as_ref().map(|l| l.short()) }),
        }
    }

    /// The panel itself; call before the CentralPanel so it sits on the right of every tab.
    pub(crate) fn ui_assist(&mut self, ctx: &egui::Context) {
        if !self.assist.open {
            return;
        }
        let tab = self.tab;
        let mut send = false;
        egui::SidePanel::right("assist").resizable(true).default_width(400.0).min_width(300.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Ask AI");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Close").clicked() {
                        self.assist.open = false;
                    }
                    if ui.small_button("Clear").clicked() {
                        self.assist.turns.lock().unwrap().clear();
                    }
                });
            });
            ui.label(RichText::new(format!("Knows what is on the {} tab and your setup.", tab_name(tab))).weak().small());

            if !ai::has_credentials(&self.ai_opts()) {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.label(RichText::new("No Claude API key is saved").color(AMBER).strong());
                    ui.label(RichText::new(
                        "Questions will go to the Claude Code command-line tool, which only works if it is logged in. \
                         Add your Anthropic API key in Settings › AI (or run `ant auth login` in a terminal).",
                    ).small());
                    if ui.button("Open Settings").clicked() {
                        self.tab = Tab::Settings;
                    }
                });
            }
            ui.separator();

            egui::TopBottomPanel::bottom("assist_in").show_inside(ui, |ui| {
                ui.add_space(4.0);
                let busy = self.assist.turns.lock().unwrap().last().map(|t| t.a.is_none()).unwrap_or(false);
                let r = ui.add(
                    egui::TextEdit::multiline(&mut self.assist.input)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .hint_text(match tab {
                            Tab::Algo => "e.g. Why hasn't it taken any trades today?",
                            Tab::Quant => "e.g. Which of these plans is strongest and why?",
                            Tab::Flow => "e.g. Is this level being absorbed? Where would you put the stop?",
                            Tab::Trade => "e.g. How much am I risking on my open positions?",
                            Tab::Alerts => "e.g. Should I take this trade?",
                            Tab::Review => "e.g. Which of my positions is the weakest, and why?",
                            _ => "Ask about this tab… (Enter to send, Shift+Enter for a new line)",
                        }),
                );
                let enter = r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
                ui.horizontal(|ui| {
                    if ui.add_enabled(!busy, egui::Button::new("Ask")).clicked() || (enter && !busy) {
                        send = true;
                    }
                    if busy {
                        ui.spinner();
                        ui.label(RichText::new("thinking…").weak());
                    }
                });
            });

            egui::ScrollArea::vertical().auto_shrink([false; 2]).stick_to_bottom(true).show(ui, |ui| {
                let turns = self.assist.turns.lock().unwrap();
                if turns.is_empty() {
                    ui.label(RichText::new("Ask anything about what you see here: what a number means, why the auto-trader did or didn't trade, whether a plan looks sound, what to change in your setup.").weak());
                }
                for t in turns.iter() {
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("You · {}", t.tab)).small().weak());
                    ui.label(RichText::new(&t.q).strong());
                    ui.add_space(2.0);
                    match &t.a {
                        None => {
                            ui.spinner();
                        }
                        Some(Ok(r)) => {
                            markdown(ui, &r.text);
                            for s in r.sources.iter().take(6) {
                                ui.hyperlink(s);
                            }
                            ui.label(RichText::new(format!("{} · {} in / {} out tokens", r.model, r.input_tokens, r.output_tokens)).small().weak());
                        }
                        Some(Err(e)) => {
                            ui.label(RichText::new(e).color(RED));
                        }
                    }
                    ui.separator();
                }
            });
        });

        if let Some(q) = self.assist.queued.take() {
            self.assist.input = q;
            send = true;
        }
        if send {
            let q = self.assist.input.trim().to_string();
            if q.is_empty() {
                return;
            }
            self.assist.input.clear();
            let context = json!({ "tab": tab_name(tab), "on_screen": self.tab_context(tab), "setup": self.setup_context(), "playbook": playbook() });
            let turns = self.assist.turns.clone();
            let history: Vec<(String, String)> = turns
                .lock()
                .unwrap()
                .iter()
                .filter_map(|t| match &t.a {
                    Some(Ok(r)) => Some((t.q.clone(), r.text.clone())),
                    _ => None,
                })
                .collect();
            turns.lock().unwrap().push(Turn { tab: tab_name(tab), q: q.clone(), a: None });
            let (sc, opts, ctx) = (self.sc.clone(), self.ai_opts(), ctx.clone());
            let name = tab_name(tab);
            self.spawn(async move {
                let r = ai::ask_app(sc.http(), &opts, name, &context, &history, &q).await.map_err(|e| format!("{e:#}"));
                if let Some(t) = turns.lock().unwrap().last_mut() {
                    t.a = Some(r);
                }
                ctx.request_repaint();
            });
        }
    }
}

/// The Order flow page as the AI needs it: the plan, the step-by-step instructions, the last
/// candles with their delta, the volume profile, zones and every signal with its outcome.
fn flow_json(r: &tvscan::orderflow::Read) -> Value {
    use tvscan::orderflow::{self, Mode};
    let mk = tvscan::market::Market::of(&r.symbol);
    let when = |t: i64| mk.at(t).format(if r.mode == Mode::Intraday { "%H:%M" } else { "%Y-%m-%d" }).to_string();
    let a = &r.advice;
    json!({
        "symbol": r.symbol,
        "mode": format!("{:?}", r.mode),
        "last_price": r.last,
        "vwap": r.vwap, "vwap_1sd": r.vwap_sd,
        "value_area": { "poc": r.profile.poc, "vah": r.profile.vah, "val": r.profile.val },
        "prior_value_area": r.prior.as_ref().map(|p| json!({ "poc": p.poc, "vah": p.vah, "val": p.val })),
        "current_plan": {
            "stance": format!("{:?}", a.stance), "setup": a.setup, "entry_how": a.entry_how,
            "entry": a.entry, "stop": a.stop, "target1": a.t1, "target2": a.t2, "reward_risk": a.rr, "score": a.score,
            "why": a.why, "exit_rules": a.exit, "what_would_make_it_a_trade": a.watch,
            "beginner_steps_for_100_usd_risk": orderflow::steps(r, 100.0),
        },
        "candles_oldest_first": r.bars.iter().rev().take(24).rev().map(|b| {
            let (sb, ss, _, _) = orderflow::stacked(b);
            json!({ "time": when(b.t), "o": b.o, "h": b.h, "l": b.l, "c": b.c, "volume": b.v, "delta": b.delta.round(),
                    "cum_delta": b.cum_delta.round(), "vwap": b.vwap, "poc": b.poc, "stacked_buy_imbalances": sb, "stacked_sell_imbalances": ss })
        }).collect::<Vec<_>>(),
        "big_trader_zones": r.zones.iter().take(12).map(|z| json!({ "kind": z.kind.label(), "low": z.lo, "high": z.hi, "strength": z.strength.round(), "note": z.note })).collect::<Vec<_>>(),
        "signals_on_chart": r.signals.iter().map(|x| json!({
            "time": when(x.t), "side": if x.long { "LONG" } else { "SHORT" }, "setup": x.setup, "entry": x.entry, "stop": x.stop,
            "target1": x.t1, "target2": x.t2, "reward_risk": x.rr, "score": x.score, "why": x.why, "outcome": x.outcome.label(),
        })).collect::<Vec<_>>(),
        "notes": r.notes,
    })
}

/// Trading rules and strategies the app uses, sent with every question so the AI reasons with
/// the same playbook the screens are built on.
fn playbook() -> Value {
    json!({
        "order_flow_rules": tvscan::orderflow::RULES.iter().map(|(k, v)| json!({"rule": k, "how": v})).collect::<Vec<_>>(),
        "algo_strategies": tvscan::algo::STRATEGIES.iter().map(|s| json!({"name": s.name, "what": s.what, "rules": s.rules, "best_in": s.best_in})).collect::<Vec<_>>(),
        "risk_rules": [
            "Decide the stop-loss before entering; never move it further away.",
            "Risk a fixed small amount per trade (commonly 0.5–1% of the account); shares = dollars at risk / (entry − stop).",
            "Only take trades with reward / risk of 1.5 or better.",
            "Take half off at target 1 and move the stop to break-even; close the rest at target 2 or trail it.",
            "Day trades: no new entries in the first 5 or last 15 minutes; be flat 10 minutes before the close.",
            "Longs are stronger above VWAP and with positive delta; shorts below VWAP with negative delta.",
            "No trade is a valid decision when the rules do not line up.",
        ],
        "glossary_terms": tvscan::orderflow::GLOSSARY.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
    })
}

fn tvscan_agent_market(app: &App) -> &'static str {
    super::agent_ui::MARKETS[app.agent_desk.market].0
}
