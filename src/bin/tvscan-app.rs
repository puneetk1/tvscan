//! tvscan desktop app (macOS): live scanner, daily movers, chart analysis with breakout
//! signals, Claude AI analyst, news sources, background chart agent and IBKR trading.

use eframe::egui::{self, Color32, RichText};
use egui_extras::{Column, TableBuilder};
use egui_plot::{BoxElem, BoxPlot, BoxSpread, HLine, Legend, Line, LineStyle, Plot, PlotPoints, Polygon};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tvscan::ai::{self, AiOptions, AiReport};
use tvscan::bars::Timeframe;
use tvscan::browser::{self, ChartInfo};
use tvscan::config::{Config, MY_STOCKS};
use tvscan::plan::{self, Plan, Stance};
use tvscan::tws::{self, Tws};
use tvscan::display::{earnings_str, human, notify, num};
use tvscan::feeds::Source;
use tvscan::ibkr::{self, Ibkr, LiveOrder, OrderType, Outcome, Position, Side, Ticket};
use tvscan::movers::{self, MoversReport};
use tvscan::news::NewsItem;
use tvscan::pool::{self, Pool, Role};
use tvscan::research::{self, Research};
use tvscan::scanner::{Row, Scanner};
use tvscan::sentiment;
use tvscan::signals::{self, Action, Signal};
use tvscan::skills;

const GREEN: Color32 = Color32::from_rgb(38, 166, 91);
const RED: Color32 = Color32::from_rgb(220, 68, 68);
const AMBER: Color32 = Color32::from_rgb(230, 160, 40);
const BLUE: Color32 = Color32::from_rgb(70, 140, 230);

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1440.0, 920.0]).with_min_inner_size([900.0, 600.0]).with_title("tvscan"),
        ..Default::default()
    };
    eframe::run_native("tvscan", opts, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

// ───────────────────────────── shared state ─────────────────────────────

#[derive(Clone)]
struct AgentEvent {
    time: String,
    symbol: String,
    action: Action,
    score: f64,
    note: String,
    ai: Option<AiReport>,
}

#[derive(Default)]
struct Busy {
    scan: bool,
    movers: bool,
    brief: bool,
    research: bool,
    ai: bool,
    news: bool,
    ibkr: bool,
    plans: bool,
}

#[derive(Default)]
struct Shared {
    busy: Busy,
    scan: Vec<Row>,
    scan_matched: usize,
    scan_time: String,
    scan_prev: Option<HashSet<String>>,
    scan_new: HashSet<String>,
    movers: Option<MoversReport>,
    movers_last_day: String,
    brief: Option<AiReport>,
    research: Option<Research>,
    ai: Option<AiReport>,
    news: Vec<NewsItem>,
    news_errors: Vec<String>,
    chart: Option<ChartInfo>,
    agent_signal: Option<Signal>,
    agent_symbol: String,
    agent_events: Vec<AgentEvent>,
    ib_status: Option<ibkr::Status>,
    ib_accounts: Vec<String>,
    ib_positions: Vec<Position>,
    ib_orders: Vec<LiveOrder>,
    ib_pending: Option<(String, Vec<String>)>,
    ib_msg: String,
    /// Trade plan per bare symbol (My stocks, scan rows, movers, chart), refreshed every 5 min.
    plans: HashMap<String, Plan>,
    plans_full_at: Option<Instant>,
    plans_time: String,
    /// IB Gateway / TWS API connection, when connected.
    tws: Option<Arc<Tws>>,
    tws_port_open: Option<bool>,
    /// Port found by auto-detection, to copy into the Settings form.
    tws_port_change: Option<u16>,
    /// My stocks lookups that finished: (tickers found, what could not be found).
    stocks_added: Option<(Vec<String>, Vec<String>)>,
    errors: Vec<String>,
    /// When the last error happened and when market data last loaded, for the status bar.
    error_at: Option<Instant>,
    data_ok_at: Option<Instant>,
}

type S = Arc<Mutex<Shared>>;

fn lock(s: &S) -> std::sync::MutexGuard<'_, Shared> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

fn err(s: &S, ctx: &egui::Context, e: impl std::fmt::Display) {
    let mut g = lock(s);
    g.errors.push(format!("{} {e}", chrono::Local::now().format("%H:%M:%S")));
    g.error_at = Some(Instant::now());
    let n = g.errors.len();
    if n > 50 {
        g.errors.drain(0..n - 50);
    }
    ctx.request_repaint();
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Dashboard,
    Movers,
    Analyze,
    News,
    Agent,
    Pool,
    Learning,
    Trade,
    Settings,
}

// ───────────────────────────── app ─────────────────────────────

struct App {
    rt: tokio::runtime::Runtime,
    sc: Scanner,
    s: S,
    cfg: Arc<Mutex<Config>>,
    edit: Config,
    tab: Tab,
    profile: Arc<Mutex<String>>,
    symbol: String,
    tf: Timeframe,
    question: String,
    skills: Vec<skills::Skill>,
    news_symbol: String,
    new_src_name: String,
    new_src_url: String,
    api_key_input: String,
    has_key: bool,
    // trade form
    ticket: Ticket,
    use_stop: bool,
    use_target: bool,
    account: String,
    review_open: bool,
    review_ack: bool,
    settings_msg: String,
    pool: Pool,
    show_passed: bool,
    stock_input: String,
    news_mine_only: bool,
    /// Symbol clicked somewhere that should open in Analyze on the next frame.
    pending_open: Option<String>,
    plans_kick: Arc<tokio::sync::Notify>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (cfg, _) = Config::load(None).unwrap_or_else(|_| (Config::default(), String::new()));
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().expect("tokio runtime");
        let sc = Scanner::new().expect("http client");
        let s: S = Arc::new(Mutex::new(Shared::default()));
        let profile = Arc::new(Mutex::new(cfg.general.default_profile.clone()));
        let cfg_a = Arc::new(Mutex::new(cfg.clone()));
        let skills = skills::discover(&cfg.claude);
        let ctx = cc.egui_ctx.clone();
        ctx.set_visuals(egui::Visuals::dark());
        let pool = Pool::new(sc.clone(), &cfg.pool);

        let app = Self {
            rt,
            sc,
            s,
            cfg: cfg_a,
            edit: cfg,
            tab: Tab::Dashboard,
            profile,
            symbol: String::new(),
            tf: Timeframe::Daily,
            question: String::new(),
            skills,
            news_symbol: String::new(),
            new_src_name: String::new(),
            new_src_url: String::new(),
            api_key_input: String::new(),
            has_key: ai::credential().is_some(),
            ticket: Ticket {
                symbol: String::new(),
                side: Side::Buy,
                quantity: 1.0,
                order_type: OrderType::Limit,
                limit_price: None,
                stop_loss: None,
                take_profit: None,
                tif: "DAY".into(),
            },
            use_stop: true,
            use_target: true,
            account: String::new(),
            review_open: false,
            review_ack: false,
            settings_msg: String::new(),
            pool,
            show_passed: false,
            stock_input: String::new(),
            news_mine_only: false,
            pending_open: None,
            plans_kick: Arc::new(tokio::sync::Notify::new()),
        };
        app.start_background(ctx);
        app
    }

    // ───────── background loops ─────────

    fn start_background(&self, ctx: egui::Context) {
        // 1. live scanner
        {
            let (sc, s, cfg, profile, ctx) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), self.profile.clone(), ctx.clone());
            self.rt.spawn(async move {
                loop {
                    run_scan(&sc, &s, &cfg, &profile, &ctx).await;
                    let secs = cfg.lock().unwrap().general.refresh_secs.max(10);
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                }
            });
        }
        // 2. chart agent
        {
            let (sc, s, cfg, ctx) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), ctx.clone());
            self.rt.spawn(async move {
                let mut last_run = Instant::now() - Duration::from_secs(3600);
                let mut last_action: Option<(String, Action)> = None;
                loop {
                    let c = cfg.lock().unwrap().clone();
                    let bc = c.browser.clone();
                    let chart = tokio::task::spawn_blocking(move || browser::find_chart_tab().map(|t| browser::read_chart(&bc, t)))
                        .await
                        .ok()
                        .flatten();
                    let sym = chart.as_ref().and_then(|x| x.symbol.clone());
                    {
                        let mut g = lock(&s);
                        g.chart = chart;
                    }
                    ctx.request_repaint();
                    if c.ai.auto_agent {
                        if let Some(sym) = sym {
                            let changed = lock(&s).agent_symbol != sym;
                            if changed || last_run.elapsed() >= Duration::from_secs(c.ai.agent_interval_min.max(1) * 60) {
                                last_run = Instant::now();
                                match research::run(&sc, &c.news_sources, &sym, Timeframe::Daily).await {
                                    Ok(r) => {
                                        let sig = r.signal.clone();
                                        let key = (sym.clone(), sig.action);
                                        let flipped = last_action.as_ref() != Some(&key);
                                        let mut ev = AgentEvent {
                                            time: chrono::Local::now().format("%H:%M:%S").to_string(),
                                            symbol: r.ticker.clone(),
                                            action: sig.action,
                                            score: sig.score,
                                            note: sig.reasons.iter().chain(sig.warnings.iter()).take(3).cloned().collect::<Vec<_>>().join(" · "),
                                            ai: None,
                                        };
                                        if flipped && matches!(sig.action, Action::BuyBreakout | Action::SellBreakdown) {
                                            notify("tvscan agent", &format!("{} {} (score {:.0})", r.ticker, sig.action.label(), sig.score));
                                            if c.ai.agent_uses_claude {
                                                let opts = AiOptions { model: c.ai.model.clone(), effort: c.ai.effort.clone(), web_search: c.ai.web_search };
                                                let q = format!("The tvscan agent flagged {} as {}. Confirm or reject it.", r.ticker, sig.action.label());
                                                if let Ok(rep) = ai::analyze(sc.http(), &opts, None, &r.context(), &q).await {
                                                    ev.ai = Some(rep);
                                                }
                                            }
                                        }
                                        let mut g = lock(&s);
                                        g.agent_symbol = sym.clone();
                                        g.agent_signal = Some(sig);
                                        if flipped {
                                            g.agent_events.insert(0, ev);
                                            g.agent_events.truncate(200);
                                        }
                                        last_action = Some(key);
                                    }
                                    Err(e) => err(&s, &ctx, format!("agent: {e:#}")),
                                }
                                ctx.request_repaint();
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(15)).await;
                }
            });
        }
        // 3. daily movers scheduler (weekdays at the configured New York time; also once at startup)
        {
            let (sc, s, cfg, ctx) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), ctx.clone());
            self.rt.spawn(async move {
                run_movers(&sc, &s, &cfg, &ctx, false).await;
                loop {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    let c = cfg.lock().unwrap().clone();
                    if !c.daily.enabled {
                        continue;
                    }
                    use chrono::{Datelike, Timelike};
                    let ny = chrono::Utc::now().with_timezone(&chrono_tz::America::New_York);
                    let today = ny.format("%Y-%m-%d").to_string();
                    let weekday = !matches!(ny.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun);
                    let (h, m) = c.daily.time_et.split_once(':').and_then(|(h, m)| Some((h.parse::<u32>().ok()?, m.parse::<u32>().ok()?))).unwrap_or((8, 45));
                    let due = ny.hour() * 60 + ny.minute() >= h * 60 + m;
                    let done = lock(&s).movers_last_day == today;
                    if weekday && due && !done {
                        lock(&s).movers_last_day = today;
                        run_movers(&sc, &s, &cfg, &ctx, c.daily.ai_brief).await;
                        notify("tvscan", "Today's movers are ready");
                    }
                }
            });
        }
        // 5. multi-agent pool: a cycle every interval_min minutes
        {
            let (p, s, cfg, ctx) = (self.pool.clone(), self.s.clone(), self.cfg.clone(), ctx.clone());
            self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(20)).await;
                loop {
                    let c = cfg.lock().unwrap().clone();
                    if c.pool.enabled {
                        let chart = lock(&s).chart.as_ref().and_then(|x| x.symbol.clone());
                        let es = p.cycle(&c, chart).await;
                        let props: Vec<String> = es.iter().filter(|e| e.proposed).map(|e| format!("{} {}", e.side, e.symbol)).collect();
                        if !props.is_empty() && c.general.notify {
                            notify("tvscan agent pool", &format!("Trade proposals: {}", props.join(", ")));
                        }
                        ctx.request_repaint();
                    }
                    tokio::time::sleep(Duration::from_secs(c.pool.interval_min.max(1) * 60)).await;
                }
            });
        }
        // 6. Learner: grade past calls hourly, retrain the model when stale
        {
            let (p, cfg, ctx) = (self.pool.clone(), self.cfg.clone(), ctx.clone());
            self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                loop {
                    let c = cfg.lock().unwrap().clone();
                    if c.pool.enabled {
                        let _ = p.learn().await;
                        if p.model_stale(&c.pool) {
                            let _ = p.retrain(&c).await;
                        }
                        ctx.request_repaint();
                    }
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                }
            });
        }
        // 4. IBKR keep-alive
        {
            let (s, cfg) = (self.s.clone(), self.cfg.clone());
            self.rt.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    let connected = lock(&s).ib_status.as_ref().map(|x| x.authenticated).unwrap_or(false);
                    let c = cfg.lock().unwrap().ibkr.clone();
                    if connected && c.mode == "web" {
                        if let Ok(ib) = Ibkr::new(&c) {
                            let _ = ib.tickle().await;
                        }
                    }
                }
            });
        }
        // 5. Trade plans for My stocks, the scan, movers and the chart
        {
            let (sc, s, cfg, ctx, kick) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), ctx.clone(), self.plans_kick.clone());
            self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                loop {
                    refresh_plans(&sc, &s, &cfg, &ctx).await;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                        _ = kick.notified() => {}
                    }
                }
            });
        }
        // 6. IB Gateway / TWS: notice when it starts and connect (read-only until you confirm an order)
        {
            let (s, cfg, ctx, sc) = (self.s.clone(), self.cfg.clone(), ctx.clone(), self.sc.clone());
            self.rt.spawn(async move {
                loop {
                    let c = cfg.lock().unwrap().ibkr.clone();
                    if c.mode == "tws" {
                        // Follow IB Gateway to whichever API port it is listening on.
                        let mut c = c;
                        let found = tws::detect(&c).await;
                        if let Some(p) = found.filter(|p| *p != c.tws_port) {
                            c.tws_port = p;
                            cfg.lock().unwrap().ibkr.tws_port = p;
                            lock(&s).tws_port_change = Some(p);
                        }
                        let open = found.is_some();
                        let (have, alive) = {
                            let g = lock(&s);
                            (g.tws.is_some(), g.tws.as_ref().map(|t| t.is_connected()).unwrap_or(false))
                        };
                        lock(&s).tws_port_open = Some(open);
                        if open && (!have || !alive) && !lock(&s).busy.ibkr {
                            tws_connect(&s, &c, &sc, &ctx, true).await;
                        } else if !open && have {
                            let mut g = lock(&s);
                            g.tws = None;
                            g.ib_status = None;
                            g.ib_msg = format!("IB Gateway closed: nothing listening on {}:{} any more.", c.tws_host, c.tws_port);
                        }
                        ctx.request_repaint();
                    }
                    tokio::time::sleep(Duration::from_secs(20)).await;
                }
            });
        }
    }

    fn spawn<F: std::future::Future<Output = ()> + Send + 'static>(&self, f: F) {
        self.rt.spawn(f);
    }

    fn cfg(&self) -> Config {
        self.cfg.lock().unwrap().clone()
    }

    fn ai_opts(&self) -> AiOptions {
        let c = self.cfg();
        AiOptions { model: c.ai.model, effort: c.ai.effort, web_search: c.ai.web_search }
    }

    // ───────── actions ─────────

    fn analyze(&mut self, ctx: &egui::Context, symbol: String) {
        let symbol = symbol.trim().to_string();
        if symbol.is_empty() {
            return;
        }
        self.symbol = symbol.clone();
        self.tab = Tab::Analyze;
        let (sc, s, ctx, tf, sources) = (self.sc.clone(), self.s.clone(), ctx.clone(), self.tf, self.cfg().news_sources);
        {
            let mut g = lock(&s);
            g.busy.research = true;
            g.ai = None;
        }
        self.spawn(async move {
            let r = research::run(&sc, &sources, &symbol, tf).await;
            let mut g = lock(&s);
            g.busy.research = false;
            match r {
                Ok(r) => g.research = Some(r),
                Err(e) => {
                    // Don't leave the previous stock on screen under the new name.
                    g.research = None;
                    drop(g);
                    err(&s, &ctx, format!("analyze {symbol}: {e:#}"));
                }
            }
            ctx.request_repaint();
        });
    }

    fn ask_claude(&mut self, ctx: &egui::Context) {
        let g = lock(&self.s);
        let Some(r) = g.research.as_ref() else { return };
        let context = r.context();
        let ticker = r.ticker.clone();
        drop(g);
        let c = self.cfg();
        let skill = skills::find(&self.skills, &c.ai.skill).and_then(|sk| sk.body().ok().map(|b| (sk.name.clone(), b)));
        let q = if self.question.trim().is_empty() { format!("Analyse {ticker} for a breakout trade today.") } else { self.question.clone() };
        let (sc, s, ctx, opts) = (self.sc.clone(), self.s.clone(), ctx.clone(), self.ai_opts());
        lock(&s).busy.ai = true;
        self.spawn(async move {
            let rep = ai::analyze(sc.http(), &opts, skill.as_ref().map(|(n, b)| (n.as_str(), b.as_str())), &context, &q).await;
            let mut g = lock(&s);
            g.busy.ai = false;
            match rep {
                Ok(r) => g.ai = Some(r),
                Err(e) => {
                    drop(g);
                    err(&s, &ctx, format!("Claude: {e:#}"));
                }
            }
            ctx.request_repaint();
        });
    }

    fn load_news(&self, ctx: &egui::Context) {
        let (sc, s, ctx, sources) = (self.sc.clone(), self.s.clone(), ctx.clone(), self.cfg().news_sources);
        let sym = self.news_symbol.trim().to_uppercase();
        lock(&s).busy.news = true;
        self.spawn(async move {
            let known: HashSet<String> = lock(&s).scan.iter().map(|r| r.symbol.clone()).collect();
            let (items, errors) = tvscan::feeds::gather(sc.http(), &sources, (!sym.is_empty()).then_some(sym.as_str()), &known).await;
            let mut g = lock(&s);
            g.news = items;
            g.news_errors = errors;
            g.busy.news = false;
            ctx.request_repaint();
        });
    }

    /// Headlines for several symbols at once (My stocks), merged newest first.
    fn load_news_many(&self, ctx: &egui::Context, symbols: Vec<String>) {
        let (sc, s, ctx, sources) = (self.sc.clone(), self.s.clone(), ctx.clone(), self.cfg().news_sources);
        lock(&s).busy.news = true;
        self.spawn(async move {
            let known: HashSet<String> = symbols.iter().map(|t| tvscan::scanner::bare(t)).collect();
            let sem = Arc::new(tokio::sync::Semaphore::new(6));
            let mut set = tokio::task::JoinSet::new();
            for sym in symbols {
                let (sc, sources, known, sem) = (sc.clone(), sources.clone(), known.clone(), sem.clone());
                set.spawn(async move {
                    let _p = sem.acquire_owned().await;
                    tvscan::feeds::gather(sc.http(), &sources, Some(&sym), &known).await
                });
            }
            let (mut items, mut errors): (Vec<NewsItem>, Vec<String>) = (vec![], vec![]);
            let mut seen = HashSet::new();
            while let Some(Ok((v, e))) = set.join_next().await {
                for n in v {
                    if seen.insert(n.title.to_lowercase()) {
                        items.push(n);
                    }
                }
                for x in e {
                    if !errors.contains(&x) {
                        errors.push(x);
                    }
                }
            }
            items.sort_by(|a, b| b.published.cmp(&a.published));
            let mut g = lock(&s);
            g.news = items;
            g.news_errors = errors;
            g.busy.news = false;
            ctx.request_repaint();
        });
    }

    fn ib(&self) -> Option<Ibkr> {
        Ibkr::new(&self.cfg().ibkr).ok()
    }

    fn ib_refresh(&self, ctx: &egui::Context) {
        let c = self.cfg().ibkr;
        if c.mode == "tws" {
            let (s, sc, ctx) = (self.s.clone(), self.sc.clone(), ctx.clone());
            self.spawn(async move {
                let mut c = c;
                if let Some(p) = tws::detect(&c).await {
                    c.tws_port = p;
                }
                tws_connect(&s, &c, &sc, &ctx, false).await;
            });
            return;
        }
        let Some(ib) = self.ib() else { return };
        let (s, ctx, acct) = (self.s.clone(), ctx.clone(), self.account.clone());
        lock(&s).busy.ibkr = true;
        self.spawn(async move {
            let st = ib.status().await;
            let mut msg = String::new();
            let (mut accts, mut pos, mut ords) = (vec![], vec![], vec![]);
            match &st {
                Ok(x) if x.authenticated => {
                    accts = ib.accounts().await.unwrap_or_default();
                    let a = if acct.is_empty() { accts.first().cloned().unwrap_or_default() } else { acct };
                    if !a.is_empty() {
                        pos = ib.positions(&a).await.unwrap_or_default();
                    }
                    ords = ib.orders().await.unwrap_or_default();
                }
                Ok(_) => msg = "Gateway is running but not logged in. Open it in your browser and log in.".into(),
                Err(e) => msg = format!("{e:#}"),
            }
            let mut g = lock(&s);
            g.ib_status = st.ok();
            g.ib_accounts = accts;
            g.ib_positions = pos;
            g.ib_orders = ords;
            g.ib_msg = msg;
            g.busy.ibkr = false;
            ctx.request_repaint();
        });
    }

    fn ib_place(&mut self, ctx: &egui::Context) {
        let mut t = self.ticket.clone();
        if !self.use_stop {
            t.stop_loss = None;
        }
        if !self.use_target {
            t.take_profit = None;
        }
        if self.cfg().ibkr.mode == "tws" {
            let Some(tw) = lock(&self.s).tws.clone() else {
                lock(&self.s).ib_msg = "Not connected to IB Gateway.".into();
                return;
            };
            let (s, ctx2, acct, sc) = (self.s.clone(), ctx.clone(), self.account.clone(), self.sc.clone());
            lock(&s).busy.ibkr = true;
            self.spawn(async move {
                let r = tw.place(&acct, &t).await;
                apply_outcome(&s, &ctx2, r, &t.describe());
                tws_load(&s, &tw, &sc, &acct).await;
                ctx2.request_repaint();
            });
            return;
        }
        let Some(ib) = self.ib() else { return };
        let (s, ctx2, acct) = (self.s.clone(), ctx.clone(), self.account.clone());
        lock(&s).busy.ibkr = true;
        let me_ctx = ctx.clone();
        self.spawn(async move {
            let r = ib.place(&acct, &t).await;
            apply_outcome(&s, &ctx2, r, &t.describe());
            me_ctx.request_repaint();
        });
    }

    fn ib_confirm(&self, ctx: &egui::Context, reply_id: String) {
        let Some(ib) = self.ib() else { return };
        let (s, ctx) = (self.s.clone(), ctx.clone());
        lock(&s).ib_pending = None;
        self.spawn(async move {
            let r = ib.confirm(&reply_id).await;
            apply_outcome(&s, &ctx, r, "order");
        });
    }
}

