//! App frame:
//! - a grouped, scrollable left menu that folds to icons on small screens;
//! - a market bar on top: NASDAQ/NYSE and ASX, each with its pre-market, regular and
//!   after-hours sessions shown as OPEN or closed, the time there, and what changes next;
//! - a page header: what the page is, one plain sentence on what it is for, and whether its
//!   trades are intraday (same day) or swing (held for days).

use super::*;
use chrono::TimeZone;
use tvscan::market::{Market, Status};

/// How long the trades a page suggests are meant to be held.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Horizon {
    /// Opened and closed the same session: flat by the close.
    Intraday,
    /// Held for days to weeks.
    Swing,
    /// Both kinds, each idea says which.
    Both,
    /// Not a trade recommendation.
    None,
}

impl Horizon {
    pub fn badge(self) -> Option<(&'static str, Color32, &'static str)> {
        match self {
            Horizon::Intraday => Some(("INTRADAY · same day", BLUE, "Same-day trades: in after the open, flat before the close. Never held overnight. DAY orders.")),
            Horizon::Swing => Some(("SWING · up to 10 days", PURPLE, "Multi-day trades on daily bars: held until the stop, the target, the exit level or 10 trading days. GTC orders.")),
            Horizon::Both => Some(("INTRADAY + SWING", NEUTRAL, "Both kinds: every idea is tagged with its own holding time.")),
            Horizon::None => None,
        }
    }
}

pub(crate) struct NavItem {
    pub tab: Tab,
    pub icon: &'static str,
    pub name: &'static str,
    pub hint: &'static str,
}

/// The menu, grouped the way a trading day runs.
pub(crate) const NAV: &[(&str, &[NavItem])] = &[
    (
        "MARKET",
        &[
            NavItem { tab: Tab::Dashboard, icon: "📊", name: "Scanner", hint: "Live stock scanner and your watchlist, with a trade plan for each stock" },
            NavItem { tab: Tab::News, icon: "📰", name: "News", hint: "Market and per-stock headlines from TradingView and your feeds" },
        ],
    ),
    (
        "INTRADAY",
        &[
            NavItem { tab: Tab::Targets, icon: "🎯", name: "Today", hint: "Stocks in play today and the same-day BUY / SHORT setups" },
            NavItem { tab: Tab::Quant, icon: "⚡", name: "Quant Lab", hint: "Tested intraday strategies and today's plan for each of your stocks" },
            NavItem { tab: Tab::Flow, icon: "👣", name: "Order flow", hint: "Footprint candles, volume profile and where big traders sit, with entry and exit prices" },
        ],
    ),
    (
        "RESEARCH",
        &[
            NavItem { tab: Tab::Agent, icon: "🔍", name: "Stock research", hint: "Look up any NASDAQ, S&P 500 or ASX stock and ask the AI about it" },
            NavItem { tab: Tab::Ideas, icon: "💡", name: "Analyst ideas", hint: "Top-rated and trending stocks from TipRanks analysts" },
        ],
    ),
    (
        "TRADE",
        &[
            NavItem { tab: Tab::Alerts, icon: "🔔", name: "Alerts", hint: "Every LONG / SHORT idea in one place, with entry, stop, target and hold time" },
            NavItem { tab: Tab::Trade, icon: "💱", name: "Orders & positions", hint: "Connect your broker, see positions and orders, and place an order" },
            NavItem { tab: Tab::Review, icon: "🩺", name: "Position review", hint: "Hold, take profit, tighten the stop or exit: each open position checked against the chart, strategies and news" },
            NavItem { tab: Tab::Algo, icon: "⚙", name: "Algo trading", hint: "Backtest strategies and let the auto-trader run them" },
            NavItem { tab: Tab::DayTrade, icon: "⚡", name: "Day Trader", hint: "Fast intraday trading of today's movers, long and short, run by the web service" },
        ],
    ),
    (
        "AGENTS",
        &[
            NavItem { tab: Tab::Pool, icon: "👥", name: "Agent pool", hint: "Research agents that vote on trade ideas and learn from the results" },
            NavItem { tab: Tab::Agents, icon: "🧠", name: "Agents desk", hint: "Market regime, session clock, stocks in play, catalysts, agent verdicts, risk state, research proposals, reports and AI spend" },
        ],
    ),
];

