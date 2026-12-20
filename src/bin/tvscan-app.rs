// No console window behind the app on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

//! tvscan desktop app (macOS and Windows): live scanner, daily movers, chart analysis with breakout
//! signals, AI analyst (Claude, OpenAI, Gemini, local models …), news sources, background chart agent and IBKR trading.

use eframe::egui::{self, Color32, RichText};
use egui_extras::{Column, TableBuilder};
use egui_plot::{BoxElem, BoxPlot, BoxSpread, HLine, Legend, Line, LineStyle, Plot, PlotPoints, Polygon};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tvscan::ai::{self, AiOptions, AiReport};
use tvscan::alerts::{self, Alert, AlertBook, Idea};
use tvscan::algo::{self, BtResult};
use tvscan::autotrade::{self, AlgoState, Engine, Venue};
use tvscan::bars::Timeframe;
use tvscan::browser::{self, ChartInfo};
use tvscan::config::{Config, MY_STOCKS};
use tvscan::plan::{self, Plan, Stance};
use tvscan::tws::{self, Tws};
use tvscan::tipranks;
use tvscan::alpaca::{self, Alpaca};
use tvscan::display::{earnings_str, human, notify, num};
use tvscan::feeds::Source;
use tvscan::ibkr::{self, Ibkr, LiveOrder, OrderType, Outcome, Position, Side, Ticket};
use tvscan::movers::{self, MoversReport};
use tvscan::targets::{self, Bias, Target, TargetsReport};
use tvscan::quant::{self, QuantReport, Strat, Verdict};
use tvscan::news::NewsItem;
use tvscan::pool::{self, Pool, Role};
use tvscan::research::{self, Research};
use tvscan::scanner::{Row, Scanner, SymbolHit};
use tvscan::sectors::{self, Category};
use tvscan::sentiment;
use tvscan::signals::{self, Action, Signal};
use tvscan::skills;

// Accent colours, picked to read well on both the dark and the light theme.
const GREEN: Color32 = Color32::from_rgb(22, 178, 130); // up / buy / target
const RED: Color32 = Color32::from_rgb(239, 83, 80); // down / sell / stop
const AMBER: Color32 = Color32::from_rgb(242, 163, 43); // caution / avoid
const BLUE: Color32 = Color32::from_rgb(59, 130, 246); // info / links: Rekognition blue
const VIOLET: Color32 = Color32::from_rgb(167, 128, 245);
const PURPLE: Color32 = Color32::from_rgb(160, 120, 245); // multi-day / swing
const NEUTRAL: Color32 = Color32::from_rgb(140, 150, 168); // flat / no signal

#[path = "../app_ui/alerts.rs"]
mod alerts_ui;
#[path = "../app_ui/algo.rs"]
mod algo_ui;
#[path = "../app_ui/assist.rs"]
mod assist_ui;
#[path = "../app_ui/agent.rs"]
mod agent_ui;
#[path = "../app_ui/nav.rs"]
mod nav_ui;
#[path = "../app_ui/review.rs"]
mod review_ui;
#[path = "../app_ui/daytrade.rs"]
mod daytrade_ui;
#[path = "../app_ui/algo_guide.rs"]
mod algo_guide_ui;
#[path = "../app_ui/broker_connect.rs"]
mod broker_connect_ui;
#[path = "../app_ui/license_ui.rs"]
mod license_ui;
#[path = "../app_ui/flow.rs"]
mod flow;
#[path = "../app_ui/agents.rs"]
mod agents_ui;

// ───────────────────────────── theme ─────────────────────────────

/// Colour theme: a calm dark navy (default) or a soft light paper theme,
/// with larger text and more breathing room than egui's defaults.
/// Use the Mac system font (SF Pro, the font of macOS itself) when it is there; it is easier to
/// read than egui's built-in font. egui's own fonts stay as fallbacks for symbols and emoji.
fn install_fonts(ctx: &egui::Context) {
    use egui::{FontData, FontDefinitions, FontFamily};
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, path: &str, fam: FontFamily| {
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert(name.into(), std::sync::Arc::new(FontData::from_owned(bytes)));
            fonts.families.entry(fam).or_default().insert(0, name.into());
        }
    };
    add("sf", "/System/Library/Fonts/SFNS.ttf", FontFamily::Proportional);
    add("sfmono", "/System/Library/Fonts/SFNSMono.ttf", FontFamily::Monospace);
    ctx.set_fonts(fonts);
}

fn apply_theme(ctx: &egui::Context, theme: &str) {
    use egui::{FontFamily, FontId, Stroke, TextStyle};
    let light = theme == "light";
    let rgb = Color32::from_rgb;
    let (bg, panel, raised, sunken, line, text, weak, w_fill, w_hover, w_active) = if light {
        (
            rgb(243, 246, 252), // window background
            rgb(249, 251, 255), // panels
            rgb(255, 255, 255), // cards / popups
            rgb(237, 242, 250), // text boxes, plot area
            rgb(212, 220, 236), // borders
            rgb(20, 30, 62),    // text: Rekognition navy, darker
            rgb(92, 104, 132),  // secondary text
            rgb(230, 236, 248),
            rgb(216, 226, 244),
            rgb(200, 214, 240),
        )
    } else {
        (
            rgb(10, 15, 32),
            rgb(14, 21, 42),
            rgb(20, 29, 56),
            rgb(8, 12, 26),
            rgb(34, 47, 84),
            rgb(228, 234, 248),
            rgb(140, 154, 186),
            rgb(26, 37, 70),
            rgb(34, 48, 90),
            rgb(44, 62, 112),
        )
    };
    let mut v = if light { egui::Visuals::light() } else { egui::Visuals::dark() };
    v.override_text_color = Some(text);
    let _ = weak; // egui derives weak text from the main text colour
    v.window_fill = raised;
    v.panel_fill = panel;
    v.faint_bg_color = if light { rgb(240, 244, 251) } else { rgb(17, 25, 48) }; // striped rows
    v.extreme_bg_color = sunken;
    v.code_bg_color = sunken;
    v.hyperlink_color = BLUE;
    v.warn_fg_color = AMBER;
    v.error_fg_color = RED;
    v.window_stroke = Stroke::new(1.0_f32, line);
    v.window_corner_radius = 10.into();
    v.menu_corner_radius = 8.into();
    v.selection.bg_fill = if light { rgb(59, 130, 246) } else { rgb(40, 96, 200) };
    v.selection.stroke = Stroke::new(1.0_f32, if light { rgb(27, 42, 94) } else { rgb(79, 195, 247) });
    let _ = bg;
    for (w, fill, stroke_col) in [
        (&mut v.widgets.noninteractive, panel, line),
        (&mut v.widgets.inactive, w_fill, line),
        (&mut v.widgets.hovered, w_hover, BLUE),
        (&mut v.widgets.active, w_active, BLUE),
        (&mut v.widgets.open, w_hover, line),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1.0_f32, stroke_col);
        w.corner_radius = 6.into();
    }
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, text);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, text);
    v.widgets.hovered.fg_stroke = Stroke::new(1.5_f32, text);
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, text);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, line);
    // egui draws secondary ("weak") text halfway between the text colour and this one, so this
    // sets how readable hints and labels are: about (165,175,192) on dark, (82,92,110) on light.
    v.widgets.noninteractive.weak_bg_fill = if light { rgb(130, 144, 176) } else { rgb(104, 120, 160) };
    // Pin the theme so macOS light/dark mode does not override it.
    let pref = if light { egui::Theme::Light } else { egui::Theme::Dark };
    ctx.set_visuals_of(pref, v);
    ctx.set_theme(pref);

    ctx.all_styles_mut(|st| {
        st.text_styles = [
            (TextStyle::Small, FontId::new(12.0, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(14.5, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(14.5, FontFamily::Proportional)),
            (TextStyle::Heading, FontId::new(21.0, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(13.5, FontFamily::Monospace)),
        ]
        .into();
        st.spacing.item_spacing = egui::vec2(9.0, 7.0);
        st.spacing.button_padding = egui::vec2(10.0, 5.0);
        st.spacing.interact_size.y = 26.0;
        st.spacing.window_margin = egui::Margin::same(12);
        st.spacing.menu_margin = egui::Margin::same(8);
    });
}

/// A soft pill: tinted background with coloured text, for compact status tags in tables.
fn chip(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), if ui.visuals().dark_mode { 38 } else { 34 });
    egui::Frame::new()
        .fill(bg)
        .corner_radius(9)
        .inner_margin(egui::Margin::symmetric(7, 1))
        .show(ui, |ui| ui.label(RichText::new(text).color(color).strong().size(12.0)))
        .inner
}

/// Coloured category tag for a TradingView sector, with the sector and industry on hover.
fn category_tag(ui: &mut egui::Ui, sector: &str, industry: &str) -> egui::Response {
    let c = sectors::of_sector(sector);
    let (r, g, b) = c.rgb();
    let hover = if industry.is_empty() { sector.to_string() } else { format!("{sector} · {industry}") };
    chip(ui, &format!("{} {}", c.icon(), c.label()), Color32::from_rgb(r, g, b)).on_hover_text(hover)
}

/// Earnings date with a sun (before the open) or moon (after the close) marker.
fn earnings_cell(ui: &mut egui::Ui, ts: Option<i64>, timing: Option<i64>) {
    let s = earnings_str(ts);
    let (mark, tip) = match timing {
        Some(-1) => ("☀", "reports before the market opens"),
        Some(1) => ("🌙", "reports after the market closes"),
        _ => ("", "report time not confirmed yet"),
    };
    let soon = ts.map(|t| (t - chrono::Utc::now().timestamp()) < 7 * 86_400 && t > chrono::Utc::now().timestamp()).unwrap_or(false);
    let txt = RichText::new(format!("{s} {mark}"));
    ui.label(if soon { txt.color(AMBER).strong() } else { txt }).on_hover_text(tip);
}

/// Analyst consensus (TradingView) and the average price target's upside.
fn analyst_cell(ui: &mut egui::Ui, r: &Row) {
    let Some(m) = r.analyst_mark else {
        ui.label(RichText::new("—").weak());
        return;
    };
    let l = tvscan::scanner::analyst_label(m);
    let col = if m < 2.2 { GREEN } else if m < 3.0 { NEUTRAL } else { RED };
    let up = match (r.price_target, r.close) {
        (Some(t), Some(c)) if c > 0.0 => Some((t / c - 1.0) * 100.0),
        _ => None,
    };
    ui.horizontal(|ui| {
        ui.label(RichText::new(l).color(col));
        if let Some(u) = up {
            ui.label(RichText::new(format!("{u:+.0}%")).weak().small()).on_hover_text(format!("average analyst price target {}", px(r.price_target.unwrap_or(f64::NAN))));
        }
    });
}

/// A card: a raised panel with a soft border, used instead of egui's plain group box.
fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let v = ui.visuals();
    let fill = if v.dark_mode { Color32::from_rgb(24, 30, 44) } else { Color32::WHITE };
    egui::Frame::new()
        .fill(fill)
        .stroke(v.widgets.noninteractive.bg_stroke)
        .corner_radius(8)
        .inner_margin(egui::Margin::same(12))
        .show(ui, add);
}

/// A section heading inside a page: a clear title and one plain line on what the section is.
fn section(ui: &mut egui::Ui, title: &str, about: &str) {
    ui.add_space(4.0);
    ui.label(RichText::new(title).strong().size(16.5));
    if !about.is_empty() {
        ui.label(RichText::new(about).color(ui.visuals().weak_text_color()));
    }
    ui.add_space(2.0);
}

/// Price formatting for display: NaN/inf show as a dash instead of "NaN".
fn px(v: f64) -> String {
    if v.is_finite() { format!("{v:.2}") } else { "—".into() }
}

fn levels(v: &[f64]) -> String {
    if v.is_empty() { "none".into() } else { v.iter().map(|x| px(*x)).collect::<Vec<_>>().join(" · ") }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1440.0, 920.0]).with_min_inner_size([900.0, 600.0]).with_title("tvscan · Rekognition Pty Ltd"),
        ..Default::default()
    };
    let r = eframe::run_native("tvscan", opts, Box::new(|cc| Ok(Box::new(App::new(cc)))));
    // Write every history row still queued before the process ends.
    tvscan::store::shutdown_writer();
    r
}

// ───────────────────────────── live TradingView chart ─────────────────────────────

/// The live chart window (the `tvscan-chart` helper next to this binary).
struct LiveChart {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
}

type Lc = Arc<Mutex<Option<LiveChart>>>;

fn tv_interval(tf: Timeframe) -> &'static str {
    match tf {
        Timeframe::Daily => "D",
        Timeframe::Hour1 => "60",
        Timeframe::Min15 => "15",
        Timeframe::Min5 => "5",
    }
}

fn live_chart_open(lc: &Lc) -> bool {
    let mut g = lc.lock().unwrap_or_else(|e| e.into_inner());
    match g.as_mut() {
        Some(c) => match c.child.try_wait() {
            Ok(None) => true,
            _ => {
                *g = None;
                false
            }
        },
        None => false,
    }
}

/// Show `ticker` in the live chart window, opening the window if `open` is set.
fn live_chart_show(lc: &Lc, ticker: &str, tf: Timeframe, open: bool) -> anyhow::Result<()> {
    use std::io::Write;
    if live_chart_open(lc) {
        let mut g = lc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = g.as_mut() {
            if writeln!(c.stdin, "{ticker}").and_then(|_| c.stdin.flush()).is_ok() {
                return Ok(());
            }
        }
        *g = None;
    }
    if !open {
        return Ok(());
    }
    let exe = std::env::current_exe()?.with_file_name(tvscan::platform::exe_name("tvscan-chart"));
    let mut child = std::process::Command::new(&exe)
        .arg(ticker)
        .arg(tv_interval(tf))
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("could not start the live chart ({}): {e}", exe.display()))?;
    let stdin = child.stdin.take().ok_or_else(|| anyhow::anyhow!("no stdin for the live chart"))?;
    *lc.lock().unwrap_or_else(|e| e.into_inner()) = Some(LiveChart { child, stdin });
    Ok(())
}

// ───────────────────────────── TipRanks ─────────────────────────────

/// Fetch TipRanks analyst data and earnings for one ticker (2 calls), unless fresh in memory.
async fn tr_fetch(s: S, http: reqwest::Client, ticker: String, ttl_h: f64, force: bool, ctx: egui::Context) {
    let key = tvscan::scanner::bare(&ticker);
    let ttl = Duration::from_secs_f64(ttl_h.max(0.1) * 3600.0);
    {
        let g = lock(&s);
        let fresh = g.tr_assets.get(&key).map(|(t, _)| t.elapsed() < ttl).unwrap_or(false) && g.tr_earn.get(&key).map(|(t, _)| t.elapsed() < ttl).unwrap_or(false);
        if (fresh && !force) || g.busy.tipranks {
            return;
        }
    }
    let Some(c) = tipranks::Client::new(http) else {
        lock(&s).tr_err = Some("Add your TipRanks API key in Settings first.".into());
        ctx.request_repaint();
        return;
    };
    {
        let mut g = lock(&s);
        g.busy.tipranks = true;
        g.tr_err = None;
    }
    ctx.request_repaint();
    let one = [key.clone()];
    let (a, e) = tokio::join!(c.assets(&one), c.earnings(&key));
    let u = c.usage().await.ok();
    let mut g = lock(&s);
    g.busy.tipranks = false;
    match a {
        Ok(list) => {
            if let Some(x) = list.into_iter().next() {
                g.tr_assets.insert(key.clone(), (Instant::now(), x));
            } else {
                g.tr_err = Some(format!("TipRanks has no data for {key}"));
            }
        }
        Err(err) => g.tr_err = Some(format!("{err:#}")),
    }
    match e {
        Ok(x) => {
            g.tr_earn.insert(key, (Instant::now(), x));
        }
        Err(err) => {
            if g.tr_err.is_none() {
                g.tr_err = Some(format!("{err:#}"));
            }
        }
    }
    if u.is_some() {
        g.tr_usage = u;
    }
    ctx.request_repaint();
}

async fn tr_usage(s: S, http: reqwest::Client, ctx: egui::Context) {
    let Some(c) = tipranks::Client::new(http) else { return };
    match c.usage().await {
        Ok(u) => lock(&s).tr_usage = Some(u),
        Err(e) => lock(&s).tr_err = Some(format!("{e:#}")),
    }
    ctx.request_repaint();
}

fn usage_text(u: &tipranks::Usage) -> String {
    let mut t = match (u.used, u.limit) {
        (Some(a), Some(b)) => format!("{a} of {b} TipRanks calls used this month"),
        (Some(a), None) => format!("{a} TipRanks calls used this month"),
        _ => "TipRanks usage unknown".into(),
    };
    if !u.plan.is_empty() {
        t.push_str(&format!(" · plan {}", u.plan));
    }
    if !u.resets.is_empty() {
        t.push_str(&format!(" · resets {}", u.resets.chars().take(10).collect::<String>()));
    }
    t
}

fn consensus_color(label: &str) -> Color32 {
    let l = label.to_lowercase();
    if l.contains("buy") {
        GREEN
    } else if l.contains("sell") {
        RED
    } else {
        NEUTRAL
    }
}

/// 0..1 signal as a short coloured word.
fn signal_word(ui: &mut egui::Ui, name: &str, v: Option<f64>, tip: &str) {
    let Some(x) = v else { return };
    let (w, c) = if x >= 0.6 { ("positive", GREEN) } else if x <= 0.4 { ("negative", RED) } else { ("neutral", NEUTRAL) };
    ui.label(RichText::new(name).weak());
    ui.label(RichText::new(w).color(c)).on_hover_text(format!("{tip}: {x:.2} on a 0–1 scale"));
    ui.end_row();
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
    tipranks: bool,
    ideas: bool,
    ai_test: bool,
    targets: bool,
    quant: bool,
    idea: bool,
    backtest: bool,
    review: bool,
}

/// Something you asked the auto-trader to do; it runs on the trader's own loop.
#[derive(Clone)]
enum AlgoCmd {
    CloseAll,
    Close(String),
}

/// The last position review (Position review tab).
#[derive(Clone)]
struct ReviewRun {
    at: i64,
    source: String,
    live: bool,
    reviews: Vec<tvscan::review::Review>,
}

#[derive(Default)]
struct Shared {
    /// Licence status (trial / licensed / locked), checked at start and every few minutes.
    license: Option<tvscan::license::Status>,
    busy: Busy,
    /// Today's session times per market from the exchange feed, refreshed every few minutes.
    live_hours: HashMap<tvscan::market::Market, tvscan::market::LiveHours>,
    scan: Vec<Row>,
    scan_matched: usize,
    scan_time: String,
    scan_prev: Option<HashSet<String>>,
    scan_new: HashSet<String>,
    movers: Option<MoversReport>,
    movers_last_day: String,
    /// Today's targets (BUY / SHORT / WATCH signals), saved to disk between runs.
    targets: Option<TargetsReport>,
    /// Quant Lab: today's plans from the research agents (saved to disk between runs).
    quant: Option<QuantReport>,
    brief: Option<AiReport>,
    research: Option<Research>,
    ai: Option<AiReport>,
    news: Vec<NewsItem>,
    news_errors: Vec<String>,
    chart: Option<ChartInfo>,
    agent_signal: Option<Signal>,
    agent_symbol: String,
    /// Stock picked on the AI Agent tab for the agent to watch (wins over the TradingView chart).
    agent_pick: Option<String>,
    agent_events: Vec<AgentEvent>,
    ib_status: Option<ibkr::Status>,
    ib_accounts: Vec<String>,
    ib_positions: Vec<Position>,
    review: Option<ReviewRun>,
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
    /// TipRanks answers, in memory only (TipRanks' terms allow transient caching only).
    tr_assets: HashMap<String, (Instant, tipranks::Asset)>,
    tr_earn: HashMap<String, (Instant, tipranks::Earnings)>,
    tr_ideas: HashMap<String, (Instant, Vec<tipranks::Idea>)>,
    tr_usage: Option<tipranks::Usage>,
    ai_models: Vec<String>,
    /// Result of List models / Test connection on the Settings tab.
    ai_status: Option<Result<String, String>>,
    tr_err: Option<String>,
    /// Type-ahead results per query, and queries being looked up.
    suggest: HashMap<String, Vec<SymbolHit>>,
    suggest_busy: HashSet<String>,
    /// Dashboard category filter (Tech, Mining, Retail …).
    category: Option<Category>,
    errors: Vec<String>,
    /// When the last error happened and when market data last loaded, for the status bar.
    error_at: Option<Instant>,
    data_ok_at: Option<Instant>,
    /// Trade alerts (saved to disk) and the last trade idea you asked for.
    alerts: AlertBook,
    idea: Option<Arc<Idea>>,
    idea_err: Option<String>,
    idea_ai: Option<Result<AiReport, String>>,
    /// Auto-trader state (saved to disk), backtest results and a pending command.
    algo: AlgoState,
    algo_bt: Vec<BtResult>,
    algo_bt_note: String,
    algo_cmd: Option<AlgoCmd>,
    /// Broker account chosen on the Trade tab (the auto-trader uses it with IB Gateway).
    trade_account: String,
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
    Targets,
    Quant,
    Flow,
    Movers,
    Ideas,
    Analyze,
    News,
    Agent,
    Pool,
    Learning,
    Agents,
    Trade,
    Review,
    Alerts,
    Algo,
    DayTrade,
    Settings,
    License,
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
    /// Sidebar folded to icons (None: decide by window width).
    nav_compact: Option<bool>,
    /// Licence page inputs and the owner's admin panel.
    lic: license_ui::LicUi,
    flow: flow::FlowUi,
    /// How long the trade on the ticket is meant to be held (from the plan that filled it).
    ticket_hold: String,
    /// Quant Lab: stock whose details are open, and which view (plans / memory).
    quant_open: Option<String>,
    quant_memory_view: bool,
    /// Which market's playbook the memory view shows.
    quant_mem_market: tvscan::market::Market,
    plans_kick: Arc<tokio::sync::Notify>,
    /// Which type-ahead box has its list open, the highlighted row, and whether the pointer is over the list.
    live: Lc,
    tr_key_input: String,
    act_filter: Option<Role>,
    alp_key_input: String,
    alp_secret_input: String,
    /// Tiger private key being pasted (cleared once saved to the keychain).
    tiger_key_input: String,
    has_tr_key: bool,
    ideas_list: &'static str,
    ideas_cat: Category,
    sugg_open: Option<&'static str>,
    sugg_idx: usize,
    sugg_hover: bool,
    /// Alerts tab: the stock you are asking about, and which alert cards are expanded.
    idea_input: String,
    alert_filter: u8,
    /// Algo Trading tab: strategy whose backtest is charted, typed stock list, live-mode word.
    algo_chart: Option<String>,
    algo_syms_input: String,
    live_word: String,
    algo_kick: Arc<tokio::sync::Notify>,
    /// "Ask AI" side panel shown on every tab.
    assist: assist_ui::Assist,
    /// Day Trader: a command waiting for its confirmation (command, symbol), and the last note.
    day_confirm: Option<(String, String)>,
    day_note: Option<(i64, String)>,
    agent_desk: agent_ui::AgentDesk,
    /// Agents tab: cached snapshot of the agents' state, read in the background.
    agents_tab: agents_ui::AgentsTab,
    /// Event bus: facts between agents, and the latest session phase, regime and risk state.
    bus: tvscan::bus::Bus,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (cfg, _) = Config::load(None).unwrap_or_else(|_| (Config::default(), String::new()));
        let has_key = ai::api_key(&cfg.ai.provider).is_some();
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().expect("tokio runtime");
        let sc = Scanner::new().expect("http client");
        let s: S = Arc::new(Mutex::new(Shared { targets: TargetsReport::load(), quant: QuantReport::load(), alerts: AlertBook::load(), algo: AlgoState::load(), ..Default::default() }));
        let profile = Arc::new(Mutex::new(cfg.general.default_profile.clone()));
        let cfg_a = Arc::new(Mutex::new(cfg.clone()));
        let skills = skills::discover(&cfg.claude);
        let ctx = cc.egui_ctx.clone();
        install_fonts(&ctx);
        apply_theme(&ctx, &cfg.general.theme);
        let pool = Pool::new(sc.clone(), &cfg.pool);
        // History writes go through one writer thread; the bus mirrors every event into it.
        tvscan::store::start_writer();
        let bus = tvscan::bus::Bus::new();
        tvscan::bus::install(bus.clone());