fn stance_color(st: Stance) -> Color32 {
    match st {
        Stance::Enter => GREEN,
        Stance::Upcoming => BLUE,
        Stance::Wait => Color32::GRAY,
        Stance::StayAway => AMBER,
        Stance::Exit => RED,
    }
}

/// "entry / stop / target", or the exit level when there is no trade.
fn plan_levels(p: &Plan) -> String {
    match (p.stance, p.entry, p.stop, p.target) {
        (Stance::Enter | Stance::Upcoming, Some(e), Some(s), Some(t)) => format!("{e:.2} / {s:.2} / {t:.2}"),
        (Stance::Upcoming, _, _, _) => p.trigger.map(|t| format!("trigger {t:.2}")).unwrap_or_default(),
        _ => format!("exit < {:.2}", p.exit_below),
    }
}

/// Small coloured stance tag; hover shows the full plan.
fn plan_tag(ui: &mut egui::Ui, p: &Plan) -> egui::Response {
    let r = ui.label(RichText::new(p.stance.label()).color(stance_color(p.stance)).strong().small());
    let mut tip = p.headline.clone();
    if let (Some(e), Some(s), Some(t)) = (p.entry, p.stop, p.target) {
        tip.push_str(&format!("\nEntry {e:.2} · stop {s:.2} · target {t:.2}"));
    }
    tip.push_str(&format!("\nHolders: exit on a close below {:.2}", p.exit_below));
    for w in &p.why {
        tip.push_str(&format!("\n• {w}"));
    }
    r.on_hover_text(tip)
}

/// Keep plans fresh: missing symbols right away, everything every 5 minutes.
async fn refresh_plans(sc: &Scanner, s: &S, cfg: &Arc<Mutex<Config>>, ctx: &egui::Context) {
    let mine = cfg.lock().unwrap().my_stocks();
    let (mut want, mut earnings, have, full_due) = {
        let g = lock(s);
        let mut want: Vec<String> = vec![];
        let mut earnings: HashMap<String, i64> = HashMap::new();
        for r in g.scan.iter().chain(g.movers.iter().flat_map(|m| m.movers.iter().map(|x| &x.row))) {
            want.push(r.ticker.clone());
            if let Some(e) = r.earnings_ts {
                earnings.insert(r.symbol.clone(), e);
            }
        }
        if let Some(sym) = g.chart.as_ref().and_then(|c| c.symbol.clone()) {
            want.push(sym);
        }
        let have: HashSet<String> = g.plans.keys().cloned().collect();
        let due = g.plans_full_at.map(|t| t.elapsed() >= Duration::from_secs(300)).unwrap_or(true);
        (want, earnings, have, due)
    };
    // My stocks: resolve exchange + earnings date once per refresh.
    if !mine.is_empty() && (full_due || mine.iter().any(|m| !have.contains(&tvscan::scanner::bare(m)))) {
        for r in sc.quotes(&mine).await.unwrap_or_default() {
            if let Some(e) = r.earnings_ts {
                earnings.insert(r.symbol.clone(), e);
            }
            want.insert(0, r.ticker.clone());
        }
        for m in &mine {
            if !want.iter().any(|w| tvscan::scanner::bare(w) == tvscan::scanner::bare(m)) {
                want.insert(0, m.clone());
            }
        }
    }
    let mut seen = HashSet::new();
    want.retain(|w| seen.insert(tvscan::scanner::bare(w)));
    want.truncate(90);
    let todo: Vec<String> = if full_due { want.clone() } else { want.iter().filter(|w| !have.contains(&tvscan::scanner::bare(w))).cloned().collect() };
    if todo.is_empty() {
        return;
    }
    lock(s).busy.plans = true;
    let (plans, errors) = plan::for_tickers(sc, &todo, &earnings).await;
    let mut g = lock(s);
    for p in plans {
        g.plans.insert(p.symbol.clone(), p);
    }
    for (t, e) in errors {
        if mine.iter().any(|m| tvscan::scanner::bare(m) == t) {
            g.errors.push(format!("{} plan for {t}: {e}", chrono::Local::now().format("%H:%M:%S")));
            g.error_at = Some(Instant::now());
        }
    }
    if full_due {
        g.plans_full_at = Some(Instant::now());
    }
    g.plans_time = chrono::Local::now().format("%H:%M").to_string();
    g.busy.plans = false;
    ctx.request_repaint();
}