/// Pages that share one menu entry, shown as sub-views: (head, [(tab, label)]).
pub(crate) const GROUPS: &[(Tab, &[(Tab, &str)])] = &[
    (Tab::Targets, &[(Tab::Targets, "Intraday targets"), (Tab::Movers, "Movers & mood")]),
    (Tab::Agent, &[(Tab::Agent, "Browse & ask the AI"), (Tab::Analyze, "Full chart analysis")]),
    (Tab::Pool, &[(Tab::Pool, "Agents at work"), (Tab::Learning, "How they learn")]),
];

/// The menu entry a page belongs to.
pub(crate) fn head_of(t: Tab) -> Tab {
    GROUPS.iter().find(|(_, subs)| subs.iter().any(|(x, _)| *x == t)).map(|(h, _)| *h).unwrap_or(t)
}

pub(crate) fn nav_item(t: Tab) -> Option<&'static NavItem> {
    let t = head_of(t);
    NAV.iter().flat_map(|(_, items)| items.iter()).find(|n| n.tab == t)
}

/// Title, what the page is for (one or two plain sentences), and the kind of trades it gives.
pub(crate) fn page_info(t: Tab) -> (&'static str, &'static str, Horizon) {
    match t {
        Tab::Dashboard => (
            "Scanner",
            "Live list of stocks that match your scan, refreshed every 30 seconds, plus your own stocks. Each row has a call (Strong Buy … Strong Sell), the side it can trade, and the entry, stop and target of its daily-chart plan.",
            Horizon::Swing,
        ),
        Tab::News => ("News", "Market headlines, or the news for one stock or all your stocks, tagged by catalyst (earnings, analyst, deal…) and tone. Add any RSS feed on the left.", Horizon::None),
        Tab::Targets => (
            "Today: intraday targets",
            "Same-day BUY and SHORT setups for stocks with a reason to move today (earnings, analyst calls, deals, big pre-market moves). Enter after the opening range, be flat before the close.",
            Horizon::Intraday,
        ),
        Tab::Movers => (
            "Today: movers & mood",
            "Stocks likely to move today and why: the catalyst, the pre-market move, volume, and the mood of the news and analysts. Background for the day, not trade signals.",
            Horizon::None,
        ),
        Tab::Flow => (
            "Order flow",
            "Footprint candles, volume profile and VWAP show where big traders are buying and selling. Fixed order-flow rules turn that into an entry, a stop and two targets, intraday or interday.",
            Horizon::Intraday,
        ),
        Tab::Quant => (
            "Quant Lab",
            "Six research agents test proven intraday strategies on the last 60 days of 5-minute bars for each of your stocks, and turn what worked into today's entry, stop, target and exit time.",
            Horizon::Intraday,
        ),
        Tab::Agent => (
            "Stock research",
            "Pick a market and a stock: see its signal, trade plan, indicators, news and analysts, then ask the AI anything about it. Press Watch to let the agent keep checking it.",
            Horizon::Swing,
        ),
        Tab::Analyze => (
            "Stock research: full chart analysis",
            "Candles with EMAs, Bollinger Bands, breakout and breakdown levels, support and resistance, the trade plan, analysts, news and the AI's read. 1D gives a swing plan; 1H, 15m and 5m give intraday plans.",
            Horizon::Both,
        ),
        Tab::Ideas => ("Analyst ideas", "Top-rated, trending and high Smart Score stocks from TipRanks analysts, with their price targets. Research ideas, not trade signals. Needs a TipRanks API key.", Horizon::None),
        Tab::Alerts => (
            "Alerts",
            "Every LONG and SHORT idea from the app in one feed: where to get in, the stop and target, how long to hold, and why. Each one also pops up as a notification.",
            Horizon::Both,
        ),
        Tab::Trade => ("Orders & positions", "Connect your broker (Interactive Brokers, moomoo, Tiger, Saxo or Alpaca directly; CommSec, nabtrade, CMC, Robinhood and others with a prepared order), see positions and open orders, and place orders. Nothing is sent until you review and confirm it.", Horizon::None),
        Tab::Review => (
            "Position review",
            "Every open position checked against the daily chart, tvscan's strategies, the news and analysts: hold, take profit, tighten the stop or exit, with the reasons and a suggested stop and target. Advice only: nothing is sent to the broker from this page.",
            Horizon::Swing,
        ),
        Tab::DayTrade => (
            "Day Trader",
            "Fast intraday trading of today's US movers, long and short: it reads each mover's 5-minute chart and news, takes a tested setup as an IBKR bracket (stop and target at the broker), and keeps hard daily limits. Run by the tvscan web service; start and stop it in the web app.",
            Horizon::Both,
        ),
        Tab::Algo => (
            "Algo trading",
            "Backtest strategies on your stocks, then let the auto-trader run them in a simulated, paper or live account. It checks every 30 seconds and trades only after you press Start.",
            Horizon::Both,
        ),
        Tab::Pool => (
            "Agent pool",
            "Six research agents scan, vote and size trade ideas; a risk manager can veto. Proposals are swing trades graded 10 trading days later. Nothing is ordered unless you review it.",
            Horizon::Swing,
        ),
        Tab::Learning => ("Agent pool: how they learn", "Is the pool getting better at picking stocks? Hit rate, average result and each agent's trust over time, plus the machine-learning model's scores and lessons.", Horizon::None),
        Tab::Agents => (
            "Agents desk",
            "What the agents see and decide: the market regime and session clock, stocks in play, today's catalyst tags, the agents' verdicts on entries, the risk state, research proposals, daily reports and AI spend. Read-only: nothing here places or cancels an order.",
            Horizon::None,
        ),
        Tab::License => ("Licence", "tvscan is proprietary software of Rekognition Pty Ltd. Each computer needs a licence: the first 4 months are free, then ask Rekognition for a licence key or an extension.", Horizon::None),
        Tab::Settings => ("Settings", "AI provider and keys, TipRanks, scan schedules, the scanner and browser, and recent errors. Your keys are kept in the system keychain.", Horizon::None),
    }
}