        let mut app = Self {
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
            has_key,
            ticket: Ticket {
                symbol: String::new(),
                side: Side::Buy,
                quantity: 1.0,
                order_type: OrderType::Limit,
                limit_price: None,
                stop_loss: None,
                take_profit: None,
                tif: "DAY".into(),
                outside_rth: false,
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
            live: Arc::new(Mutex::new(None)),
            tr_key_input: String::new(),
            act_filter: None,
            alp_key_input: String::new(),
            alp_secret_input: String::new(),
            tiger_key_input: String::new(),
            has_tr_key: tipranks::api_key().is_some(),
            ideas_list: "top_rated",
            ideas_cat: Category::All,
            sugg_open: None,
            sugg_idx: 0,
            sugg_hover: false,
            news_mine_only: false,
            pending_open: None,
            nav_compact: None,
            lic: Default::default(),
            flow: Default::default(),
            ticket_hold: String::new(),
            quant_open: None,
            quant_memory_view: false,
            quant_mem_market: tvscan::market::Market::Us,
            plans_kick: Arc::new(tokio::sync::Notify::new()),
            idea_input: String::new(),
            alert_filter: 0,
            algo_chart: None,
            algo_syms_input: String::new(),
            live_word: String::new(),
            algo_kick: Arc::new(tokio::sync::Notify::new()),
            assist: Default::default(),
            day_confirm: None,
            day_note: None,
            agent_desk: Default::default(),
            agents_tab: Default::default(),
            bus,
        };
        lock(&app.s).license = Some(tvscan::license::status());
        if !app.licensed() {
            app.tab = Tab::License;
        }
        app.start_background(ctx);
        app
    }

    /// Licensed or in the free trial.
    fn licensed(&self) -> bool {
        lock(&self.s).license.as_ref().map(|l| l.usable()).unwrap_or(false)
    }

    // ───────── background loops ─────────