/// Connect to IB Gateway / TWS and load accounts, positions and orders.
async fn tws_connect(s: &S, c: &ibkr::IbkrCfg, sc: &Scanner, ctx: &egui::Context, quiet: bool) {
    lock(s).busy.ibkr = true;
    ctx.request_repaint();
    let reuse = lock(s).tws.clone().filter(|t| t.is_connected());
    let r = match reuse {
        Some(t) => Ok(t),
        None => Tws::connect(c).await.map(Arc::new),
    };
    match r {
        Ok(t) => {
            {
                let mut g = lock(s);
                g.tws = Some(t.clone());
                g.ib_status = Some(t.status());
                g.ib_msg = String::new();
            }
            tws_load(s, &t, sc, &c.account).await;
        }
        Err(e) => {
            let mut g = lock(s);
            g.tws = None;
            g.ib_status = None;
            if !quiet {
                g.ib_msg = format!("{e:#}");
            }
        }
    }
    lock(s).busy.ibkr = false;
    ctx.request_repaint();
}

async fn tws_load(s: &S, t: &Tws, sc: &Scanner, pref_account: &str) {
    let accts = t.accounts().await.unwrap_or_default();
    let acct = if !pref_account.is_empty() && accts.iter().any(|a| a == pref_account) { pref_account.to_string() } else { accts.first().cloned().unwrap_or_default() };
    let mut pos = t.positions(&acct).await.unwrap_or_default();
    let ords = t.orders().await.unwrap_or_default();
    // TWS positions carry no market price: fill it from live quotes.
    if !pos.is_empty() {
        let syms: Vec<String> = pos.iter().map(|p| p.symbol.clone()).collect();
        let q = sc.quotes(&syms).await.unwrap_or_default();
        for p in pos.iter_mut() {
            if let Some(px) = q.iter().find(|r| r.symbol == p.symbol).and_then(|r| r.close) {
                p.market_price = px;
                p.market_value = px * p.quantity;
                p.unrealized_pnl = (px - p.avg_cost) * p.quantity;
            }
        }
    }
    let mut g = lock(s);
    g.ib_status = Some(t.status());
    g.ib_accounts = accts;
    g.ib_positions = pos;
    g.ib_orders = ords;
}

fn apply_outcome(s: &S, ctx: &egui::Context, r: anyhow::Result<Outcome>, what: &str) {
    let mut g = lock(s);
    g.busy.ibkr = false;
    match r {
        Ok(Outcome::NeedsConfirm { reply_id, messages }) => g.ib_pending = Some((reply_id, messages)),
        Ok(Outcome::Placed { order_id, status }) => {
            g.ib_msg = format!("Order {order_id} {status}: {what}");
            notify("tvscan", &g.ib_msg.clone());
        }
        Err(e) => g.ib_msg = format!("Order failed: {e:#}"),
    }
    ctx.request_repaint();
}

async fn run_scan(sc: &Scanner, s: &S, cfg: &Arc<Mutex<Config>>, profile: &Arc<Mutex<String>>, ctx: &egui::Context) {
    let c = cfg.lock().unwrap().clone();
    let name = profile.lock().unwrap().clone();
    let Ok((_, p)) = c.profile(Some(&name)) else { return };
    lock(s).busy.scan = true;
    ctx.request_repaint();
    match sc.scan(&p).await {
        Ok((matched, rows)) => {
            let mut g = lock(s);
            let cur: HashSet<String> = rows.iter().map(|r| r.ticker.clone()).collect();
            let new: HashSet<String> = g.scan_prev.as_ref().map(|p| cur.difference(p).cloned().collect()).unwrap_or_default();
            if !new.is_empty() && c.general.notify && g.scan_prev.is_some() {
                let names: Vec<String> = rows.iter().filter(|r| new.contains(&r.ticker)).map(|r| r.symbol.clone()).collect();
                notify("tvscan scanner", &format!("New in {name}: {}", names.join(", ")));
            }
            g.scan_prev = Some(cur);
            g.scan_new = new;
            g.scan = rows;
            g.scan_matched = matched;
            g.scan_time = chrono::Local::now().format("%H:%M:%S").to_string();
            g.data_ok_at = Some(Instant::now());
            g.busy.scan = false;
        }
        Err(e) => {
            lock(s).busy.scan = false;
            err(s, ctx, format!("scan: {e:#}"));
        }
    }
    ctx.request_repaint();
}

async fn run_movers(sc: &Scanner, s: &S, cfg: &Arc<Mutex<Config>>, ctx: &egui::Context, brief: bool) {
    let c = cfg.lock().unwrap().clone();
    lock(s).busy.movers = true;
    ctx.request_repaint();
    let opt = movers::Options { universe: c.daily.universe.clone(), max_results: c.daily.max_results, news_hours: 18, always: c.my_stocks() };
    match movers::scan(sc, &c.news_sources, &opt).await {
        Ok(rep) => {
            let json = serde_json::to_value(&rep.movers).unwrap_or_default();
            {
                let mut g = lock(s);
                g.movers = Some(rep);
                g.busy.movers = false;
            }
            ctx.request_repaint();
            if brief {
                run_brief(sc, s, &c, ctx, json).await;
            }
        }
        Err(e) => {
            lock(s).busy.movers = false;
            err(s, ctx, format!("movers: {e:#}"));
        }
    }
}

async fn run_brief(sc: &Scanner, s: &S, c: &Config, ctx: &egui::Context, movers: serde_json::Value) {
    lock(s).busy.brief = true;
    ctx.request_repaint();
    let opts = AiOptions { model: c.ai.model.clone(), effort: c.ai.effort.clone(), web_search: c.ai.web_search };
    let r = ai::movers_brief(sc.http(), &opts, &movers).await;
    let mut g = lock(s);
    g.busy.brief = false;
    match r {
        Ok(b) => g.brief = Some(b),
        Err(e) => {
            drop(g);
            err(s, ctx, format!("brief: {e:#}"));
        }
    }
    ctx.request_repaint();
}

// ───────────────────────────── UI helpers ─────────────────────────────

fn pct(ui: &mut egui::Ui, v: Option<f64>) {
    match v {
        Some(x) => {
            ui.label(RichText::new(format!("{x:+.2}%")).color(if x >= 0.0 { GREEN } else { RED }));
        }
        None => {
            ui.label("-");
        }
    }
}

fn action_color(a: Action) -> Color32 {
    match a {
        Action::BuyBreakout => GREEN,
        Action::SellBreakdown => RED,
        Action::Avoid => AMBER,
        Action::Watch => BLUE,
        Action::Neutral => Color32::GRAY,
    }
}

fn mood_color(score: f64) -> Color32 {
    if score >= 12.0 {
        GREEN
    } else if score <= -12.0 {
        RED
    } else {
        Color32::GRAY
    }
}

fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new().fill(color).corner_radius(4).inner_margin(egui::Margin::symmetric(6, 2)).show(ui, |ui| {
        ui.label(RichText::new(text).color(Color32::BLACK).strong());
    });
}

/// Minimal markdown: headings / bold lines, bullets, links.
fn markdown(ui: &mut egui::Ui, text: &str) {
    for line in text.lines() {
        let t = line.trim_end();
        if t.is_empty() {
            ui.add_space(4.0);
        } else if let Some(h) = t.strip_prefix("#").map(|x| x.trim_start_matches('#').trim()) {
            ui.label(RichText::new(h).strong().size(16.0));
        } else if t.starts_with("**") && t.ends_with("**") && t.len() > 4 {
            ui.label(RichText::new(t.trim_matches('*')).strong());
        } else if let Some(b) = t.trim_start().strip_prefix("- ").or(t.trim_start().strip_prefix("* ")) {
            ui.horizontal_wrapped(|ui| {
                ui.label("•");
                ui.label(b.replace("**", ""));
            });
        } else {
            ui.label(t.replace("**", ""));
        }
    }
}

// ───────────────────────────── eframe ─────────────────────────────

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_secs(2));

        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("tvscan").strong().size(18.0).color(AMBER));
                ui.separator();
                for (t, name) in [
                    (Tab::Dashboard, "Dashboard"),
                    (Tab::Movers, "Today's Movers"),
                    (Tab::Analyze, "Analyze"),
                    (Tab::News, "News"),
                    (Tab::Agent, "AI Agent"),
                    (Tab::Pool, "Agent Pool"),
                    (Tab::Learning, "Learning"),
                    (Tab::Trade, "Trade (IBKR)"),
                    (Tab::Settings, "Settings"),
                ] {
                    ui.selectable_value(&mut self.tab, t, name);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let g = lock(&self.s);
                    if let Some(c) = &g.chart {
                        let sym = c.symbol.clone().unwrap_or_else(|| "?".into());
                        ui.label(RichText::new(format!("Chart: {sym} {}", num(c.price, 2))).color(AMBER));
                    } else {
                        ui.label(RichText::new("No TradingView chart").weak());
                    }
                    let b = &g.busy;
                    if b.scan || b.movers || b.research || b.ai || b.news || b.brief || b.ibkr {
                        ui.spinner();
                    }
                });
            });
            ui.add_space(4.0);
        });

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            let g = lock(&self.s);
            ui.horizontal(|ui| {
                // An error stays up until data loads again (or for 2 minutes), so a past
                // network blip doesn't look like the app is still disconnected.
                let recovered = matches!((g.error_at, g.data_ok_at), (Some(e), Some(ok)) if ok > e);
                let recent = g.error_at.map(|t| t.elapsed() < Duration::from_secs(120)).unwrap_or(false);
                match g.errors.last() {
                    Some(e) if recent && !recovered => {
                        ui.label(RichText::new(e).color(RED).small());
                    }
                    _ => {
                        let state = match (g.data_ok_at, g.error_at) {
                            (Some(_), _) if g.data_ok_at > g.error_at || g.error_at.is_none() => {
                                RichText::new(format!("● Market data connected · updated {}", g.scan_time)).color(GREEN)
                            }
                            (_, Some(_)) => RichText::new("● Market data not reachable: retrying").color(AMBER),
                            _ => RichText::new("● Connecting…").weak(),
                        };
                        ui.label(state.small());
                        ui.label(RichText::new("· TradingView & Yahoo (may be delayed). Research only, not investment advice.").small().weak());
                    }
                }
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Dashboard => self.ui_dashboard(ui, ctx),
            Tab::Movers => self.ui_movers(ui, ctx),
            Tab::Analyze => self.ui_analyze(ui, ctx),
            Tab::News => self.ui_news(ui, ctx),
            Tab::Agent => self.ui_agent(ui, ctx),
            Tab::Pool => self.ui_pool(ui, ctx),
            Tab::Learning => self.ui_learning(ui, ctx),
            Tab::Trade => self.ui_trade(ui, ctx),
            Tab::Settings => self.ui_settings(ui, ctx),
        });

        self.ui_order_windows(ctx);
        if let Some(sym) = self.pending_open.take() {
            self.analyze(ctx, sym);
        }
    }
}

// ───────────────────────────── tabs ─────────────────────────────