fn hm(min: u32) -> String {
    format!("{}:{:02}", min / 60, min % 60)
}

fn until(now: i64, t: i64) -> String {
    let m = ((t - now).max(0) + 59) / 60;
    if m >= 24 * 60 {
        format!("{}d {}h", m / 1440, (m % 1440) / 60)
    } else if m >= 60 {
        format!("{}h {:02}m", m / 60, m % 60)
    } else {
        format!("{m}m")
    }
}

const YELLOW: Color32 = Color32::from_rgb(234, 179, 8);

/// Colour of a session state: green = regular session open, yellow = pre/post open, red = closed.
fn state_col(name: Option<&str>) -> Color32 {
    match name {
        Some("Regular") => GREEN,
        Some(_) => YELLOW,
        None => RED,
    }
}

/// A solid badge with high-contrast text.
fn badge(ui: &mut egui::Ui, text: &str, fill: Color32) -> egui::Response {
    let txt = if fill == YELLOW { Color32::from_rgb(30, 24, 0) } else { Color32::WHITE };
    egui::Frame::new()
        .fill(fill)
        .corner_radius(5)
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| ui.label(RichText::new(text).color(txt).strong().size(12.5)))
        .response
        .interact(egui::Sense::hover())
}

/// One market in the top bar: a solid status badge (green OPEN, yellow PRE-MARKET / AFTER HOURS,
/// red CLOSED), the day's three sessions each with its own green / yellow / red dot, and when the
/// next change comes. Times are live from the exchange feed when available.
fn market_block(ui: &mut egui::Ui, st: &Status, now: i64, fetched: Option<i64>) {
    let mk = st.market;
    let (name, full) = match mk {
        Market::Us => ("NASDAQ / NYSE", "US stocks (NASDAQ and NYSE). Times are New York time (ET)."),
        Market::Asx => ("ASX", "Australian stocks (ASX). Times are Sydney time."),
    };
    let local = mk.at(now);
    let cur = st.current.map(|i| st.sessions[i]);
    let col = state_col(cur.map(|s| s.name));
    let status = match cur {
        Some(s) if s.name == "Regular" => "OPEN".to_string(),
        Some(s) => s.name.to_uppercase(),
        None => "CLOSED".to_string(),
    };
    let source = if st.live {
        format!("Session times: live from the exchange feed (Yahoo Finance), checked {} ago.", fetched.map(|f| until(f, now)).unwrap_or_else(|| "–".into()))
    } else {
        "Session times: built-in exchange timetable (live feed not reached yet or market not trading today).".to_string()
    };
    let dark = ui.visuals().dark_mode;
    egui::Frame::new()
        .fill(if dark { Color32::from_rgb(22, 28, 41) } else { Color32::WHITE })
        .stroke(egui::Stroke::new(1.5_f32, col.gamma_multiply(0.8)))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new(name).strong().size(14.0)).on_hover_text(format!("{full}\n{source}"));
                ui.label(RichText::new(format!("{} {}", local.format("%H:%M"), mk.tz_label())).small().color(ui.visuals().weak_text_color()))
                    .on_hover_text(local.format("%A %-d %B, %H:%M").to_string());
                badge(ui, &status, col).on_hover_text(match (cur, st.closed_reason) {
                    (Some(s), _) => format!("{} session is open now. {}\n{source}", s.name, s.about),
                    (None, Some(r)) => format!("Closed all day: {r}.\n{source}"),
                    (None, None) => format!("No session is running right now.\n{source}"),
                });
                if let Some(r) = st.closed_reason {
                    ui.label(RichText::new(r).color(RED).small());
                } else {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    for (i, s) in st.sessions.iter().enumerate() {
                        let open = st.current == Some(i);
                        let short = match s.name {
                            "Pre-market" => "Pre",
                            "After hours" => "Post",
                            n => n,
                        };
                        let your = |m: u32| -> String {
                            local
                                .date_naive()
                                .and_hms_opt(m / 60 % 24, m % 60, 0)
                                .and_then(|n| mk.tz().from_local_datetime(&n).earliest())
                                .map(|x| x.with_timezone(&chrono::Local).format("%H:%M").to_string())
                                .unwrap_or_default()
                        };
                        session_pill(ui, short, if open { state_col(Some(s.name)) } else { RED }, open).on_hover_text(format!(
                            "{}: {}\n{}–{} {}  ({}–{} your time)\n{}",
                            s.name,
                            if open { "OPEN now" } else { "closed now" },
                            hm(s.start),
                            hm(s.end),
                            mk.tz_label(),
                            your(s.start),
                            your(s.end),
                            s.about
                        ));
                    }
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if let Some(n) = &st.note {
                        chip(ui, n, YELLOW);
                    }
                }
                if let Some((what, t)) = &st.next {
                    let when = mk.at(*t);
                    let at = if when.date_naive() == local.date_naive() { when.format("%H:%M").to_string() } else { when.format("%a %H:%M").to_string() };
                    let what_short = what.replace("Regular opens", "Opens").replace("Regular ends", "Closes");
                    ui.label(RichText::new(format!("{what_short} in {}", until(now, *t))).small().color(ui.visuals().text_color()))
                        .on_hover_text(format!("{what} at {at} {} ({} your time)", mk.tz_label(), when.with_timezone(&chrono::Local).format("%a %H:%M")));
                }
            });
        });
}