    fn start_background(&self, ctx: egui::Context) {
        // Supervised agents on the event bus. The Clock publishes each market's session phase
        // and the risk state; the loops below read them.
        // The Regime agent reads VIX, VIX3M, SPY/QQQ/RSP every 5 minutes of the US session; the
        // Stocks-in-Play Scout ranks the universe from 9:35 to 10:00 New York.
        // The LLM agents (src/agents) go through one LLM Gateway (priority queue, budget
        // reservation, feature-keyed cache), gated by the Clock's phases: the Catalyst Analyst
        // in the pre-market and the session, the post-mortem in US after hours, the research
        // overnight. What they say can only skip or shrink an entry.
        {
            let (bus, sc) = (self.bus.clone(), self.sc.clone());
            let cfg = self.cfg.clone();
            self.rt.spawn(async move {
                let c = cfg.lock().unwrap().clone();
                // Checking for AI credentials can read the keychain: off the async threads.
                let h = sc.http().clone();
                if let Ok(g) = tokio::task::spawn_blocking(move || tvscan::llm_gateway::Gateway::from_cfg(&c.ai, &c.agents, h)).await {
                    tvscan::llm_gateway::install(Arc::new(g));
                }
                // Strategies the live kill rule blocked, held in memory for the entry path.
                let _ = tokio::task::spawn_blocking(tvscan::agents::validation::refresh_blocks).await;
                let read_cfg: Arc<dyn Fn() -> Config + Send + Sync> = Arc::new(move || cfg.lock().unwrap().clone());
                let mut sup = tvscan::bus::Supervisor::new(bus);
                sup.spawn(tvscan::clock::Clock::default);
                let http = sc.http().clone();
                sup.spawn(move || tvscan::regime::RegimeAgent::new(http.clone()));
                let http = sc.http().clone();
                sup.spawn(move || tvscan::scout::ScoutAgent::new(sc.clone()));
                let rc = read_cfg.clone();
                sup.spawn(move || tvscan::agents::catalyst::CatalystAgent { http: http.clone(), cfg: rc.clone() });
                let rc = read_cfg.clone();
                sup.spawn(move || tvscan::agents::journal::JournalAgent { cfg: rc.clone() });
                let rc = read_cfg.clone();
                sup.spawn(move || tvscan::agents::validation::ResearchAgent { cfg: rc.clone() });
                let rc = read_cfg.clone();
                sup.spawn(move || tvscan::score::ScoreAgent { cfg: rc.clone() });
                sup.join().await;
            });
        }
        // 0. live market hours (pre / regular / post) for the market bar
        {
            let (sc, s, ctx) = (self.sc.clone(), self.s.clone(), ctx.clone());
            self.rt.spawn(async move {
                loop {
                    for mk in tvscan::market::Market::ALL {
                        match tvscan::market::LiveHours::fetch(sc.http(), mk).await {
                            Ok(h) => {
                                lock(&s).live_hours.insert(mk, h);
                            }
                            Err(_) => {} // keep the last good times; the timetable covers gaps
                        }
                    }
                    ctx.request_repaint();
                    tokio::time::sleep(Duration::from_secs(180)).await;
                }
            });
        }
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
                    let picked = lock(&s).agent_pick.clone();
                    let sym = picked.or_else(|| chart.as_ref().and_then(|x| x.symbol.clone()));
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
                                                let opts = AiOptions::background_from_cfg(&c.ai);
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
        // 4. today's targets: refresh before the open and after the close (weekdays), and once at
        //    startup if the latest refresh was missed; picks go into My stocks.
        {
            let (sc, s, cfg, ctx, kick, prof) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), ctx.clone(), self.plans_kick.clone(), self.profile.clone());
            self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(8)).await;
                loop {
                    let c = cfg.lock().unwrap().clone();
                    if c.targets.enabled && !lock(&s).busy.targets {
                        let ny = chrono::Utc::now().with_timezone(&chrono_tz::America::New_York);
                        let pre = targets::parse_hm(&c.targets.premarket_et, (8, 30));
                        let post = targets::parse_hm(&c.targets.after_close_et, (16, 20));
                        let (slot, session) = targets::due_slot(ny, pre, post);
                        if slot != c.targets.last_slot {
                            run_targets(&sc, &s, &cfg, &ctx, &kick, &prof, session, Some(slot)).await;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            });
        }
        // 4b. Quant Lab: research the selected stocks before the open and after the close, right
        //     after today's targets so their picks are included; once at startup if missed.
        {
            let (sc, s, cfg, ctx) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), ctx.clone());
            self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(15)).await;
                loop {
                    let c = cfg.lock().unwrap().clone();
                    if c.quant.auto_run && !lock(&s).busy.quant && !lock(&s).busy.targets {
                        let ny = chrono::Utc::now().with_timezone(&chrono_tz::America::New_York);
                        let pre = targets::parse_hm(&c.targets.premarket_et, (8, 30));
                        let post = targets::parse_hm(&c.targets.after_close_et, (16, 20));
                        let (slot, _) = targets::due_slot(ny, pre, post);
                        let targets_done = !c.targets.enabled || c.targets.last_slot == slot;
                        if slot != c.quant.last_slot && targets_done {
                            run_quant(sc.http().clone(), &s, &cfg, &ctx, Some(slot)).await;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            });
        }
        // 5. multi-agent pool: a cycle every interval_min minutes
        {
            let (p, s, cfg, ctx, bus) = (self.pool.clone(), self.s.clone(), self.cfg.clone(), ctx.clone(), self.bus.clone());
            self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(20)).await;
                loop {
                    let c = cfg.lock().unwrap().clone();
                    // Trading days only, pre-market to after hours (the Clock's US phase).
                    if c.pool.enabled && pool::cycle_due(bus.phase(tvscan::market::Market::Us)) {
                        let chart = lock(&s).chart.as_ref().and_then(|x| x.symbol.clone());
                        let es = p.cycle(&c, chart).await;
                        let props: Vec<String> = es.iter().filter(|e| e.proposed).map(|e| format!("{} {}", e.side, e.symbol)).collect();
                        if c.alerts.from_pool {
                            push_alerts(&s, &c, es.iter().filter_map(alerts::from_pool).collect());
                        } else if !props.is_empty() && c.general.notify {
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
                        // Grading needs new daily bars: trading days only. Retraining may run any day.
                        if pool::learn_due(chrono::Utc::now().timestamp()) {
                            let _ = p.learn().await;
                        }
                        if p.model_stale(&c.pool) {
                            let _ = p.retrain(&c).await;
                        }
                        ctx.request_repaint();
                    }
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                }
            });
        }
        // 4c. Quant Lab plans trigger during the session: re-check the stocks with a plan every
        //     5 minutes while their market is open and alert when a BUY / SHORT plan goes live.
        {
            let (sc, s, cfg) = (self.sc.clone(), self.s.clone(), self.cfg.clone());
            self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(45)).await;
                loop {
                    let c = cfg.lock().unwrap().clone();
                    if c.alerts.from_quant && !lock(&s).busy.quant {
                        let now = chrono::Utc::now().timestamp();
                        let syms: Vec<String> = lock(&s)
                            .quant
                            .as_ref()
                            .map(|r| r.stocks.iter().filter(|a| a.verdict != Verdict::NoTrade && algo::in_session(a.market, now, 5, 20)).map(|a| a.symbol.clone()).take(15).collect())
                            .unwrap_or_default();
                        for sym in syms {
                            if let Ok(adv) = quant::study_one(sc.http(), &sym).await {
                                if let Some(a) = alerts::from_quant(&adv) {
                                    push_alerts(&s, &c, vec![a]);
                                }
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(300)).await;
                }
            });
        }
        // Licence: re-checked every 10 minutes (trial days, expiry, clock).
        {
            let (s, ctx) = (self.s.clone(), ctx.clone());
            self.rt.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    let st = tokio::task::spawn_blocking(tvscan::license::status).await.ok();
                    if let Some(st) = st {
                        lock(&s).license = Some(st);
                        ctx.request_repaint();
                    }
                }
            });
        }
        // 7. Auto-trader: a pass every 30 seconds while it is running (and on Start / Stop / Close).
        {
            let (sc, s, cfg, ctx, kick) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), ctx.clone(), self.algo_kick.clone());
            self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let mut engine = Engine::default();
                let mut last_preview: Option<Instant> = None;
                // IB Gateway reconnects: 5 s, then doubling to 60 s between tries.
                let mut backoff = tvscan::risk::Backoff::default();
                loop {
                    // The kill switch (risk.rs; also `tvscan kill`): disarm the algo until you
                    // start it again, and close what it opened on every pass until it is flat.
                    let kill = tvscan::risk::killed();
                    if kill.is_some() {
                        let mut live = cfg.lock().unwrap();
                        if live.algo.armed {
                            live.algo.armed = false;
                            let _ = live.save_user();
                        }
                    }
                    let c = cfg.lock().unwrap().clone();
                    engine.risk = c.risk.clone();
                    engine.agents = c.agents.clone();
                    engine.score = c.score.clone();
                    if autotrade::web_engine_active() {
                        // The always-on web service trades: show its state, never trade here.
                        let mut st = AlgoState::load();
                        st.status = format!("Trading runs in the tvscan web service (open it in your browser). {}", st.status);
                        if lock(&s).algo_cmd.take().is_some() {
                            st.note("Close requests go through the web app while the web service trades.");
                        }
                        lock(&s).algo = st;
                        ctx.request_repaint();
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                            _ = kick.notified() => {}
                        }
                        continue;
                    }
                    let mut cmd = lock(&s).algo_cmd.take();
                    if kill.is_some() && cmd.is_none() && !lock(&s).algo.positions.is_empty() {
                        cmd = Some(AlgoCmd::CloseAll);
                    }
                    if c.algo.armed || cmd.is_some() {
                        let mut venue = algo_venue(&c, &s, sc.http());
                        let mut st = lock(&s).algo.clone();
                        // IB Gateway gone: reconnect with backoff instead of skipping passes. The
                        // pass then runs at once, so stops and flat-by-close carry on.
                        let now = chrono::Utc::now().timestamp();
                        if venue.is_err() && c.algo.mode != "sim" && c.broker.kind == "ibkr" && c.ibkr.mode == "tws" && backoff.due(now) {
                            tws_connect(&s, &c.ibkr, &sc, &ctx, true).await;
                            venue = algo_venue(&c, &s, sc.http());
                            if venue.is_ok() {
                                if backoff.fails() > 0 {
                                    st.note("Reconnected to IB Gateway.");
                                }
                                backoff.reset();
                            } else {
                                let wait = backoff.fail(now);
                                if backoff.fails() == 1 || wait < 60 {
                                    st.note(format!("IB Gateway is not reachable; trying again in {wait} seconds."));
                                }
                            }
                        } else if venue.is_ok() {
                            backoff.reset();
                        }
                        let mut evs = vec![];
                        match (&venue, cmd) {
                            (Ok(v), Some(AlgoCmd::CloseAll)) => evs.extend(engine.flatten(v, &mut st, "closed by you").await),
                            (Ok(v), Some(AlgoCmd::Close(sym))) => evs.extend(engine.close_symbol(v, &mut st, &sym, "closed by you").await),
                            (Err(e), Some(_)) => st.note(format!("Could not close: {e}")),
                            _ => {}
                        }
                        let licensed = lock(&s).license.as_ref().map(|l| l.usable()).unwrap_or(false);
                        if c.algo.armed && !licensed {
                            st.status = "Paused: a tvscan licence is needed (Licence page). Open positions keep their broker stops.".into();
                        } else if c.algo.armed {
                            let syms = algo_symbols(&c);
                            if c.algo.strategies.is_empty() {
                                st.status = "Pick at least one strategy.".into();
                            } else if syms.is_empty() {
                                st.status = "No stocks to trade: add stocks to My stocks or list them here.".into();
                            } else {
                                match &venue {
                                    Ok(v) => evs.extend(engine.tick(&sc, &c.algo, &syms, v, &mut st).await),
                                    Err(e) => {
                                        // Connected to IB Gateway but the account list came back
                                        // empty at startup: load it again instead of waiting for
                                        // the Trade tab to be opened.
                                        let tws = lock(&s).tws.clone().filter(|t| t.is_connected());
                                        let no_accounts = lock(&s).ib_accounts.is_empty();
                                        if let (Some(t), true) = (tws, no_accounts) {
                                            tws_load(&s, &t, &sc, &c.ibkr.account).await;
                                        }
                                        if st.status != *e {
                                            st.note(e.clone());
                                        }
                                        st.status = e.clone();
                                    }
                                }
                            }
                        }
                        let _ = st.save();
                        lock(&s).algo = st;
                        algo_events(&s, &c, evs);
                        ctx.request_repaint();
                    } else if last_preview.map(|t: Instant| t.elapsed() > Duration::from_secs(60)).unwrap_or(true) {
                        // Stopped: keep the live board current as a preview of what it would do.
                        last_preview = Some(Instant::now());
                        let syms = algo_symbols(&c);
                        let mut st = lock(&s).algo.clone();
                        engine.preview(&sc, &c.algo, &syms, &mut st).await;
                        st.status = "Stopped: press Start to trade. The board below previews what it would do.".into();
                        let mut g = lock(&s);
                        g.algo.board = st.board;
                        g.algo.board_time = st.board_time;
                        g.algo.phase = st.phase;
                        g.algo.next = st.next;
                        g.algo.status = st.status;
                        drop(g);
                        ctx.request_repaint();
                    }
                    // While reconnecting, the next try may be due sooner than the next pass.
                    let wait = match backoff.wait(chrono::Utc::now().timestamp()) {
                        0 => 30,
                        w => w.clamp(5, 30) as u64,
                    };
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                        _ = kick.notified() => {}
                    }
                }
            });
        }
        // 8. Watchdog: with positions open, a loud alert when IB Gateway, prices or either
        // engine's loop has been silent for more than `[risk] stale_alert_secs` (2 minutes).
        {
            let (s, cfg, ctx) = (self.s.clone(), self.cfg.clone(), ctx.clone());
            self.rt.spawn(async move {
                let mut dog = tvscan::risk::Watchdog::default();
                loop {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    let (max_age, armed) = {
                        let c = cfg.lock().unwrap();
                        (c.risk.stale_alert_secs.max(30), c.algo.armed)
                    };
                    let now = chrono::Utc::now().timestamp();
                    let algo = lock(&s).algo.clone();
                    let day = tokio::task::spawn_blocking(tvscan::daytrade::DayState::load).await.unwrap_or_default();
                    // A stopped algo leaves its positions to their broker stops on purpose; it is
                    // watched while running here or in the web service (whose state the app shows).
                    let algo_open = if armed || autotrade::web_engine_active() { algo.positions.len() } else { 0 };
                    let engines = [
                        tvscan::risk::Health { name: "The algo", open: algo_open, beat: algo.heartbeat, broker: algo.broker_at, prices: algo.prices_at },
                        tvscan::risk::Health { name: "The Day Trader", open: day.open_count(), beat: day.updated, broker: day.broker_at, prices: day.prices_at },
                    ];
                    let problem = tvscan::risk::merge(engines.iter().filter_map(|h| tvscan::risk::stale(h, now, max_age)).collect());
                    if let Some((title, msg)) = dog.step(now, problem) {
                        // Always shown, whatever the notification setting: positions may be unwatched.
                        notify(&title, &msg);
                        err(&s, &ctx, format!("{title}: {msg}"));
                    }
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
                    let is_ib = cfg.lock().unwrap().broker.kind == "ibkr";
                    if c.mode == "tws" && is_ib {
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

    /// Type-ahead list under a text box: looks up the last entry as you type (ticker or company
    /// name) and returns the stock you picked with a click, or with ↑/↓ and Enter.
    fn suggestions(&mut self, ui: &egui::Ui, ctx: &egui::Context, id: &'static str, text: &str, resp: &egui::Response) -> Option<SymbolHit> {
        let q = text.rsplit([',', ';']).next().unwrap_or("").trim().to_string();
        if resp.changed() {
            self.sugg_open = Some(id);
            self.sugg_idx = 0;
        }
        let open = self.sugg_open == Some(id) && !q.is_empty() && (resp.has_focus() || self.sugg_hover);
        if !open {
            if self.sugg_open == Some(id) && !resp.has_focus() && !self.sugg_hover {
                self.sugg_open = None;
            }
            return None;
        }
        let key = q.to_lowercase();
        let hits = {
            let mut g = lock(&self.s);
            let hits = g.suggest.get(&key).cloned();
            if hits.is_none() && !g.suggest_busy.contains(&key) {
                g.suggest_busy.insert(key.clone());
                let (sc, s, ctx2, k) = (self.sc.clone(), self.s.clone(), ctx.clone(), key.clone());
                self.rt.spawn(async move {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let r = sc.search(&k).await.unwrap_or_default();
                    let mut g = lock(&s);
                    g.suggest_busy.remove(&k);
                    if g.suggest.len() > 300 {
                        g.suggest.clear();
                    }
                    g.suggest.insert(k, r);
                    ctx2.request_repaint();
                });
            }
            hits
        };
        let hits: Vec<SymbolHit> = hits.unwrap_or_default().into_iter().take(8).collect();
        let mut picked = None;
        if !hits.is_empty() && resp.has_focus() {
            if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                self.sugg_idx = (self.sugg_idx + 1).min(hits.len() - 1);
            }
            if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                self.sugg_idx = self.sugg_idx.saturating_sub(1);
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.sugg_open = None;
                return None;
            }
        }
        let area = egui::Area::new(egui::Id::new(("sugg", id)))
            .order(egui::Order::Foreground)
            .fixed_pos(resp.rect.left_bottom() + egui::vec2(0.0, 4.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(resp.rect.width().max(340.0));
                    if hits.is_empty() {
                        let busy = lock(&self.s).suggest_busy.contains(&key);
                        ui.label(RichText::new(if busy { "Searching…" } else { "No US stock found" }).weak());
                        return;
                    }
                    for (i, h) in hits.iter().enumerate() {
                        let exch = h.ticker.split(':').next().unwrap_or("");
                        let sel = i == self.sugg_idx;
                        let r = ui
                            .horizontal(|ui| {
                                let r = ui.selectable_label(sel, RichText::new(format!("{:<6}", h.symbol)).strong().monospace());
                                ui.label(RichText::new(&h.name).color(if sel { Color32::WHITE } else { ui.visuals().text_color() }));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.label(RichText::new(format!("{exch}{}", if h.kind == "fund" { " · ETF" } else { "" })).weak().small());
                                });
                                r
                            })
                            .inner;
                        if r.clicked() {
                            picked = Some(h.clone());
                        }
                        if r.hovered() {
                            self.sugg_idx = i;
                        }
                    }
                    ui.label(RichText::new("↑ ↓ to choose · Enter or click to pick · Esc to close").weak().small());
                });
            });
        self.sugg_hover = area.response.contains_pointer();
        if picked.is_none() && resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            picked = hits.get(self.sugg_idx).cloned();
        }
        if picked.is_some() {
            self.sugg_open = None;
            self.sugg_hover = false;
        }
        picked
    }

    fn spawn<F: std::future::Future<Output = ()> + Send + 'static>(&self, f: F) {
        self.rt.spawn(f);
    }

    fn cfg(&self) -> Config {
        self.cfg.lock().unwrap().clone()
    }

    fn ai_opts(&self) -> AiOptions {
        let c = self.cfg();
        AiOptions::from_cfg(&c.ai)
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
        let (lc, follow) = (self.live.clone(), self.cfg().general.live_chart_follow);
        let (tr_auto, tr_ttl) = (self.cfg().tipranks.auto_on_analyze && self.has_tr_key, self.cfg().tipranks.cache_hours);
        {
            let mut g = lock(&s);
            g.busy.research = true;
            g.ai = None;
        }
        self.spawn(async move {
            let r = research::run(&sc, &sources, &symbol, tf).await;
            if let (Ok(r), true) = (&r, follow) {
                let _ = live_chart_show(&lc, &r.ticker, tf, false);
            }
            if let (Ok(r), true) = (&r, tr_auto) {
                let (s2, h, t, c2) = (s.clone(), sc.http().clone(), r.ticker.clone(), ctx.clone());
                tokio::spawn(tr_fetch(s2, h, t, tr_ttl, false, c2));
            }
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
                    err(&s, &ctx, format!("AI: {e:#}"));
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

    fn broker(&self) -> String {
        self.cfg().broker.kind
    }

    fn broker_name(&self) -> String {
        let b = self.cfg().broker;
        match b.kind.as_str() {
            "alpaca" => format!("Alpaca ({})", if b.alpaca_paper { "paper" } else { "live" }),
            "other" => if b.other_name.is_empty() { "your broker".into() } else { b.other_name },
            "moomoo" => format!("moomoo ({})", if b.moomoo_paper { "paper" } else { "live" }),
            "tiger" => "Tiger Brokers".into(),
            "saxo" => format!("Saxo ({})", if b.saxo_live { "LIVE" } else { "SIM" }),
            _ => "Interactive Brokers".into(),
        }
    }

    /// Paper (simulated) account for the current broker?
    fn paper_now(&self) -> bool {
        match self.broker().as_str() {
            "alpaca" => self.cfg().broker.alpaca_paper,
            "other" => false,
            "moomoo" => self.cfg().broker.moomoo_paper,
            "tiger" => { let a = self.cfg().broker.tiger_account; a.len() >= 17 && a.chars().all(|c| c.is_ascii_digit()) }
            "saxo" => !self.cfg().broker.saxo_live,
            _ => ibkr::is_paper(&self.account),
        }
    }

    /// moomoo / Tiger / Saxo connection for manual orders, when one of those is chosen.
    fn api_broker(&self) -> Option<Result<tvscan::brokers::Api, String>> {
        tvscan::brokers::Api::from_cfg(self.sc.http(), &self.cfg().broker, true)
    }

    fn api_refresh(&self, ctx: &egui::Context) {
        let a = match self.api_broker() {
            Some(Ok(a)) => a,
            Some(Err(e)) => {
                let mut g = lock(&self.s);
                g.ib_status = None;
                g.ib_msg = e;
                return;
            }
            None => return,
        };
        let (s, ctx) = (self.s.clone(), ctx.clone());
        lock(&s).busy.ibkr = true;
        self.spawn(async move {
            let sum = a.summary().await;
            let (pos, ords) = tokio::join!(a.positions(), a.orders());
            let mut g = lock(&s);
            g.busy.ibkr = false;
            match sum {
                Ok(m) => {
                    g.ib_status = Some(ibkr::Status { authenticated: true, connected: true, competing: false, message: m });
                    g.ib_accounts = vec![a.name()];
                    let mut notes = vec![];
                    match pos {
                        Ok(p) => g.ib_positions = p,
                        Err(e) => notes.push(format!("positions: {e:#}")),
                    }
                    match ords {
                        Ok(o) => g.ib_orders = o,
                        Err(e) => notes.push(format!("orders: {e:#}")),
                    }
                    g.ib_msg = notes.join(" · ");
                }
                Err(e) => {
                    g.ib_status = None;
                    g.ib_msg = format!("{e:#}");
                }
            }
            ctx.request_repaint();
        });
    }

    fn alpaca(&self) -> Option<Alpaca> {
        Alpaca::new(self.sc.http().clone(), self.cfg().broker.alpaca_paper)
    }

    fn alpaca_refresh(&self, ctx: &egui::Context) {
        let Some(a) = self.alpaca() else {
            lock(&self.s).ib_msg = "Save your Alpaca API key id and secret first.".into();
            return;
        };
        let (s, ctx) = (self.s.clone(), ctx.clone());
        lock(&s).busy.ibkr = true;
        self.spawn(async move {
            let acct = a.account().await;
            let (pos, ords) = tokio::join!(a.positions(), a.orders());
            let mut g = lock(&s);
            g.busy.ibkr = false;
            match acct {
                Ok(x) => {
                    g.ib_status = Some(ibkr::Status {
                        authenticated: true,
                        connected: true,
                        competing: false,
                        message: format!("{} account {} · equity ${:.2} · buying power ${:.2}", if a.paper { "paper" } else { "LIVE" }, x.status.to_lowercase(), x.equity, x.buying_power),
                    });
                    g.ib_accounts = vec![x.number];
                    g.ib_positions = pos.unwrap_or_default();
                    g.ib_orders = ords.unwrap_or_default();
                    g.ib_msg.clear();
                }
                Err(e) => {
                    g.ib_status = None;
                    g.ib_msg = format!("{e:#}");
                }
            }
            ctx.request_repaint();
        });
    }

    fn ib_refresh(&self, ctx: &egui::Context) {
        if self.broker() == "alpaca" {
            return self.alpaca_refresh(ctx);
        }
        if self.broker() == "other" {
            return;
        }
        if matches!(self.broker().as_str(), "moomoo" | "tiger" | "saxo") {
            return self.api_refresh(ctx);
        }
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
        if !self.licensed() {
            lock(&self.s).ib_msg = "A tvscan licence is needed to place orders (Licence page).".into();
            return;
        }
        let mut t = self.ticket.clone();
        if !self.use_stop {
            t.stop_loss = None;
        }
        if !self.use_target {
            t.take_profit = None;
        }
        if self.broker() == "alpaca" {
            let Some(a) = self.alpaca() else { return };
            let (s, ctx2, me) = (self.s.clone(), ctx.clone(), ctx.clone());
            lock(&s).busy.ibkr = true;
            self.spawn(async move {
                let r = a.place(&t).await;
                apply_outcome(&s, &ctx2, r, &t.describe());
                lock(&s).busy.ibkr = false;
                me.request_repaint();
            });
            // Refresh positions and orders shortly after.
            let (s2, c2, a2) = (self.s.clone(), ctx.clone(), self.alpaca());
            self.spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                if let Some(a) = a2 {
                    let (p, o) = tokio::join!(a.positions(), a.orders());
                    let mut g = lock(&s2);
                    g.ib_positions = p.unwrap_or_default();
                    g.ib_orders = o.unwrap_or_default();
                }
                c2.request_repaint();
            });
            return;
        }
        if let Some(r) = self.api_broker() {
            let a = match r {
                Ok(a) => a,
                Err(e) => {
                    lock(&self.s).ib_msg = e;
                    return;
                }
            };
            let (s, ctx2) = (self.s.clone(), ctx.clone());
            lock(&s).busy.ibkr = true;
            self.spawn(async move {
                let r = a.place(&t).await;
                apply_outcome(&s, &ctx2, r, &t.describe());
                lock(&s).busy.ibkr = false;
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let (p, o) = tokio::join!(a.positions(), a.orders());
                let mut g = lock(&s);
                g.ib_positions = p.unwrap_or_default();
                g.ib_orders = o.unwrap_or_default();
                ctx2.request_repaint();
            });
            return;
        }
        if self.broker() == "other" {
            ctx.copy_text(t.describe());
            let url = self.cfg().broker.other_url;
            if !url.is_empty() {
                ctx.open_url(egui::OpenUrl::new_tab(url));
            }
            lock(&self.s).ib_msg = format!("Order copied: {}. Paste or enter it in {}.", t.describe(), self.broker_name());
            return;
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
        Stance::Wait => NEUTRAL,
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

/// Strong Buy … Strong Sell: a confirmed breakout / breakdown, strong when TradingView's
/// technical rating agrees; otherwise the technical rating itself.
fn plan_call(p: Option<&Plan>, rating: Option<f64>) -> (&'static str, egui::Color32) {
    let r = rating.unwrap_or(0.0);
    match p.map(|p| p.stance) {
        Some(Stance::Enter) => (if r >= 0.1 { "STRONG BUY" } else { "BUY" }, GREEN),
        Some(Stance::Exit) => (if r <= -0.1 { "STRONG SELL" } else { "SELL" }, RED),
        _ => match rating {
            Some(x) if x >= 0.5 => ("Strong Buy", GREEN),
            Some(x) if x >= 0.1 => ("Buy", GREEN),
            Some(x) if x > -0.1 => ("Neutral", NEUTRAL),
            Some(x) if x > -0.5 => ("Sell", RED),
            Some(_) => ("Strong Sell", RED),
            None => ("—", NEUTRAL),
        },
    }
}

/// Entry / stop / target for the side the trend allows.
fn side_levels(p: &Plan) -> (String, egui::Color32) {
    let long = p.long_levels.map(|[e, s, t]| format!("{} {e:.2} · stop {s:.2} · tgt {t:.2}", if p.stance == Stance::Enter { "buy" } else { "buy >" }));
    let short = match (p.short_entry, p.short_stop, p.short_target) {
        (Some(e), Some(s), Some(t)) => Some(format!("{} {e:.2} · stop {s:.2} · tgt {t:.2}", if p.stance == Stance::Exit { "short" } else { "short <" })),
        _ => None,
    };
    match p.side.as_str() {
        "Long" => (long.unwrap_or_else(|| plan_levels(p)), GREEN),
        "Short" => (short.unwrap_or_else(|| plan_levels(p)), RED),
        "Long or short" => match (long, short) {
            (Some(l), Some(s)) => (format!("{l}  |  {s}"), NEUTRAL),
            _ => (plan_levels(p), NEUTRAL),
        },
        "None" => (format!("stay out · exit < {:.2}", p.exit_below), AMBER),
        _ => (plan_levels(p), stance_color(p.stance)),
    }
}

/// Page explanation, folded away so the data comes first.
fn about(ui: &mut egui::Ui, text: &str) {
    egui::CollapsingHeader::new(RichText::new("How this page works").weak()).id_salt(("about", ui.id())).show(ui, |ui| {
        ui.label(RichText::new(text).weak());
    });
}

/// Small coloured stance tag; hover shows the full plan.
fn plan_tag(ui: &mut egui::Ui, p: &Plan) -> egui::Response {
    let r = chip(ui, p.stance.label(), stance_color(p.stance));
    let mut tip = p.headline.clone();
    if let (Some(e), Some(s), Some(t)) = (p.entry, p.stop, p.target) {
        tip.push_str(&format!("\nEntry {e:.2} · stop {s:.2} · target {t:.2}"));
    }
    if let (Some(e), Some(s), Some(t)) = (p.short_entry, p.short_stop, p.short_target) {
        tip.push_str(&format!("\nShort side: below {e:.2} · stop {s:.2} · target {t:.2}"));
    }
    if !p.side.is_empty() {
        tip.push_str(&format!("\nCan go: {}", p.side));
    }
    tip.push_str(&format!("\nHolders: exit on a close below {:.2}", p.exit_below));
    if !p.hold.is_empty() {
        tip.push_str(&format!("\nHow long: {}", p.hold));
    }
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
    if !mine.is_empty() && (full_due || mine.iter().any(|m| !have.contains(&tvscan::market::qsym(m)))) {
        for r in sc.quotes(&mine).await.unwrap_or_default() {
            if let Some(e) = r.earnings_ts {
                earnings.insert(r.symbol.clone(), e);
            }
            want.insert(0, r.ticker.clone());
        }
        for m in &mine {
            if !want.iter().any(|w| tvscan::market::qsym(w) == tvscan::market::qsym(m)) {
                want.insert(0, m.clone());
            }
        }
    }
    let mut seen = HashSet::new();
    want.retain(|w| seen.insert(tvscan::market::qsym(w)));
    want.truncate(90);
    let todo: Vec<String> = if full_due { want.clone() } else { want.iter().filter(|w| !have.contains(&tvscan::market::qsym(w))).cloned().collect() };
    if todo.is_empty() {
        return;
    }
    lock(s).busy.plans = true;
    let (plans, errors) = plan::for_tickers(sc, &todo, &earnings).await;
    let c = cfg.lock().unwrap().clone();
    if c.alerts.from_plans {
        // Breakout alerts for your own stocks only (not every scanner row).
        let mine_q: HashSet<String> = mine.iter().map(|m| tvscan::market::qsym(m)).collect();
        push_alerts(s, &c, plans.iter().filter(|p| mine_q.contains(&tvscan::market::qsym(&p.symbol))).filter_map(alerts::from_plan).collect());
    }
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
    // Right after connecting, IB Gateway can answer the account list empty: ask a few times.
    let mut accts = vec![];
    for i in 0..4 {
        accts = t.accounts().await.unwrap_or_default();
        if !accts.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500 * (i + 1))).await;
    }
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
    let Ok((_, mut p)) = c.profile(Some(&name)) else { return };
    let cat = lock(s).category.unwrap_or(Category::All);
    if cat != Category::All && name != MY_STOCKS {
        p.sectors = cat.tv_sectors().iter().map(|x| x.to_string()).collect();
    }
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

/// Refresh today's targets; with auto-add on, put the picks into My stocks (your own stocks
/// stay, yesterday's automatic picks go). `slot` marks a scheduled refresh as done.
#[allow(clippy::too_many_arguments)]
async fn run_targets(sc: &Scanner, s: &S, cfg: &Arc<Mutex<Config>>, ctx: &egui::Context, kick: &tokio::sync::Notify, prof: &Arc<Mutex<String>>, session: &str, slot: Option<String>) {
    let mut c = cfg.lock().unwrap().clone();
    lock(s).busy.targets = true;
    ctx.request_repaint();
    let before = c.watchlist.clone();
    let r = targets::run(sc, &mut c, session, true).await;
    lock(s).busy.targets = false;
    match r {
        Ok((rep, _)) => {
            let changed = {
                // Apply only what the refresh changed, onto the live settings.
                let mut live = cfg.lock().unwrap();
                let changed = c.watchlist != before;
                if changed {
                    // Keep anything the user added while the scan ran.
                    let mut wl = c.watchlist.clone();
                    for w in &live.watchlist {
                        let b = tvscan::scanner::bare(w);
                        if !before.iter().any(|x| tvscan::scanner::bare(x) == b) && !wl.iter().any(|x| tvscan::scanner::bare(x) == b) {
                            wl.push(w.clone());
                        }
                    }
                    live.watchlist = wl;
                    live.targets.auto = c.targets.auto.clone();
                }
                if let Some(sl) = &slot {
                    live.targets.last_slot = sl.clone();
                }
                if let Err(e) = live.save_user() {
                    drop(live);
                    err(s, ctx, format!("could not save My stocks: {e:#}"));
                }
                changed
            };
            let (b, sh) = (rep.picked().iter().filter(|t| t.bias == Bias::Long).count(), rep.picked().iter().filter(|t| t.bias == Bias::Short).count());
            let secs: HashSet<_> = rep.picked().iter().map(|t| t.category()).collect();
            let auto_add = c.targets.auto_add;
            lock(s).targets = Some(rep);
            if changed {
                kick.notify_one();
                if *prof.lock().unwrap() == MY_STOCKS {
                    let (sc, s, cfg, prof, ctx) = (sc.clone(), s.clone(), cfg.clone(), prof.clone(), ctx.clone());
                    tokio::spawn(async move { run_scan(&sc, &s, &cfg, &prof, &ctx).await });
                }
            }
            if slot.is_some() && cfg.lock().unwrap().general.notify {
                notify(
                    "tvscan · Today's targets",
                    &format!("{b} buy and {sh} short signals across {} sectors ({session}){}", secs.len(), if auto_add { ", added to My stocks" } else { "" }),
                );
            }
        }
        Err(e) => err(s, ctx, format!("today's targets: {e:#}")),
    }
    ctx.request_repaint();
}

/// Quant Lab: research the selected stocks and plan the session. `slot` marks a scheduled
/// run as done.
async fn run_quant(http: reqwest::Client, s: &S, cfg: &Arc<Mutex<Config>>, ctx: &egui::Context, slot: Option<String>) {
    let c = cfg.lock().unwrap().clone();
    let syms = quant::selected(&c);
    if syms.is_empty() {
        err(s, ctx, "Quant Lab: add stocks to My stocks first");
        return;
    }
    lock(s).busy.quant = true;
    ctx.request_repaint();
    let r = quant::run(&http, &syms).await;
    lock(s).busy.quant = false;
    if let Some(sl) = &slot {
        let mut live = cfg.lock().unwrap();
        live.quant.last_slot = sl.clone();
        let _ = live.save_user();
    }
    match r {
        Ok(rep) => {
            let trades = rep.stocks.iter().filter(|a| a.verdict != Verdict::NoTrade).count();
            if slot.is_some() && c.general.notify {
                notify(
                    "tvscan · Quant Lab",
                    &format!("{trades} of {} stocks have a tested plan for {} (playbook v{})", rep.stocks.len(), rep.for_day, rep.playbook_version),
                );
            }
            if c.alerts.from_quant {
                push_alerts(s, &c, rep.stocks.iter().filter_map(alerts::from_quant).collect());
            }
            lock(s).quant = Some(rep);
        }
        Err(e) => err(s, ctx, format!("Quant Lab: {e:#}")),
    }
    ctx.request_repaint();
}

/// Add alerts to the book and pop up the new ones in the notification area.
fn push_alerts(s: &S, cfg: &Config, list: Vec<Alert>) {
    if list.is_empty() {
        return;
    }
    let mut fresh = vec![];
    {
        let mut g = lock(s);
        for a in list {
            let asked = a.source == "Trade idea" || a.source == "Algo";
            if !asked && a.confidence < cfg.alerts.min_confidence {
                continue;
            }
            if g.alerts.add(a.clone()) {
                fresh.push(a);
            }
        }
        if !fresh.is_empty() {
            let _ = g.alerts.save();
        }
    }
    if cfg.alerts.notify {
        for a in fresh.iter().take(4) {
            notify(&a.title(), &a.body());
        }
        if fresh.len() > 4 {
            notify("tvscan · trade alerts", &format!("{} more alerts on the Alerts tab", fresh.len() - 4));
        }
    }
}

/// Stocks the auto-trader watches: its own list, else My stocks.
fn algo_symbols(c: &Config) -> Vec<String> {
    // ASX trading ticked: ASX stocks only (see Config::algo_symbols).
    c.algo_symbols()
}

/// Where the auto-trader's orders go, for its mode and the broker set on the Trade tab.
fn algo_venue(c: &Config, s: &S, http: &reqwest::Client) -> Result<Venue, String> {
    if c.algo.mode == "sim" {
        return Ok(Venue::Sim);
    }
    match c.broker.kind.as_str() {
        "alpaca" => Alpaca::new(http.clone(), c.broker.alpaca_paper).map(Venue::Alpaca).ok_or_else(|| "Save your Alpaca API keys on the Trade tab first.".to_string()),
        "ibkr" if c.ibkr.mode == "tws" => {
            let g = lock(s);
            let t = g.tws.clone().filter(|t| t.is_connected()).ok_or_else(|| "Not connected to IB Gateway: start it and connect on the Trade tab.".to_string())?;
            let acct = if g.trade_account.is_empty() { g.ib_accounts.first().cloned().unwrap_or_default() } else { g.trade_account.clone() };
            if acct.is_empty() {
                return Err("No IBKR account loaded yet: open the Trade tab.".into());
            }
            Ok(Venue::Tws(t, acct))
        }
        "ibkr" => Err("The auto-trader works with IB Gateway / TWS (socket API), not the Client Portal gateway: switch the IBKR connection in Settings.".into()),
        _ => match tvscan::brokers::Api::from_cfg(http, &c.broker, false) {
            Some(r) => r.map(Venue::Api),
            None => Err("The auto-trader needs a broker tvscan connects to directly (IBKR, moomoo, Tiger, Saxo or Alpaca). This one only takes orders you place yourself.".into()),
        },
    }
}

/// Turn the auto-trader's entries, exits and stops into alerts and notifications.
fn algo_events(s: &S, c: &Config, evs: Vec<autotrade::Event>) {
    let mut list = vec![];
    for e in evs {
        match e {
            autotrade::Event::Entry { pos, why } => {
                if c.alerts.from_algo {
                    list.extend(alerts::from_algo(&pos, &why));
                }
            }
            autotrade::Event::Exit { trade } => {
                if c.alerts.from_algo && c.alerts.notify {
                    notify(
                        &format!("Algo closed {} {}", if trade.long { "long" } else { "short" }, trade.symbol),
                        &format!("{} @ {} ({}): {}{:.2} ({:+.2}%)", trade.qty, quant::fmt_px(trade.exit), trade.reason, if trade.pnl >= 0.0 { "+" } else { "-" }, trade.pnl.abs(), trade.pnl_pct),
                    );
                }
            }
            autotrade::Event::Halt { msg } => {
                if c.alerts.notify {
                    notify("tvscan · Algo Trading", &msg);
                }
            }
        }
    }
    push_alerts(s, c, list);
}

async fn run_brief(sc: &Scanner, s: &S, c: &Config, ctx: &egui::Context, movers: serde_json::Value) {
    lock(s).busy.brief = true;
    ctx.request_repaint();
    let opts = AiOptions::from_cfg(&c.ai);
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
            ui.label(RichText::new(format!("{x:+.2}%")).color(if x >= 0.0 { GREEN } else { RED }).strong());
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
        Action::Neutral => NEUTRAL,
    }
}

fn mood_color(score: f64) -> Color32 {
    if score >= 12.0 {
        GREEN
    } else if score <= -12.0 {
        RED
    } else {
        NEUTRAL
    }
}

fn bias_color(b: Bias) -> Color32 {
    match b {
        Bias::Long => GREEN,
        Bias::Short => RED,
        Bias::Watch => AMBER,
    }
}

fn verdict_color(v: Verdict) -> Color32 {
    match v {
        Verdict::Long => GREEN,
        Verdict::Short => RED,
        Verdict::Either => BLUE,
        Verdict::NoTrade => NEUTRAL,
    }
}

fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    // Dark text on light colours, white text on deeper ones, so every badge stays readable.
    let lum = 0.299 * color.r() as f32 + 0.587 * color.g() as f32 + 0.114 * color.b() as f32;
    let fg = if lum > 150.0 { Color32::from_rgb(15, 20, 30) } else { Color32::WHITE };
    egui::Frame::new().fill(color).corner_radius(10).inner_margin(egui::Margin::symmetric(9, 3)).show(ui, |ui| {
        ui.label(RichText::new(text).color(fg).strong().size(13.0));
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
        // No licence and no trial left: only the Licence page is open.
        if !self.licensed() && self.tab != Tab::License {
            self.tab = Tab::License;
        }

        self.ui_sidebar(ctx);
        self.ui_topbar(ctx);

        let mut go_license = false;
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            let g = lock(&self.s);
            ui.horizontal(|ui| {
                if let Some(c) = &g.chart {
                    let sym = c.symbol.clone().unwrap_or_else(|| "?".into());
                    ui.label(RichText::new(format!("Chart: {sym} {}", num(c.price, 2))).color(AMBER).small());
                    ui.separator();
                }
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
                                RichText::new(format!("• Market data connected · updated {}", g.scan_time)).color(GREEN)
                            }
                            (_, Some(_)) => RichText::new("• Market data not reachable: retrying").color(AMBER),
                            _ => RichText::new("• Connecting…").weak(),
                        };
                        ui.label(state.small());
                        ui.label(RichText::new("· TradingView & Yahoo (may be delayed). Research only, not investment advice.").small().weak());
                    }
                }
                let lic = g.license.as_ref().map(|l| (l.short(), l.usable()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new("© Rekognition Pty Ltd").small().color(license_ui::BRAND_BLUE));
                    if let Some((t, ok)) = lic {
                        if ui.add(egui::Label::new(RichText::new(t).small().color(if ok { ui.visuals().weak_text_color() } else { RED })).sense(egui::Sense::click())).on_hover_text("Open the Licence page").clicked() {
                            go_license = true;
                        }
                        ui.label(RichText::new("·").small().weak());
                    }
                });
            });
        });

        if go_license {
            self.tab = Tab::License;
        }
        self.ui_assist(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            self.ui_page_header(ui);
            match self.tab {
                Tab::Dashboard => self.ui_dashboard(ui, ctx),
                Tab::Targets => self.ui_targets(ui, ctx),
                Tab::Quant => self.ui_quant(ui, ctx),
                Tab::Flow => self.ui_flow(ui, ctx),
                Tab::Movers => self.ui_movers(ui, ctx),
                Tab::Ideas => self.ui_ideas(ui, ctx),
                Tab::Analyze => self.ui_analyze(ui, ctx),
                Tab::News => self.ui_news(ui, ctx),
                Tab::Agent => self.ui_agent(ui, ctx),
                Tab::Pool => self.ui_pool(ui, ctx),
                Tab::Learning => self.ui_learning(ui, ctx),
                Tab::Agents => self.ui_agents(ui, ctx),
                Tab::Trade => self.ui_trade(ui, ctx),
                Tab::Review => self.ui_review(ui, ctx),
                Tab::Alerts => self.ui_alerts(ui, ctx),
                Tab::Algo => self.ui_algo(ui, ctx),
                Tab::DayTrade => self.ui_daytrade(ui, ctx),
                Tab::Settings => self.ui_settings(ui, ctx),
                Tab::License => self.ui_license(ui, ctx),
            }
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
            ui.label(RichText::new("Live scanner").strong());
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
                card(ui, |ui| {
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

        // Category bar: filter the scan by Tech, Mining, Retail, Health, Energy …
        let (all_rows, new, cur_cat) = {
            let g = lock(&self.s);
            (g.scan.clone(), g.scan_new.clone(), g.category.unwrap_or(Category::All))
        };
        let mut counts: HashMap<Category, usize> = HashMap::new();
        for r in &all_rows {
            *counts.entry(sectors::of_sector(&r.sector)).or_default() += 1;
        }
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Category").weak());
            for c in Category::LIST {
                let on = c == cur_cat;
                let n = if c == Category::All { all_rows.len() } else { counts.get(&c).copied().unwrap_or(0) };
                let label = if cur_cat == Category::All || on { format!("{} {} {}", c.icon(), c.label(), n) } else { format!("{} {}", c.icon(), c.label()) };
                let (r, g, b) = c.rgb();
                let txt = if on { RichText::new(label).strong().color(Color32::WHITE) } else { RichText::new(label).color(Color32::from_rgb(r, g, b)) };
                if ui.selectable_label(on, txt).on_hover_text(if c == Category::All { "Every sector".to_string() } else { format!("TradingView sectors: {}", c.tv_sectors().join(", ")) }).clicked() && !on {
                    lock(&self.s).category = Some(c);
                    lock(&self.s).scan_prev = None;
                    self.rescan(ctx);
                }
            }
        });
        let rows: Vec<Row> = if cur_cat == Category::All { all_rows } else { all_rows.into_iter().filter(|r| sectors::of_sector(&r.sector) == cur_cat).collect() };
        let mine: HashSet<String> = c.my_stocks().iter().map(|t| tvscan::scanner::bare(t)).collect();
        let plans = lock(&self.s).plans.clone();
        if rows.is_empty() && *self.profile.lock().unwrap() == MY_STOCKS {
            ui.label(RichText::new("My stocks is empty: type tickers in the box above and press Add.").color(AMBER));
        }
        let mut open: Option<String> = None;
        let mut live: Option<String> = None;
        let mut add_mine: Option<String> = None;
        { ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend); }
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .column(Column::exact(28.0))
            .column(Column::auto().at_least(60.0))
            .column(Column::auto().at_least(78.0))
            .column(Column::auto().at_least(86.0))
            .column(Column::auto().at_least(70.0))
            .columns(Column::auto().at_least(64.0), 9)
            .column(Column::auto().at_least(150.0))
            .column(Column::remainder())
            .header(26.0, |mut h| {
                for t in ["#", "Symbol", "Plan", "Call", "Can go", "Price", "Chg%", "Gap%", "Volume", "RelVol", "MCap", "RSI", "Analysts", "Earnings", "Entry / stop / target", "Category"] {
                    h.col(|ui| {
                        let l = ui.label(RichText::new(t).strong().weak());
                        match t {
                            "Call" => {
                                l.on_hover_text("STRONG BUY / STRONG SELL: a confirmed breakout (or breakdown) and TradingView's technical rating agrees. Otherwise TradingView's technical rating: Strong Buy, Buy, Neutral, Sell, Strong Sell.");
                            }
                            "Can go" => {
                                l.on_hover_text("Which side the trend allows: Long (uptrend or a long setup), Short (downtrend or a breakdown), Long or short, or None (choppy or stay away).");
                            }
                            "Entry / stop / target" => {
                                l.on_hover_text("For the side in 'Can go': buy on a close above (or short on a close below) the entry, the stop, and the target at the plan's reward:risk.");
                            }
                            _ => {}
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(27.0, rows.len(), |mut row| {
                    let r = &rows[row.index()];
                    let i = row.index();
                    row.col(|ui| {
                        ui.label(format!("{}", i + 1));
                    });
                    row.col(|ui| {
                        let resp = ui.link(RichText::new(&r.symbol).strong()).on_hover_text(format!("{}\nClick to analyze · right-click for more", r.name));
                        if resp.clicked() {
                            open = Some(r.ticker.clone());
                        }
                        resp.context_menu(|ui| {
                            ui.label(RichText::new(&r.name).weak());
                            if ui.button("🔎 Analyze").clicked() {
                                open = Some(r.ticker.clone());
                                ui.close_menu();
                            }
                            if ui.button("📈 Live TradingView chart").clicked() {
                                live = Some(r.ticker.clone());
                                ui.close_menu();
                            }
                            if !mine.contains(&r.symbol) && ui.button("＋ Add to My stocks").clicked() {
                                add_mine = Some(r.ticker.clone());
                                ui.close_menu();
                            }
                        });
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
                        let (call, col) = plan_call(pl, r.rating);
                        let l = ui.label(RichText::new(call).color(col).strong());
                        if let Some(x) = r.rating {
                            l.on_hover_text(format!("TradingView technical rating {x:+.2} (−1 strong sell … +1 strong buy)"));
                        }
                    });
                    row.col(|ui| {
                        if let Some(p) = pl {
                            let col = match p.side.as_str() {
                                "Long" => GREEN,
                                "Short" => RED,
                                _ => NEUTRAL,
                            };
                            ui.label(RichText::new(if p.side.is_empty() { "—" } else { p.side.as_str() }).color(col));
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
                    row.col(|ui| analyst_cell(ui, r));
                    row.col(|ui| earnings_cell(ui, r.earnings_ts, r.earnings_time));
                    row.col(|ui| {
                        if let Some(p) = pl {
                            let (txt, col) = side_levels(p);
                            ui.label(RichText::new(txt).color(col)).on_hover_text(format!("{}\n\nHow long: {}", p.headline, p.hold));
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
                            category_tag(ui, &r.sector, &r.industry);
                        });
                    });
                });
            });
        if let Some(t) = live {
            if let Err(e) = live_chart_show(&self.live, &t, self.tf, true) {
                err(&self.s, ctx, format!("{e:#}"));
            }
        }
        if let Some(t) = add_mine {
            let mut l = self.cfg().watchlist;
            if !l.contains(&t) {
                l.push(t);
                self.set_watchlist(l, ctx);
            }
        }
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
                if !l.iter().any(|x| tvscan::market::qsym(x) == tvscan::market::qsym(t)) {
                    l.push(t.clone());
                }
            }
            if !missing.is_empty() {
                err(&self.s, ctx, format!("No US or ASX stock found for: {} (ASX stocks: type ASX:BHP or BHP.AX)", missing.join(", ")));
            }
            if !found.is_empty() {
                self.set_watchlist(l, ctx);
            }
        }
        let list = self.cfg().watchlist;
        let plans = lock(&self.s).plans.clone();
        let tgt = lock(&self.s).targets.clone();
        let auto: HashSet<String> = self.cfg().targets.auto.iter().map(|t| tvscan::scanner::bare(t)).collect();
        let mut keep: Option<String> = None;
        let mut remove: Option<String> = None;
        let mut open: Option<String> = None;
        let mut add = false;
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("My stocks").strong());
                if list.is_empty() {
                    ui.label(RichText::new("none yet").weak());
                }
                for t in &list {
                    // "BHP.AX" for ASX stocks: never matched against a US namesake's targets or plans.
                    let b = tvscan::market::qsym(t);
                    // Start a new row rather than squeezing a chip into the space left.
                    if ui.available_size_before_wrap().x < 270.0 {
                        ui.end_row();
                    }
                    ui.group(|ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if ui.link(RichText::new(&b).strong()).on_hover_text("Open in Analyze").clicked() {
                            open = Some(t.clone());
                        }
                        if let Some(sig) = tgt.as_ref().and_then(|r| r.get(&b)).filter(|x| x.bias != Bias::Watch) {
                            let txt = RichText::new(sig.bias.short_label()).color(bias_color(sig.bias)).strong().small();
                            if ui.add(egui::Label::new(txt).sense(egui::Sense::click())).on_hover_text(format!("Today's targets: {}\n• {}\nHow to trade it: {}", sig.bias.label(), sig.reasons.join("\n• "), sig.how)).clicked() {
                                self.tab = Tab::Targets;
                            }
                        }
                        if auto.contains(&b) && ui.small_button("📌").on_hover_text("Added automatically by Today's targets and replaced at the next refresh. Click to keep it.").clicked() {
                            keep = Some(t.clone());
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
                let resp = ui.add(egui::TextEdit::singleline(&mut self.stock_input).desired_width(200.0).hint_text("🔍 add: AAPL, Anthropic, ASX:BHP"));
                let typed = self.stock_input.clone();
                if let Some(h) = self.suggestions(ui, ctx, "mystocks", &typed, &resp) {
                    // Replace the entry being typed with the picked ticker, then add.
                    let mut parts: Vec<String> = typed.split([',', ';']).map(|x| x.trim().to_string()).collect();
                    parts.pop();
                    parts.push(h.ticker);
                    self.stock_input = parts.into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ");
                    add = true;
                } else if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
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
        if let Some(t) = keep {
            self.keep_target(&t, ctx);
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

    /// Keep an automatically added stock: it becomes one of yours and stays after the next refresh.
    fn keep_target(&mut self, ticker: &str, ctx: &egui::Context) {
        let b = tvscan::scanner::bare(ticker);
        let c = {
            let mut live = self.cfg.lock().unwrap();
            live.targets.auto.retain(|x| tvscan::scanner::bare(x) != b);
            live.clone()
        };
        self.edit.targets.auto = c.targets.auto.clone();
        if let Err(e) = c.save_user() {
            err(&self.s, ctx, format!("could not save My stocks: {e:#}"));
        }
    }

    fn refresh_targets(&self, ctx: &egui::Context) {
        let (sc, s, cfg, ctx, kick, prof) = (self.sc.clone(), self.s.clone(), self.cfg.clone(), ctx.clone(), self.plans_kick.clone(), self.profile.clone());
        let session = targets::session_now(chrono::Utc::now().with_timezone(&chrono_tz::America::New_York));
        self.spawn(async move { run_targets(&sc, &s, &cfg, &ctx, &kick, &prof, session, None).await });
    }

    fn ui_targets(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let c = self.cfg();
        let (rep, busy, plans) = {
            let g = lock(&self.s);
            (g.targets.clone(), g.busy.targets, g.plans.clone())
        };
        ui.horizontal_wrapped(|ui| {
            
            if ui.add_enabled(!busy, egui::Button::new("⟳ Refresh now")).clicked() {
                self.refresh_targets(ctx);
            }
            if busy {
                ui.spinner();
                ui.label(RichText::new("reading the news, earnings and pre-market moves…").weak());
            }
            ui.label(
                RichText::new(if c.targets.enabled {
                    format!("Refreshes on weekdays at {} (pre-market) and {} (after the close) New York time", c.targets.premarket_et, c.targets.after_close_et)
                } else {
                    "Automatic refresh is off (Settings)".into()
                })
                .weak(),
            );
        });
        about(
            ui,
                "Intraday BUY and SHORT signals for stocks with a reason to move today: earnings beats and misses, analyst upgrades and downgrades, \
                 regulators and lawsuits, debt, offerings and dilution, deals and guidance, confirmed by the pre-market or after-hours move and volume. \
                 Picked from the S&P 500 and NASDAQ-100, at most a few per sector.",
        );
        let Some(rep) = rep else {
            ui.add_space(8.0);
            ui.label(if busy { "Working on the first list…" } else { "No list yet: press Refresh now." });
            return;
        };
        let picks = rep.picked();
        let auto: HashSet<String> = c.targets.auto.iter().map(|t| tvscan::scanner::bare(t)).collect();
        let mine: HashSet<String> = c.watchlist.iter().map(|t| tvscan::scanner::bare(t)).collect();
        ui.horizontal_wrapped(|ui| {
            if let Some(t) = chrono::DateTime::from_timestamp(rep.generated, 0) {
                ui.label(RichText::new(format!("Updated {} · {}", t.with_timezone(&chrono::Local).format("%a %d %b %H:%M"), rep.session)).weak());
            }
            for (b, n) in [Bias::Long, Bias::Short, Bias::Watch].map(|b| (b, picks.iter().filter(|t| t.bias == b).count())) {
                if n > 0 {
                    badge(ui, &format!("{n} {}", b.short_label()), bias_color(b));
                }
            }
            let mut cats: Vec<Category> = vec![];
            for t in &picks {
                if !cats.contains(&t.category()) {
                    cats.push(t.category());
                }
            }
            ui.label(RichText::new(format!("{} sectors:", cats.len())).weak());
            for cat in cats {
                let (r, g, b) = cat.rgb();
                ui.label(RichText::new(format!("{} {}", cat.icon(), cat.label())).color(Color32::from_rgb(r, g, b)));
            }
        });
        if c.targets.auto_add {
            ui.label(RichText::new("The picks are in My stocks (marked AUTO) until the next refresh. Press 📌 Keep to make one yours.").weak().small());
        }
        ui.separator();

        enum Act {
            Open(String),
            Live(String),
            Add(String),
            Keep(String),
        }
        let mut act: Option<Act> = None;
        let mut show = |ui: &mut egui::Ui, t: &Target, i: usize| {
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.link(RichText::new(&t.symbol).strong().size(16.0)).on_hover_text("Open in Analyze").clicked() {
                        act = Some(Act::Open(t.ticker.clone()));
                    }
                    badge(ui, t.bias.label(), bias_color(t.bias));
                    ui.label(RichText::new(format!("strength {:.0}", t.strength)).strong()).on_hover_text("0–100: how clear the signal is (news, price move, volume, kind of catalyst)");
                    category_tag(ui, &t.sector, &t.industry);
                    ui.label(px(t.price.unwrap_or(f64::NAN)));
                    if let Some(m) = t.move_pct {
                        ui.label(RichText::new(format!("{m:+.1}% {}", t.move_label)).color(if m >= 0.0 { GREEN } else { RED }).strong());
                    }
                    ui.label(RichText::new(&t.name).weak());
                    if auto.contains(&t.symbol) {
                        badge(ui, "AUTO", VIOLET);
                    } else if t.mine || mine.contains(&t.symbol) {
                        badge(ui, "MY STOCK", BLUE);
                    }
                    if let Some(p) = plans.get(&t.symbol) {
                        ui.label(RichText::new("multi-day plan:").weak().small()).on_hover_text("The stock's daily-chart (swing) plan, for reference. Today's target above is a same-day trade.");
                        plan_tag(ui, p);
                    }
                });
                for r in &t.reasons {
                    ui.label(format!("• {r}"));
                }
                ui.label(RichText::new(format!("How to trade it: {}", t.how)).color(bias_color(t.bias)).small());
                ui.horizontal_wrapped(|ui| {
                    if ui.small_button("🔎 Analyze").clicked() {
                        act = Some(Act::Open(t.ticker.clone()));
                    }
                    if ui.small_button("📈 Live chart").clicked() {
                        act = Some(Act::Live(t.ticker.clone()));
                    }
                    if auto.contains(&t.symbol) {
                        if ui.small_button("📌 Keep").on_hover_text("Keep it in My stocks after the next refresh").clicked() {
                            act = Some(Act::Keep(t.ticker.clone()));
                        }
                    } else if !mine.contains(&t.symbol) && ui.small_button("＋ Add to My stocks").clicked() {
                        act = Some(Act::Add(t.ticker.clone()));
                    }
                    if let Some(h) = &t.headline {
                        if !h.url.is_empty() {
                            ui.hyperlink_to(RichText::new(format!("Read: {}", h.source)).small(), &h.url).on_hover_text(&h.title);
                        }
                    }
                });
            });
            let _ = i;
            ui.add_space(4.0);
        };
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            if picks.is_empty() {
                ui.label("No stock had a clear reason to move in this scan.");
            }
            for (i, t) in picks.iter().enumerate() {
                show(ui, t, i);
            }
            let own: Vec<&Target> = rep.all.iter().filter(|t| t.mine && !rep.picks.contains(&t.symbol) && !auto.contains(&t.symbol)).collect();
            if !own.is_empty() {
                ui.add_space(6.0);
                section(ui, "Signals on My stocks", "Same-day setups found on the stocks you follow, strongest first.");
                let mut own = own;
                own.sort_by(|a, b| (b.bias != Bias::Watch, b.strength).partial_cmp(&(a.bias != Bias::Watch, a.strength)).unwrap_or(std::cmp::Ordering::Equal));
                for (i, t) in own.into_iter().enumerate() {
                    show(ui, t, 1000 + i);
                }
            }
            ui.add_space(6.0);
            ui.label(RichText::new("Rule-based signals from headlines, earnings, analysts and price moves, not investment advice. News can be wrong or already priced in: confirm on the chart, size small, and you place every trade.").weak().small());
        });
        match act {
            Some(Act::Open(t)) => self.analyze(ctx, t),
            Some(Act::Live(t)) => {
                if let Err(e) = live_chart_show(&self.live, &t, self.tf, true) {
                    err(&self.s, ctx, format!("{e:#}"));
                }
            }
            Some(Act::Add(t)) => {
                let mut l = self.cfg().watchlist;
                if !l.contains(&t) {
                    l.push(t);
                    self.set_watchlist(l, ctx);
                }
            }
            Some(Act::Keep(t)) => self.keep_target(&t, ctx),
            None => {}
        }
    }

    fn run_quant_now(&self, ctx: &egui::Context) {
        let (http, s, cfg, ctx) = (self.sc.http().clone(), self.s.clone(), self.cfg.clone(), ctx.clone());
        self.spawn(async move { run_quant(http, &s, &cfg, &ctx, None).await });
    }

    fn ui_quant(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let c = self.cfg();
        let (rep, busy) = {
            let g = lock(&self.s);
            (g.quant.clone(), g.busy.quant)
        };
        use tvscan::market::{qsym, tv_ticker, Market};
        let mem = quant::Memory::load_for(self.quant_mem_market);
        let has_asx = c.my_stocks().iter().any(|t| Market::of(t) == Market::Asx);
        ui.horizontal_wrapped(|ui| {
            
            if ui.add_enabled(!busy, egui::Button::new("⟳ Run research now")).clicked() {
                self.run_quant_now(ctx);
            }
            if busy {
                ui.spinner();
                ui.label(RichText::new("six agents are testing strategies on 60 days of 5-minute bars…").weak());
            }
            for mk in Market::ALL {
                if mk == Market::Us || has_asx {
                    let v = if mk == self.quant_mem_market { mem.version } else { quant::Memory::load_for(mk).version };
                    badge(ui, &format!("{} playbook v{v}", mk.name()), VIOLET);
                }
            }
            ui.label(
                RichText::new(if c.quant.auto_run {
                    format!(
                        "Runs on weekdays at {} and {} New York time, after Today's targets{}",
                        c.targets.premarket_et,
                        c.targets.after_close_et,
                        if has_asx { " (both before the 10:00 Sydney open, so ASX stocks get plans for their next session)" } else { "" }
                    )
                } else {
                    "Automatic runs are off (Settings)".into()
                })
                .weak(),
            );
        });
        about(
            ui,
                "Six research agents each test one published intraday strategy on every selected stock: opening-range breakout on stocks in play, \
                 noise-boundary momentum, VWAP trend, gap and go / gap fade, the last half-hour, and RSI(2) mean reversion. The lead agent picks what has \
                 worked on that stock and turns it into today's entry, stop, target and exit time. The agents remember what they learn and update the playbook. \
                 US and ASX stocks (add them as ASX:BHP or BHP.AX) are researched on their own session times, and each market keeps its own playbook.",
        );
        // Stock selection.
        let mine: Vec<String> = c.my_stocks().iter().map(|t| qsym(t)).collect();
        let sel: HashSet<String> = c.quant.selected.iter().map(|t| qsym(t)).collect();
        let mut new_sel: Option<Vec<String>> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Stocks:").strong());
            if mine.is_empty() {
                ui.label(RichText::new("My stocks is empty: add stocks on the Dashboard or let Today's targets add them.").weak());
            }
            let all = sel.iter().all(|t| !mine.contains(t));
            if ui.selectable_label(all, "All of My stocks").on_hover_text("Research every stock in My stocks").clicked() {
                new_sel = Some(vec![]);
            }
            for t in &mine {
                let on = !all && sel.contains(t);
                if ui.selectable_label(on, t).on_hover_text("Click to choose which stocks to research").clicked() {
                    let mut v: Vec<String> = if all { vec![] } else { sel.iter().filter(|x| mine.contains(x)).cloned().collect() };
                    if on {
                        v.retain(|x| x != t);
                    } else {
                        v.push(t.clone());
                    }
                    new_sel = Some(v);
                }
            }
        });
        if let Some(v) = new_sel {
            let mut live = self.cfg.lock().unwrap();
            live.quant.selected = v;
            let _ = live.save_user();
        }
        ui.horizontal(|ui| {
            if ui.selectable_label(!self.quant_memory_view, RichText::new("Today's plans").strong()).clicked() {
                self.quant_memory_view = false;
            }
            if ui.selectable_label(self.quant_memory_view, RichText::new("Agents' memory & learning").strong()).clicked() {
                self.quant_memory_view = true;
            }
            if self.quant_memory_view {
                ui.separator();
                for mk in Market::ALL {
                    if ui.selectable_label(self.quant_mem_market == mk, format!("{} playbook", mk.name())).clicked() {
                        self.quant_mem_market = mk;
                    }
                }
            }
        });
        ui.separator();
        if self.quant_memory_view {
            self.ui_quant_memory(ui, &mem);
            return;
        }
        let Some(rep) = rep else {
            ui.label(if busy { "Working on the first research run…" } else { "No research yet: press Run research now." });
            return;
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("Plans for {} · researched {}", rep.for_day, rep.generated)).weak());
            for v in [Verdict::Long, Verdict::Short, Verdict::Either, Verdict::NoTrade] {
                let n = rep.stocks.iter().filter(|a| a.verdict == v).count();
                if n > 0 {
                    badge(ui, &format!("{n} {}", v.label()), verdict_color(v));
                }
            }
            if rep.in_session {
                ui.label(RichText::new("Market open: plans use today's bars so far").color(GREEN));
            }
        });
        enum Act {
            Open(String),
            Live(String),
            Toggle(String),
        }
        let mut act: Option<Act> = None;
        let open = self.quant_open.clone();
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            for ch in &rep.changes {
                ui.label(RichText::new(format!("Playbook updated: {ch}")).color(VIOLET).small());
            }
            for a in &rep.stocks {
                card(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.link(RichText::new(&a.symbol).strong().size(16.0)).on_hover_text("Show what each agent found").clicked() {
                            act = Some(Act::Toggle(a.symbol.clone()));
                        }
                        if a.market != Market::Us {
                            badge(ui, a.market.name(), BLUE);
                        }
                        badge(ui, a.verdict.label(), verdict_color(a.verdict));
                        if a.verdict != Verdict::NoTrade {
                            ui.label(RichText::new(format!("confidence {}%", a.confidence)).strong())
                                .on_hover_text("How sure the backtest is: number of trades, consistency (t-statistic) and the last 20 sessions");
                        }
                        if a.price > 0.0 {
                            ui.label(format!("{}{}", a.market.currency(), quant::fmt_px(a.price)));
                            ui.label(RichText::new(format!("ATR {:.2} · {} sessions tested", a.atr, a.days)).weak());
                        }
                        if let Some(b) = a.best {
                            ui.label(RichText::new(b.name()).color(BLUE));
                        }
                        if !a.plan.status.is_empty() && a.plan.status != "none" {
                            badge(ui, &a.plan.status.to_uppercase(), match a.plan.status.as_str() {
                                "triggered" => GREEN,
                                "closed" => NEUTRAL,
                                "armed" => AMBER,
                                _ => BLUE,
                            });
                        }
                    });
                    if let Some(e) = &a.error {
                        ui.label(RichText::new(e).color(RED));
                        return;
                    }
                    ui.label(RichText::new(&a.headline).color(verdict_color(a.verdict)));
                    if a.plan.entry.is_some() || a.plan.stop.is_some() {
                        ui.horizontal_wrapped(|ui| {
                            if let Some(e) = a.plan.entry {
                                ui.label(RichText::new(format!("Entry {}", quant::fmt_px(e))).strong());
                            }
                            if let Some(st) = a.plan.stop {
                                ui.label(RichText::new(format!("Stop {}", quant::fmt_px(st))).color(RED).strong());
                            }
                            if let Some(t) = a.plan.target {
                                ui.label(RichText::new(format!("Target {}", quant::fmt_px(t))).color(GREEN).strong());
                            }
                            ui.label(RichText::new(format!("Exit: {}", a.plan.exit)).weak());
                        });
                    } else if a.verdict != Verdict::NoTrade {
                        ui.label(RichText::new(format!("Exit: {}", a.plan.exit)).weak().small());
                    }
                    for w in &a.why {
                        ui.label(RichText::new(format!("• {w}")).small());
                    }
                    ui.horizontal_wrapped(|ui| {
                        let shown = open.as_deref() == Some(a.symbol.as_str());
                        if ui.small_button(if shown { "▾ Hide agents' findings" } else { "▸ What each agent found" }).clicked() {
                            act = Some(Act::Toggle(a.symbol.clone()));
                        }
                        if ui.small_button("🔎 Analyze").clicked() {
                            act = Some(Act::Open(tv_ticker(&a.symbol)));
                        }
                        if ui.small_button("📈 Live chart").clicked() {
                            act = Some(Act::Live(tv_ticker(&a.symbol)));
                        }
                        if a.market != Market::Us && !a.for_day.is_empty() {
                            ui.label(RichText::new(format!("plan for {} ({} time)", a.for_day, a.market.tz_label())).weak().small());
                        }
                    });
                    if open.as_deref() == Some(a.symbol.as_str()) {
                        for (i, f) in a.findings.iter().enumerate() {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(&f.agent).strong());
                                ui.label(RichText::new(f.strat.name()).color(BLUE));
                                if f.eligible {
                                    badge(ui, "WORKS HERE", GREEN);
                                } else if f.all.n >= 6 && f.all.avg() < -0.05 {
                                    badge(ui, "LOSES HERE", RED);
                                }
                                if !(f.longs && f.shorts) {
                                    ui.label(RichText::new(if f.longs { "longs only" } else { "shorts only" }).color(AMBER).small());
                                }
                            });
                            ui.label(RichText::new(format!("Setting: {}", f.setting)).weak().small());
                            for o in &f.observations {
                                ui.label(RichText::new(format!("– {o}")).small());
                            }
                            if f.today.status != "" {
                                ui.label(RichText::new(format!("Today ({}): {}", f.today.status, f.today.steps)).small().color(NEUTRAL));
                            }
                            if f.equity.len() >= 3 {
                                let pts: PlotPoints = f.equity.iter().enumerate().map(|(k, v)| [k as f64, *v]).collect();
                                let col = if *f.equity.last().unwrap() >= 0.0 { GREEN } else { RED };
                                Plot::new(format!("qeq{}{i}", a.symbol))
                                    .height(60.0)
                                    .show_axes([false, true])
                                    .allow_drag(false)
                                    .allow_zoom(false)
                                    .allow_scroll(false)
                                    .show_grid(false)
                                    .show(ui, |p| {
                                        p.hline(HLine::new(0.0).color(NEUTRAL.gamma_multiply(0.5)));
                                        p.line(Line::new(pts).color(col).width(1.5_f32).name("Cumulative R"));
                                    });
                            }
                            ui.label(RichText::new(format!("Source: {}", f.strat.source())).weak().small());
                        }
                    }
                });
                ui.add_space(4.0);
            }
            if !rep.followups.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("How earlier plans did (the agents learn from these)").strong().size(15.0));
                for f in &rep.followups {
                    let col = match f.r {
                        Some(r) if r > 0.0 => GREEN,
                        Some(_) => RED,
                        None => NEUTRAL,
                    };
                    ui.label(RichText::new(format!("{} {} · {}: {}", f.date, f.symbol, f.strategy, f.outcome)).color(col));
                }
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "R = multiples of the risk per share (entry to stop), after costs. Backtests on 60 days of delayed bars are noisy and past results do not \
                     promise future ones. Research only, not investment advice: check the chart, size small, and you place every trade.",
                )
                .weak()
                .small(),
            );
        });
        match act {
            Some(Act::Open(t)) => self.analyze(ctx, t),
            Some(Act::Live(t)) => {
                if let Err(e) = live_chart_show(&self.live, &t, self.tf, true) {
                    err(&self.s, ctx, format!("{e:#}"));
                }
            }
            Some(Act::Toggle(t)) => {
                self.quant_open = if self.quant_open.as_deref() == Some(t.as_str()) { None } else { Some(t) };
            }
            None => {}
        }
    }

    fn ui_quant_memory(&mut self, ui: &mut egui::Ui, mem: &quant::Memory) {
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("{} playbook v{}", mem.market.name(), mem.version)).strong().size(15.0));
                ui.label(RichText::new(format!("updated {}", if mem.updated.is_empty() { "never" } else { &mem.updated })).weak());
                let ev: usize = mem.evidence.values().map(|e| e.n).sum();
                ui.label(RichText::new(format!("· {ev} backtested trades on {} stocks · {} plans checked afterwards", mem.seen.len(), mem.calls.iter().filter(|c| c.done).count())).weak());
            });
            ui.label(
                RichText::new(
                    "Each run adds only new sessions to the evidence. A strategy switches to another setting when the evidence across all stocks says it is better; \
                     its weight goes up or down with how its plans actually did. Every change bumps the playbook version.",
                )
                .weak()
                .small(),
            );
            ui.add_space(4.0);
            for s in Strat::ALL {
                card(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(s.name()).strong().size(15.0));
                        ui.label(RichText::new(s.agent()).color(BLUE));
                        let w = mem.weight(s);
                        badge(ui, &format!("weight {w:.2}"), if w > 1.05 { GREEN } else if w < 0.95 { RED } else { NEUTRAL });
                    });
                    ui.label(RichText::new(format!("Active setting: {}", mem.active_variant(s).describe_in(s, mem.market))).small());
                    match mem.lessons.get(s.key()) {
                        Some(ls) if !ls.is_empty() => {
                            for l in ls {
                                ui.label(RichText::new(format!("• {l}")).small());
                            }
                        }
                        _ => {
                            ui.label(RichText::new("No lessons yet: run the research.").weak().small());
                        }
                    }
                    ui.label(RichText::new(format!("Source: {}", s.source())).weak().small());
                });
                ui.add_space(4.0);
            }
            egui::CollapsingHeader::new(RichText::new("Playbook changelog").strong()).default_open(true).show(ui, |ui| {
                for c in mem.changelog.iter().rev() {
                    ui.label(RichText::new(c).small());
                }
            });
            egui::CollapsingHeader::new(RichText::new("What the agents learned per stock").strong()).show(ui, |ui| {
                for (sym, notes) in &mem.stock_notes {
                    ui.label(RichText::new(sym).strong());
                    if notes.is_empty() {
                        ui.label(RichText::new("  nothing stands out yet").weak().small());
                    }
                    for n in notes {
                        ui.label(RichText::new(format!("  • {n}")).small());
                    }
                }
            });
            egui::CollapsingHeader::new(RichText::new("Plans and follow-ups").strong()).show(ui, |ui| {
                for c in mem.calls.iter().rev().take(80) {
                    let col = match c.r {
                        Some(r) if r > 0.0 => GREEN,
                        Some(_) => RED,
                        None => NEUTRAL,
                    };
                    let out = if c.done { c.outcome.clone() } else { "waiting for the session to finish".into() };
                    ui.label(RichText::new(format!("{} {} · {}: {out}", c.date, c.symbol, c.strat.name())).color(col).small());
                }
            });
            egui::CollapsingHeader::new(RichText::new("Agents' journal (every observation)").strong()).default_open(true).show(ui, |ui| {
                for n in mem.journal.iter().rev().take(150) {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&n.time).weak().small());
                        ui.label(RichText::new(&n.agent).color(BLUE).small());
                        if !n.symbol.is_empty() {
                            ui.label(RichText::new(&n.symbol).strong().small());
                        }
                        ui.label(RichText::new(&n.text).small());
                    });
                }
            });
            ui.label(RichText::new(format!("Memory file: {}", quant::Memory::path_for(mem.market).map(|p| p.display().to_string()).unwrap_or_default())).weak().small());
        });
    }

    fn ui_movers(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            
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
        about(ui, "Earnings in the window, deals, analyst calls, regulatory news, guidance, gaps and unusual volume across the S&P 500 + NASDAQ-100, plus every one of My stocks (always listed first). Mood blends headline tone, analyst consensus and the move. Each card shows the stock's multi-day (swing) plan; same-day trades are on the Intraday targets view.");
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
                card(ui, |ui| {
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
                                let col = if h.tone > 0.2 { GREEN } else if h.tone < -0.2 { RED } else { NEUTRAL };
                                ui.label(RichText::new("•").color(col));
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

    /// Stock ideas from TipRanks: top-rated by the best analysts, trending, perfect Smart Scores.
    fn ui_ideas(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            
            ui.label(RichText::new("from TipRanks analysts").weak());
        });
        if !self.has_tr_key {
            card(ui, |ui| {
                ui.label("Stock ideas come from TipRanks. Add your TipRanks API key in Settings (Premium and Ultimate subscribers get a free monthly allowance).");
                ui.horizontal(|ui| {
                    if ui.button("Open Settings").clicked() {
                        self.tab = Tab::Settings;
                    }
                    ui.hyperlink_to("Get a TipRanks key", tipranks::KEYS_URL);
                    ui.hyperlink_to("Top analyst stocks on tipranks.com", "https://www.tipranks.com/top-rated-stocks");
                });
            });
            return;
        }
        let lists: [(&'static str, &str, &str); 3] = [
            ("top_rated", "⭐ Top-rated by best analysts", "Stocks the best-performing analysts (by track record) rate highest"),
            ("trending", "🔥 Trending best-rated", "Stocks that recently got the most best-rated analyst attention"),
            ("smart_score", "🔟 Smart Score 10", "Stocks with a perfect TipRanks Smart Score (at most 10)"),
        ];
        ui.horizontal_wrapped(|ui| {
            for (k, l, tip) in lists {
                if ui.selectable_label(self.ideas_list == k, l).on_hover_text(tip).clicked() {
                    self.ideas_list = k;
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Category").weak());
            for c in Category::LIST {
                if c != Category::All && c.tipranks_sector().is_empty() {
                    continue;
                }
                let on = self.ideas_cat == c;
                let (r, g, b) = c.rgb();
                let txt = if on { RichText::new(format!("{} {}", c.icon(), c.label())).strong().color(Color32::WHITE) } else { RichText::new(format!("{} {}", c.icon(), c.label())).color(Color32::from_rgb(r, g, b)) };
                if ui.selectable_label(on, txt).clicked() {
                    self.ideas_cat = c;
                }
            }
        });
        let key = format!("{}:{}", self.ideas_list, self.ideas_cat.tipranks_sector());
        let (cached, busy, use_, er) = {
            let g = lock(&self.s);
            (g.tr_ideas.get(&key).cloned(), g.busy.ideas, g.tr_usage.clone(), g.tr_err.clone())
        };
        ui.horizontal(|ui| {
            let lbl = if cached.is_some() { "⟳ Refresh (1 call)" } else { "Load ideas (1 call)" };
            if ui.add_enabled(!busy, egui::Button::new(lbl)).on_hover_text("Each load uses one call from your TipRanks monthly allowance. Results stay in memory for a few hours.").clicked() {
                let (s2, h, c2, list, sector, k2) = (self.s.clone(), self.sc.http().clone(), ctx.clone(), self.ideas_list, self.ideas_cat.tipranks_sector().to_string(), key.clone());
                lock(&self.s).busy.ideas = true;
                self.spawn(async move {
                    let Some(c) = tipranks::Client::new(h) else { return };
                    let r = c.ideas(list, &sector).await;
                    let u = c.usage().await.ok();
                    let mut g = lock(&s2);
                    g.busy.ideas = false;
                    match r {
                        Ok(v) => {
                            g.tr_ideas.insert(k2, (Instant::now(), v));
                            g.tr_err = None;
                        }
                        Err(e) => g.tr_err = Some(format!("{e:#}")),
                    }
                    if u.is_some() {
                        g.tr_usage = u;
                    }
                    c2.request_repaint();
                });
            }
            if busy {
                ui.spinner();
            }
            if let Some((t, _)) = &cached {
                ui.label(RichText::new(format!("loaded {} min ago", t.elapsed().as_secs() / 60)).weak());
            }
            if let Some(u) = &use_ {
                ui.label(RichText::new(format!("· {}", usage_text(u))).weak().small());
            }
        });
        if let Some(e) = er {
            ui.label(RichText::new(e).color(AMBER));
        }
        let Some((_, ideas)) = cached else {
            ui.add_space(8.0);
            ui.label(RichText::new("Pick a list and a category, then press Load ideas.").weak());
            return;
        };
        if ideas.is_empty() {
            ui.label(RichText::new("TipRanks returned no stocks for this list and category. Try All or another list.").weak());
            return;
        }
        let mine: HashSet<String> = self.cfg().my_stocks().iter().map(|t| tvscan::scanner::bare(t)).collect();
        let (mut open, mut live, mut add) = (None::<String>, None::<String>, None::<String>);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .column(Column::exact(28.0))
            .column(Column::auto().at_least(64.0))
            .column(Column::auto().at_least(200.0))
            .columns(Column::auto().at_least(80.0), 6)
            .column(Column::remainder())
            .header(26.0, |mut h| {
                for t in ["#", "Symbol", "Company", "Smart Score", "Consensus", "Price", "Target", "Upside", "Buy / Hold / Sell", "Category"] {
                    h.col(|ui| {
                        ui.label(RichText::new(t).strong().weak());
                    });
                }
            })
            .body(|body| {
                body.rows(28.0, ideas.len(), |mut row| {
                    let i = row.index();
                    let x = &ideas[i];
                    row.col(|ui| {
                        ui.label(format!("{}", i + 1));
                    });
                    row.col(|ui| {
                        let r = ui.link(RichText::new(&x.ticker).strong()).on_hover_text("Click to analyze · right-click for more");
                        if r.clicked() {
                            open = Some(x.ticker.clone());
                        }
                        r.context_menu(|ui| {
                            if ui.button("🔎 Analyze").clicked() {
                                open = Some(x.ticker.clone());
                                ui.close_menu();
                            }
                            if ui.button("📈 Live TradingView chart").clicked() {
                                live = Some(x.ticker.clone());
                                ui.close_menu();
                            }
                            if !mine.contains(&x.ticker) && ui.button("＋ Add to My stocks").clicked() {
                                add = Some(x.ticker.clone());
                                ui.close_menu();
                            }
                        });
                    });
                    row.col(|ui| {
                        ui.label(&x.company);
                    });
                    row.col(|ui| match x.smart_score {
                        Some(sc) => {
                            chip(ui, &format!("{sc:.0}"), if sc >= 8.0 { GREEN } else if sc <= 3.0 { RED } else { NEUTRAL });
                        }
                        None => {
                            ui.label(RichText::new("—").weak());
                        }
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(&x.consensus).color(consensus_color(&x.consensus)));
                    });
                    row.col(|ui| {
                        ui.label(x.price.map(px).unwrap_or_else(|| "—".into()));
                    });
                    row.col(|ui| {
                        ui.label(x.price_target.map(px).unwrap_or_else(|| "—".into()));
                    });
                    row.col(|ui| pct(ui, x.upside_pct));
                    row.col(|ui| {
                        let f = |v: Option<f64>| v.map(|n| format!("{n:.0}")).unwrap_or_else(|| "–".into());
                        ui.label(format!("{} / {} / {}", f(x.buys), f(x.holds), f(x.sells)));
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(&x.sector).weak());
                    });
                });
            });
        ui.hyperlink_to(RichText::new("Data by TipRanks").small(), "https://www.tipranks.com");
        if let Some(t) = open {
            self.analyze(ctx, t);
        }
        if let Some(t) = live {
            if let Err(e) = live_chart_show(&self.live, &t, self.tf, true) {
                err(&self.s, ctx, format!("{e:#}"));
            }
        }
        if let Some(t) = add {
            let mut l = self.cfg().watchlist;
            l.push(t);
            self.set_watchlist(l, ctx);
        }
    }

    fn ui_analyze(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.label("Symbol");
            let resp = ui.add(egui::TextEdit::singleline(&mut self.symbol).desired_width(220.0).hint_text("🔍 ticker or company name"));
            let typed = self.symbol.clone();
            let picked = self.suggestions(ui, ctx, "analyze", &typed, &resp);
            let enter = picked.is_none() && resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if let Some(h) = picked {
                self.symbol = h.ticker.clone();
                self.analyze(ctx, h.ticker);
            }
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
            let live_on = live_chart_open(&self.live);
            let live_btn = egui::Button::new(RichText::new(if live_on { "📈 Live chart ●" } else { "📈 Live chart" }).color(if live_on { GREEN } else { ui.visuals().text_color() }));
            if ui
                .add_enabled(has || !self.symbol.trim().is_empty(), live_btn)
                .on_hover_text("Open this stock's live TradingView chart in its own window. Sign in to TradingView there once to use your subscription (live data, your layouts and indicators). The window then follows every stock you open.")
                .clicked()
            {
                let t = lock(&self.s).research.as_ref().map(|r| r.ticker.clone()).unwrap_or_else(|| self.symbol.trim().to_uppercase());
                if let Err(e) = live_chart_show(&self.live, &t, self.tf, true) {
                    err(&self.s, ctx, format!("{e:#}"));
                }
            }
            if ui.add_enabled(has, egui::Button::new("Show on TradingView")).on_hover_text("Open in your browser's TradingView tab").clicked() {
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

        let ai_name = ai::provider(&self.cfg().ai.provider).name;
        let g = lock(&self.s);
        let Some(r) = g.research.as_ref() else {
            ui.label("Enter a symbol (or click a stock anywhere in the app) to see the chart, indicators, breakout signal, news, analysts and an AI read.");
            return;
        };
        let sig = r.signal.clone();
        let the_plan = plan::from_signal(&sig, r.row.as_ref().and_then(|x| x.earnings_ts), &signals::Params::default());
        let mut trade_this = false;
        let mut ask = false;
        let bkey = tvscan::scanner::bare(&r.ticker);
        let tr_a = g.tr_assets.get(&bkey).map(|x| x.1.clone());
        let tr_e = g.tr_earn.get(&bkey).map(|x| x.1.clone());
        let (tr_busy, tr_err, tr_use) = (g.busy.tipranks, g.tr_err.clone(), g.tr_usage.clone());
        let has_tr = self.has_tr_key;
        let mut load_tr = false;

        egui::SidePanel::right("signal_panel").resizable(true).default_width(420.0).show_inside(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(&r.ticker).strong().size(20.0));
                    let name = if !r.company.is_empty() { r.company.clone() } else { r.row.as_ref().map(|x| x.name.clone()).unwrap_or_default() };
                    ui.label(RichText::new(name).weak());
                });
                ui.horizontal(|ui| {
                    let ch = sig.ind.change_pct;
                    let col = if !ch.is_finite() { NEUTRAL } else if ch >= 0.0 { GREEN } else { RED };
                    ui.label(RichText::new(px(sig.ind.close)).size(28.0).strong());
                    if ch.is_finite() {
                        ui.label(RichText::new(format!("{ch:+.2}%")).size(17.0).color(col).strong());
                    }
                    ui.label(RichText::new(sig.timeframe.label()).weak());
                });
                ui.horizontal(|ui| {
                    badge(ui, sig.action.label(), action_color(sig.action));
                    ui.label(format!("score {:.0}/100", sig.score));
                });
                card(ui, |ui| {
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
                        ui.label("How long");
                        let intraday = sig.timeframe != Timeframe::Daily;
                        ui.label(RichText::new(if intraday { "Intraday: flat before the close".to_string() } else { format!("Swing: up to {} trading days", plan::SWING_MAX_DAYS) }).color(if intraday { BLUE } else { PURPLE }).strong())
                            .on_hover_text(&the_plan.hold);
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
                        ui.label(RichText::new("Entry").weak());
                        ui.label(RichText::new(px(e)).strong().size(16.0));
                        ui.end_row();
                        ui.label(RichText::new("Stop").weak());
                        ui.label(RichText::new(px(st)).color(RED).strong().size(16.0));
                        ui.end_row();
                        ui.label(RichText::new("Target").weak());
                        ui.label(RichText::new(px(t)).color(GREEN).strong().size(16.0));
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
                ui.add_space(4.0);
                egui::Grid::new("keylv").num_columns(2).spacing([14.0, 5.0]).show(ui, |ui| {
                    ui.label(RichText::new("Breakout above").weak());
                    ui.label(RichText::new(px(sig.breakout_level)).color(GREEN).strong());
                    ui.end_row();
                    ui.label(RichText::new("Breakdown below").weak());
                    ui.label(RichText::new(px(sig.breakdown_level)).color(RED).strong());
                    ui.end_row();
                    ui.label(RichText::new("Resistance").weak());
                    ui.label(RichText::new(levels(&sig.resistances)).color(RED));
                    ui.end_row();
                    ui.label(RichText::new("Support").weak());
                    ui.label(RichText::new(levels(&sig.supports)).color(GREEN));
                    ui.end_row();
                });
                ui.add_space(4.0);
                for x in &sig.reasons {
                    ui.label(RichText::new(format!("✔ {x}")).color(GREEN));
                }
                for x in &sig.warnings {
                    ui.label(RichText::new(format!("✖ {x}")).color(RED));
                }
                for z in &sig.avoid_zones {
                    ui.label(RichText::new(format!("Avoid {:.2}–{:.2}: {}", z.low, z.high, z.why)).color(AMBER));
                }
                ui.add_space(6.0);
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("Analysts & earnings");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if tr_busy {
                                ui.spinner();
                            } else if has_tr {
                                let lbl = if tr_a.is_some() { "⟳ TipRanks" } else { "Load TipRanks" };
                                if ui.small_button(lbl).on_hover_text("Ask TipRanks for analyst ratings, Smart Score and earnings history (2 calls from your monthly allowance)").clicked() {
                                    load_tr = true;
                                }
                            }
                        });
                    });
                    // TradingView: always available.
                    if let Some(row) = r.row.as_ref() {
                        egui::Grid::new("an_tv").num_columns(2).spacing([14.0, 5.0]).show(ui, |ui| {
                            if let Some(m) = row.analyst_mark {
                                let l = tvscan::scanner::analyst_label(m);
                                ui.label(RichText::new("Wall St consensus").weak());
                                ui.label(RichText::new(format!("{l} ({m:.1} of 5)")).color(consensus_color(l)).strong()).on_hover_text("TradingView analyst consensus: 1 strong buy … 5 strong sell");
                                ui.end_row();
                            }
                            if let (Some(t), Some(c)) = (row.price_target, row.close) {
                                let up = (t / c - 1.0) * 100.0;
                                ui.label(RichText::new("Avg price target").weak());
                                ui.label(RichText::new(format!("{} ({up:+.1}%)", px(t))).color(if up >= 0.0 { GREEN } else { RED }));
                                ui.end_row();
                            }
                            if let Some(ts) = row.earnings_ts {
                                let when = chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono_tz::America::New_York)).map(|d| d.format("%a %d %b %Y").to_string()).unwrap_or_default();
                                let days = (ts - chrono::Utc::now().timestamp()) as f64 / 86_400.0;
                                let mark = match row.earnings_time { Some(-1) => "☀ ", Some(1) => "🌙 ", _ => "" };
                                ui.label(RichText::new("Next earnings").weak());
                                ui.label(RichText::new(format!("{when} · {mark}{} · in {:.0} days", tvscan::scanner::earnings_timing(row.earnings_time), days.max(0.0))).color(if (0.0..7.0).contains(&days) { AMBER } else { ui.visuals().text_color() }));
                                ui.end_row();
                            }
                            if let Some(e) = row.eps_forecast {
                                ui.label(RichText::new("EPS expected").weak());
                                ui.label(format!("{e:.2}"));
                                ui.end_row();
                            }
                            if let Some(v) = row.revenue_forecast {
                                ui.label(RichText::new("Revenue expected").weak());
                                ui.label(human(Some(v)));
                                ui.end_row();
                            }
                        });
                    }
                    // TipRanks: on request, with attribution.
                    if let Some(a) = &tr_a {
                        ui.add_space(4.0);
                        ui.separator();
                        egui::Grid::new("an_tr").num_columns(2).spacing([14.0, 5.0]).show(ui, |ui| {
                            if let Some(sc) = a.smart_score {
                                ui.label(RichText::new("Smart Score").weak());
                                let c = if sc >= 8.0 { GREEN } else if sc <= 3.0 { RED } else { NEUTRAL };
                                ui.label(RichText::new(format!("{sc:.0} / 10")).color(c).strong().size(16.0)).on_hover_text("TipRanks' 1–10 score combining analysts, bloggers, news, hedge funds, insiders and more");
                                ui.end_row();
                            }
                            if !a.consensus.is_empty() {
                                ui.label(RichText::new("All analysts").weak());
                                ui.label(RichText::new(&a.consensus).color(consensus_color(&a.consensus)).strong());
                                ui.end_row();
                            }
                            if !a.best_consensus.is_empty() {
                                ui.label(RichText::new("Top analysts").weak());
                                ui.label(RichText::new(&a.best_consensus).color(consensus_color(&a.best_consensus)).strong()).on_hover_text("Consensus of the analysts with the best track record. When it differs from all analysts, that is worth noticing.");
                                ui.end_row();
                            }
                            if let Some(t) = a.price_target {
                                ui.label(RichText::new("TipRanks target").weak());
                                ui.label(format!("{}{}", px(t), a.upside_pct.map(|u| format!(" ({u:+.1}%)")).unwrap_or_default()));
                                ui.end_row();
                            }
                            signal_word(ui, "News sentiment", a.news_sentiment, "TipRanks news sentiment");
                            signal_word(ui, "Hedge funds", a.hedge_funds, "TipRanks hedge-fund signal");
                            signal_word(ui, "Insiders", a.insiders, "TipRanks insider signal");
                        });
                    }
                    if let Some(e) = &tr_e {
                        let (beats, n, avg) = e.beat_record();
                        let dates: Vec<String> = e.quarters.iter().map(|q| q.report_date.clone()).collect();
                        let mv = tipranks::typical_move(&dates, &r.bars);
                        ui.add_space(4.0);
                        ui.label(RichText::new("Expected outcome").strong());
                        if let Some(x) = e.next_eps {
                            let band = match (e.next_eps_low, e.next_eps_high) {
                                (Some(l), Some(h)) => format!(" (range {l:.2} to {h:.2})"),
                                _ => String::new(),
                            };
                            ui.label(format!("Consensus EPS {x:.2}{band}{}", if e.next_date.is_empty() { String::new() } else { format!(", report {}", e.next_date) }));
                        }
                        if n > 0 {
                            let c = if beats * 2 > n { GREEN } else { RED };
                            ui.label(RichText::new(format!("Beat EPS estimates in {beats} of the last {n} quarters{}", avg.map(|a| format!(", average surprise {a:+.1}%")).unwrap_or_default())).color(c));
                        }
                        if let Some((m, k)) = mv {
                            ui.label(format!("Typical earnings move: ±{m:.1}% (average of {k} reports)")).on_hover_text("Average size of the close-to-close move across each report, from daily prices. Direction not included.");
                        }
                        if n > 0 {
                            let eps: Vec<(f64, f64)> = e.quarters.iter().filter_map(|q| Some((q.eps?, q.eps_est?))).collect();
                            if !eps.is_empty() {
                                Plot::new("eps").height(90.0).show_axes([false, true]).allow_drag(false).allow_zoom(false).allow_scroll(false).show_grid(false).show(ui, |p| {
                                    let est: Vec<egui_plot::Bar> = eps.iter().enumerate().map(|(i, (_, es))| egui_plot::Bar::new(i as f64 - 0.18, *es).width(0.34).fill(NEUTRAL.gamma_multiply(0.6))).collect();
                                    let act: Vec<egui_plot::Bar> = eps.iter().enumerate().map(|(i, (a, es))| egui_plot::Bar::new(i as f64 + 0.18, *a).width(0.34).fill(if a >= es { GREEN } else { RED })).collect();
                                    p.bar_chart(egui_plot::BarChart::new(est).name("Estimate"));
                                    p.bar_chart(egui_plot::BarChart::new(act).name("Actual"));
                                });
                                ui.label(RichText::new("EPS per quarter: grey = estimate, green/red = actual beat/miss").weak().small());
                            }
                        }
                        if e.next_eps.is_none() && !e.next_raw.is_empty() {
                            for (k, v) in e.next_raw.iter().take(6) {
                                ui.label(RichText::new(format!("{k}: {v}")).small());
                            }
                        }
                    }
                    if tr_a.is_some() || tr_e.is_some() {
                        ui.horizontal(|ui| {
                            let url = tr_a.as_ref().map(|a| a.url.clone()).filter(|u| !u.is_empty()).unwrap_or_else(|| format!("https://www.tipranks.com/stocks/{}/forecast", bkey.to_lowercase()));
                            ui.hyperlink_to(RichText::new("Data by TipRanks").small(), url);
                            if let Some(u) = &tr_use {
                                ui.label(RichText::new(format!("· {}", usage_text(u))).weak().small());
                            }
                        });
                    } else if !has_tr {
                        ui.label(RichText::new("Add your TipRanks API key in Settings to see Smart Score, top-analyst consensus and earnings history here.").weak().small());
                    }
                    if let Some(e) = &tr_err {
                        ui.label(RichText::new(e).color(AMBER).small());
                    }
                });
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
                        ui.label(RichText::new(a).weak());
                        ui.label(RichText::new(px(b)).strong());
                        ui.label(RichText::new(c).weak());
                        ui.label(RichText::new(px(d)).strong());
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
                ui.strong("Ask the AI");
                ui.add(egui::TextEdit::multiline(&mut self.question).desired_rows(2).hint_text("e.g. Is this a good breakout to buy at the open? Where should I avoid entering?"));
                ui.horizontal(|ui| {
                    if ui.add_enabled(!g.busy.ai, egui::Button::new("✨ AI analysis")).clicked() {
                        ask = true;
                    }
                    if g.busy.ai {
                        ui.spinner();
                        ui.label(format!("{ai_name} is reading the chart, news and investor sentiment…"));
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
                        badge(ui, &format!("AI: {}", rep.verdict), col);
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
                        ui.label(RichText::new("•").color(if t > 0.2 { GREEN } else if t < -0.2 { RED } else { NEUTRAL }));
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
        if load_tr {
            let (s2, h, t, c2, ttl) = (self.s.clone(), self.sc.http().clone(), bkey.clone(), ctx.clone(), self.cfg().tipranks.cache_hours);
            self.spawn(tr_fetch(s2, h, t, ttl, true, c2));
        }

        if trade_this {
            self.ticket.symbol = sig.symbol.clone();
            self.ticket.side = if sig.action == Action::SellBreakdown { Side::Sell } else { Side::Buy };
            self.ticket.order_type = OrderType::Limit;
            self.ticket.limit_price = sig.entry;
            self.ticket.stop_loss = sig.stop;
            self.ticket.take_profit = sig.target;
            self.use_stop = sig.stop.is_some();
            self.use_target = sig.target.is_some();
            let intraday = sig.timeframe != Timeframe::Daily;
            self.ticket.tif = if intraday { "DAY".into() } else { "GTC".into() };
            self.ticket_hold = plan::hold_rule(sig.timeframe, sig.breakdown_level);
            self.tab = Tab::Trade;
        }
        if ask {
            self.ask_claude(ctx);
        }
    }

    fn ui_news(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::SidePanel::left("sources").default_width(360.0).show_inside(ui, |ui| {
            section(ui, "News sources", "Where headlines come from: TradingView plus any RSS/Atom feed. Put {symbol} in a feed URL for per-stock news.");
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
                        ui.label(RichText::new("•").color(if t > 0.2 { GREEN } else if t < -0.2 { RED } else { NEUTRAL }));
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

    fn ui_trade(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        lock(&self.s).trade_account = self.account.clone();
        ui.label(RichText::new("Orders here are only sent after you review and confirm them. Agents never place orders; only Algo trading trades on its own, after you press Start.").weak().small());
        self.ui_broker_picker(ui, ctx);
        ui.add_space(4.0);
        match self.edit.broker.kind.as_str() {
            "alpaca" => self.ui_alpaca_connect(ui, ctx),
            "other" => self.ui_other_broker(ui),
            "moomoo" | "tiger" | "saxo" => self.ui_api_broker_connect(ui, ctx),
            _ => self.ui_ibkr_connect(ui, ctx),
        }
        self.ui_trade_body(ui, ctx);
    }

    fn ui_alpaca_connect(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(RichText::new(format!("Create API keys in your Alpaca dashboard (Paper trading keys are separate from live ones). They are stored in your {}.", tvscan::platform::KEY_STORE)).weak());
        ui.horizontal(|ui| {
            let before = self.edit.broker.alpaca_paper;
            ui.selectable_value(&mut self.edit.broker.alpaca_paper, true, "Paper (simulated)");
            ui.selectable_value(&mut self.edit.broker.alpaca_paper, false, RichText::new("Live money").color(RED));
            if before != self.edit.broker.alpaca_paper {
                self.cfg.lock().unwrap().broker = self.edit.broker.clone();
                let _ = self.cfg().save_user();
                lock(&self.s).ib_status = None;
                self.alpaca_refresh(ctx);
            }
        });
        let paper = self.edit.broker.alpaca_paper;
        let has = alpaca::keys(paper).is_some();
        ui.horizontal(|ui| {
            ui.label("API key id");
            ui.add(egui::TextEdit::singleline(&mut self.alp_key_input).desired_width(200.0).hint_text(if has { "saved" } else { "PK…" }));
            ui.label("Secret");
            ui.add(egui::TextEdit::singleline(&mut self.alp_secret_input).password(true).desired_width(260.0).hint_text(if has { "saved" } else { "secret key" }));
            if ui.button(format!("Save to {}", tvscan::platform::KEY_STORE_SHORT)).clicked() {
                match alpaca::save_keys(paper, &self.alp_key_input, &self.alp_secret_input) {
                    Ok(_) => {
                        self.alp_key_input.clear();
                        self.alp_secret_input.clear();
                        self.alpaca_refresh(ctx);
                    }
                    Err(e) => lock(&self.s).ib_msg = format!("Could not save keys: {e}"),
                }
            }
            if ui.button("Connect / refresh").clicked() {
                self.alpaca_refresh(ctx);
            }
            if lock(&self.s).busy.ibkr {
                ui.spinner();
            }
            ui.hyperlink_to("Alpaca dashboard", if paper { "https://app.alpaca.markets/paper/dashboard/overview" } else { "https://app.alpaca.markets/" });
        });
    }

    /// Broker choice: direct connections first, then brokers tvscan prepares orders for.
    fn ui_broker_picker(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        use tvscan::brokers::{Link, BROKERS};
        let cur = tvscan::brokers::find(&self.edit.broker.kind, &self.edit.broker.other_name);
        let before = (self.edit.broker.kind.clone(), self.edit.broker.other_name.clone());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Broker").strong());
            let shown = cur.map(|b| b.name).unwrap_or("choose your broker…");
            egui::ComboBox::from_id_salt("broker_pick").width(260.0).selected_text(shown).height(520.0).show_ui(ui, |ui| {
                for (head, link) in [("CONNECT DIRECTLY: orders sent from tvscan", Link::Api), ("PREPARED ORDER: you place it in the broker's app (no API)", Link::Prepared)] {
                    ui.label(RichText::new(head).small().strong().color(NEUTRAL));
                    for b in BROKERS.iter().filter(|b| b.link == link) {
                        let on = cur.map(|c| c.name == b.name).unwrap_or(false);
                        let label = format!("{}   ·  {} · {}", b.name, b.region, b.markets());
                        if ui.selectable_label(on, label).clicked() {
                            self.edit.broker.kind = b.key.to_string();
                            if b.link == Link::Prepared {
                                self.edit.broker.other_name = b.name.to_string();
                                self.edit.broker.other_url = b.url.to_string();
                            }
                        }
                    }
                    ui.separator();
                }
            });
            if let Some(b) = cur {
                match b.link {
                    Link::Api => badge(ui, "DIRECT", GREEN),
                    Link::Prepared => badge(ui, "PREPARED ORDER", AMBER),
                };
                chip(ui, &b.markets(), BLUE);
                if b.paper {
                    chip(ui, "paper account available", PURPLE);
                }
            }
        });
        if let Some(b) = cur {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(match b.link {
                    Link::Api => format!("tvscan connects to {} directly. You need: {}", b.name, b.needs),
                    Link::Prepared => format!("{} has no trading API for customers. tvscan builds and checks each order (size, stop, target, max loss), copies it and opens {} so you can place it there.", b.name, b.name),
                }).weak());
                ui.hyperlink_to(if b.link == Link::Api { "Setup page" } else { "Open broker" }, b.url);
            });
        }
        if (self.edit.broker.kind.clone(), self.edit.broker.other_name.clone()) != before {
            self.cfg.lock().unwrap().broker = self.edit.broker.clone();
            let _ = self.cfg().save_user();
            let mut g = lock(&self.s);
            g.ib_status = None;
            g.ib_accounts.clear();
            g.ib_positions.clear();
            g.ib_orders.clear();
            g.ib_msg.clear();
            drop(g);
            self.account.clear();
            if self.edit.broker.kind == "alpaca" {
                self.alpaca_refresh(ctx);
            }
        }
    }

    fn ui_other_broker(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Trading page");
            if ui.add(egui::TextEdit::singleline(&mut self.edit.broker.other_url).desired_width(360.0).hint_text("https://…")).lost_focus() {
                self.cfg.lock().unwrap().broker = self.edit.broker.clone();
                let _ = self.cfg().save_user();
            }
        });
    }

    fn ui_ibkr_connect(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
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
                    let name = tws::app_name(app);
                    if ui.button(format!("Start {name}")).on_hover_text(app.display().to_string()).clicked() {
                        let _ = tvscan::platform::launch(app);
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
    }

    fn ui_trade_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let other = self.broker() == "other";
        let (status, accounts, positions, orders, msg) = {
            let g = lock(&self.s);
            (g.ib_status.clone(), g.ib_accounts.clone(), g.ib_positions.clone(), g.ib_orders.clone(), g.ib_msg.clone())
        };
        match &status {
            _ if other => {}
            Some(st) if st.authenticated => {
                let detail = if self.edit.ibkr.mode == "tws" || self.broker() == "alpaca" { format!(" · {}", st.message) } else { String::new() };
                ui.label(RichText::new(format!("• Connected and logged in{detail}")).color(GREEN));
            }
            Some(_) => {
                ui.label(RichText::new("• Gateway running, not logged in").color(AMBER));
            }
            None => {
                ui.label(RichText::new("• Not connected").color(NEUTRAL));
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
                if self.paper_now() {
                    badge(ui, "PAPER", BLUE);
                } else {
                    badge(ui, "LIVE MONEY", RED);
                }
            }
        });
        ui.separator();

        ui.columns(2, |cols| {
            let ui = &mut cols[0];
            section(ui, "Order ticket", "Fill in a trade, then press Review: nothing is sent until you confirm.");
            if !self.ticket_hold.is_empty() {
                let swing = self.ticket_hold.starts_with("Swing");
                ui.horizontal_wrapped(|ui| {
                    chip(ui, if swing { "SWING" } else { "INTRADAY" }, if swing { PURPLE } else { BLUE });
                    ui.label(RichText::new(&self.ticket_hold).small());
                });
            }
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
            let connected = other || status.as_ref().map(|s| s.authenticated).unwrap_or(false);
            if ui.add_enabled(connected && (other || !self.account.is_empty()), egui::Button::new(RichText::new("Review order…").strong())).clicked() {
                self.review_open = true;
                self.review_ack = false;
            }
            if !connected {
                ui.label(RichText::new("Connect to your broker to trade.").weak());
            }

            let ui = &mut cols[1];
            section(ui, "Positions", "What you hold now, with the unrealised profit or loss.");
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
            section(ui, "Open orders", "Orders waiting at the broker. Cancel any of them here.");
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
            let tws_conn = lock(&self.s).tws.clone().filter(|_| self.edit.ibkr.mode == "tws" && self.broker() == "ibkr");
            let alp = if self.broker() == "alpaca" { self.alpaca() } else { None };
            let api = self.api_broker().and_then(|r| r.ok());
            if let (Some(id), Some(a)) = (cancel.clone(), api) {
                let (s, ctx2) = (self.s.clone(), ctx.clone());
                self.spawn(async move {
                    let r = a.cancel(&id).await;
                    lock(&s).ib_msg = match r {
                        Ok(_) => format!("Cancel requested for order {id}"),
                        Err(e) => format!("Cancel failed: {e:#}"),
                    };
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    lock(&s).ib_orders = a.orders().await.unwrap_or_default();
                    ctx2.request_repaint();
                });
            } else if let (Some(id), Some(a)) = (cancel.clone(), alp) {
                let (s, ctx2) = (self.s.clone(), ctx.clone());
                self.spawn(async move {
                    let r = a.cancel(&id).await;
                    lock(&s).ib_msg = match r {
                        Ok(_) => format!("Cancel requested for order {id}"),
                        Err(e) => format!("Cancel failed: {e:#}"),
                    };
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    lock(&s).ib_orders = a.orders().await.unwrap_or_default();
                    ctx2.request_repaint();
                });
            } else if let (Some(id), Some(tw)) = (cancel.clone(), tws_conn) {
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
            } else if let (Some(id), Some(ib)) = (cancel.filter(|_| self.broker() == "ibkr"), self.ib()) {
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
                let other = self.broker() == "other";
                if other {
                    ui.label(format!("Broker: {} (tvscan copies the order; you enter it there)", self.broker_name()));
                } else {
                    ui.label(format!("{} · account {}", self.broker_name(), self.account));
                    if self.paper_now() {
                        badge(ui, "PAPER ACCOUNT", BLUE);
                    } else {
                        badge(ui, "LIVE ACCOUNT — REAL MONEY", RED);
                    }
                }
                if let Err(e) = &valid {
                    ui.label(RichText::new(format!("Fix this first: {e}")).color(RED));
                }
                let bn = self.broker_name();
                let (ack, btn) = if other { (format!("I have checked this order and will enter it in {bn}"), "Copy order & open broker") } else { (format!("I have checked this order and want to send it to {bn}"), "Place order") };
                ui.checkbox(&mut self.review_ack, ack);
                ui.horizontal(|ui| {
                    if ui.add_enabled(valid.is_ok() && self.review_ack, egui::Button::new(RichText::new(btn).strong())).clicked() {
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
        let _ctx = _ctx;
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            section(ui, "AI provider", "");
            ui.label(RichText::new("The AI analyst, morning brief and agent pool can use Claude, OpenAI, Gemini, Grok, DeepSeek, Mistral, Groq, OpenRouter, any OpenAI-compatible API, or a model running on this computer (Ollama, LM Studio).").weak());
            let before = self.edit.ai.provider.clone();
            egui::Grid::new("ai").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Provider");
                let cur = ai::provider(&self.edit.ai.provider);
                egui::ComboBox::from_id_salt("ai_provider").width(260.0).selected_text(cur.name).show_ui(ui, |ui| {
                    for p in ai::PROVIDERS {
                        ui.selectable_value(&mut self.edit.ai.provider, p.id.to_string(), p.name);
                    }
                });
                ui.end_row();
                let p = ai::provider(&self.edit.ai.provider);
                ui.label("API address");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.edit.ai.base_url).desired_width(320.0).hint_text(p.base_url));
                    ui.label(RichText::new(if p.local { "runs on this computer" } else if p.id == "custom" { "your server's /v1 address" } else { "leave empty for the default" }).weak());
                });
                ui.end_row();
                ui.label("API key");
                ui.horizontal(|ui| {
                    let hint = if self.has_key && !p.local { "saved — enter a new one to replace".to_string() } else if p.local { "not needed".to_string() } else if p.id == "custom" { "optional".to_string() } else { format!("paste your {} key", p.name) };
                    ui.add_enabled(!p.local, egui::TextEdit::singleline(&mut self.api_key_input).password(true).desired_width(320.0).hint_text(hint));
                    if !p.local {
                        if ui.button(format!("Save to {}", tvscan::platform::KEY_STORE_SHORT)).clicked() {
                            match ai::save_api_key(p.id, &self.api_key_input) {
                                Ok(_) => {
                                    self.settings_msg = format!("{} key saved in your {}.", p.name, tvscan::platform::KEY_STORE);
                                    self.api_key_input.clear();
                                }
                                Err(e) => self.settings_msg = format!("Could not save key: {e}"),
                            }
                            self.has_key = ai::api_key(&self.edit.ai.provider).is_some();
                        }
                        if ai::api_key(p.id).is_some() && ui.button("Remove").clicked() {
                            let _ = ai::save_api_key(p.id, "");
                            self.has_key = ai::api_key(&self.edit.ai.provider).is_some();
                        }
                        if !p.key_url.is_empty() {
                            ui.hyperlink_to("Get a key", p.key_url);
                        }
                    } else {
                        ui.hyperlink_to(format!("Download {}", p.name.trim_end_matches(" (local)")), p.key_url);
                    }
                });
                ui.end_row();
                ui.label("Model");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.edit.ai.model).desired_width(240.0).hint_text(p.model));
                    let models = lock(&self.s).ai_models.clone();
                    if !models.is_empty() {
                        egui::ComboBox::from_id_salt("ai_models").selected_text("pick…").width(200.0).height(400.0).show_ui(ui, |ui| {
                            for m in &models {
                                ui.selectable_value(&mut self.edit.ai.model, m.clone(), m);
                            }
                        });
                    }
                    let busy = lock(&self.s).busy.ai_test;
                    if ui.add_enabled(!busy, egui::Button::new("List models")).clicked() {
                        let (s2, h, c2, o) = (self.s.clone(), self.sc.http().clone(), _ctx.clone(), AiOptions::from_cfg(&self.edit.ai));
                        self.spawn(async move {
                            lock(&s2).busy.ai_test = true;
                            let r = ai::list_models(&h, &o).await;
                            let mut g = lock(&s2);
                            g.busy.ai_test = false;
                            match r {
                                Ok(m) if m.is_empty() => g.ai_status = Some(Err("The provider returned no models.".into())),
                                Ok(m) => {
                                    g.ai_status = Some(Ok(format!("{} models available: pick one from the list.", m.len())));
                                    g.ai_models = m;
                                }
                                Err(e) => g.ai_status = Some(Err(format!("{e:#}"))),
                            }
                            c2.request_repaint();
                        });
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Test connection")).clicked() {
                        let (s2, h, c2, o) = (self.s.clone(), self.sc.http().clone(), _ctx.clone(), AiOptions::from_cfg(&self.edit.ai));
                        self.spawn(async move {
                            lock(&s2).busy.ai_test = true;
                            let r = ai::test_connection(&h, &o).await;
                            let mut g = lock(&s2);
                            g.busy.ai_test = false;
                            g.ai_status = Some(match r {
                                Ok((reply, secs)) => Ok(format!("Connected in {secs:.1} s: {reply}")),
                                Err(e) => Err(format!("{e:#}")),
                            });
                            c2.request_repaint();
                        });
                    }
                    if busy {
                        ui.spinner();
                    }
                });
                ui.end_row();
                ui.label("Effort");
                egui::ComboBox::from_id_salt("effort").selected_text(&self.edit.ai.effort).show_ui(ui, |ui| {
                    for e in ["low", "medium", "high", "xhigh", "max"] {
                        ui.selectable_value(&mut self.edit.ai.effort, e.to_string(), e);
                    }
                }).response.on_hover_text("How hard Claude (and OpenAI's reasoning models) think before answering.");
                ui.end_row();
                ui.label("Web search");
                ui.add_enabled(p.api == ai::Api::Anthropic, egui::Checkbox::new(&mut self.edit.ai.web_search, "Let Claude search the web for investor sentiment"))
                    .on_disabled_hover_text("Web search is available with Claude. Other providers answer from the data tvscan sends them.");
                ui.end_row();
                ui.label("Skill").on_hover_text("An installed Claude skill added to the analyst's instructions. Works with any provider.");
                egui::ComboBox::from_id_salt("skill").selected_text(if self.edit.ai.skill.is_empty() { "none" } else { &self.edit.ai.skill }).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.edit.ai.skill, String::new(), "none");
                    for s in &self.skills {
                        ui.selectable_value(&mut self.edit.ai.skill, s.name.clone(), &s.name).on_hover_text(&s.description);
                    }
                });
                ui.end_row();
                ui.label("Background model").on_hover_text(
                    "Used by agents that run on their own (Agent pool, chart agent). They also skip web search and use low effort. \
                     Questions you ask yourself use the model above.",
                );
                let auto = if p.api == ai::Api::Anthropic { format!("automatic ({})", ai::BACKGROUND_MODEL) } else { "automatic (same as above)".to_string() };
                ui.add(egui::TextEdit::singleline(&mut self.edit.ai.background_model).hint_text(auto).desired_width(220.0));
                ui.end_row();
                ui.label("Daily AI budget").on_hover_text("Background agents pause for the rest of the day once today's estimated AI spend reaches this. 0 = no limit. Your own questions always go through.");
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut self.edit.ai.daily_budget_usd).range(0.0..=1000.0).speed(0.5).prefix("US$").max_decimals(2));
                    let (spent, calls) = tvscan::store::ai_spend_today();
                    ui.label(RichText::new(format!("today: about US${spent:.2} over {calls} call(s)")).weak());
                });
                ui.end_row();
                ui.label("Reuse answers").on_hover_text("An identical AI request (same question and same data) within this time gets the saved answer, at no cost. 0 = always ask again.");
                ui.add(egui::DragValue::new(&mut self.edit.ai.cache_hours).range(0.0..=48.0).speed(0.25).suffix(" h").max_decimals(1));
                ui.end_row();
            });
            if self.edit.ai.provider != before {
                // New provider: suggest its model, clear the old model list and re-check the key.
                let p = ai::provider(&self.edit.ai.provider);
                self.edit.ai.model = p.model.to_string();
                self.edit.ai.base_url.clear();
                self.api_key_input.clear();
                self.has_key = ai::api_key(&self.edit.ai.provider).is_some();
                let mut g = lock(&self.s);
                g.ai_models.clear();
                g.ai_status = None;
            }
            {
                let p = ai::provider(&self.edit.ai.provider);
                let status = lock(&self.s).ai_status.clone();
                match status {
                    Some(Ok(m)) => {
                        ui.label(RichText::new(format!("✔ {m}")).color(GREEN));
                    }
                    Some(Err(e)) => {
                        ui.label(RichText::new(e).color(AMBER));
                    }
                    None => {
                        let msg = if p.local {
                            format!("{} runs on this computer: start it, then click List models or Test connection.", p.name)
                        } else if self.has_key {
                            format!("✔ {} is set up. Click Save settings to use it.", p.name)
                        } else if p.api == ai::Api::Anthropic {
                            "No Anthropic API key saved: Claude runs through `ant auth login` or the Claude Code CLI if either is set up. Add a key to use the API directly.".to_string()
                        } else {
                            format!("Add your {} API key to use it.", p.name)
                        };
                        ui.label(RichText::new(msg).weak());
                    }
                }
            }
            ui.separator();
            section(ui, "TipRanks", "");
            ui.label(RichText::new("Analyst ratings, Smart Score, stock ideas and earnings history from TipRanks' official API, with your own API key.").weak());
            ui.horizontal(|ui| {
                ui.label("TipRanks API key");
                ui.add(egui::TextEdit::singleline(&mut self.tr_key_input).password(true).desired_width(320.0).hint_text(if self.has_tr_key { "saved — enter a new one to replace" } else { "tr_live_…" }));
                if ui.button(format!("Save to {}", tvscan::platform::KEY_STORE_SHORT)).clicked() {
                    match tipranks::keychain_set(&self.tr_key_input) {
                        Ok(_) => {
                            self.settings_msg = format!("TipRanks key saved in your {}.", tvscan::platform::KEY_STORE);
                            self.tr_key_input.clear();
                        }
                        Err(e) => self.settings_msg = format!("Could not save key: {e}"),
                    }
                    self.has_tr_key = tipranks::api_key().is_some();
                    if self.has_tr_key {
                        let (s2, h, c2) = (self.s.clone(), self.sc.http().clone(), _ctx.clone());
                        self.spawn(tr_usage(s2, h, c2));
                    }
                }
                if self.has_tr_key && ui.button("Remove").clicked() {
                    let _ = tipranks::keychain_set("");
                    self.has_tr_key = tipranks::api_key().is_some();
                }
                ui.hyperlink_to("Get a key", tipranks::KEYS_URL);
            });
            {
                let g = lock(&self.s);
                if let Some(u) = &g.tr_usage {
                    ui.label(RichText::new(format!("✔ {}", usage_text(u))).color(GREEN));
                } else if self.has_tr_key {
                    ui.label(RichText::new("✔ Key saved. Usage shows here after the first call.").weak());
                }
                if let Some(e) = &g.tr_err {
                    ui.label(RichText::new(e).color(AMBER));
                }
            }
            ui.checkbox(&mut self.edit.tipranks.auto_on_analyze, "Load TipRanks data automatically when I open a stock (2 calls per stock)");
            ui.horizontal(|ui| {
                ui.label("Keep answers in memory for");
                ui.add(egui::DragValue::new(&mut self.edit.tipranks.cache_hours).range(0.5..=24.0).speed(0.5).suffix(" h"));
            });
            ui.label(RichText::new("Premium and Ultimate subscribers get a free monthly allowance (about 100–200 calls); paid API plans allow more. Per TipRanks' API terms, tvscan shows the data with attribution, keeps it in memory only, and never feeds it to the agents' learning.").weak().small());
            ui.separator();
            section(ui, "Daily movers scan", "When the app scans for today's movers (feeds Today › Movers & mood).");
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
                ui.checkbox(&mut self.edit.daily.ai_brief, "Ask the AI for a morning brief after the scan");
                ui.end_row();
            });
            ui.separator();
            section(ui, "Today's targets", "When the intraday targets are rebuilt and whether picks are added to My stocks.");
            egui::Grid::new("targets_cfg").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Automatic");
                ui.checkbox(&mut self.edit.targets.enabled, "Refresh before the open and after the close on weekdays");
                ui.end_row();
                ui.label("My stocks");
                ui.checkbox(&mut self.edit.targets.auto_add, "Add the picks to My stocks (replacing the previous automatic picks; yours stay)");
                ui.end_row();
                ui.label("Pre-market (New York)");
                ui.add(egui::TextEdit::singleline(&mut self.edit.targets.premarket_et).desired_width(70.0));
                ui.end_row();
                ui.label("After close (New York)");
                ui.add(egui::TextEdit::singleline(&mut self.edit.targets.after_close_et).desired_width(70.0));
                ui.end_row();
                ui.label("Picks");
                ui.add(egui::DragValue::new(&mut self.edit.targets.max_picks).range(3..=40));
                ui.end_row();
                ui.label("Per sector");
                ui.add(egui::DragValue::new(&mut self.edit.targets.per_sector).range(1..=10)).on_hover_text("At most this many from one sector, so the picks are spread across sectors");
                ui.end_row();
            });
            ui.separator();
            section(ui, "Quant Lab", "When the intraday strategy research runs.");
            egui::Grid::new("quant_cfg").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Automatic");
                ui.checkbox(&mut self.edit.quant.auto_run, "Research the selected stocks before the open and after the close (same times as Today's targets)");
                ui.end_row();
                ui.label("Stocks per run");
                ui.add(egui::DragValue::new(&mut self.edit.quant.max_stocks).range(1..=60));
                ui.end_row();
            });
            ui.separator();
            section(ui, "Scanner & browser", "How often the scanner refreshes, how many rows it shows, and which browser opens charts.");
            egui::Grid::new("gen").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Refresh every");
                ui.add(egui::DragValue::new(&mut self.edit.general.refresh_secs).range(10..=3600).suffix(" s"));
                ui.end_row();
                ui.label("Notifications");
                ui.checkbox(&mut self.edit.general.notify, "Desktop notifications for new scan hits and signals");
                ui.end_row();
                ui.label("TradingView");
                ui.checkbox(&mut self.edit.browser.auto_open, "Open TradingView automatically if no chart is open");
                ui.end_row();
                ui.label("Browser");
                if !cfg!(target_os = "macos") {
                    ui.label(RichText::new("Your default browser").weak());
                } else {
                egui::ComboBox::from_id_salt("browser").selected_text(&self.edit.browser.browser).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.edit.browser.browser, "auto".to_string(), "auto");
                    for b in browser::BROWSERS {
                        ui.selectable_value(&mut self.edit.browser.browser, b.to_string(), *b);
                    }
                });
                }
                ui.end_row();
            });
            ui.label(RichText::new(format!("Scan profiles, filters and price-level alerts are edited in {} (see the README).", tvscan::config::Config::user_path().map(|p| p.display().to_string()).unwrap_or_else(|| "~/.config/tvscan/config.toml".into()))).weak());
            ui.separator();
            if ui.button(RichText::new("Save settings").strong()).clicked() {
                let mut c = self.cfg();
                c.ai = self.edit.ai.clone();
                c.daily = self.edit.daily.clone();
                // Only the settings: the automatic picks and the last refresh belong to the scheduler.
                let t = &self.edit.targets;
                c.targets.enabled = t.enabled;
                c.targets.auto_add = t.auto_add;
                c.targets.premarket_et = t.premarket_et.clone();
                c.targets.after_close_et = t.after_close_et.clone();
                c.targets.max_picks = t.max_picks;
                c.targets.per_sector = t.per_sector;
                c.quant.auto_run = self.edit.quant.auto_run;
                c.quant.max_stocks = self.edit.quant.max_stocks;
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
            section(ui, "Recent errors", "The last problems the app ran into (network, broker, AI). Useful when something looks stuck.");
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
            let mid = (b.o + b.c) / 2.0;
            BoxElem::new(i as f64, BoxSpread::new(b.l, b.o.min(b.c), mid, b.o.max(b.c), b.h))
                .whisker_width(0.0)
                .box_width(0.72)
                .fill(col)
                .stroke(egui::Stroke::new(1.2_f32, col))
                .name(format!(
                    "{}\nO {}  H {}\nL {}  C {}",
                    chrono::DateTime::from_timestamp(b.t, 0)
                        .map(|d| d.with_timezone(&chrono_tz::America::New_York).format("%a %b %d %Y %H:%M").to_string())
                        .unwrap_or_default(),
                    px(b.o),
                    px(b.h),
                    px(b.l),
                    px(b.c)
                ))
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

    let dark = ui.visuals().dark_mode;
    let last = bars.last().map(|b| b.c).unwrap_or(f64::NAN);
    let first = bars.first().map(|b| b.c).unwrap_or(f64::NAN);
    ui.horizontal(|ui| {
        ui.label(RichText::new(&r.ticker).strong().size(17.0));
        ui.label(RichText::new(px(last)).strong().size(17.0));
        if first.is_finite() && first > 0.0 && last.is_finite() {
            let ch = (last / first - 1.0) * 100.0;
            ui.label(RichText::new(format!("{ch:+.1}% over {} bars", bars.len())).color(if ch >= 0.0 { GREEN } else { RED }));
        }
        ui.label(RichText::new(format!("· {} · hover a candle for open/high/low/close · drag to pan, scroll to zoom, double-click to reset", sig.timeframe.label())).weak().small());
    });
    let grid_alpha = if dark { 1.0 } else { 0.8 };
    let ema20 = Color32::from_rgb(242, 163, 43);
    let ema50 = BLUE;
    let ema200 = VIOLET;
    let bb = if dark { Color32::from_rgba_unmultiplied(150, 165, 190, 110) } else { Color32::from_rgba_unmultiplied(90, 105, 130, 130) };
    let label_times = times.clone();
    // Colour key instead of a legend box, so nothing covers the candles.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        for (name, c) in [("EMA 20", ema20), ("EMA 50", ema50), ("EMA 200", ema200), ("Bollinger", bb), ("Breakout", GREEN), ("Breakdown", RED), ("Avoid zone", AMBER)] {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 3.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 1.0, c);
            ui.label(RichText::new(name).small().weak());
            ui.add_space(8.0);
        }
    });
    let h = ui.available_height() - 150.0;
    Plot::new("price")
        .y_axis_position(egui_plot::HPlacement::Right)
        .y_axis_formatter(|m, _| format!("{:.2}", m.value))
        .grid_spacing(egui::Rangef::new(26.0, 220.0))
        .show_grid([false, true])
        .label_formatter(move |name, v| {
            if !name.is_empty() && name.contains('\n') {
                return name.to_string();
            }
            let i = v.x.round() as usize;
            let when = label_times.get(i).and_then(|t| chrono::DateTime::from_timestamp(*t, 0)).map(|d| d.with_timezone(&chrono_tz::America::New_York).format("%b %d %Y").to_string()).unwrap_or_default();
            if name.is_empty() { format!("{when}\n{:.2}", v.y) } else { format!("{name}\n{when}  {:.2}", v.y) }
        })
        .set_margin_fraction(egui::vec2(0.02, 0.06))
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
                p.polygon(Polygon::new(PlotPoints::from(pts)).fill_color(if dark { Color32::from_rgba_premultiplied(26, 18, 5, 20) } else { Color32::from_rgba_unmultiplied(242, 163, 43, 18) }).stroke(egui::Stroke::NONE).name("Avoid zone"));
            }
            p.line(Line::new(series(&r.series.bb_upper)).color(bb).width(1.0_f32).style(LineStyle::dashed_dense()).name("Bollinger"));
            p.line(Line::new(series(&r.series.bb_lower)).color(bb).width(1.0_f32).style(LineStyle::dashed_dense()).name("Bollinger"));
            for x in &sig.resistances {
                p.hline(HLine::new(*x).color(Color32::from_rgba_unmultiplied(239, 83, 80, 110)).style(LineStyle::dotted_dense()).name("Resistance"));
            }
            for x in &sig.supports {
                p.hline(HLine::new(*x).color(Color32::from_rgba_unmultiplied(22, 178, 130, 110)).style(LineStyle::dotted_dense()).name("Support"));
            }
            p.box_plot(BoxPlot::new(candles).name("Price").element_formatter(Box::new(|e, _| e.name.clone())));
            p.line(Line::new(series(&r.series.ema20)).color(ema20).width(1.6_f32).name("EMA 20"));
            p.line(Line::new(series(&r.series.ema50)).color(ema50).width(1.6_f32).name("EMA 50"));
            p.line(Line::new(series(&r.series.ema200)).color(ema200).width(1.8_f32).name("EMA 200"));
            p.hline(HLine::new(sig.breakout_level).color(GREEN).width(1.4_f32).style(LineStyle::dashed_loose()).name(format!("Breakout {}", px(sig.breakout_level))));
            p.hline(HLine::new(sig.breakdown_level).color(RED).width(1.4_f32).style(LineStyle::dashed_loose()).name(format!("Breakdown {}", px(sig.breakdown_level))));
            if last.is_finite() {
                let lc = if last >= first { GREEN } else { RED };
                p.hline(HLine::new(last).color(lc.gamma_multiply(0.7)).width(1.0_f32).name(format!("Last {}", px(last))));
            }
            if let (Some(e), Some(st), Some(t)) = (sig.entry, sig.stop, sig.target) {
                let ec = if dark { Color32::from_rgb(230, 235, 245) } else { Color32::from_rgb(30, 36, 50) };
                p.hline(HLine::new(e).color(ec).width(1.4_f32).style(LineStyle::dashed_loose()).name(format!("Entry {e:.2}")));
                p.hline(HLine::new(st).color(RED).style(LineStyle::dashed_loose()).name(format!("Stop {st:.2}")));
                p.hline(HLine::new(t).color(GREEN).style(LineStyle::dashed_loose()).name(format!("Target {t:.2}")));
            }
        });
    // RSI pane
    let rsi_now = r.series.rsi.last().copied().unwrap_or(f64::NAN);
    ui.horizontal(|ui| {
        ui.label(RichText::new("RSI 14").weak());
        let (c, w) = if !rsi_now.is_finite() { (NEUTRAL, "") } else if rsi_now >= 70.0 { (RED, "overbought") } else if rsi_now <= 30.0 { (GREEN, "oversold") } else { (NEUTRAL, "neutral") };
        ui.label(RichText::new(px(rsi_now)).strong().color(c));
        ui.label(RichText::new(w).color(c).small());
    });
    let band = if dark { Color32::from_rgba_premultiplied(16, 12, 26, 18) } else { Color32::from_rgba_unmultiplied(167, 128, 245, 26) };
    let guide = if dark { Color32::from_gray(95) } else { Color32::from_gray(150) };
    let span = bars.len() as f64 + 3.0;
    Plot::new("rsi")
        .height(115.0)
        .include_y(0.0)
        .include_y(100.0)
        .show_x(false)
        .allow_drag(false)
        .allow_zoom(false)
        .y_axis_position(egui_plot::HPlacement::Right)
        .show_axes([false, true])
        .show_grid(false)
        .show(ui, |p| {
            p.polygon(Polygon::new(PlotPoints::from(vec![[-1.0, 30.0], [span, 30.0], [span, 70.0], [-1.0, 70.0]])).fill_color(band).stroke(egui::Stroke::NONE));
            p.hline(HLine::new(70.0).color(RED.gamma_multiply(0.6)).style(LineStyle::dashed_dense()));
            p.hline(HLine::new(50.0).color(guide).style(LineStyle::dotted_dense()));
            p.hline(HLine::new(30.0).color(GREEN.gamma_multiply(0.6)).style(LineStyle::dashed_dense()));
            p.line(Line::new(series(&r.series.rsi)).color(VIOLET).width(1.6_f32).name("RSI 14"));
        });
    let _ = grid_alpha;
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