impl App {
    fn ui_dashboard(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let c = self.cfg();
        ui.horizontal(|ui| {
            ui.heading("Live scanner");
            let mut p = self.profile.lock().unwrap().clone();
            let before = p.clone();
            let shown = if p == MY_STOCKS { "My stocks".to_string() } else { p.clone() };
            egui::ComboBox::from_id_salt("profile").selected_text(shown).show_ui(ui, |ui| {
                ui.selectable_value(&mut p, MY_STOCKS.to_string(), RichText::new("My stocks").strong()).on_hover_text("Exactly the stocks you added below");
                for (name, prof) in &c.profiles {
                    ui.selectable_value(&mut p, name.clone(), name).on_hover_text(&prof.description);
                }
            });
            if p != before {
                *self.profile.lock().unwrap() = p;
                lock(&self.s).scan_prev = None;
            }
            if ui.button("⟳ Refresh").clicked() {
                let (sc, s, cfg, prof, ctx) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), self.profile.clone(), ctx.clone());
                self.spawn(async move { run_scan(&sc, &s, &cfg, &prof, &ctx).await });
            }
            let g = lock(&self.s);
            ui.label(RichText::new(format!("{} matches · updated {} · every {}s", g.scan_matched, g.scan_time, c.general.refresh_secs)).weak());
            if g.busy.plans {
                ui.spinner();
                ui.label(RichText::new("updating trade plans…").weak());
            } else if !g.plans_time.is_empty() {
                ui.label(RichText::new(format!("· plans {}", g.plans_time)).weak());
            }
        });
        self.ui_my_stocks(ui, ctx);

        // Agent card
        {
            let g = lock(&self.s);
            if let Some(sig) = &g.agent_signal {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("AI agent · TradingView chart").weak());
                        ui.label(RichText::new(&sig.symbol).strong().size(16.0));
                        badge(ui, sig.action.label(), action_color(sig.action));
                        ui.label(format!("score {:.0}/100", sig.score));
                        if let (Some(e), Some(st), Some(t)) = (sig.entry, sig.stop, sig.target) {
                            ui.label(format!("entry {e:.2} · stop {st:.2} · target {t:.2}"));
                        }
                        ui.label(format!("breakout > {:.2} · breakdown < {:.2}", sig.breakout_level, sig.breakdown_level));
                    });
                    if let Some(p) = g.plans.get(&sig.symbol) {
                        ui.horizontal_wrapped(|ui| {
                            plan_tag(ui, p);
                            ui.label(RichText::new(&p.headline).small());
                        });
                    }
                });
            }
        }

        let (rows, new) = {
            let g = lock(&self.s);
            (g.scan.clone(), g.scan_new.clone())
        };
        let mine: HashSet<String> = c.my_stocks().iter().map(|t| tvscan::scanner::bare(t)).collect();
        let plans = lock(&self.s).plans.clone();
        if rows.is_empty() && *self.profile.lock().unwrap() == MY_STOCKS {
            ui.label(RichText::new("My stocks is empty: type tickers in the box above and press Add.").color(AMBER));
        }
        let mut open: Option<String> = None;
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .column(Column::exact(28.0))
            .column(Column::auto().at_least(60.0))
            .column(Column::auto().at_least(78.0))
            .columns(Column::auto().at_least(64.0), 9)
            .column(Column::auto().at_least(150.0))
            .column(Column::remainder())
            .header(22.0, |mut h| {
                for t in ["#", "Symbol", "Plan", "Price", "Chg%", "Gap%", "Volume", "RelVol", "MCap", "RSI", "Rating", "Earnings", "Entry / stop / target", "Sector / flags"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(22.0, rows.len(), |mut row| {
                    let r = &rows[row.index()];
                    let i = row.index();
                    row.col(|ui| {
                        ui.label(format!("{}", i + 1));
                    });
                    row.col(|ui| {
                        if ui.link(RichText::new(&r.symbol).strong()).on_hover_text(&r.name).clicked() {
                            open = Some(r.ticker.clone());
                        }
                    });
                    let pl = plans.get(&r.symbol);
                    row.col(|ui| match pl {
                        Some(p) => {
                            if plan_tag(ui, p).clicked() {
                                open = Some(r.ticker.clone());
                            }
                        }
                        None => {
                            ui.label(RichText::new("…").weak());
                        }
                    });
                    row.col(|ui| {
                        ui.label(num(r.close, 2));
                    });
                    row.col(|ui| pct(ui, r.change_pct));
                    row.col(|ui| pct(ui, r.gap_pct));
                    row.col(|ui| {
                        ui.label(human(r.volume));
                    });
                    row.col(|ui| {
                        let rv = r.rel_volume.unwrap_or(0.0);
                        ui.label(RichText::new(num(r.rel_volume, 2)).color(if rv >= 2.0 { AMBER } else { ui.visuals().text_color() }));
                    });
                    row.col(|ui| {
                        ui.label(human(r.market_cap));
                    });
                    row.col(|ui| {
                        ui.label(num(r.rsi, 1));
                    });
                    row.col(|ui| {
                        let (l, _) = tvscan::display::rating_label(r.rating);
                        ui.label(l);
                    });
                    row.col(|ui| {
                        ui.label(earnings_str(r.earnings_ts));
                    });
                    row.col(|ui| {
                        if let Some(p) = pl {
                            ui.label(RichText::new(plan_levels(p)).color(stance_color(p.stance))).on_hover_text(&p.headline);
                        }
                    });
                    row.col(|ui| {
                        ui.horizontal(|ui| {
                            if mine.contains(&r.symbol) {
                                badge(ui, "MINE", BLUE);
                            }
                            if new.contains(&r.ticker) {
                                badge(ui, "NEW", AMBER);
                            }
                            ui.label(RichText::new(&r.sector).weak());
                        });
                    });
                });
            });
        if let Some(t) = open {
            self.analyze(ctx, t);
        }
    }

    /// "My stocks" strip: add/remove tickers; each shows its trade plan.
    fn ui_my_stocks(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let added = lock(&self.s).stocks_added.take();
        if let Some((found, missing)) = added {
            let mut l = self.cfg().watchlist;
            for t in &found {
                if !l.iter().any(|x| tvscan::scanner::bare(x) == tvscan::scanner::bare(t)) {
                    l.push(t.clone());
                }
            }
            if !missing.is_empty() {
                err(&self.s, ctx, format!("No US stock found for: {}", missing.join(", ")));
            }
            if !found.is_empty() {
                self.set_watchlist(l, ctx);
            }
        }
        let list = self.cfg().watchlist;
        let plans = lock(&self.s).plans.clone();
        let mut remove: Option<String> = None;
        let mut open: Option<String> = None;
        let mut add = false;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("My stocks").strong());
                if list.is_empty() {
                    ui.label(RichText::new("none yet").weak());
                }
                for t in &list {
                    let b = tvscan::scanner::bare(t);
                    ui.group(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if ui.link(RichText::new(&b).strong()).on_hover_text("Open in Analyze").clicked() {
                            open = Some(t.clone());
                        }
                        match plans.get(&b) {
                            Some(p) => {
                                if plan_tag(ui, p).clicked() {
                                    open = Some(t.clone());
                                }
                                if let Some(d) = p.to_trigger_pct.filter(|_| p.stance == Stance::Upcoming) {
                                    ui.label(RichText::new(format!("{d:+.1}%")).small().weak()).on_hover_text("distance to the trigger price");
                                }
                            }
                            None => {
                                ui.label(RichText::new("…").weak());
                            }
                        }
                        if ui.small_button("✕").on_hover_text("Remove from My stocks").clicked() {
                            remove = Some(t.clone());
                        }
                    });
                }
                let resp = ui.add(egui::TextEdit::singleline(&mut self.stock_input).desired_width(150.0).hint_text("add: AAPL, Anthropic, shop"));
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    add = true;
                }
                if ui.button("Add").clicked() {
                    add = true;
                }
                let is_mine = *self.profile.lock().unwrap() == MY_STOCKS;
                if !list.is_empty() && !is_mine && ui.button("Scan only these").clicked() {
                    *self.profile.lock().unwrap() = MY_STOCKS.to_string();
                    lock(&self.s).scan_prev = None;
                    self.rescan(ctx);
                }
            });
        });
        if add {
            let wanted = split_entries(&self.stock_input);
            if !wanted.is_empty() {
                self.stock_input.clear();
                let (sc, s, ctx2) = (self.sc.clone(), self.s.clone(), ctx.clone());
                self.spawn(async move {
                    let (mut found, mut missing) = (vec![], vec![]);
                    for w in wanted {
                        match sc.resolve(&w).await {
                            Ok(h) => found.push(h.ticker),
                            Err(_) => missing.push(w),
                        }
                    }
                    lock(&s).stocks_added = Some((found, missing));
                    ctx2.request_repaint();
                });
            }
        }
        if let Some(t) = remove {
            let l: Vec<String> = list.into_iter().filter(|x| *x != t).collect();
            self.set_watchlist(l, ctx);
        }
        if let Some(t) = open {
            self.analyze(ctx, t);
        }
    }

    fn set_watchlist(&mut self, list: Vec<String>, ctx: &egui::Context) {
        self.edit.watchlist = list.clone();
        self.cfg.lock().unwrap().watchlist = list;
        if let Err(e) = self.cfg().save_user() {
            err(&self.s, ctx, format!("could not save My stocks: {e:#}"));
        }
        self.plans_kick.notify_one();
        if *self.profile.lock().unwrap() == MY_STOCKS {
            self.rescan(ctx);
        }
    }

    fn rescan(&self, ctx: &egui::Context) {
        let (sc, s, cfg, prof, ctx) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), self.profile.clone(), ctx.clone());
        self.spawn(async move { run_scan(&sc, &s, &cfg, &prof, &ctx).await });
    }

    fn ui_movers(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.heading("Stocks that can move today");
            let busy = lock(&self.s).busy.movers;
            if ui.add_enabled(!busy, egui::Button::new("⟳ Scan now")).clicked() {
                let (sc, s, cfg, ctx) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), ctx.clone());
                self.spawn(async move { run_movers(&sc, &s, &cfg, &ctx, false).await });
            }
            let (has, bbusy) = {
                let g = lock(&self.s);
                (g.movers.is_some(), g.busy.brief)
            };
            if ui.add_enabled(has && !bbusy, egui::Button::new("✨ AI morning brief")).clicked() {
                let json = serde_json::to_value(lock(&self.s).movers.as_ref().map(|m| m.movers.clone()).unwrap_or_default()).unwrap_or_default();
                let (sc, s, c, ctx) = (self.sc.clone(), self.s.clone(), self.cfg(), ctx.clone());
                self.spawn(async move { run_brief(&sc, &s, &c, &ctx, json).await });
            }
            if busy || bbusy {
                ui.spinner();
            }
            let c = self.cfg();
            ui.label(
                RichText::new(if c.daily.enabled { format!("Runs automatically on weekdays at {} New York time", c.daily.time_et) } else { "Daily auto-scan is off (Settings)".into() })
                    .weak(),
            );
        });
        ui.label(RichText::new("Earnings in the window, deals, analyst calls, regulatory news, guidance, gaps and unusual volume across the S&P 500 + NASDAQ-100, plus every one of My stocks (always listed first). Mood blends headline tone, analyst consensus and the move. Each card shows its trade plan.").weak());
        ui.separator();

        let (rep, brief, plans) = {
            let g = lock(&self.s);
            (g.movers.clone(), g.brief.clone(), g.plans.clone())
        };
        let mut open: Option<String> = None;
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            if let Some(b) = brief {
                egui::CollapsingHeader::new(RichText::new("AI morning brief").strong()).default_open(true).show(ui, |ui| {
                    markdown(ui, &b.text);
                    for src in &b.sources {
                        ui.hyperlink(src);
                    }
                });
                ui.separator();
            }
            let Some(rep) = rep else {
                ui.label("Scanning…");
                return;
            };
            if let Some(t) = chrono::DateTime::from_timestamp(rep.generated, 0) {
                ui.label(RichText::new(format!("Generated {}", t.with_timezone(&chrono::Local).format("%a %d %b %H:%M"))).weak());
            }
            for (i, m) in rep.movers.iter().enumerate() {
                let r = &m.row;
                let chg = r.premarket_change_pct.filter(|p| p.abs() > 0.0).or(r.change_pct);
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("{}.", i + 1)).weak());
                        if ui.link(RichText::new(&r.symbol).strong().size(16.0)).clicked() {
                            open = Some(r.ticker.clone());
                        }
                        ui.label(RichText::new(&r.name).weak());
                        ui.label(num(r.close, 2));
                        pct(ui, chg);
                        if m.mine {
                            badge(ui, "MY STOCK", BLUE);
                        }
                        badge(ui, m.primary.label(), BLUE);
                        if let Some(p) = plans.get(&r.symbol) {
                            plan_tag(ui, p);
                        }
                        ui.label(format!("score {:.0}", m.score));
                        ui.label(RichText::new(format!("Investors: {} ({:+.0})", m.mood.label, m.mood.score)).color(mood_color(m.mood.score)).strong());
                    });
                    ui.label(RichText::new(m.why.join(" · ")).weak());
                    if let Some(p) = plans.get(&r.symbol) {
                        ui.label(RichText::new(format!("Plan: {}", p.headline)).color(stance_color(p.stance)).small());
                    }
                    ui.label(RichText::new(&m.mood.summary).small());
                    egui::CollapsingHeader::new(format!("{} headlines", m.headlines.len())).id_salt(format!("mh{i}")).show(ui, |ui| {
                        for h in &m.headlines {
                            ui.horizontal_wrapped(|ui| {
                                let col = if h.tone > 0.2 { GREEN } else if h.tone < -0.2 { RED } else { Color32::GRAY };
                                ui.label(RichText::new("●").color(col));
                                ui.label(RichText::new(format!("{}m", h.minutes_ago)).weak());
                                ui.label(RichText::new(h.catalyst.label()).color(BLUE).small());
                                ui.hyperlink_to(&h.title, &h.url);
                                ui.label(RichText::new(&h.source).weak());
                            });
                        }
                    });
                });
            }
            for e in &rep.source_errors {
                ui.label(RichText::new(format!("News source problem: {e}")).color(AMBER).small());
            }
        });
        if let Some(t) = open {
            self.analyze(ctx, t);
        }
    }

    fn ui_analyze(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.label("Symbol");
            let resp = ui.add(egui::TextEdit::singleline(&mut self.symbol).desired_width(160.0).hint_text("ticker or company name"));
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            for tf in Timeframe::ALL {
                ui.selectable_value(&mut self.tf, tf, tf.label());
            }
            if ui.button("Analyze").clicked() || enter {
                let s = self.symbol.clone();
                self.analyze(ctx, s);
            }
            let chart_sym = lock(&self.s).chart.as_ref().and_then(|c| c.symbol.clone());
            if ui.add_enabled(chart_sym.is_some(), egui::Button::new("Use TradingView chart")).clicked() {
                self.analyze(ctx, chart_sym.unwrap());
            }
            let has = lock(&self.s).research.is_some();
            if ui.add_enabled(has, egui::Button::new("Show on TradingView")).clicked() {
                let t = lock(&self.s).research.as_ref().map(|r| r.ticker.clone()).unwrap_or_default();
                let bc = self.cfg().browser;
                std::thread::spawn(move || match browser::find_chart_tab() {
                    Some(tab) => {
                        let _ = browser::set_symbol(&bc, &tab, &t);
                    }
                    None => {
                        let _ = browser::open_chart(&bc, Some(&t));
                    }
                });
            }
            if ui.add_enabled(has, egui::Button::new("Copy Pine Script")).on_hover_text("Paste into TradingView's Pine Editor, then Add to chart to see the same indicators and signals").clicked() {
                if let Some(r) = lock(&self.s).research.as_ref() {
                    ctx.copy_text(signals::pine_script(&r.signal, &signals::Params::default()));
                }
            }
            if lock(&self.s).busy.research {
                ui.spinner();
            }
        });
        ui.separator();

        let g = lock(&self.s);
        let Some(r) = g.research.as_ref() else {
            ui.label("Enter a symbol (or click a stock anywhere in the app) to see the chart, indicators, breakout signal, news, analysts and an AI read.");
            return;
        };
        let sig = r.signal.clone();
        let the_plan = plan::from_signal(&sig, r.row.as_ref().and_then(|x| x.earnings_ts), &signals::Params::default());
        let mut trade_this = false;
        let mut ask = false;

        egui::SidePanel::right("signal_panel").resizable(true).default_width(420.0).show_inside(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(&r.ticker).strong().size(20.0));
                    let name = if !r.company.is_empty() { r.company.clone() } else { r.row.as_ref().map(|x| x.name.clone()).unwrap_or_default() };
                    ui.label(RichText::new(name).weak());
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{:.2}", sig.ind.close)).size(18.0));
                    pct(ui, Some(sig.ind.change_pct));
                    ui.label(RichText::new(sig.timeframe.label()).weak());
                });
                ui.horizontal(|ui| {
                    badge(ui, sig.action.label(), action_color(sig.action));
                    ui.label(format!("score {:.0}/100", sig.score));
                });
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("Trade plan");
                        badge(ui, the_plan.stance.label(), stance_color(the_plan.stance));
                        if sig.timeframe != Timeframe::Daily {
                            ui.label(RichText::new(format!("({} bars)", sig.timeframe.label())).weak());
                        }
                    });
                    ui.label(RichText::new(&the_plan.headline).color(stance_color(the_plan.stance)));
                    egui::Grid::new("plan_lv").num_columns(2).show(ui, |ui| {
                        if let Some(t) = the_plan.trigger.filter(|_| the_plan.stance == Stance::Upcoming) {
                            ui.label("Trigger");
                            ui.label(format!("close above {t:.2}{}", the_plan.to_trigger_pct.map(|d| format!(" ({d:+.1}% away)")).unwrap_or_default()));
                            ui.end_row();
                        }
                        ui.label("Holders exit");
                        ui.label(RichText::new(format!("close below {:.2}", the_plan.exit_below)).color(RED));
                        ui.end_row();
                        ui.label("Stay away");
                        let zones: Vec<String> = sig.avoid_zones.iter().map(|z| format!("{:.2}–{:.2}", z.low, z.high)).collect();
                        ui.label(RichText::new(if zones.is_empty() { "none".into() } else { zones.join(", ") }).color(AMBER)).on_hover_text("Price zones where entries usually fail (see the reasons below)");
                        ui.end_row();
                        if let Some(d) = the_plan.earnings_days {
                            ui.label("Earnings");
                            ui.label(format!("in {d:.0} days"));
                            ui.end_row();
                        }
                    });
                });
                if let (Some(e), Some(st), Some(t)) = (sig.entry, sig.stop, sig.target) {
                    egui::Grid::new("plan").num_columns(2).show(ui, |ui| {
                        ui.label("Entry");
                        ui.label(RichText::new(format!("{e:.2}")).strong());
                        ui.end_row();
                        ui.label("Stop");
                        ui.label(RichText::new(format!("{st:.2}")).color(RED));
                        ui.end_row();
                        ui.label("Target");
                        ui.label(RichText::new(format!("{t:.2}")).color(GREEN));
                        ui.end_row();
                    });
                    if the_plan.stance == Stance::Enter {
                        if ui.button("Trade this plan").clicked() {
                            trade_this = true;
                        }
                    } else {
                        ui.label(RichText::new("Not an entry yet: wait for the trigger before trading.").weak().small());
                    }
                }
                ui.label(format!("Breakout above {:.2} · breakdown below {:.2}", sig.breakout_level, sig.breakdown_level));
                ui.label(format!("Resistance {:?}", sig.resistances));
                ui.label(format!("Support {:?}", sig.supports));
                ui.add_space(4.0);
                for x in &sig.reasons {
                    ui.label(RichText::new(format!("+ {x}")).color(GREEN));
                }
                for x in &sig.warnings {
                    ui.label(RichText::new(format!("− {x}")).color(RED));
                }
                for z in &sig.avoid_zones {
                    ui.label(RichText::new(format!("Avoid {:.2}–{:.2}: {}", z.low, z.high, z.why)).color(AMBER));
                }
                ui.separator();
                ui.strong("Indicators");
                let i = &sig.ind;
                egui::Grid::new("ind").num_columns(4).striped(true).show(ui, |ui| {
                    for (a, b, c, d) in [
                        ("EMA20", i.ema20, "EMA50", i.ema50),
                        ("EMA200", i.ema200, "RSI", i.rsi),
                        ("MACD", i.macd, "Signal", i.macd_signal),
                        ("ADX", i.adx, "CHOP", i.chop),
                        ("ATR", i.atr, "RelVol", i.rel_volume),
                        ("BB up", i.bb_upper, "BB low", i.bb_lower),
                    ] {
                        ui.label(a);
                        ui.label(format!("{b:.2}"));
                        ui.label(c);
                        ui.label(format!("{d:.2}"));
                        ui.end_row();
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.strong("Investor mood");
                    ui.label(RichText::new(format!("{} ({:+.0})", r.mood.label, r.mood.score)).color(mood_color(r.mood.score)).strong());
                });
                ui.label(RichText::new(&r.mood.summary).small());
                if let Some(a) = &r.analyst {
                    ui.label(format!(
                        "Analysts: {} · {} buy / {} hold / {} sell · target {} ({})",
                        a.label(),
                        a.buy,
                        a.hold,
                        a.sell,
                        num(a.target_avg, 2),
                        a.upside_pct().map(|u| format!("{u:+.0}%")).unwrap_or_default()
                    ));
                }
                ui.separator();
                ui.strong("Ask Claude");
                ui.add(egui::TextEdit::multiline(&mut self.question).desired_rows(2).hint_text("e.g. Is this a good breakout to buy at the open? Where should I avoid entering?"));
                ui.horizontal(|ui| {
                    if ui.add_enabled(!g.busy.ai, egui::Button::new("✨ AI analysis")).clicked() {
                        ask = true;
                    }
                    if g.busy.ai {
                        ui.spinner();
                        ui.label("Claude is reading the chart, news and investor sentiment…");
                    }
                });
                if let Some(rep) = &g.ai {
                    ui.horizontal(|ui| {
                        let col = match rep.verdict.as_str() {
                            "BUY" => GREEN,
                            "SELL" => RED,
                            "AVOID" => AMBER,
                            _ => BLUE,
                        };
                        badge(ui, &format!("Claude: {}", rep.verdict), col);
                        ui.label(RichText::new(format!("{} · {} in / {} out tokens", rep.model, rep.input_tokens, rep.output_tokens)).weak().small());
                    });
                    markdown(ui, &rep.text);
                    if !rep.sources.is_empty() {
                        ui.label(RichText::new("Sources").strong());
                        for s in &rep.sources {
                            ui.hyperlink(s);
                        }
                    }
                }
                ui.separator();
                ui.strong(format!("Headlines ({})", r.news.len()));
                for n in r.news.iter().take(25) {
                    ui.horizontal_wrapped(|ui| {
                        let t = sentiment::tone(&n.title);
                        ui.label(RichText::new("●").color(if t > 0.2 { GREEN } else if t < -0.2 { RED } else { Color32::GRAY }));
                        let age = n.age_min();
                        ui.label(RichText::new(if age < 60 { format!("{age}m") } else if age < 1440 { format!("{}h", age / 60) } else { format!("{}d", age / 1440) }).weak());
                        ui.hyperlink_to(&n.title, n.url());
                        ui.label(RichText::new(&n.source).weak());
                    });
                }
            });
        });

        // Chart
        egui::CentralPanel::default().show_inside(ui, |ui| {
            chart(ui, r);
        });
        drop(g);

        if trade_this {
            self.ticket.symbol = sig.symbol.clone();
            self.ticket.side = if sig.action == Action::SellBreakdown { Side::Sell } else { Side::Buy };
            self.ticket.order_type = OrderType::Limit;
            self.ticket.limit_price = sig.entry;
            self.ticket.stop_loss = sig.stop;
            self.ticket.take_profit = sig.target;
            self.use_stop = sig.stop.is_some();
            self.use_target = sig.target.is_some();
            self.tab = Tab::Trade;
        }
        if ask {
            self.ask_claude(ctx);
        }
    }

    fn ui_news(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::SidePanel::left("sources").default_width(360.0).show_inside(ui, |ui| {
            ui.heading("News sources");
            ui.label(RichText::new("TradingView plus any RSS/Atom feed. Use {symbol} in a URL for per-stock feeds.").weak());
            let mut changed = false;
            let mut remove: Option<usize> = None;
            for (i, src) in self.edit.news_sources.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    changed |= ui.checkbox(&mut src.enabled, "").changed();
                    ui.label(RichText::new(&src.name).strong()).on_hover_text(if src.url.is_empty() { "built in" } else { &src.url });
                    if src.kind != "tradingview" && ui.small_button("✕").clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                self.edit.news_sources.remove(i);
                changed = true;
            }
            ui.separator();
            ui.label("Add a source");
            ui.add(egui::TextEdit::singleline(&mut self.new_src_name).hint_text("Name, e.g. Reuters Business"));
            ui.add(egui::TextEdit::singleline(&mut self.new_src_url).hint_text("https://…/rss  (may contain {symbol})"));
            if ui.button("Add source").clicked() && !self.new_src_url.trim().is_empty() {
                let name = if self.new_src_name.trim().is_empty() { self.new_src_url.clone() } else { self.new_src_name.clone() };
                self.edit.news_sources.push(Source { name, kind: "rss".into(), url: self.new_src_url.trim().into(), enabled: true });
                self.new_src_name.clear();
                self.new_src_url.clear();
                changed = true;
            }
            if changed {
                self.cfg.lock().unwrap().news_sources = self.edit.news_sources.clone();
                let _ = self.cfg().save_user();
            }
        });
        egui::CentralPanel::default().show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Symbol (blank = market)");
                let resp = ui.add(egui::TextEdit::singleline(&mut self.news_symbol).desired_width(100.0));
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Load headlines").clicked() || enter {
                    self.load_news(ctx);
                }
                let mine = self.cfg().my_stocks();
                if ui.add_enabled(!mine.is_empty(), egui::Button::new("My stocks headlines")).on_hover_text("Headlines for every one of My stocks, from all sources").clicked() {
                    self.load_news_many(ctx, mine);
                }
                ui.checkbox(&mut self.news_mine_only, "Only My stocks");
                if lock(&self.s).busy.news {
                    ui.spinner();
                }
            });
            let mine: HashSet<String> = self.cfg().my_stocks().iter().map(|t| tvscan::scanner::bare(t)).collect();
            let mine_only = self.news_mine_only;
            let g = lock(&self.s);
            for e in &g.news_errors {
                ui.label(RichText::new(e).color(AMBER).small());
            }
            egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                if g.news.is_empty() {
                    ui.label("Click “Load headlines”.");
                }
                let mut open_sym: Option<String> = None;
                for n in g.news.iter().filter(|n| !mine_only || n.symbols().iter().any(|x| mine.contains(&tvscan::scanner::bare(x)))).take(300) {
                    ui.horizontal_wrapped(|ui| {
                        let t = sentiment::tone(&n.title);
                        ui.label(RichText::new("●").color(if t > 0.2 { GREEN } else if t < -0.2 { RED } else { Color32::GRAY }));
                        let age = n.age_min();
                        ui.label(RichText::new(if age < 60 { format!("{age}m") } else if age < 1440 { format!("{}h", age / 60) } else { format!("{}d", age / 1440) }).weak());
                        ui.label(RichText::new(sentiment::classify(&n.title).label()).color(BLUE).small());
                        ui.hyperlink_to(&n.title, n.url());
                        ui.label(RichText::new(&n.source).weak());
                        for sym in n.symbols().iter().take(4).map(|s| tvscan::scanner::bare(s)) {
                            let txt = if mine.contains(&sym) { format!("{sym}★") } else { sym.clone() };
                            if ui.link(RichText::new(txt).color(AMBER).small()).on_hover_text("Open in Analyze").clicked() {
                                open_sym = Some(sym.clone());
                            }
                            if let Some(p) = g.plans.get(&sym) {
                                plan_tag(ui, p);
                            }
                        }
                    });
                }
                if let Some(sym) = open_sym {
                    self.pending_open = Some(sym);
                }
            });
        });
    }

    fn ui_agent(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading("AI agent");
        ui.label(RichText::new(
            "The agent watches the chart open in TradingView. Every few minutes (and whenever you switch symbol) it pulls price history, \
             applies EMA 20/50/200, RSI, MACD, ADX, Choppiness, Bollinger Bands, ATR and volume, and signals breakouts (BUY), \
             breakdowns (SELL), setups to WATCH and conditions to AVOID. It never trades on its own.",
        ).weak());
        let mut c = self.cfg();
        let mut changed = false;
        ui.horizontal(|ui| {
            changed |= ui.checkbox(&mut c.ai.auto_agent, "Agent on").changed();
            ui.label("check every");
            changed |= ui.add(egui::DragValue::new(&mut c.ai.agent_interval_min).range(1..=60).suffix(" min")).changed();
            changed |= ui.checkbox(&mut c.ai.agent_uses_claude, "Ask Claude to confirm BUY/SELL signals").changed();
        });
        if changed {
            self.edit.ai = c.ai.clone();
            *self.cfg.lock().unwrap() = c.clone();
            let _ = c.save_user();
        }
        let g = lock(&self.s);
        if let Some(sig) = &g.agent_signal {
            ui.horizontal(|ui| {
                ui.label("Now watching");
                ui.label(RichText::new(&sig.symbol).strong());
                badge(ui, sig.action.label(), action_color(sig.action));
                ui.label(format!("score {:.0}", sig.score));
            });
            let p = g.plans.get(&sig.symbol).cloned().unwrap_or_else(|| plan::from_signal(sig, None, &signals::Params::default()));
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Chart trade plan");
                    badge(ui, p.stance.label(), stance_color(p.stance));
                });
                ui.label(RichText::new(&p.headline).color(stance_color(p.stance)));
                let mut lv = vec![];
                if let (Some(e), Some(st), Some(t)) = (p.entry, p.stop, p.target) {
                    lv.push(format!("entry {e:.2} · stop {st:.2} · target {t:.2}"));
                }
                lv.push(format!("holders exit below {:.2}", p.exit_below));
                for z in &sig.avoid_zones {
                    lv.push(format!("avoid {:.2}–{:.2}", z.low, z.high));
                }
                ui.label(RichText::new(lv.join(" · ")).weak());
            });
        } else if g.chart.is_none() {
            ui.label(RichText::new("Open a chart on tradingview.com in Chrome, Brave, Edge, Arc or Safari.").color(AMBER));
            if ui.button("Open TradingView").clicked() {
                let bc = self.cfg().browser;
                std::thread::spawn(move || {
                    let _ = browser::open_chart(&bc, None);
                });
            }
        }
        ui.separator();
        ui.strong("Signal log");
        let mut open = None;
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            for (i, e) in g.agent_events.iter().enumerate() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&e.time).weak());
                        if ui.link(RichText::new(&e.symbol).strong()).clicked() {
                            open = Some(e.symbol.clone());
                        }
                        badge(ui, e.action.label(), action_color(e.action));
                        ui.label(format!("score {:.0}", e.score));
                        ui.label(RichText::new(&e.note).weak());
                    });
                    if let Some(a) = &e.ai {
                        egui::CollapsingHeader::new(format!("Claude: {}", a.verdict)).id_salt(format!("ag{i}")).show(ui, |ui| markdown(ui, &a.text));
                    }
                });
            }
        });
        drop(g);
        if let Some(s) = open {
            self.analyze(ctx, s);
        }
    }

    fn ui_trade(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading("Trade with Interactive Brokers");
        if let Some(p) = lock(&self.s).tws_port_change.take() {
            self.edit.ibkr.tws_port = p;
            let _ = self.cfg().save_user();
        }
        ui.horizontal(|ui| {
            ui.label("Connect through");
            let before = self.edit.ibkr.mode.clone();
            ui.selectable_value(&mut self.edit.ibkr.mode, "tws".to_string(), "IB Gateway / TWS");
            ui.selectable_value(&mut self.edit.ibkr.mode, "web".to_string(), "Client Portal Gateway (web)");
            if self.edit.ibkr.mode != before {
                self.cfg.lock().unwrap().ibkr = self.edit.ibkr.clone();
                let _ = self.cfg().save_user();
                let mut g = lock(&self.s);
                g.ib_status = None;
                g.ib_msg.clear();
            }
        });
        if self.edit.ibkr.mode == "tws" {
            ui.label(RichText::new(
                "Start IB Gateway (or Trader Workstation) and log in there. tvscan finds its API port and connects automatically. \
                 It reads your accounts, positions and orders, and only sends an order after you review and confirm it here.",
            ).weak());
            ui.horizontal(|ui| {
                ui.label("Host");
                ui.add(egui::TextEdit::singleline(&mut self.edit.ibkr.tws_host).desired_width(90.0));
                ui.label("Port");
                ui.add(egui::DragValue::new(&mut self.edit.ibkr.tws_port).range(1..=65535));
                for (p, name) in [(4001u16, "Gateway live"), (4002, "Gateway paper"), (7496, "TWS live"), (7497, "TWS paper")] {
                    ui.selectable_value(&mut self.edit.ibkr.tws_port, p, name);
                }
                ui.label("Client id");
                ui.add(egui::DragValue::new(&mut self.edit.ibkr.tws_client_id).range(0..=999)).on_hover_text("Must differ from other programs connected to the same gateway (your ibkr-bot uses 21, 22 and 24).");
            });
            ui.horizontal(|ui| {
                if ui.button("Connect / refresh").clicked() {
                    self.cfg.lock().unwrap().ibkr = self.edit.ibkr.clone();
                    let _ = self.cfg().save_user();
                    self.ib_refresh(ctx);
                }
                let apps = tws::find_apps();
                if let Some(app) = apps.first() {
                    let name = app.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    if ui.button(format!("Start {name}")).on_hover_text(app.display().to_string()).clicked() {
                        let _ = std::process::Command::new("open").arg(app).spawn();
                        lock(&self.s).ib_msg = format!("Starting {name}: log in there; tvscan connects automatically once its API is up.");
                    }
                } else {
                    ui.hyperlink_to("Download IB Gateway", "https://www.interactivebrokers.com/en/trading/ibgateway-stable.php");
                }
                if lock(&self.s).busy.ibkr {
                    ui.spinner();
                }
                let port_open = lock(&self.s).tws_port_open;
                let label = tws::port_label(self.edit.ibkr.tws_port);
                match port_open {
                    Some(true) => ui.label(RichText::new(format!("API port {} open ({label})", self.edit.ibkr.tws_port)).color(GREEN)),
                    Some(false) => ui.label(RichText::new("IB Gateway / TWS API not detected on 4001, 4002, 7496 or 7497").color(AMBER)),
                    None => ui.label(RichText::new("checking…").weak()),
                };
            });
        } else {
            ui.label(RichText::new(
                "Uses the IBKR Client Portal Gateway (a separate download from IB Gateway). Start it, log in at its page in your browser, then click Connect. \
                 Orders are only sent when you review and confirm them here.",
            ).weak());
            ui.horizontal(|ui| {
                ui.label("Gateway");
                ui.add(egui::TextEdit::singleline(&mut self.edit.ibkr.url).desired_width(300.0));
                if ui.button("Connect / refresh").clicked() {
                    self.cfg.lock().unwrap().ibkr = self.edit.ibkr.clone();
                    let _ = self.cfg().save_user();
                    self.ib_refresh(ctx);
                }
                if ui.button("Open gateway login").clicked() {
                    let base = self.edit.ibkr.url.split("/v1").next().unwrap_or("https://localhost:5000").to_string();
                    ctx.open_url(egui::OpenUrl::new_tab(base));
                }
                if lock(&self.s).busy.ibkr {
                    ui.spinner();
                }
            });
        }
        let (status, accounts, positions, orders, msg) = {
            let g = lock(&self.s);
            (g.ib_status.clone(), g.ib_accounts.clone(), g.ib_positions.clone(), g.ib_orders.clone(), g.ib_msg.clone())
        };
        match &status {
            Some(st) if st.authenticated => {
                let detail = if self.edit.ibkr.mode == "tws" { format!(" · {}", st.message) } else { String::new() };
                ui.label(RichText::new(format!("● Connected and logged in{detail}")).color(GREEN));
            }
            Some(_) => {
                ui.label(RichText::new("● Gateway running, not logged in").color(AMBER));
            }
            None => {
                ui.label(RichText::new("● Not connected").color(Color32::GRAY));
            }
        }
        if !msg.is_empty() {
            ui.label(RichText::new(&msg).color(AMBER));
        }
        if self.account.is_empty() {
            if let Some(a) = accounts.first() {
                self.account = a.clone();
            }
        }
        ui.horizontal(|ui| {
            ui.label("Account");
            egui::ComboBox::from_id_salt("acct").selected_text(&self.account).show_ui(ui, |ui| {
                for a in &accounts {
                    ui.selectable_value(&mut self.account, a.clone(), a);
                }
            });
            if !self.account.is_empty() {
                if ibkr::is_paper(&self.account) {
                    badge(ui, "PAPER", BLUE);
                } else {
                    badge(ui, "LIVE MONEY", RED);
                }
            }
        });
        ui.separator();

        ui.columns(2, |cols| {
            let ui = &mut cols[0];
            ui.strong("Order ticket");
            egui::Grid::new("ticket").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Symbol");
                ui.add(egui::TextEdit::singleline(&mut self.ticket.symbol).desired_width(100.0));
                ui.end_row();
                ui.label("Side");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.ticket.side, Side::Buy, "Buy");
                    ui.selectable_value(&mut self.ticket.side, Side::Sell, "Sell");
                });
                ui.end_row();
                ui.label("Quantity");
                ui.add(egui::DragValue::new(&mut self.ticket.quantity).range(1.0..=100_000.0).speed(1.0));
                ui.end_row();
                ui.label("Type");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.ticket.order_type, OrderType::Limit, "Limit");
                    ui.selectable_value(&mut self.ticket.order_type, OrderType::Market, "Market");
                });
                ui.end_row();
                if self.ticket.order_type == OrderType::Limit {
                    ui.label("Limit price");
                    let mut p = self.ticket.limit_price.unwrap_or(0.0);
                    if ui.add(egui::DragValue::new(&mut p).speed(0.01).range(0.0..=1e6)).changed() {
                        self.ticket.limit_price = Some(p);
                    }
                    ui.end_row();
                }
                ui.checkbox(&mut self.use_stop, "Stop loss");
                let mut sl = self.ticket.stop_loss.unwrap_or(0.0);
                if ui.add_enabled(self.use_stop, egui::DragValue::new(&mut sl).speed(0.01).range(0.0..=1e6)).changed() {
                    self.ticket.stop_loss = Some(sl);
                }
                ui.end_row();
                ui.checkbox(&mut self.use_target, "Take profit");
                let mut tp = self.ticket.take_profit.unwrap_or(0.0);
                if ui.add_enabled(self.use_target, egui::DragValue::new(&mut tp).speed(0.01).range(0.0..=1e6)).changed() {
                    self.ticket.take_profit = Some(tp);
                }
                ui.end_row();
                ui.label("Time in force");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.ticket.tif, "DAY".to_string(), "DAY");
                    ui.selectable_value(&mut self.ticket.tif, "GTC".to_string(), "GTC");
                });
                ui.end_row();
            });
            let connected = status.as_ref().map(|s| s.authenticated).unwrap_or(false);
            if ui.add_enabled(connected && !self.account.is_empty(), egui::Button::new(RichText::new("Review order…").strong())).clicked() {
                self.review_open = true;
                self.review_ack = false;
            }
            if !connected {
                ui.label(RichText::new("Connect to the gateway to trade.").weak());
            }

            let ui = &mut cols[1];
            ui.strong("Positions");
            for p in &positions {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&p.symbol).strong());
                    ui.label(format!("{} @ {:.2}", p.quantity, p.avg_cost));
                    ui.label(format!("mkt {:.2}", p.market_price));
                    ui.label(RichText::new(format!("P&L {:+.2}", p.unrealized_pnl)).color(if p.unrealized_pnl >= 0.0 { GREEN } else { RED }));
                });
            }
            if positions.is_empty() {
                ui.label(RichText::new("none").weak());
            }
            ui.separator();
            ui.strong("Open orders");
            let mut cancel: Option<String> = None;
            for o in &orders {
                ui.horizontal(|ui| {
                    ui.label(format!("{} {} {} {} {} · {}", o.side, o.quantity, o.symbol, o.order_type, o.price, o.status));
                    if ui.small_button("Cancel").clicked() {
                        cancel = Some(o.order_id.clone());
                    }
                });
            }
            if orders.is_empty() {
                ui.label(RichText::new("none").weak());
            }
            let tws_conn = lock(&self.s).tws.clone().filter(|_| self.edit.ibkr.mode == "tws");
            if let (Some(id), Some(tw)) = (cancel.clone(), tws_conn) {
                let (s, ctx2, acct, sc) = (self.s.clone(), ctx.clone(), self.account.clone(), self.sc.clone());
                self.spawn(async move {
                    let r = tw.cancel(&id).await;
                    lock(&s).ib_msg = match r {
                        Ok(_) => format!("Cancel requested for order {id}"),
                        Err(e) => format!("Cancel failed: {e:#}"),
                    };
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    tws_load(&s, &tw, &sc, &acct).await;
                    ctx2.request_repaint();
                });
            } else if let (Some(id), Some(ib)) = (cancel, self.ib()) {
                let (s, ctx2, acct) = (self.s.clone(), ctx.clone(), self.account.clone());
                self.spawn(async move {
                    let r = ib.cancel(&acct, &id).await;
                    lock(&s).ib_msg = match r {
                        Ok(_) => format!("Cancel requested for order {id}"),
                        Err(e) => format!("Cancel failed: {e:#}"),
                    };
                    ctx2.request_repaint();
                });
            }
        });
    }

    fn ui_order_windows(&mut self, ctx: &egui::Context) {
        if self.review_open {
            let mut t = self.ticket.clone();
            if !self.use_stop {
                t.stop_loss = None;
            }
            if !self.use_target {
                t.take_profit = None;
            }
            let valid = t.validate();
            let mut open = true;
            let mut place = false;
            egui::Window::new("Review order").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).open(&mut open).show(ctx, |ui| {
                ui.label(RichText::new(t.describe()).strong().size(16.0));
                ui.label(format!("Account {}", self.account));
                if ibkr::is_paper(&self.account) {
                    badge(ui, "PAPER ACCOUNT", BLUE);
                } else {
                    badge(ui, "LIVE ACCOUNT — REAL MONEY", RED);
                }
                if let Err(e) = &valid {
                    ui.label(RichText::new(format!("Fix this first: {e}")).color(RED));
                }
                ui.checkbox(&mut self.review_ack, "I have checked this order and want to send it to IBKR");
                ui.horizontal(|ui| {
                    if ui.add_enabled(valid.is_ok() && self.review_ack, egui::Button::new(RichText::new("Place order").strong())).clicked() {
                        place = true;
                    }
                    if ui.button("Cancel").clicked() {
                        self.review_open = false;
                    }
                });
            });
            if !open {
                self.review_open = false;
            }
            if place {
                self.review_open = false;
                self.ib_place(ctx);
            }
        }
        let pending = lock(&self.s).ib_pending.clone();
        if let Some((id, msgs)) = pending {
            let mut yes = false;
            let mut no = false;
            egui::Window::new("IBKR needs your confirmation").collapsible(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                for m in &msgs {
                    ui.label(m);
                }
                ui.horizontal(|ui| {
                    yes = ui.button("Yes, send the order").clicked();
                    no = ui.button("No, cancel").clicked();
                });
            });
            if yes {
                self.ib_confirm(ctx, id);
            } else if no {
                let mut g = lock(&self.s);
                g.ib_pending = None;
                g.ib_msg = "Order cancelled.".into();
            }
        }
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context) {
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            ui.heading("Claude AI");
            ui.horizontal(|ui| {
                ui.label("Anthropic API key");
                ui.add(egui::TextEdit::singleline(&mut self.api_key_input).password(true).desired_width(320.0).hint_text(if self.has_key { "saved — enter a new one to replace" } else { "sk-ant-…" }));
                if ui.button("Save to Keychain").clicked() {
                    match ai::keychain_set(&self.api_key_input) {
                        Ok(_) => {
                            self.settings_msg = "API key saved in your macOS Keychain.".into();
                            self.api_key_input.clear();
                        }
                        Err(e) => self.settings_msg = format!("Could not save key: {e}"),
                    }
                    self.has_key = ai::credential().is_some();
                }
                if self.has_key && ui.button("Remove").clicked() {
                    let _ = ai::keychain_set("");
                    self.has_key = ai::credential().is_some();
                }
            });
            ui.label(RichText::new(if self.has_key {
                "✓ Claude credentials found (env, Keychain or `ant auth login`)."
            } else {
                "No API credentials: AI features will use the Claude Code CLI if it is installed and logged in. Get a key at console.anthropic.com, or run `ant auth login`."
            }).weak());
            egui::Grid::new("ai").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Model");
                ui.add(egui::TextEdit::singleline(&mut self.edit.ai.model).desired_width(220.0));
                ui.end_row();
                ui.label("Effort");
                egui::ComboBox::from_id_salt("effort").selected_text(&self.edit.ai.effort).show_ui(ui, |ui| {
                    for e in ["low", "medium", "high", "xhigh", "max"] {
                        ui.selectable_value(&mut self.edit.ai.effort, e.to_string(), e);
                    }
                });
                ui.end_row();
                ui.label("Web search");
                ui.checkbox(&mut self.edit.ai.web_search, "Let Claude search the web for investor sentiment");
                ui.end_row();
                ui.label("Claude skill");
                egui::ComboBox::from_id_salt("skill").selected_text(if self.edit.ai.skill.is_empty() { "none" } else { &self.edit.ai.skill }).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.edit.ai.skill, String::new(), "none");
                    for s in &self.skills {
                        ui.selectable_value(&mut self.edit.ai.skill, s.name.clone(), &s.name).on_hover_text(&s.description);
                    }
                });
                ui.end_row();
            });
            ui.separator();
            ui.heading("Daily movers scan");
            egui::Grid::new("daily").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Automatic");
                ui.checkbox(&mut self.edit.daily.enabled, "Run every weekday");
                ui.end_row();
                ui.label("Time (New York)");
                ui.add(egui::TextEdit::singleline(&mut self.edit.daily.time_et).desired_width(70.0));
                ui.end_row();
                ui.label("Results");
                ui.add(egui::DragValue::new(&mut self.edit.daily.max_results).range(5..=100));
                ui.end_row();
                ui.label("AI brief");
                ui.checkbox(&mut self.edit.daily.ai_brief, "Ask Claude for a morning brief after the scan");
                ui.end_row();
            });
            ui.separator();
            ui.heading("Scanner & browser");
            egui::Grid::new("gen").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Refresh every");
                ui.add(egui::DragValue::new(&mut self.edit.general.refresh_secs).range(10..=3600).suffix(" s"));
                ui.end_row();
                ui.label("Notifications");
                ui.checkbox(&mut self.edit.general.notify, "macOS notifications for new scan hits and signals");
                ui.end_row();
                ui.label("TradingView");
                ui.checkbox(&mut self.edit.browser.auto_open, "Open TradingView automatically if no chart is open");
                ui.end_row();
                ui.label("Browser");
                egui::ComboBox::from_id_salt("browser").selected_text(&self.edit.browser.browser).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.edit.browser.browser, "auto".to_string(), "auto");
                    for b in browser::BROWSERS {
                        ui.selectable_value(&mut self.edit.browser.browser, b.to_string(), *b);
                    }
                });
                ui.end_row();
            });
            ui.label(RichText::new("Scan profiles, filters and price-level alerts are edited in ~/.config/tvscan/config.toml (see the README).").weak());
            ui.separator();
            if ui.button(RichText::new("Save settings").strong()).clicked() {
                let mut c = self.cfg();
                c.ai = self.edit.ai.clone();
                c.daily = self.edit.daily.clone();
                c.general = self.edit.general.clone();
                c.browser = self.edit.browser.clone();
                *self.cfg.lock().unwrap() = c.clone();
                self.settings_msg = match c.save_user() {
                    Ok(p) => format!("Saved to {}", p.display()),
                    Err(e) => format!("Save failed: {e:#}"),
                };
            }
            if !self.settings_msg.is_empty() {
                ui.label(&self.settings_msg);
            }
            ui.separator();
            ui.heading("Recent errors");
            for e in lock(&self.s).errors.iter().rev().take(15) {
                ui.label(RichText::new(e).small().color(RED));
            }
        });
    }
}