/// One session: a coloured dot (green open, yellow pre/post open, red closed) and its name.
fn session_pill(ui: &mut egui::Ui, text: &str, col: Color32, open: bool) -> egui::Response {
    let fill = if open { Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 45) } else { Color32::TRANSPARENT };
    let stroke = egui::Stroke::new(1.0_f32, if open { col } else { ui.visuals().widgets.noninteractive.bg_stroke.color });
    egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(5)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 4.0, col);
            let t = if open { RichText::new(text).strong().size(12.0) } else { RichText::new(text).size(12.0).color(ui.visuals().weak_text_color()) };
            ui.label(t);
        })
        .response
        .interact(egui::Sense::hover())
}

impl App {
    /// Left menu. Folds to icons when the window is narrow or the user folds it.
    pub(crate) fn ui_sidebar(&mut self, ctx: &egui::Context) {
        let narrow = ctx.screen_rect().width() < 1180.0;
        let compact = self.nav_compact.unwrap_or(narrow);
        let width = if compact { 62.0 } else { 214.0 };
        let dark = ctx.style().visuals.dark_mode;
        // Rekognition navy, as in the logo's shield.
        let fill = if dark { Color32::from_rgb(11, 18, 42) } else { license_ui::BRAND_NAVY };
        egui::SidePanel::left("nav")
            .resizable(false)
            .exact_width(width)
            .frame(egui::Frame::new().fill(fill).inner_margin(egui::Margin { left: 12, right: 8, top: 10, bottom: 10 }))
            .show(ctx, |ui| {
                // Sidebar text is light on navy in both themes.
                ui.visuals_mut().override_text_color = Some(Color32::from_rgb(226, 233, 250));
                ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::from_rgb(36, 54, 108);
                ui.visuals_mut().widgets.hovered.weak_bg_fill = Color32::from_rgb(48, 70, 136);
                let tex = self.shield(ctx);
                ui.horizontal(|ui| {
                    if !compact {
                        ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(34.0, 34.0)));
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.label(RichText::new("tvscan").strong().size(19.0).color(Color32::WHITE));
                            ui.label(RichText::new("by REKOGNITION").size(10.5).strong().color(license_ui::BRAND_SKY).extra_letter_spacing(0.6));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("«").on_hover_text("Fold the menu to icons").clicked() {
                                self.nav_compact = Some(true);
                            }
                        });
                    } else {
                        ui.vertical_centered(|ui| {
                            ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(30.0, 30.0)));
                            if ui.small_button("»").on_hover_text("Show the menu names").clicked() {
                                self.nav_compact = Some(false);
                            }
                        });
                    }
                });
                if !compact {
                    ui.add_space(4.0);
                    license_ui::brand_rule(ui, ui.available_width() - 4.0, 2.0);
                }
                ui.add_space(8.0);
                let unseen = lock(&self.s).alerts.unseen();
                let armed = self.cfg().algo.armed;
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    for (group, items) in NAV {
                        ui.add_space(10.0);
                        if compact {
                            ui.separator();
                        } else {
                            ui.label(RichText::new(*group).size(11.5).strong().color(Color32::from_rgb(128, 156, 214)).extra_letter_spacing(0.8));
                            ui.add_space(2.0);
                        }
                        for it in items.iter() {
                            let on = head_of(self.tab) == it.tab;
                            let badge = if it.tab == Tab::Alerts && unseen > 0 {
                                Some((unseen.to_string(), RED))
                            } else if it.tab == Tab::Algo && armed {
                                Some(("ON".to_string(), GREEN))
                            } else {
                                None
                            };
                            if self.nav_button(ui, it.icon, it.name, on, compact, badge).on_hover_text(format!("{}\n{}", it.name, it.hint)).clicked() && !on {
                                self.tab = it.tab;
                            }
                        }
                    }
                    ui.add_space(14.0);
                    ui.separator();
                    let on = self.tab == Tab::Settings;
                    if self.nav_button(ui, "🔧", "Settings", on, compact, None).on_hover_text("AI provider and keys, TipRanks, schedules, scanner and browser").clicked() {
                        self.tab = Tab::Settings;
                    }
                    let lic = lock(&self.s).license.clone();
                    let lbadge = match &lic {
                        Some(tvscan::license::Status::Locked { .. }) => Some(("!".to_string(), RED)),
                        Some(tvscan::license::Status::Trial { days_left, .. }) => Some((format!("{days_left}d"), if *days_left <= 14 { AMBER } else { license_ui::BRAND_BLUE })),
                        _ => None,
                    };
                    let on = self.tab == Tab::License;
                    if self.nav_button(ui, "🔑", "Licence", on, compact, lbadge).on_hover_text(lic.map(|l| l.short()).unwrap_or_default()).clicked() {
                        self.tab = Tab::License;
                    }
                });
            });
    }

    fn nav_button(&self, ui: &mut egui::Ui, icon: &str, name: &str, on: bool, compact: bool, badge: Option<(String, Color32)>) -> egui::Response {
        let h = 34.0;
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::click());
        let dark = ui.visuals().dark_mode;
        let p = ui.painter();
        let _ = dark;
        if on {
            p.rect_filled(rect, 7.0, Color32::from_rgb(44, 78, 168));
            p.rect_filled(egui::Rect::from_min_size(rect.min + egui::vec2(0.0, 7.0), egui::vec2(3.0, h - 14.0)), 2.0, license_ui::BRAND_SKY);
        } else if resp.hovered() {
            p.rect_filled(rect, 7.0, Color32::from_rgb(38, 56, 112));
        }
        let text_col = if on { Color32::WHITE } else { Color32::from_rgb(206, 216, 240) };
        if compact {
            p.text(rect.center(), egui::Align2::CENTER_CENTER, icon, egui::FontId::proportional(17.0), text_col);
        } else {
            p.text(rect.left_center() + egui::vec2(12.0, 0.0), egui::Align2::LEFT_CENTER, icon, egui::FontId::proportional(16.0), text_col);
            p.text(rect.left_center() + egui::vec2(40.0, 0.0), egui::Align2::LEFT_CENTER, name, egui::FontId::proportional(15.0), text_col);
        }
        if let Some((d, c)) = badge {
            let pos = if compact { egui::pos2(rect.right() - 9.0, rect.top() + 9.0) } else { egui::pos2(rect.right() - 18.0, rect.center().y) };
            let w = (d.len() as f32 * 6.5 + 10.0).max(18.0);
            p.rect_filled(egui::Rect::from_center_size(pos, egui::vec2(w, 17.0)), 8.5, c);
            p.text(pos, egui::Align2::CENTER_CENTER, d, egui::FontId::proportional(10.5), Color32::WHITE);
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp
    }

    /// Top bar: both markets' sessions on the left (wrapping on small windows), Ask AI and the theme on the right.
    pub(crate) fn ui_topbar(&mut self, ctx: &egui::Context) {
        let now = chrono::Utc::now().timestamp();
        egui::TopBottomPanel::top("topbar").frame(egui::Frame::side_top_panel(&ctx.style()).inner_margin(egui::Margin::symmetric(12, 6))).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let right = 150.0;
                let w = (ui.available_width() - right).max(200.0);
                // Side by side when both fit (widths measured last frame), else one per row.
                let id = egui::Id::new("mk_block_w");
                let prev: [f32; 2] = ui.ctx().data(|d| d.get_temp(id)).unwrap_or([520.0, 520.0]);
                let stack = prev[0] + prev[1] + 12.0 > w;
                let live = lock(&self.s).live_hours.clone();
                let mut widths = prev;
                let layout = if stack { egui::Layout::top_down(egui::Align::Min) } else { egui::Layout::left_to_right(egui::Align::Center) };
                ui.allocate_ui_with_layout(egui::vec2(w, 0.0), layout, |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(12.0, 4.0);
                    for (k, mk) in [Market::Us, Market::Asx].into_iter().enumerate() {
                        let l = live.get(&mk);
                        let r = ui.scope(|ui| market_block(ui, &mk.status_with(now, l), now, l.map(|h| h.fetched))).response.rect;
                        widths[k] = r.width();
                    }
                });
                if widths != prev {
                    ui.ctx().data_mut(|d| d.insert_temp(id, widths));
                    ui.ctx().request_repaint();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let light = self.edit.general.theme == "light";
                    if ui.button(if light { "🌙" } else { "☀" }).on_hover_text(if light { "Switch to the dark theme" } else { "Switch to the light theme" }).clicked() {
                        let t = if light { "dark" } else { "light" };
                        self.edit.general.theme = t.into();
                        self.cfg.lock().unwrap().general.theme = t.into();
                        apply_theme(ctx, t);
                        let _ = self.cfg().save_user();
                    }
                    let on = self.assist.open;
                    let t = if on { RichText::new("Ask AI").strong().color(Color32::WHITE) } else { RichText::new("Ask AI").strong().color(AMBER) };
                    if ui.selectable_label(on, t).on_hover_text("Ask the AI about this page and your setup").clicked() {
                        self.assist.open = !on;
                    }
                    let g = lock(&self.s);
                    let b = &g.busy;
                    if b.scan || b.movers || b.research || b.ai || b.news || b.brief || b.ibkr || b.quant {
                        ui.spinner().on_hover_text("Loading data…");
                    }
                });
            });
        });
    }

    /// Page title, what it is for, its trade horizon, and its sub-views.
    pub(crate) fn ui_page_header(&mut self, ui: &mut egui::Ui) {
        let (title, about, horizon) = page_info(self.tab);
        let head = head_of(self.tab);
        let title = match GROUPS.iter().find(|(h, _)| *h == head) {
            // Sub-view pages: the menu name as the title, the view as a tab below.
            Some(_) => nav_item(self.tab).map(|n| n.name).unwrap_or(title),
            None => title,
        };
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(title).strong().size(22.0));
            if let Some((b, c, tip)) = horizon.badge() {
                ui.add_space(4.0);
                chip(ui, b, c).on_hover_text(tip);
            }
        });
        ui.label(RichText::new(about).color(ui.visuals().weak_text_color()).size(14.0));
        if let Some((_, subs)) = GROUPS.iter().find(|(h, _)| *h == head) {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                for (t, label) in subs.iter() {
                    let on = self.tab == *t;
                    if segment(ui, label, on).clicked() {
                        self.tab = *t;
                    }
                }
            });
        }
        ui.add_space(6.0);
        license_ui::brand_rule(ui, ui.available_width(), 2.0);
        ui.add_space(6.0);
    }
}

/// A tab-like segment button: underlined when selected.
fn segment(ui: &mut egui::Ui, text: &str, on: bool) -> egui::Response {
    let font = egui::FontId::proportional(15.0);
    let col = if on { BLUE } else { ui.visuals().text_color() };
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, col);
    let size = galley.size() + egui::vec2(20.0, 12.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let p = ui.painter();
    if resp.hovered() && !on {
        p.rect_filled(rect, 6.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    p.galley(rect.center() - galley.size() / 2.0, galley, col);
    if on {
        p.rect_filled(egui::Rect::from_min_max(egui::pos2(rect.left() + 6.0, rect.bottom() - 3.0), egui::pos2(rect.right() - 6.0, rect.bottom())), 1.5, BLUE);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}