fn role_color(r: Role) -> Color32 {
    match r {
        Role::Scout => BLUE,
        Role::Technician => AMBER,
        Role::Quant => VIOLET,
        Role::NewsAnalyst => Color32::from_rgb(64, 190, 200),
        Role::RiskManager => RED,
        Role::Learner => GREEN,
    }
}

fn role_icon(r: Role) -> &'static str {
    match r {
        Role::Scout => "🔭",
        Role::Technician => "📐",
        Role::Quant => "🧮",
        Role::NewsAnalyst => "📰",
        Role::RiskManager => "🛡",
        Role::Learner => "🎓",
    }
}

fn kind_label(k: &str) -> (&'static str, Color32) {
    match k {
        "fetch" => ("FETCH", BLUE),
        "read" => ("READ", Color32::from_rgb(64, 190, 200)),
        "vote" => ("VOTE", VIOLET),
        "decide" => ("DECIDE", AMBER),
        "learn" => ("LEARN", GREEN),
        "error" => ("ERROR", RED),
        _ => ("INFO", NEUTRAL),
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
    p.line_segment([egui::pos2(mid, rect.top()), egui::pos2(mid, rect.bottom())], egui::Stroke::new(1.0_f32, NEUTRAL));
}

impl App {
    fn ui_pool(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let st = self.pool.state.lock().unwrap().clone();
        if st.agents.iter().any(|a| a.busy) || st.cycle_running {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        let act_w = (ui.available_width() * 0.4).clamp(260.0, 430.0);
        egui::SidePanel::right("activity").resizable(true).default_width(act_w).max_width(ui.available_width() * 0.55).show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Live activity");
                if st.cycle_running {
                    ui.spinner();
                }
                ui.label(RichText::new(format!("{} events", st.activity.len())).weak().small());
            });
            ui.horizontal_wrapped(|ui| {
                if ui.selectable_label(self.act_filter.is_none(), "All").clicked() {
                    self.act_filter = None;
                }
                for r in Role::ALL {
                    if ui.selectable_label(self.act_filter == Some(r), RichText::new(format!("{} {}", role_icon(r), r.label())).color(role_color(r))).clicked() {
                        self.act_filter = Some(r);
                    }
                }
            });
            ui.separator();
            egui::ScrollArea::vertical().id_salt("actfeed").auto_shrink([false; 2]).show(ui, |ui| {
                let items: Vec<&pool::Activity> = st.activity.iter().filter(|a| self.act_filter.map(|r| r == a.role).unwrap_or(true)).take(300).collect();
                if items.is_empty() {
                    ui.label(RichText::new("Nothing yet. Press “Run cycle now”, or wait for the next cycle: every fetch, vote, decision and lesson shows up here.").weak());
                }
                for a in items {
                    let (k, kc) = kind_label(a.kind);
                    ui.horizontal_wrapped(|ui| {
                        let t = chrono::DateTime::from_timestamp(a.ts, 0).map(|d| d.with_timezone(&chrono::Local).format("%H:%M:%S").to_string()).unwrap_or_default();
                        ui.label(RichText::new(t).weak().small().monospace());
                        chip(ui, k, kc);
                        ui.label(RichText::new(format!("{} {}", role_icon(a.role), a.role.label())).color(role_color(a.role)).small().strong());
                        ui.label(RichText::new(&a.text).small());
                    });
                }
            });
        });
        // Keep the left side inside its own area so nothing draws over the activity panel.
        let left = ui.max_rect();
        ui.set_clip_rect(left.intersect(ui.clip_rect()));
        let mut c = self.cfg();
        ui.horizontal_wrapped(|ui| {
            let mut changed = ui.checkbox(&mut c.pool.enabled, "Running").changed();
            ui.label(format!("· workers {}/{} busy", st.workers_busy, st.workers));
            ui.label(format!("· last cycle {}", ago(st.last_cycle)));
            ui.label("· every");
            changed |= ui.add(egui::DragValue::new(&mut c.pool.interval_min).range(1..=240).suffix(" min")).changed();
            ui.label("· propose at confidence ≥");
            changed |= ui.add(egui::DragValue::new(&mut c.pool.threshold).range(0.05..=0.95).speed(0.01)).changed();
            changed |= ui.checkbox(&mut c.pool.use_claude, "AI Strategist").on_hover_text("The AI (Settings > AI provider) writes a thesis for each proposal, reading the votes and the model's probabilities (uses API credits)").changed();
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
        ui.horizontal_wrapped(|ui| {
            ui.label("Sizing: account $");
            let mut changed = ui.add(egui::DragValue::new(&mut c.pool.account_size).range(100.0..=1e8).speed(100.0)).changed();
            ui.label("risk per trade");
            changed |= ui.add(egui::DragValue::new(&mut c.pool.risk_pct).range(0.05..=5.0).speed(0.05).suffix("%")).changed();
            ui.label("max position");
            changed |= ui.add(egui::DragValue::new(&mut c.pool.max_position_pct).range(1.0..=100.0).suffix("%")).changed();
            ui.label("watchlist");
            let mut wl = c.pool.watchlist.join(", ");
            if ui.add(egui::TextEdit::singleline(&mut wl).desired_width(200.0).hint_text("NVDA, AAPL")).changed() {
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

        // Agents: what each one is doing right now (two rows of three cards).
        let weights = self.pool.journal.lock().unwrap().weights.clone();
        let avail = ui.available_width();
        let cols = ((avail / 210.0).floor() as usize).clamp(1, 3);
        let card_w = (avail - 10.0 * (cols as f32 - 1.0)) / cols as f32 - 2.0;
        egui::Grid::new("agent_cards").num_columns(cols).spacing([8.0, 8.0]).show(ui, |ui| {
            for (n, a) in st.agents.iter().enumerate() {
                let col = role_color(a.role);
                egui::Frame::new()
                    .fill(if ui.visuals().dark_mode { Color32::from_rgb(24, 30, 44) } else { Color32::WHITE })
                    .stroke(egui::Stroke::new(if a.busy { 1.5_f32 } else { 1.0_f32 }, if a.busy { col } else { ui.visuals().widgets.noninteractive.bg_stroke.color }))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(card_w - 22.0);
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("{} {}", role_icon(a.role), a.role.label())).strong().color(col));
                                if a.busy {
                                    ui.spinner();
                                    ui.label(RichText::new("working").color(col).small());
                                } else if a.status.starts_with("error") {
                                    ui.label(RichText::new("error").color(RED).small());
                                } else {
                                    ui.label(RichText::new("idle").weak().small());
                                }
                            });
                            let now = st.current.get(&a.role).cloned().unwrap_or_else(|| a.status.clone());
                            ui.add(egui::Label::new(RichText::new(now).color(if a.status.starts_with("error") { RED } else { ui.visuals().text_color() })).truncate());
                            ui.add(egui::Label::new(RichText::new(a.role.job()).weak().small()).truncate());
                            ui.horizontal(|ui| {
                                if let Some(w) = weights.get(&a.role) {
                                    ui.label(RichText::new(format!("trust {w:.2}")).small().strong()).on_hover_text("Voting weight the Learner gives this agent from its track record (1.00 = average)");
                                }
                                ui.label(RichText::new(format!("{} jobs · {} errors · {}", a.jobs, a.errors, ago(a.last_run))).weak().small());
                            });
                        });
                    });
                if n % cols == cols - 1 {
                    ui.end_row();
                }
            }
        });
        let f = &st.fetched;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Fetched since start:").weak());
            for (n, l) in [(f.scans, "scans"), (f.scan_rows, "scan rows"), (f.charts, "charts read"), (f.bars, "price bars"), (f.news, "headlines"), (f.graded, "calls graded")] {
                ui.label(RichText::new(format!("{n}")).strong());
                ui.label(RichText::new(l).weak());
                ui.add_space(6.0);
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
                card(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        badge(ui, &e.side, if e.side == "LONG" { GREEN } else { RED });
                        if ui.link(RichText::new(&e.symbol).strong().size(16.0)).clicked() {
                            open = Some(e.ticker.clone());
                        }
                        ui.label(format!("confidence {:.2}", e.confidence));
                        ui.label(format!("{} sh @ {:.2} · stop {:.2} · target {:.2} · risk ${:.0}", e.shares, e.entry, e.stop, e.target, e.risk_usd));
                        chip(ui, &format!("SWING · up to {} days", plan::SWING_MAX_DAYS), PURPLE).on_hover_text("The agents vote on daily bars and grade each idea 10 trading days later: hold it for days, not hours.");
                        if let Some(v) = &e.claude_verdict {
                            badge(ui, &format!("AI: {v}"), BLUE);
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
                        egui::CollapsingHeader::new("Strategist's thesis (AI)").id_salt(format!("th{}", e.id)).show(ui, |ui| markdown(ui, t));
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
            // Pool proposals are graded over 10 daily bars: a swing trade, so GTC.
            self.ticket.tif = "GTC".into();
            self.ticket_hold = format!("Swing (multi-day): the agents' horizon is {} trading days (target 2 ATR, stop 1 ATR). Out at the stop or the target, or after {} days.", plan::SWING_MAX_DAYS, plan::SWING_MAX_DAYS);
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
        let skill = self.pool.journal.lock().unwrap().skill.clone();
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            ui.strong("Is it getting better at picking stocks?");
            if skill.len() < 2 {
                ui.label(RichText::new("Progress charts appear after the Learner has graded calls a couple of times (each call is graded 10 trading days after it was made).").weak());
            }
            if let Some(p) = skill.last() {
                ui.horizontal_wrapped(|ui| {
                    let first = skill.first().unwrap();
                    let d = |a: f64, b: f64| if (a - b).abs() < 1e-9 { String::new() } else { format!(" ({:+.0} pts since start)", (a - b) * 100.0) };
                    ui.label(RichText::new(format!("Right {:.0}% of {} graded proposals{}", p.hit_rate * 100.0, p.proposals, d(p.hit_rate, first.hit_rate))).strong().color(if p.hit_rate >= 0.5 { GREEN } else { AMBER }));
                    ui.label(RichText::new(format!("· last 20: {:.0}%", p.recent_hit_rate * 100.0)).weak());
                    ui.label(RichText::new(format!("· average {:+.2}R per proposal", p.avg_r)).color(if p.avg_r >= 0.0 { GREEN } else { RED }));
                    if p.auc_long > 0.0 {
                        ui.label(RichText::new(format!("· Quant AUC long {:.3} / short {:.3}", p.auc_long, p.auc_short)).weak());
                    }
                    for (r, a) in &p.accuracy {
                        ui.label(RichText::new(format!("· {} right {:.0}%", r.label(), a * 100.0)).color(role_color(*r)));
                    }
                });
            }
            if skill.len() >= 2 {
                let xs = |i: usize| i as f64;
                let dates: Vec<i64> = skill.iter().map(|p| p.ts).collect();
                let fmt_dates = dates.clone();
                ui.columns(2, |cols| {
                    cols[0].label(RichText::new("Hit rate of proposals (%) and Quant AUC").weak().small());
                    Plot::new("skill_hit")
                        .height(170.0)
                        .legend(Legend::default())
                        .include_y(0.0)
                        .include_y(100.0)
                        .x_axis_formatter(move |m, _| fmt_dates.get(m.value.round() as usize).and_then(|t| chrono::DateTime::from_timestamp(*t, 0)).map(|d| d.format("%d %b").to_string()).unwrap_or_default())
                        .show(&mut cols[0], |p| {
                            p.line(Line::new(PlotPoints::from(skill.iter().enumerate().map(|(i, s)| [xs(i), s.hit_rate * 100.0]).collect::<Vec<_>>())).color(GREEN).width(2.0_f32).name("All proposals"));
                            p.line(Line::new(PlotPoints::from(skill.iter().enumerate().map(|(i, s)| [xs(i), s.recent_hit_rate * 100.0]).collect::<Vec<_>>())).color(BLUE).name("Last 20"));
                            p.line(Line::new(PlotPoints::from(skill.iter().enumerate().filter(|(_, s)| s.auc_long > 0.0).map(|(i, s)| [xs(i), s.auc_long * 100.0]).collect::<Vec<_>>())).color(VIOLET).style(LineStyle::dashed_dense()).name("AUC long ×100"));
                            p.hline(HLine::new(50.0).color(NEUTRAL).style(LineStyle::dotted_dense()));
                        });
                    cols[1].label(RichText::new("Trust (voting weight) per agent").weak().small());
                    let fd = dates.clone();
                    Plot::new("skill_w")
                        .height(170.0)
                        .legend(Legend::default())
                        .include_y(0.0)
                        .x_axis_formatter(move |m, _| fd.get(m.value.round() as usize).and_then(|t| chrono::DateTime::from_timestamp(*t, 0)).map(|d| d.format("%d %b").to_string()).unwrap_or_default())
                        .show(&mut cols[1], |p| {
                            for r in Role::VOTERS {
                                let pts: Vec<[f64; 2]> = skill.iter().enumerate().map(|(i, s)| [xs(i), s.weights.get(&r).copied().unwrap_or(1.0)]).collect();
                                p.line(Line::new(PlotPoints::from(pts)).color(role_color(r)).width(1.8_f32).name(r.label()));
                            }
                            p.hline(HLine::new(1.0).color(NEUTRAL).style(LineStyle::dotted_dense()));
                        });
                });
            }
            let lessons: Vec<pool::Activity> = self.pool.state.lock().unwrap().activity.iter().filter(|a| a.role == Role::Learner).take(8).cloned().collect();
            if !lessons.is_empty() {
                ui.label(RichText::new("Latest lessons").strong());
                for a in lessons {
                    ui.label(RichText::new(format!("• {}", a.text)).small());
                }
            }
            ui.separator();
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
    // "VAS:ASX" → "ASX:VAS"; names and plain tickers are unchanged.
    let fix = |w: &str| if w.contains(':') { tvscan::market::canon(w) } else { w.to_string() };
    if input.contains(',') || input.contains(';') {
        return input.split([',', ';']).map(|w| w.trim()).filter(|w| !w.is_empty()).map(fix).collect();
    }
    let words: Vec<&str> = input.split_whitespace().collect();
    let tickerish = |w: &str| w.trim_start_matches('$').len() <= 6 && w.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '$' | '-'));
    if words.len() > 1 && !words.iter().all(|w| tickerish(w)) {
        return vec![input.to_string()];
    }
    words.into_iter().map(fix).collect()
}