// ───────────────────────────── chart ─────────────────────────────

fn chart(ui: &mut egui::Ui, r: &Research) {
    let n = r.bars.len();
    let start = n.saturating_sub(160);
    let bars = &r.bars[start..];
    let sig = &r.signal;
    let candles: Vec<BoxElem> = bars
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let up = b.c >= b.o;
            let col = if up { GREEN } else { RED };
            BoxElem::new(i as f64, BoxSpread::new(b.l, b.o.min(b.c), b.c, b.o.max(b.c), b.h))
                .whisker_width(0.0)
                .box_width(0.7)
                .fill(col)
                .stroke(egui::Stroke::new(1.0_f32, col))
        })
        .collect();
    let series = |v: &[f64]| -> PlotPoints {
        v[start..].iter().enumerate().filter(|(_, y)| y.is_finite()).map(|(i, y)| [i as f64, *y]).collect::<Vec<_>>().into()
    };
    let times: Vec<i64> = bars.iter().map(|b| b.t).collect();
    let daily = sig.timeframe == Timeframe::Daily;
    let last_x = bars.len() as f64;
    let ymin = bars.iter().map(|b| b.l).fold(f64::MAX, f64::min);
    let ymax = bars.iter().map(|b| b.h).fold(f64::MIN, f64::max);

    ui.label(RichText::new(format!(
        "{} · {} · last {} bars · candles, EMA 20/50/200, Bollinger Bands, breakout/breakdown levels, support/resistance, avoid zones",
        r.ticker,
        sig.timeframe.label(),
        bars.len()
    )).weak());
    let h = ui.available_height() - 140.0;
    Plot::new("price")
        .legend(Legend::default())
        .height(h.max(240.0))
        .x_axis_formatter(move |m, _r| {
            let i = m.value.round() as usize;
            times.get(i).and_then(|t| chrono::DateTime::from_timestamp(*t, 0)).map(|d| {
                let d = d.with_timezone(&chrono_tz::America::New_York);
                if daily { d.format("%b %d").to_string() } else { d.format("%d %H:%M").to_string() }
            }).unwrap_or_default()
        })
        .include_y(ymin * 0.98)
        .include_y(ymax * 1.02)
        .show(ui, |p| {
            for z in &sig.avoid_zones {
                if z.high < ymin * 0.9 || z.low > ymax * 1.1 {
                    continue;
                }
                let pts = vec![[0.0, z.low], [last_x + 3.0, z.low], [last_x + 3.0, z.high], [0.0, z.high]];
                p.polygon(Polygon::new(PlotPoints::from(pts)).fill_color(Color32::from_rgba_unmultiplied(230, 160, 40, 28)).stroke(egui::Stroke::NONE).name("Avoid zone"));
            }
            p.box_plot(BoxPlot::new(candles).name("Price"));
            p.line(Line::new(series(&r.series.ema20)).color(Color32::from_rgb(255, 165, 0)).name("EMA20"));
            p.line(Line::new(series(&r.series.ema50)).color(BLUE).name("EMA50"));
            p.line(Line::new(series(&r.series.ema200)).color(Color32::from_rgb(170, 110, 230)).name("EMA200"));
            p.line(Line::new(series(&r.series.bb_upper)).color(Color32::from_gray(110)).style(LineStyle::dashed_dense()).name("Bollinger"));
            p.line(Line::new(series(&r.series.bb_lower)).color(Color32::from_gray(110)).style(LineStyle::dashed_dense()).name("Bollinger"));
            p.hline(HLine::new(sig.breakout_level).color(GREEN).width(1.5_f32).name(format!("Breakout {:.2}", sig.breakout_level)));
            p.hline(HLine::new(sig.breakdown_level).color(RED).width(1.5_f32).name(format!("Breakdown {:.2}", sig.breakdown_level)));
            for x in &sig.resistances {
                p.hline(HLine::new(*x).color(Color32::from_rgba_unmultiplied(220, 68, 68, 120)).style(LineStyle::dotted_dense()).name("Resistance"));
            }
            for x in &sig.supports {
                p.hline(HLine::new(*x).color(Color32::from_rgba_unmultiplied(38, 166, 91, 120)).style(LineStyle::dotted_dense()).name("Support"));
            }
            if let (Some(e), Some(st), Some(t)) = (sig.entry, sig.stop, sig.target) {
                p.hline(HLine::new(e).color(Color32::WHITE).style(LineStyle::dashed_loose()).name(format!("Entry {e:.2}")));
                p.hline(HLine::new(st).color(RED).style(LineStyle::dashed_loose()).name(format!("Stop {st:.2}")));
                p.hline(HLine::new(t).color(GREEN).style(LineStyle::dashed_loose()).name(format!("Target {t:.2}")));
            }
        });
    // RSI pane
    Plot::new("rsi")
        .height(110.0)
        .include_y(0.0)
        .include_y(100.0)
        .show_x(false)
        .allow_drag(false)
        .allow_zoom(false)
        .show(ui, |p| {
            p.line(Line::new(series(&r.series.rsi)).color(Color32::from_rgb(200, 200, 90)).name("RSI 14"));
            p.hline(HLine::new(70.0).color(Color32::from_gray(90)).style(LineStyle::dotted_dense()));
            p.hline(HLine::new(30.0).color(Color32::from_gray(90)).style(LineStyle::dotted_dense()));
        });
}

// ───────────────────────────── agent pool & learning ─────────────────────────────

fn ago(ts: i64) -> String {
    if ts == 0 {
        return "never".into();
    }
    let m = (chrono::Utc::now().timestamp() - ts) / 60;
    if m < 1 {
        "just now".into()
    } else if m < 60 {
        format!("{m} min ago")
    } else if m < 1440 {
        format!("{} h ago", m / 60)
    } else {
        format!("{} d ago", m / 1440)
    }
}

fn vote_bar(ui: &mut egui::Ui, v: f64) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(120.0, 10.0), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 2.0, ui.visuals().faint_bg_color);
    let mid = rect.center().x;
    let w = (v.clamp(-1.0, 1.0) * 60.0) as f32;
    let r = if w >= 0.0 {
        egui::Rect::from_min_max(egui::pos2(mid, rect.top()), egui::pos2(mid + w, rect.bottom()))
    } else {
        egui::Rect::from_min_max(egui::pos2(mid + w, rect.top()), egui::pos2(mid, rect.bottom()))
    };
    p.rect_filled(r, 2.0, if v >= 0.0 { GREEN } else { RED });
    p.line_segment([egui::pos2(mid, rect.top()), egui::pos2(mid, rect.bottom())], egui::Stroke::new(1.0_f32, Color32::GRAY));
}

impl App {
    fn ui_pool(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let st = self.pool.state.lock().unwrap().clone();
        let mut c = self.cfg();
        ui.horizontal_wrapped(|ui| {
            ui.heading("Agent pool");
            let mut changed = ui.checkbox(&mut c.pool.enabled, "Running").changed();
            ui.label(format!("· workers {}/{} busy", st.workers_busy, st.workers));
            ui.label(format!("· last cycle {}", ago(st.last_cycle)));
            ui.label("· every");
            changed |= ui.add(egui::DragValue::new(&mut c.pool.interval_min).range(1..=240).suffix(" min")).changed();
            ui.label("· propose at confidence ≥");
            changed |= ui.add(egui::DragValue::new(&mut c.pool.threshold).range(0.05..=0.95).speed(0.01)).changed();
            changed |= ui.checkbox(&mut c.pool.use_claude, "Claude Strategist").on_hover_text("Claude writes a thesis for each proposal, reading the votes and the model's probabilities (uses API credits)").changed();
            if changed {
                self.edit.pool = c.pool.clone();
                *self.cfg.lock().unwrap() = c.clone();
                let _ = c.save_user();
            }
            if ui.add_enabled(!st.cycle_running, egui::Button::new("▶ Run cycle now")).clicked() {
                let (p, cfg, chart, ctx) = (self.pool.clone(), self.cfg(), lock(&self.s).chart.as_ref().and_then(|x| x.symbol.clone()), ctx.clone());
                self.spawn(async move {
                    p.cycle(&cfg, chart).await;
                    ctx.request_repaint();
                });
            }
            if st.cycle_running {
                ui.spinner();
            }
        });
        ui.horizontal(|ui| {
            ui.label("Sizing: account $");
            let mut changed = ui.add(egui::DragValue::new(&mut c.pool.account_size).range(100.0..=1e8).speed(100.0)).changed();
            ui.label("risk per trade");
            changed |= ui.add(egui::DragValue::new(&mut c.pool.risk_pct).range(0.05..=5.0).speed(0.05).suffix("%")).changed();
            ui.label("max position");
            changed |= ui.add(egui::DragValue::new(&mut c.pool.max_position_pct).range(1.0..=100.0).suffix("%")).changed();
            ui.label("watchlist");
            let mut wl = c.pool.watchlist.join(", ");
            if ui.add(egui::TextEdit::singleline(&mut wl).desired_width(240.0).hint_text("NVDA, AAPL")).changed() {
                c.pool.watchlist = wl.split(',').map(|x| x.trim().to_uppercase()).filter(|x| !x.is_empty()).collect();
                changed = true;
            }
            if changed {
                self.edit.pool = c.pool.clone();
                *self.cfg.lock().unwrap() = c.clone();
                let _ = c.save_user();
            }
        });
        ui.label(RichText::new("Agents propose; you decide. Nothing here places an order: “Review trade” fills the ticket on the Trade tab, where you confirm it.").weak());
        ui.separator();

        // Agents
        let weights = self.pool.journal.lock().unwrap().weights.clone();
        egui::Grid::new("agents").num_columns(6).striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
            for h in ["Agent", "Job", "Voting weight", "Status", "Jobs / errors", "Last run"] {
                ui.strong(h);
            }
            ui.end_row();
            for a in &st.agents {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(a.role.label()).strong());
                    if a.busy {
                        ui.spinner();
                    }
                });
                ui.label(RichText::new(a.role.job()).weak());
                ui.label(weights.get(&a.role).map(|w| format!("{w:.2}")).unwrap_or_else(|| "-".into()));
                ui.label(RichText::new(&a.status).color(if a.status.starts_with("error") { RED } else { ui.visuals().text_color() }));
                ui.label(format!("{} / {}", a.jobs, a.errors));
                ui.label(RichText::new(ago(a.last_run)).weak());
                ui.end_row();
            }
        });
        if let Some(t) = &st.training {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Learner: {t}"));
            });
        }
        ui.separator();

        let today = pool::ny_day(chrono::Utc::now().timestamp());
        let entries: Vec<pool::Entry> = {
            let j = self.pool.journal.lock().unwrap();
            let mut v: Vec<pool::Entry> = j.entries.iter().filter(|e| pool::ny_day(e.created) == today).cloned().collect();
            v.sort_by(|a, b| b.proposed.cmp(&a.proposed).then(b.confidence.abs().partial_cmp(&a.confidence.abs()).unwrap()));
            v
        };
        let mut open: Option<String> = None;
        let mut review: Option<pool::Entry> = None;
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            let proposals: Vec<&pool::Entry> = entries.iter().filter(|e| e.proposed).collect();
            ui.strong(format!("Today's proposals ({})", proposals.len()));
            if proposals.is_empty() {
                ui.label(RichText::new("None yet. The pool only proposes when the agents agree and the Risk Manager finds nothing wrong, so quiet days are normal.").weak());
            }
            for e in &proposals {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        badge(ui, &e.side, if e.side == "LONG" { GREEN } else { RED });
                        if ui.link(RichText::new(&e.symbol).strong().size(16.0)).clicked() {
                            open = Some(e.ticker.clone());
                        }
                        ui.label(format!("confidence {:.2}", e.confidence));
                        ui.label(format!("{} sh @ {:.2} · stop {:.2} · target {:.2} · risk ${:.0}", e.shares, e.entry, e.stop, e.target, e.risk_usd));
                        if let Some(v) = &e.claude_verdict {
                            badge(ui, &format!("Claude: {v}"), BLUE);
                        }
                        if ui.button("Review trade").clicked() {
                            review = Some((*e).clone());
                        }
                    });
                    ui.label(RichText::new(e.why.join(" · ")).small().weak());
                    for v in &e.votes {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(v.role.label()).small()).on_hover_text(v.role.job());
                            vote_bar(ui, v.score);
                            ui.label(RichText::new(format!("{:+.2} {}", v.score, v.note)).small());
                        });
                    }
                    if let Some(t) = &e.thesis {
                        egui::CollapsingHeader::new("Strategist's thesis (Claude)").id_salt(format!("th{}", e.id)).show(ui, |ui| markdown(ui, t));
                    }
                });
            }
            ui.add_space(6.0);
            let passed: Vec<&pool::Entry> = entries.iter().filter(|e| !e.proposed).collect();
            ui.checkbox(&mut self.show_passed, format!("Show the {} candidates the pool passed on, and why", passed.len()));
            if self.show_passed {
                for e in passed {
                    ui.horizontal_wrapped(|ui| {
                        if ui.link(RichText::new(&e.symbol).strong()).clicked() {
                            open = Some(e.ticker.clone());
                        }
                        ui.label(RichText::new(format!("{} {:+.2}", e.side, e.confidence)).small());
                        for v in &e.votes {
                            vote_bar(ui, v.score);
                        }
                        ui.label(RichText::new(e.vetoes.join("; ")).small().color(AMBER));
                    });
                }
            }
            ui.separator();
            egui::CollapsingHeader::new("Pool log").default_open(false).show(ui, |ui| {
                for l in st.log.iter().take(80) {
                    ui.label(RichText::new(l).small().monospace());
                }
            });
        });
        if let Some(e) = review {
            self.ticket.symbol = e.symbol.clone();
            self.ticket.side = if e.side == "LONG" { Side::Buy } else { Side::Sell };
            self.ticket.quantity = e.shares.max(1) as f64;
            self.ticket.order_type = OrderType::Limit;
            self.ticket.limit_price = Some(e.entry);
            self.ticket.stop_loss = Some(e.stop);
            self.ticket.take_profit = Some(e.target);
            self.use_stop = true;
            self.use_target = true;
            self.tab = Tab::Trade;
        }
        if let Some(t) = open {
            self.analyze(ctx, t);
        }
    }

    fn ui_learning(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let st = self.pool.state.lock().unwrap().clone();
        let model = self.pool.model.read().unwrap().clone();
        ui.horizontal(|ui| {
            ui.heading("How the agents learn");
            let training = st.training.is_some() || st.agents.iter().any(|a| a.role == Role::Learner && a.busy);
            if ui.add_enabled(!training, egui::Button::new("⟳ Retrain model now")).clicked() {
                let (p, cfg, ctx) = (self.pool.clone(), self.cfg(), ctx.clone());
                self.spawn(async move {
                    let _ = p.retrain(&cfg).await;
                    ctx.request_repaint();
                });
            }
            if ui.add_enabled(!training, egui::Button::new("Grade past calls")).clicked() {
                let (p, ctx) = (self.pool.clone(), ctx.clone());
                self.spawn(async move {
                    let _ = p.learn().await;
                    ctx.request_repaint();
                });
            }
            if training {
                ui.spinner();
                ui.label(st.training.clone().unwrap_or_else(|| "working…".into()));
            }
        });
        ui.label(RichText::new(
            "1) The Quant's random forest learns from 5 years of daily bars on the most liquid S&P 500 / NASDAQ-100 stocks: 30 features \
             (trend, momentum, volatility, volume, Parabolic SAR, candlestick patterns, plus the S&P 500's trend and volatility and the stock's strength against it), \
             labelled by whether a 2:1 trade (2 ATR target, 1 ATR stop, 10 bars) worked. \
             It is tested walk-forward on three separate years, each with a model trained only on earlier data; its voting strength uses the average. It retrains weekly. \
             2) Every call the pool makes is journaled; after 10 trading days the Learner grades it and shifts voting weight \
             toward the agents that were right (multiplicative weights). 3) The Risk Manager uses the backtest: it blocks shorts while shorts lose money out-of-sample.",
        ).weak());
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            let Some(m) = model else {
                ui.label("No model yet. Click “Retrain model now” (about a minute).");
                return;
            };
            let r = &m.report;
            let d = |t: i64| chrono::DateTime::from_timestamp(t, 0).map(|d| d.format("%d %b %Y").to_string()).unwrap_or_default();
            ui.label(format!(
                "Model trained {} on {} labelled bars from {} stocks. Tested on {} unseen bars, {} to {}.",
                ago(r.trained_at), r.samples, r.symbols, r.test_samples, d(r.test_from), d(r.test_to)
            ));
            egui::Grid::new("mstats").num_columns(6).striped(true).show(ui, |ui| {
                for h in ["", "AUC (0.5 = coin flip)", "Base hit rate", "Model top 10% hit rate", "Avg R top 10%", "Avg R all bars"] {
                    ui.strong(h);
                }
                ui.end_row();
                for (n, s) in [("Long", &r.long), ("Short", &r.short)] {
                    ui.label(n);
                    ui.label(RichText::new(format!("{:.3}", s.auc)).color(if s.auc >= 0.55 { GREEN } else if s.auc >= 0.52 { AMBER } else { RED }));
                    ui.label(format!("{:.1}%", s.base_rate * 100.0));
                    ui.label(format!("{:.1}%", s.top_decile_hit_rate * 100.0));
                    ui.label(format!("{:+.3}", s.top_decile_avg_r));
                    ui.label(format!("{:+.3}", s.all_avg_r));
                    ui.end_row();
                }
            });
            if !r.folds.is_empty() {
                ui.add_space(4.0);
                ui.strong("Walk-forward: each year tested on a model trained only on earlier data");
                egui::Grid::new("folds").num_columns(6).striped(true).show(ui, |ui| {
                    for h in ["Test period", "Long AUC", "Short AUC", "Rules R/trade", "ML top 10% R/trade", "Rules + ML R/trade"] {
                        ui.strong(h);
                    }
                    ui.end_row();
                    let auc = |ui: &mut egui::Ui, a: f64| {
                        ui.label(RichText::new(format!("{a:.3}")).color(if a >= 0.55 { GREEN } else if a >= 0.52 { AMBER } else { RED }));
                    };
                    let rr = |ui: &mut egui::Ui, v: f64| {
                        ui.label(RichText::new(format!("{v:+.3}")).color(if v > 0.0 { GREEN } else { RED }));
                    };
                    for f in &r.folds {
                        ui.label(format!("{} – {}", d(f.test_from), d(f.test_to)));
                        auc(ui, f.long_auc);
                        auc(ui, f.short_auc);
                        rr(ui, f.rules_long_r);
                        rr(ui, f.ml_top_long_r);
                        rr(ui, f.rules_ml_long_r);
                        ui.end_row();
                    }
                    let (al, as_) = r.mean_auc();
                    ui.strong("Average (used for voting strength)");
                    auc(ui, al);
                    auc(ui, as_);
                    ui.end_row();
                });
            }
            for n in &r.notes {
                ui.label(RichText::new(n).small().color(AMBER));
            }
            ui.add_space(6.0);
            ui.columns(2, |cols| {
                let ui = &mut cols[0];
                ui.strong("Out-of-sample backtest, latest test year (R per trade, after costs)");
                egui::Grid::new("bt").num_columns(7).striped(true).show(ui, |ui| {
                    for h in ["Strategy", "Side", "Trades", "Win %", "Avg R", "PF", "Max DD R"] {
                        ui.strong(h);
                    }
                    ui.end_row();
                    for b in &r.backtest {
                        ui.label(&b.name);
                        ui.label(&b.side);
                        ui.label(b.trades.to_string());
                        ui.label(format!("{:.1}", b.win_rate * 100.0));
                        ui.label(RichText::new(format!("{:+.3}", b.avg_r)).color(if b.avg_r > 0.0 { GREEN } else { RED }));
                        ui.label(format!("{:.2}", b.profit_factor));
                        ui.label(format!("{:.1}", b.max_drawdown_r));
                        ui.end_row();
                    }
                });
                Plot::new("equity").height(220.0).legend(Legend::default()).show(ui, |p| {
                    for b in r.backtest.iter().filter(|b| b.name != "Every bar (baseline)") {
                        let pts: Vec<[f64; 2]> = b.equity.iter().enumerate().map(|(i, y)| [i as f64 / b.equity.len().max(1) as f64 * 100.0, *y]).collect();
                        p.line(Line::new(PlotPoints::from(pts)).name(format!("{} ({})", b.name, b.side)));
                    }
                });
                ui.label(RichText::new("Equity in R, x = % of the test period's trades").small().weak());

                let ui = &mut cols[1];
                ui.strong("What the model relies on (feature importance)");
                let maxv = r.top_features.first().map(|x| x.1).unwrap_or(1.0).max(1e-9);
                egui::Grid::new("imp").num_columns(3).spacing([8.0, 3.0]).show(ui, |ui| {
                    for (name, v) in r.top_features.iter() {
                        ui.label(RichText::new(name).small());
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(220.0, 10.0), egui::Sense::hover());
                        let w = (v / maxv * 220.0) as f32;
                        ui.painter().rect_filled(egui::Rect::from_min_size(rect.min, egui::vec2(w, 10.0)), 2.0, BLUE);
                        ui.label(RichText::new(format!("{:.1}%", v * 100.0)).small());
                        ui.end_row();
                    }
                });
            });
            ui.separator();

            let j = self.pool.journal.lock().unwrap().clone();
            ui.strong("Agent track record (graded calls)");
            egui::Grid::new("track").num_columns(5).striped(true).show(ui, |ui| {
                for h in ["Agent", "Voting weight", "Graded votes", "Right", "Avg R when followed"] {
                    ui.strong(h);
                }
                ui.end_row();
                for role in Role::VOTERS {
                    let s = j.stats.get(&role).cloned().unwrap_or_default();
                    ui.label(role.label());
                    ui.label(format!("{:.2}", j.weight(role)));
                    ui.label(s.calls.to_string());
                    ui.label(if s.calls > 0 { format!("{:.0}%", s.correct as f64 / s.calls as f64 * 100.0) } else { "-".into() });
                    ui.label(if s.calls > 0 { format!("{:+.2}", s.sum_r / s.calls as f64) } else { "-".into() });
                    ui.end_row();
                }
            });
            let graded: Vec<&pool::Entry> = j.entries.iter().rev().filter(|e| e.outcome.is_some()).take(60).collect();
            let pending = j.entries.iter().filter(|e| e.outcome.is_none()).count();
            ui.label(RichText::new(format!("{} calls journaled · {} waiting for their 10-day outcome", j.entries.len(), pending)).weak());
            for e in graded {
                let o = e.outcome.as_ref().unwrap();
                let r = if e.side == "LONG" { o.r_long } else { o.r_short };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(pool::ny_day(e.created)).small().weak());
                    ui.label(RichText::new(&e.symbol).strong());
                    ui.label(format!("{} {:+.2}", e.side, e.confidence));
                    if e.proposed {
                        badge(ui, "PROPOSED", AMBER);
                    }
                    ui.label(&o.result);
                    ui.label(RichText::new(format!("{r:+.2}R")).color(if r > 0.0 { GREEN } else { RED }));
                });
            }
        });
    }
}

/// What the user typed into "add": commas separate entries, so "Berkshire Hathaway, AAPL" is two.
/// Without commas, short words are tickers ("AAPL NVDA msft") and anything else is one company name.
fn split_entries(input: &str) -> Vec<String> {
    let input = input.trim();
    if input.contains(',') || input.contains(';') {
        return input.split([',', ';']).map(|w| w.trim().to_string()).filter(|w| !w.is_empty()).collect();
    }
    let words: Vec<&str> = input.split_whitespace().collect();
    let tickerish = |w: &str| w.trim_start_matches('$').len() <= 6 && w.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '$' | '-'));
    if words.len() > 1 && !words.iter().all(|w| tickerish(w)) {
        return vec![input.to_string()];
    }
    words.into_iter().map(str::to_string).collect()
}
