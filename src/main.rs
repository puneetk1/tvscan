use tvscan::{ai, bars, browser, config, display, ml, movers, news, pool, research, scanner, signals, skills};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use colored::Colorize;
use config::{Config, Profile};
use scanner::{Row, Scanner};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "tvscan", version, about = "TradingView chart reader + S&P 500 / NASDAQ-100 scanner with AI analysis and Claude skills")]
struct Cli {
    /// Path to a config file (default: ./tvscan.toml, then ~/.config/tvscan/config.toml)
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a starter config file you can edit
    Init {
        /// Write to ~/.config/tvscan/config.toml instead of ./tvscan.toml
        #[arg(long)]
        global: bool,
        /// Overwrite an existing file
        #[arg(long)]
        force: bool,
    },
    /// Run a scan once and print the results
    Scan {
        #[command(flatten)]
        o: Overrides,
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
        /// Save results to a .csv or .json file
        #[arg(long)]
        export: Option<PathBuf>,
    },
    /// Live dashboard: chart + scan + news + level alerts, refreshed continuously
    Watch {
        #[command(flatten)]
        o: Overrides,
        /// Refresh interval in seconds (overrides config)
        #[arg(short, long)]
        interval: Option<u64>,
        /// Don't read the TradingView chart
        #[arg(long)]
        no_chart: bool,
        /// Don't show market news
        #[arg(long)]
        no_news: bool,
        /// Load the #1 result into the TradingView chart on every refresh
        #[arg(long)]
        follow: bool,
        /// Append each refresh's results to a .csv or .json file
        #[arg(long)]
        export: Option<PathBuf>,
    },
    /// Read the TradingView chart open in your browser (opens it if needed)
    Chart {
        /// Switch the chart to this symbol (e.g. NVDA or NASDAQ:NVDA)
        #[arg(long)]
        set: Option<String>,
        /// Keep reading the chart every N seconds
        #[arg(long)]
        watch: Option<u64>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Show market headlines, or headlines for one symbol
    News {
        /// Symbol, e.g. AAPL or NASDAQ:AAPL
        symbol: Option<String>,
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: usize,
        /// Show article links
        #[arg(long)]
        links: bool,
    },
    /// List scan profiles from the config
    Profiles,
    /// List Claude skills installed on this computer
    Skills {
        /// Only skills whose name/description contains this text
        filter: Option<String>,
    },
    /// Breakout signal for one stock: indicators, levels, BUY/SELL/WATCH/AVOID
    Signal {
        /// Symbol, or "chart" for whatever the TradingView chart shows
        #[arg(default_value = "chart")]
        symbol: String,
        /// Timeframe: 1D, 1H, 15m, 5m
        #[arg(short, long, default_value = "1D")]
        tf: String,
        /// Print a Pine Script you can paste into TradingView
        #[arg(long)]
        pine: bool,
        #[arg(long)]
        json: bool,
    },
    /// Stocks that can move today: earnings, deals, news, unusual activity, investor mood
    Movers {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Also ask Claude for a morning brief
        #[arg(long)]
        ai: bool,
        #[arg(long)]
        json: bool,
    },
    /// Day Trader: backtest its setups on 60 days of 5-minute bars (the live gate)
    DaytradeBacktest {
        /// Symbols to test (default: the built-in basket of liquid, volatile names)
        symbols: Vec<String>,
        /// Try other settings: target in R, time stop (minutes), smallest stop in 5-minute ATRs
        #[arg(long)]
        target_r: Option<f64>,
        #[arg(long)]
        time_stop: Option<i64>,
        #[arg(long)]
        min_stop_atr: Option<f64>,
        /// After hours only, on the S&P 500 and Nasdaq 100 (earnings reactions are rare)
        #[arg(long)]
        ah_only: bool,
    },
    /// Today's targets: intraday BUY / SHORT / WATCH signals from news, earnings, analysts,
    /// regulators and debt news, spread across sectors
    Targets {
        /// Add the picks to My stocks (replacing the previous automatic picks; yours stay)
        #[arg(long)]
        apply: bool,
        /// pre (before the open) or post (after the close); default: by the time in New York
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// AI analysis of a stock with Claude, OpenAI, Gemini or a local model (signal + news + analysts + web search + a skill)
    Analyze {
        /// Symbol to analyse, or "chart" for whatever the TradingView chart shows
        #[arg(default_value = "chart")]
        symbol: String,
        /// Skill name (default from config), e.g. trader-news, tradingview-breakout-alerts
        #[arg(short, long)]
        skill: Option<String>,
        /// Extra instructions added to the prompt
        #[arg(short, long)]
        ask: Option<String>,
        /// Show the command and prompt without running Claude
        #[arg(long)]
        dry_run: bool,
    },
    /// Train the Quant agent's ML model (random forest, walk-forward validated)
    Train {
        /// How many liquid S&P 500 / NASDAQ-100 stocks to learn from (default from config)
        #[arg(short = 'n', long)]
        symbols: Option<usize>,
    },
    /// Show the saved model's out-of-sample results and backtest
    Backtest,
    /// Run the multi-agent pool: Scout, Technician, Quant, News Analyst, Risk Manager, Learner
    Pool {
        /// Keep running every [pool] interval_min minutes
        #[arg(long)]
        watch: bool,
        /// Also show candidates that were not proposed, with the reasons
        #[arg(short, long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Learner: grade past calls, re-weight agents, show the track record
    Learn {
        /// Also retrain the ML model now
        #[arg(long)]
        retrain: bool,
    },
    /// Manage "My stocks", the tickers you add yourself (scan them with `-p my_stocks`)
    Stocks {
        #[command(subcommand)]
        action: Option<StocksCmd>,
    },
    /// Quant Lab: six research agents test published intraday strategies on each stock and give today's entry, stop and exit
    Quant {
        /// Tickers (default: the Quant Lab selection, or My stocks)
        symbols: Vec<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
        /// Show the agents' memory: playbook, lessons, changelog
        #[arg(long)]
        memory: bool,
        /// With --memory: which market's playbook, "us" (default) or "asx"
        #[arg(long)]
        market: Option<String>,
    },
    /// Trade idea: should you go LONG or SHORT on a stock now? Entry, stop, target and the evidence
    Idea {
        /// Ticker or company name (e.g. NVDA, "ASX:BHP")
        symbol: String,
    },
    /// Algo strategies: list them, or backtest them on stocks over the last 1 or 2 years
    Algo {
        /// Stocks to test on (default: My stocks)
        symbols: Vec<String>,
        /// Strategy keys to test, comma separated (default: all)
        #[arg(long)]
        strategies: Option<String>,
        /// Test period in years (1 or 2)
        #[arg(long, default_value_t = 2)]
        years: u32,
        /// Capital for the equity figures
        #[arg(long, default_value_t = 10000.0)]
        capital: f64,
        /// Only list the strategies and what they do
        #[arg(long)]
        list: bool,
    },
    /// Order flow: estimated footprint, volume profile, VWAP, big-trader zones and entry/exit advice
    Flow {
        symbol: String,
        /// Daily footprint (interday) instead of minute candles (intraday)
        #[arg(long)]
        interday: bool,
        /// Intraday footprint candle size in minutes
        #[arg(long, default_value_t = 5)]
        minutes: i64,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Trade plan per stock: ENTER, UPCOMING, WAIT, STAY AWAY or EXIT, with entry/stop/target
    Plan {
        /// Tickers (default: My stocks)
        symbols: Vec<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Review open positions: P&L, chart, strategies, news, and hold / take profit / exit advice.
    /// Reads tvscan's algo positions (or the symbols given as SYM:QTY@COST). Never places orders.
    Review {
        /// Optional positions as SYM:QTY@COST (negative QTY for a short), e.g. AAPL:10@180
        positions: Vec<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Back up everything (settings, history, models, agent memory) into one encrypted file.
    /// The passphrase is asked for, or read from $TVSCAN_BACKUP_PASSPHRASE.
    Backup {
        /// Folder for the backup file (default: ~/tvscan-backups)
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// Also include the API keys and broker sign-ins stored in the Keychain (encrypted)
        #[arg(long)]
        with_keys: bool,
    },
    /// Rebuild the data folder from a backup file (the current folder is kept, renamed aside)
    Restore {
        file: std::path::PathBuf,
        /// Only check the file and passphrase, and show what is inside
        #[arg(long)]
        check: bool,
        /// Restore even though tvscan looks like it is running
        #[arg(long)]
        force: bool,
    },
    /// What the permanent history holds, and today's AI spend
    History,
    /// Overnight research proposals: `list`, `approve <id>`, `reject <id>`, `enable <strategy>`
    /// (re-enable one the kill rule blocked), `blocked`. Approving only marks the proposal and
    /// prints the config change for you to make; nothing changes your settings.
    Proposals {
        /// list | approve | reject | enable | blocked
        #[arg(default_value = "list")]
        action: String,
        /// The proposal id (approve, reject) or strategy (enable, e.g. daytrader:orb)
        arg: Option<String>,
    },
    /// KILL SWITCH: close everything the Algo and the Day Trader opened and stop both until
    /// `tvscan rearm`. Saved to disk, so it holds across restarts.
    Kill {
        /// Why (kept with the switch and shown in the app)
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// Lift the kill switch. The engines stay stopped until you start them again.
    Rearm,
}

#[derive(Subcommand)]
enum StocksCmd {
    /// List My stocks
    List,
    /// Add tickers, e.g. `tvscan stocks add AAPL MSFT NVDA`
    Add { symbols: Vec<String> },
    /// Remove tickers
    Remove { symbols: Vec<String> },
    /// Remove all
    Clear,
}

/// Quick command-line tweaks on top of a profile.
#[derive(Args, Clone, Default)]
struct Overrides {
    /// Profile name from the config
    #[arg(short, long)]
    profile: Option<String>,
    /// Comma list: sp500,ndx100,dow30,all
    #[arg(long, value_delimiter = ',')]
    universe: Option<Vec<String>>,
    /// Comma list of tickers to scan instead of an index
    #[arg(long, value_delimiter = ',')]
    symbols: Option<Vec<String>>,
    #[arg(long)]
    min_price: Option<f64>,
    #[arg(long)]
    max_price: Option<f64>,
    #[arg(long)]
    min_volume: Option<f64>,
    #[arg(long)]
    min_rel_volume: Option<f64>,
    /// Minimum % change today (negative allowed)
    #[arg(long, allow_hyphen_values = true)]
    min_change: Option<f64>,
    #[arg(long, allow_hyphen_values = true)]
    max_change: Option<f64>,
    #[arg(long)]
    min_gap: Option<f64>,
    #[arg(long)]
    min_rsi: Option<f64>,
    #[arg(long)]
    max_rsi: Option<f64>,
    /// Minimum market cap in billions
    #[arg(long)]
    min_mcap: Option<f64>,
    /// Earnings within N days
    #[arg(long)]
    earnings_days: Option<u32>,
    /// Within N% of the 52-week high
    #[arg(long)]
    near_high: Option<f64>,
    /// Sort: volume|change|abs_change|rel_volume|gap|market_cap|rsi|price|earnings|rating
    #[arg(long)]
    sort: Option<String>,
    /// Sort ascending
    #[arg(long)]
    asc: bool,
    #[arg(short = 'l', long)]
    limit: Option<usize>,
}

impl Overrides {
    fn apply(&self, cfg: &Config) -> Result<(String, Profile)> {
        let (name, mut p) = cfg.profile(self.profile.as_deref())?;
        if let Some(u) = &self.universe {
            p.universe = u.clone();
        }
        if let Some(s) = &self.symbols {
            p.symbols = s.clone();
            p.universe = vec!["custom".into()];
        }
        macro_rules! set {
            ($($f:ident => $t:ident),*) => { $( if self.$f.is_some() { p.$t = self.$f; } )* };
        }
        set!(min_price => min_price, max_price => max_price, min_volume => min_volume,
             min_rel_volume => min_rel_volume, min_change => min_change_pct, max_change => max_change_pct,
             min_gap => min_gap_pct, min_rsi => min_rsi, max_rsi => max_rsi, min_mcap => min_market_cap_b,
             near_high => within_pct_of_52w_high, limit => limit);
        if self.earnings_days.is_some() {
            p.earnings_within_days = self.earnings_days;
        }
        if let Some(s) = &self.sort {
            p.sort_by = Some(s.clone());
        }
        if self.asc {
            p.sort_desc = Some(false);
        }
        Ok((name, p))
    }
}

#[tokio::main]
async fn main() {
    // The kill switch works without a licence: stopping must never be blocked.
    let safety = std::env::args().nth(1).is_some_and(|a| a == "kill" || a == "rearm");
    let lic = tvscan::license::status();
    if !safety && !lic.usable() {
        let why = match &lic {
            tvscan::license::Status::Locked { reason, .. } => reason.clone(),
            _ => String::new(),
        };
        eprintln!("{} {why}", "licence needed:".red().bold());
        eprintln!("tvscan is proprietary software of Rekognition Pty Ltd. Open the tvscan app, go to Licence, and request a licence key.");
        eprintln!("Machine code: {}", tvscan::license::machine_code());
        std::process::exit(2);
    }
    if let Err(e) = run().await {
        eprintln!("{} {e:#}", "error:".red().bold());
        std::process::exit(1);
    }
}

/// `tvscan kill`: the global kill switch (see `risk.rs`).
fn kill_cmd(reason: &str) -> Result<()> {
    let k = tvscan::risk::kill("the command line", reason)?;
    // Disarm the algo in the saved settings too, so lifting the switch never restarts it by itself.
    if let Some(p) = Config::user_path().filter(|p| p.exists()) {
        if let Ok((mut c, _)) = Config::load(Some(&p)) {
            if c.algo.armed {
                c.algo.armed = false;
                let _ = c.save_user();
            }
        }
    }
    println!("{} {}", "KILL SWITCH ON".red().bold(), k.describe());
    println!("The Algo closes everything it opened on its next pass (within 30 seconds while tvscan runs) and the Day Trader was told to flatten (it refuses new entries while the switch is on).");
    println!("No new trades from either until you run `tvscan rearm`. Check Orders & positions at IBKR.");
    Ok(())
}

/// `tvscan rearm`: lift the kill switch.
fn rearm_cmd() -> Result<()> {
    if tvscan::risk::rearm("the command line")? {
        println!("{} The engines stay stopped: start them again in the app when you are ready.", "Kill switch off.".green().bold());
    } else {
        println!("The kill switch was not on.");
    }
    Ok(())
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Cmd::Init { global, force } = &cli.cmd {
        return init(*global, *force);
    }
    // Before the config is read: a broken config must not stop the kill switch.
    match &cli.cmd {
        Cmd::Kill { reason } => return kill_cmd(reason),
        Cmd::Rearm => return rearm_cmd(),
        _ => {}
    }
    let (cfg, source) = Config::load(cli.config.as_deref())?;

    match cli.cmd {
        Cmd::Init { .. } => unreachable!(),
        Cmd::Profiles => {
            println!("{} {}\n", "config:".dimmed(), source);
            for (n, p) in &cfg.profiles {
                let mark = if *n == cfg.general.default_profile { "*" } else { " " };
                println!("{mark} {:<16} {}", n.bold(), p.description);
            }
        }
        Cmd::Scan { o, json, export } => {
            let (name, p) = o.apply(&cfg)?;
            let sc = Scanner::new()?;
            let t0 = Instant::now();
            let (matched, rows) = sc.scan(&p).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                println!(
                    "{} {}  {} matches, showing {}  ({} ms)",
                    "scan".bold(),
                    name.cyan(),
                    matched,
                    rows.len(),
                    t0.elapsed().as_millis()
                );
                println!("{}", display::rows_table(&rows, None));
            }
            if let Some(path) = export {
                export_rows(&path, &rows, false)?;
                eprintln!("saved {}", path.display());
            }
        }
        Cmd::Watch { o, interval, no_chart, no_news, follow, export } => {
            watch(&cfg, o, interval, no_chart, no_news, follow, export).await?;
        }
        Cmd::Chart { set, watch, json } => chart_cmd(&cfg, set, watch, json).await?,
        Cmd::News { symbol, limit, links } => {
            let sc = Scanner::new()?;
            let items = match &symbol {
                Some(s) => news::symbol(sc.http(), &resolve_ticker(&sc, s).await).await?,
                None => news::market(sc.http()).await?,
            };
            if items.is_empty() {
                println!("no headlines");
            }
            display::print_news(&items, limit, links);
        }
        Cmd::Skills { filter } => {
            let all = skills::discover(&cfg.claude);
            let f = filter.map(|s| s.to_lowercase());
            let mut n = 0;
            for s in all.iter().filter(|s| {
                f.as_ref().map(|f| s.name.to_lowercase().contains(f) || s.description.to_lowercase().contains(f)).unwrap_or(true)
            }) {
                n += 1;
                println!("{}  {}", s.name.bold().cyan(), display::truncate(&s.description, 110));
                println!("    {}", s.path.display().to_string().dimmed());
            }
            println!(
                "\n{n} skills. Claude CLI: {}",
                skills::claude_bin(&cfg.claude).map(|p| p.display().to_string()).unwrap_or_else(|| "NOT FOUND".red().to_string())
            );
        }
        Cmd::Analyze { symbol, skill, ask, dry_run } => analyze(&cfg, &symbol, skill, ask, dry_run).await?,
        Cmd::Signal { symbol, tf, pine, json } => signal_cmd(&cfg, &symbol, &tf, pine, json).await?,
        Cmd::Movers { limit, ai, json } => movers_cmd(&cfg, limit, ai, json).await?,
        Cmd::DaytradeBacktest { symbols, target_r, time_stop, min_stop_atr, ah_only } => {
            let mut dc = cfg.daytrade.clone();
            if let Some(v) = target_r { dc.target_r = v; }
            if let Some(v) = time_stop { dc.time_stop_min = v; }
            if let Some(v) = min_stop_atr { dc.min_stop_atr = v; }
            if ah_only {
                let sc = tvscan::scanner::Scanner::new()?;
                let syms = tvscan::daytrade::ah_universe(&sc).await?;
                println!("{} stocks", syms.len());
                let mut ext = vec![];
                for s in &syms {
                    if let Ok(b) = tvscan::bars::fetch_range_ext(sc.http(), s, "5m", "60d").await {
                        ext.push((s.clone(), b));
                    }
                }
                let (mut ev, mut cont, mut fade) = (0, 0, 0);
                for (_, x) in &ext {
                    for d in tvscan::daytrade::ah_days(x) {
                        let p: Vec<&tvscan::bars::Bar> = d.bars.iter().filter(|b| (970..985).contains(&tvscan::daytrade::ny_mins(b.t))).collect();
                        if p.len() < 3 { continue; }
                        let mv = p[0].o / d.reg_close - 1.0;
                        if mv.abs() < dc.ah_min_move_pct / 100.0 { continue; }
                        ev += 1;
                        let at = |m: u32| d.bars.iter().find(|b| tvscan::daytrade::ny_mins(b.t) >= m).map(|b| b.c);
                        if let (Some(a), Some(z)) = (at(16 * 60 + 25), at(18 * 60 + 30)) {
                            if (z - a) * mv.signum() > 0.0 { cont += 1 } else { fade += 1 }
                        }
                    }
                }
                println!("after-hours moves of {}%+: {ev}; from 16:25 to 18:30 they continued {cont} times, faded {fade}", dc.ah_min_move_pct);
                let b = tvscan::daytrade::backtest_ah(&ext, &dc);
                println!("{} with bars · {:<12} {} trades ({} long, {} short) win {:.0}% {:+.3}R/trade PF {:.2} total {:+.1}R maxDD {:.1}R {}", ext.len(), b.setup, b.trades, b.longs, b.shorts, if b.trades > 0 { 100.0 * b.wins as f64 / b.trades as f64 } else { 0.0 }, b.exp_r, b.profit_factor, b.total_r, b.max_dd_r, if b.passed { "PASS" } else { "off" });
            } else {
                daytrade_backtest_cmd(&dc, symbols).await?
            }
        }
        Cmd::Targets { apply, session, json } => targets_cmd(cfg, apply, session, json).await?,
        Cmd::Train { symbols } => train_cmd(&cfg, symbols).await?,
        Cmd::Backtest => match ml::Model::load() {
            Some(m) => print_report(&m.report),
            None => bail!("no model yet: run `tvscan train` first"),
        },
        Cmd::Pool { watch, all, json } => pool_cmd(&cfg, watch, all, json).await?,
        Cmd::Learn { retrain } => learn_cmd(&cfg, retrain).await?,
        Cmd::Stocks { action } => stocks_cmd(cfg, &source, action.unwrap_or(StocksCmd::List))?,
        Cmd::Flow { symbol, interday, minutes, json } => {
            let sc = Scanner::new()?;
            let mode = if interday { tvscan::orderflow::Mode::Interday } else { tvscan::orderflow::Mode::Intraday };
            let r = tvscan::orderflow::fetch(sc.http(), &symbol, mode, minutes).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", tvscan::orderflow::summary(&r));
                println!("Research only, not financial advice.");
            }
        }
        Cmd::Plan { symbols, json } => plan_cmd(&cfg, symbols, json).await?,
        Cmd::Review { positions, json } => review_cmd(positions, json).await?,
        Cmd::Quant { symbols, json, memory, market } => quant_cmd(&cfg, symbols, json, memory, market).await?,
        Cmd::Idea { symbol } => idea_cmd(&cfg, &symbol).await?,
        Cmd::Algo { symbols, strategies, years, capital, list } => algo_cmd(&cfg, symbols, strategies, years, capital, list).await?,
        Cmd::Backup { out, with_keys } => backup_cmd(out, with_keys)?,
        Cmd::Restore { file, check, force } => restore_cmd(&file, check, force)?,
        Cmd::History => history_cmd(&cfg)?,
        Cmd::Proposals { action, arg } => tvscan::agents::validation::cli(&action, arg.as_deref())?,
        Cmd::Kill { .. } | Cmd::Rearm => unreachable!(),
    }
    Ok(())
}

fn stocks_cmd(mut cfg: Config, source: &str, action: StocksCmd) -> Result<()> {
    let before = cfg.watchlist.clone();
    match action {
        StocksCmd::List => {}
        StocksCmd::Add { symbols } => {
            for t in tvscan::plan::parse_list(&symbols.join(" ")) {
                if !cfg.watchlist.iter().any(|w| tvscan::market::qsym(w) == tvscan::market::qsym(&t)) {
                    cfg.watchlist.push(t);
                }
            }
        }
        StocksCmd::Remove { symbols } => {
            let gone: Vec<String> = tvscan::plan::parse_list(&symbols.join(" ")).iter().map(|t| tvscan::market::qsym(t)).collect();
            cfg.watchlist.retain(|w| !gone.contains(&tvscan::market::qsym(w)));
        }
        StocksCmd::Clear => cfg.watchlist.clear(),
    }
    if cfg.watchlist != before {
        let path = if std::path::Path::new(source).is_file() { PathBuf::from(source) } else { Config::user_path().context("no home directory")? };
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&path, toml::to_string_pretty(&cfg)?)?;
        eprintln!("{} {}", "saved".dimmed(), path.display());
    }
    let list = cfg.my_stocks();
    if list.is_empty() {
        println!("My stocks is empty. Add some: tvscan stocks add AAPL MSFT NVDA");
    } else {
        println!("My stocks ({}): {}", list.len(), list.join(", "));
        println!("{}", "Scan them: tvscan scan -p my_stocks · plans: tvscan plan".dimmed());
    }
    Ok(())
}

async fn review_cmd(positions: Vec<String>, json: bool) -> Result<()> {
    use tvscan::review::{Holding, Verdict};
    let holdings: Vec<Holding> = if positions.is_empty() {
        tvscan::review::from_algo_state()
    } else {
        positions
            .iter()
            .map(|p| -> Result<Holding> {
                let (sym, rest) = p.split_once(':').context("use SYM:QTY@COST, e.g. AAPL:10@180")?;
                let (q, c) = rest.split_once('@').context("use SYM:QTY@COST, e.g. AAPL:10@180")?;
                Ok(Holding { symbol: sym.trim().to_uppercase(), qty: q.trim().parse().context("quantity")?, avg_cost: c.trim().parse().context("cost")?, ..Default::default() })
            })
            .collect::<Result<_>>()?
    };
    if holdings.is_empty() {
        bail!("no open positions in tvscan's algo record: pass some, e.g. tvscan review AAPL:10@180 TSLA:-5@250");
    }
    let http = reqwest::Client::builder().user_agent("Mozilla/5.0").timeout(std::time::Duration::from_secs(20)).build()?;
    let reviews = tvscan::review::run(&http, &holdings).await;
    if json {
        println!("{}", serde_json::to_string_pretty(&reviews)?);
        return Ok(());
    }
    for r in &reviews {
        let tag = format!("{:<13}", r.verdict_label);
        let tag = match r.verdict {
            Verdict::Hold => tag.green().bold(),
            Verdict::TakeProfit => tag.cyan().bold(),
            Verdict::Tighten => tag.yellow().bold(),
            Verdict::Exit => tag.red().bold(),
        };
        let pnl = format!("{:+.2} ({:+.1}%)", r.pnl, r.pnl_pct);
        println!("{} {:<6} {} {} @ {:.2} → {:.2}  P&L {}  confidence {}%", tag, r.symbol.bold(), r.side, r.qty, r.avg_cost, r.last, if r.pnl >= 0.0 { pnl.green() } else { pnl.red() }, r.confidence);
        println!("    {}", r.advice);
        for x in &r.reasons {
            println!("    • {x}");
        }
        for x in &r.risks {
            println!("    {} {x}", "!".yellow());
        }
        if let Some(s) = r.stop {
            println!("    stop {s:.2} ({}){}", r.stop_why, r.target.map(|t| format!(" · target {t:.2} ({})", r.target_why)).unwrap_or_default());
        }
        for h in r.headlines.iter().take(3) {
            println!("    {} {} ({}h ago)", "›".dimmed(), h.title, h.age_min / 60);
        }
        if let Some(e) = &r.error {
            println!("    {} {e}", "partial:".yellow());
        }
        println!();
    }
    println!("{}", "Advice only: tvscan has not placed, changed or cancelled any order.".dimmed());
    Ok(())
}

async fn plan_cmd(cfg: &Config, symbols: Vec<String>, json: bool) -> Result<()> {
    use tvscan::plan::Stance;
    let list = if symbols.is_empty() { cfg.my_stocks() } else { tvscan::plan::parse_list(&symbols.join(" ")) };
    if list.is_empty() {
        bail!("no symbols: pass some (tvscan plan AAPL MSFT) or add My stocks (tvscan stocks add AAPL)");
    }
    let sc = Scanner::new()?;
    let quotes = sc.quotes(&list).await.unwrap_or_default();
    let earnings: HashMap<String, i64> = quotes.iter().filter_map(|r| r.earnings_ts.map(|e| (tvscan::market::qsym(&r.ticker), e))).collect();
    let tickers: Vec<String> = list
        .iter()
        .map(|t| quotes.iter().find(|r| tvscan::market::qsym(&r.ticker) == tvscan::market::qsym(t)).map(|r| r.ticker.clone()).unwrap_or_else(|| t.clone()))
        .collect();
    let (plans, errors) = tvscan::plan::for_tickers(&sc, &tickers, &earnings).await;
    if json {
        println!("{}", serde_json::to_string_pretty(&plans)?);
        return Ok(());
    }
    for p in &plans {
        let tag = format!("{:<9}", p.stance.label());
        let tag = match p.stance {
            Stance::Enter => tag.green().bold(),
            Stance::Upcoming => tag.cyan().bold(),
            Stance::Exit => tag.red().bold(),
            Stance::StayAway => tag.yellow().bold(),
            Stance::Wait => tag.dimmed(),
        };
        println!("{tag} {:<7} {:>9.2}  {}", p.symbol.bold(), p.close, p.headline);
        let mut levels = vec![];
        if let (Some(e), Some(s), Some(t)) = (p.entry, p.stop, p.target) {
            levels.push(format!("entry {e:.2} · stop {s:.2} · target {t:.2}"));
        }
        if let Some(d) = p.to_trigger_pct {
            if p.stance != Stance::Enter {
                levels.push(if p.stance == Stance::StayAway { format!("needs {:+.1}% to reclaim", d) } else { format!("trigger {:+.1}% away", d) });
            }
        }
        levels.push(format!("holders exit below {:.2}", p.exit_below));
        if let Some(d) = p.earnings_days {
            levels.push(format!("earnings in {d:.0}d"));
        }
        println!("{:>18} {}", "", levels.join(" · ").dimmed());
    }
    for (t, e) in errors {
        eprintln!("{} {t}: {e}", "skipped".yellow());
    }
    eprintln!("{}", "Plans use daily bars and the rule-based signal engine. Not investment advice; you place every trade.".dimmed());
    Ok(())
}

fn init(global: bool, force: bool) -> Result<()> {
    let path = if global { Config::user_path().context("no home dir")? } else { PathBuf::from("tvscan.toml") };
    if path.exists() && !force {
        bail!("{} already exists (use --force to overwrite)", path.display());
    }
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    std::fs::write(&path, config::EXAMPLE_CONFIG)?;
    println!("wrote {} — edit it to customise profiles, levels and Claude settings", path.display());
    Ok(())
}

/// Bare "AAPL" -> "NASDAQ:AAPL" using the scanner; falls back to input.
async fn resolve_ticker(sc: &Scanner, s: &str) -> String {
    match sc.resolve(s).await {
        Ok(h) => h.ticker,
        Err(_) => s.to_uppercase(),
    }
}

async fn read_chart_blocking(cfg: &Config) -> Option<browser::ChartInfo> {
    let bc = cfg.browser.clone();
    tokio::task::spawn_blocking(move || browser::find_chart_tab().map(|t| browser::read_chart(&bc, t)))
        .await
        .ok()
        .flatten()
}

async fn chart_cmd(cfg: &Config, set: Option<String>, every: Option<u64>, json: bool) -> Result<()> {
    let sc = Scanner::new()?;
    let tab = browser::ensure_chart(&cfg.browser).await?;
    if let Some(sym) = set {
        let t = resolve_ticker(&sc, &sym).await;
        browser::set_symbol(&cfg.browser, &tab, &t)?;
        println!("chart -> {t}");
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    let mut last = String::new();
    loop {
        let Some(info) = read_chart_blocking(cfg).await else {
            println!("chart tab closed");
            return Ok(());
        };
        let key = format!("{:?}{:?}", info.symbol, info.price);
        if key != last {
            last = key;
            let snap = match &info.symbol {
                Some(s) => sc.quotes(&[s.clone()]).await.ok().and_then(|v| v.into_iter().next()),
                None => None,
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "chart": info, "snapshot": snap }))?);
            } else {
                display::print_chart(&info, snap.as_ref());
                if every.is_none() {
                    if let Some(r) = &snap {
                        let items = news::symbol(sc.http(), &r.ticker).await.unwrap_or_default();
                        if !items.is_empty() {
                            println!("\n{}", "Latest headlines".bold());
                            display::print_news(&items, 6, false);
                        }
                    }
                }
            }
        }
        match every {
            Some(s) => tokio::time::sleep(Duration::from_secs(s.max(1))).await,
            None => return Ok(()),
        }
    }
}

fn notify(enabled: bool, msg: &str) {
    if !enabled {
        return;
    }
    print!("\x07");
    tvscan::platform::notify("tvscan", msg);
}

#[allow(clippy::too_many_arguments)]
async fn watch(
    cfg: &Config,
    o: Overrides,
    interval: Option<u64>,
    no_chart: bool,
    no_news: bool,
    follow: bool,
    export: Option<PathBuf>,
) -> Result<()> {
    let (pname, profile) = o.apply(cfg)?;
    let sc = Scanner::new()?;
    let every = Duration::from_secs(interval.unwrap_or(cfg.general.refresh_secs).max(5));
    let show_chart = cfg.general.show_chart && !no_chart;
    let show_news = cfg.general.market_news && !no_news;

    if show_chart {
        if let Err(e) = browser::ensure_chart(&cfg.browser).await {
            eprintln!("{} {e}", "chart:".yellow());
        }
    }

    let level_syms: Vec<String> = cfg.levels.iter().map(|l| l.symbol.to_uppercase()).collect();
    let mut prev: Option<HashSet<String>> = None;
    let mut level_hit: HashMap<usize, bool> = HashMap::new();
    let mut seen_news: HashSet<String> = HashSet::new();
    let mut first = true;
    let mut alerts_log: Vec<String> = Vec::new();
    let mut last_follow = String::new();

    loop {
        let t0 = Instant::now();
        let scan_f = sc.scan(&profile);
        let news_f = async { if show_news { news::market(sc.http()).await.unwrap_or_default() } else { vec![] } };
        let lvl_f = async {
            if level_syms.is_empty() { vec![] } else { sc.quotes(&level_syms).await.unwrap_or_default() }
        };
        let chart_f = async { if show_chart { read_chart_blocking(cfg).await } else { None } };
        let (scan_r, mut news_items, lvl_rows, chart) = tokio::join!(scan_f, news_f, lvl_f, chart_f);
        // Headlines for the top results (the "news moving the most active names" feed).
        if show_news && cfg.general.news_top_symbols > 0 {
            if let Ok((_, rows)) = &scan_r {
                let top: Vec<String> = rows.iter().take(cfg.general.news_top_symbols).map(|r| r.ticker.clone()).collect();
                let extra = news::for_symbols(sc.http(), &top).await;
                let ids: HashSet<String> = news_items.iter().map(|n| n.id.clone()).collect();
                news_items.extend(extra.into_iter().filter(|n| !ids.contains(&n.id)));
                news_items.sort_by(|a, b| b.published.cmp(&a.published));
            }
        }
        let elapsed = t0.elapsed();

        let now = chrono::Local::now();
        let mut fresh_alerts: Vec<String> = Vec::new();

        let (matched, rows) = match scan_r {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{} {e:#} — retrying", "scan failed:".red());
                tokio::select! { _ = tokio::time::sleep(every) => continue, _ = tokio::signal::ctrl_c() => break }
            }
        };
        let current: HashSet<String> = rows.iter().map(|r| r.ticker.clone()).collect();
        let new: HashSet<String> = match &prev {
            Some(p) => current.difference(p).cloned().collect(),
            None => HashSet::new(),
        };
        for t in &new {
            if let Some(r) = rows.iter().find(|r| &r.ticker == t) {
                fresh_alerts.push(format!("{} entered {} ({} {:+.2}%)", r.symbol, pname, display::num(r.close, 2), r.change_pct.unwrap_or(0.0)));
            }
        }

        // News: which scanned tickers have fresh headlines; alert on new ones.
        let lookback = cfg.general.news_lookback_min;
        let mut news_syms: HashSet<String> = HashSet::new();
        for n in &news_items {
            let recent = n.age_min() <= lookback;
            for s in n.symbols() {
                if current.contains(&s) {
                    if recent {
                        news_syms.insert(s.clone());
                    }
                    if !first && recent && !seen_news.contains(&n.id) {
                        fresh_alerts.push(format!("NEWS {}: {}", scanner::bare(&s), n.title));
                    }
                }
            }
        }
        seen_news.extend(news_items.iter().map(|n| n.id.clone()));

        // Levels
        for (i, l) in cfg.levels.iter().enumerate() {
            let sym = l.symbol.to_uppercase();
            let Some(r) = lvl_rows.iter().find(|r| r.symbol == scanner::bare(&sym) || r.ticker == sym) else { continue };
            let Some(px) = r.close else { continue };
            let hit = l.above.map(|a| px >= a).unwrap_or(false) || l.below.map(|b| px <= b).unwrap_or(false);
            let was = level_hit.insert(i, hit).unwrap_or(false);
            if hit && !was {
                let lvl = l.above.map(|a| format!("above {a}")).or(l.below.map(|b| format!("below {b}"))).unwrap_or_default();
                fresh_alerts.push(format!("LEVEL {} {} @ {:.2} {}", r.symbol, lvl, px, l.note));
            }
        }

        if follow {
            if let (Some(top), Some(c)) = (rows.first(), &chart) {
                if top.ticker != last_follow {
                    last_follow = top.ticker.clone();
                    let _ = browser::set_symbol(&cfg.browser, &c.tab, &top.ticker);
                }
            }
        }

        // ── render ──
        print!("\x1B[2J\x1B[H");
        println!(
            "{}  {}  {} — {}   {} matches · {} shown · {} ms · every {}s · Ctrl-C to quit",
            "tvscan".bold().yellow(),
            now.format("%H:%M:%S"),
            pname.cyan().bold(),
            profile.description.dimmed(),
            matched,
            rows.len(),
            elapsed.as_millis(),
            every.as_secs()
        );
        if let Some(c) = &chart {
            let snap = c.symbol.as_ref().and_then(|s| {
                let b = scanner::bare(s);
                rows.iter().chain(lvl_rows.iter()).find(|r| r.symbol == b).cloned()
            });
            display::print_chart(c, snap.as_ref());
        } else if show_chart {
            println!("{}", "CHART  no TradingView tab found".dimmed());
        }
        println!("{}", display::rows_table(&rows, Some(display::Flags { new: &new, news: &news_syms })));

        for a in &fresh_alerts {
            alerts_log.push(format!("{} {a}", now.format("%H:%M:%S")));
        }
        if !fresh_alerts.is_empty() {
            notify(cfg.general.notify, &fresh_alerts.join(" · "));
        }
        let start = alerts_log.len().saturating_sub(6);
        if !alerts_log.is_empty() {
            println!("{}", "Alerts".bold().red());
            for a in &alerts_log[start..] {
                println!("  {a}");
            }
        }
        if show_news && !news_items.is_empty() {
            println!("{}", "Market news".bold());
            display::print_news(&news_items, cfg.general.news_limit, false);
        }

        if let Some(path) = &export {
            if let Err(e) = export_rows(path, &rows, true) {
                eprintln!("export failed: {e}");
            }
        }

        prev = Some(current);
        first = false;
        tokio::select! {
            _ = tokio::time::sleep(every) => {}
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    println!("\nbye");
    Ok(())
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn export_rows(path: &PathBuf, rows: &[Row], append: bool) -> Result<()> {
    use std::io::Write;
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let is_json = path.extension().map(|e| e == "json").unwrap_or(false);
    if is_json {
        // JSON: one object per line when appending (JSON Lines), pretty array otherwise.
        if append {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
            writeln!(f, "{}", serde_json::to_string(&serde_json::json!({ "time": ts, "rows": rows }))?)?;
        } else {
            std::fs::write(path, serde_json::to_string_pretty(rows)?)?;
        }
        return Ok(());
    }
    let exists = path.exists();
    let mut f = std::fs::OpenOptions::new().create(true).write(true).append(append).truncate(!append).open(path)?;
    if !append || !exists {
        writeln!(f, "time,ticker,symbol,name,close,change_pct,gap_pct,volume,rel_volume,market_cap,rsi,sma50,sma200,high_52w,atr,rating,earnings,sector")?;
    }
    let o = |v: Option<f64>| v.map(|x| x.to_string()).unwrap_or_default();
    for r in rows {
        writeln!(
            f,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            ts,
            r.ticker,
            r.symbol,
            csv_escape(&r.name),
            o(r.close),
            o(r.change_pct),
            o(r.gap_pct),
            o(r.volume),
            o(r.rel_volume),
            o(r.market_cap),
            o(r.rsi),
            o(r.sma50),
            o(r.sma200),
            o(r.high_52w),
            o(r.atr),
            o(r.rating),
            r.earnings_ts.and_then(|t| chrono::DateTime::from_timestamp(t, 0)).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default(),
            csv_escape(&r.sector)
        )?;
    }
    Ok(())
}

pub fn parse_tf(s: &str) -> bars::Timeframe {
    match s.to_ascii_lowercase().as_str() {
        "1h" | "60" | "h" => bars::Timeframe::Hour1,
        "15m" | "15" => bars::Timeframe::Min15,
        "5m" | "5" => bars::Timeframe::Min5,
        _ => bars::Timeframe::Daily,
    }
}

async fn resolve_symbol(cfg: &Config, symbol: &str) -> Result<String> {
    if symbol.eq_ignore_ascii_case("chart") {
        let tab = browser::ensure_chart(&cfg.browser).await?;
        let info = browser::read_chart(&cfg.browser, tab);
        info.symbol.context("could not read a symbol from the TradingView chart")
    } else {
        Ok(symbol.to_uppercase())
    }
}

async fn signal_cmd(cfg: &Config, symbol: &str, tf: &str, pine: bool, json: bool) -> Result<()> {
    let sc = Scanner::new()?;
    let sym = resolve_symbol(cfg, symbol).await?;
    let r = research::run(&sc, &cfg.news_sources, &sym, parse_tf(tf)).await?;
    let s = &r.signal;
    if json {
        println!("{}", serde_json::to_string_pretty(&r.context())?);
        return Ok(());
    }
    if pine {
        println!("{}", signals::pine_script(s, &signals::Params::default()));
        return Ok(());
    }
    let act = match s.action {
        signals::Action::BuyBreakout => s.action.label().black().on_green().bold(),
        signals::Action::SellBreakdown => s.action.label().white().on_red().bold(),
        signals::Action::Avoid => s.action.label().black().on_yellow().bold(),
        _ => s.action.label().bold(),
    };
    println!("{} {}  {}  score {:.0}/100   close {:.2} ({:+.2}%)", r.ticker.bold(), s.timeframe.label(), act, s.score, s.ind.close, s.ind.change_pct);
    if let (Some(e), Some(st), Some(t)) = (s.entry, s.stop, s.target) {
        println!("  plan: entry {e:.2}  stop {st:.2}  target {t:.2}");
    }
    println!("  breakout above {:.2} · breakdown below {:.2}", s.breakout_level, s.breakdown_level);
    println!("  resistance {:?}  support {:?}", s.resistances, s.supports);
    let i = &s.ind;
    println!(
        "  EMA20 {:.2} EMA50 {:.2} EMA200 {:.2} · RSI {:.0} · MACD {:.2}/{:.2} · ADX {:.0} · CHOP {:.0} · ATR {:.2} · relvol {:.2}",
        i.ema20, i.ema50, i.ema200, i.rsi, i.macd, i.macd_signal, i.adx, i.chop, i.atr, i.rel_volume
    );
    for x in &s.reasons {
        println!("  {} {x}", "+".green());
    }
    for x in &s.warnings {
        println!("  {} {x}", "-".red());
    }
    for z in &s.avoid_zones {
        println!("  {} {:.2}–{:.2}: {}", "avoid".yellow(), z.low, z.high, z.why);
    }
    println!("  investor mood: {} ({:+.0}) — {}", r.mood.label.bold(), r.mood.score, r.mood.summary);
    Ok(())
}

async fn daytrade_backtest_cmd(dc: &tvscan::daytrade::DayCfg, symbols: Vec<String>) -> Result<()> {
    let http = tvscan::scanner::Scanner::new()?.http().clone();
    let syms: Vec<String> = if symbols.is_empty() { tvscan::daytrade::BACKTEST_BASKET.iter().map(|s| s.to_string()).collect() } else { symbols };
    let mut series = vec![];
    for s in &syms {
        match tvscan::bars::fetch_range(&http, s, "5m", "60d").await {
            Ok(b) => series.push((s.clone(), b)),
            Err(e) => eprintln!("{s}: {e:#}"),
        }
    }
    println!("{} symbols, 60 days of 5-minute bars, costs: 0.05% slippage per side + $0.0035/share", series.len());
    let mut ext = vec![];
    for s in &syms {
        if let Ok(b) = tvscan::bars::fetch_range_ext(&http, s, "5m", "60d").await {
            ext.push((s.clone(), b));
        }
    }
    let mut all = tvscan::daytrade::backtest(&series, dc);
    all.push(tvscan::daytrade::backtest_ah(&ext, dc));
    println!("after hours: {} symbols with extended-hours bars, 0.2% slippage per side", ext.len());
    for b in all {
        println!(
            "{:<14} {:>4} trades ({:>3} long, {:>3} short)  win {:>5.1}%  {:+.3}R/trade  PF {:>5.2}  total {:+7.1}R  max DD {:>5.1}R  {}",
            b.setup, b.trades, b.longs, b.shorts, if b.trades > 0 { 100.0 * b.wins as f64 / b.trades as f64 } else { 0.0 },
            b.exp_r, b.profit_factor, b.total_r, b.max_dd_r, if b.passed { "PASS" } else { "off" }
        );
    }
    Ok(())
}

async fn movers_cmd(cfg: &Config, limit: usize, with_ai: bool, json: bool) -> Result<()> {
    let sc = Scanner::new()?;
    let t0 = Instant::now();
    let opt = movers::Options { universe: cfg.daily.universe.clone(), max_results: limit, news_hours: 18, always: cfg.my_stocks() };
    let rep = movers::scan(&sc, &cfg.news_sources, &opt).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        println!("{} {} stocks that can move today ({} ms)", "movers".bold(), rep.movers.len(), t0.elapsed().as_millis());
        for (i, m) in rep.movers.iter().enumerate() {
            let chg = m.row.premarket_change_pct.filter(|p| p.abs() > 0.0).or(m.row.change_pct).unwrap_or(0.0);
            let c = format!("{chg:+.1}%");
            let c = if chg >= 0.0 { c.green() } else { c.red() };
            println!(
                "{:>2}. {:<6} {:>8} {}  [{}]  score {:.0}  mood {} ({:+.0})",
                i + 1, m.row.symbol.bold(), display::num(m.row.close, 2), c, m.primary.label().cyan(), m.score, m.mood.label, m.mood.score
            );
            println!("      {}", m.why.join(" · ").dimmed());
            for h in m.headlines.iter().take(2) {
                println!("      • {} {}", display::truncate(&h.title, 100), format!("({})", h.source).dimmed());
            }
        }
        for e in &rep.source_errors {
            eprintln!("{} {e}", "news source:".yellow());
        }
    }
    if with_ai {
        let brief = ai::movers_brief(sc.http(), &ai_opts(cfg), &serde_json::to_value(&rep.movers)?).await?;
        println!("\n{}", brief.text);
    }
    Ok(())
}

async fn quant_cmd(cfg: &Config, symbols: Vec<String>, json: bool, memory: bool, market: Option<String>) -> Result<()> {
    use tvscan::quant::{self, Memory, Strat, Verdict};
    if memory {
        let mk = market.as_deref().and_then(tvscan::market::Market::from_key).unwrap_or_default();
        let m = Memory::load_for(mk);
        if json {
            println!("{}", serde_json::to_string_pretty(&m)?);
            return Ok(());
        }
        println!("{} {} v{} (updated {})", m.market.name().bold(), "quant playbook".bold(), m.version, m.updated);
        for s in Strat::ALL {
            println!("\n  {} · weight {:.2}", s.name().bold(), m.weight(s));
            println!("    setting: {}", m.active_variant(s).describe_in(s, m.market).dimmed());
            for l in m.lessons.get(s.key()).into_iter().flatten() {
                println!("    {} {l}", "·".dimmed());
            }
        }
        println!("\n  {}", "changelog".bold());
        for c in m.changelog.iter().rev().take(10) {
            println!("    {c}");
        }
        return Ok(());
    }
    let syms = if symbols.is_empty() { quant::selected(cfg) } else { symbols };
    if syms.is_empty() {
        bail!("no stocks: add some to My stocks (tvscan stocks add AAPL) or pass tickers");
    }
    let sc = Scanner::new()?;
    let t0 = Instant::now();
    let rep = quant::run(sc.http(), &syms).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
        return Ok(());
    }
    println!(
        "{} {} stocks · plans for {} · playbook v{} ({} ms)",
        "quant lab".bold(),
        rep.stocks.len(),
        rep.for_day,
        rep.playbook_version,
        t0.elapsed().as_millis()
    );
    for a in &rep.stocks {
        let v = match a.verdict {
            Verdict::Long => a.verdict.label().green().bold(),
            Verdict::Short => a.verdict.label().red().bold(),
            Verdict::Either => a.verdict.label().yellow().bold(),
            Verdict::NoTrade => a.verdict.label().dimmed(),
        };
        println!("\n  {:<6} {:<9} {:>3}%  {}  ATR {}", a.symbol.bold(), v, a.confidence, quant::fmt_px(a.price), quant::fmt_px(a.atr));
        if let Some(e) = &a.error {
            println!("         {}", e.red());
            continue;
        }
        println!("         {}", a.headline);
        for w in a.why.iter().take(4) {
            println!("         {} {}", "·".dimmed(), w.dimmed());
        }
    }
    if !rep.followups.is_empty() {
        println!("\n  {}", "follow-ups on earlier plans".bold());
        for f in &rep.followups {
            println!("    {} {:<6} {}: {}", f.date, f.symbol, f.strategy, f.outcome);
        }
    }
    for c in &rep.changes {
        println!("  {} {c}", "playbook:".cyan());
    }
    println!("\n  {}", "Research only, from 60 days of delayed 5-minute bars. Not investment advice.".dimmed());
    Ok(())
}

async fn targets_cmd(mut cfg: Config, apply: bool, session: Option<String>, json: bool) -> Result<()> {
    use tvscan::targets::{self, Bias};
    let sc = Scanner::new()?;
    let ny = chrono::Utc::now().with_timezone(&chrono_tz::America::New_York);
    let pre = targets::parse_hm(&cfg.targets.premarket_et, (8, 30));
    let post = targets::parse_hm(&cfg.targets.after_close_et, (16, 20));
    let (slot, auto_session) = targets::due_slot(ny, pre, post);
    let session = match session.as_deref() {
        Some("pre") | Some("premarket") | Some("pre-market") => "pre-market",
        Some("post") | Some("after") | Some("after-close") => "after close",
        Some(x) => bail!("--session must be pre or post, not {x}"),
        None => auto_session,
    };
    let t0 = Instant::now();
    let (rep, _) = targets::run(&sc, &mut cfg, session, apply).await?;
    if apply {
        cfg.targets.last_slot = slot;
        let p = cfg.save_user()?;
        if !json {
            eprintln!("{} My stocks updated in {}", "✔".green(), p.display());
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
        return Ok(());
    }
    println!("{} {} picks across sectors ({}, {} ms)", "today's targets".bold(), rep.picks.len(), session, t0.elapsed().as_millis());
    let show = |t: &targets::Target| {
        let b = match t.bias {
            Bias::Long => t.bias.label().green().bold(),
            Bias::Short => t.bias.label().red().bold(),
            Bias::Watch => t.bias.label().yellow().bold(),
        };
        let mv = t.move_pct.map(|p| format!("{p:+.1}% {}", t.move_label)).unwrap_or_default();
        println!("  {:<6} {:<13} {:>3}  {:<18} {}  {}", t.symbol.bold(), b, t.strength, display::truncate(t.category().label(), 18), mv, display::truncate(&t.name, 30).dimmed());
        for r in t.reasons.iter().take(3) {
            println!("         {} {r}", "·".dimmed());
        }
        println!("         {} {}", "→".cyan(), t.how.dimmed());
    };
    for t in rep.picked() {
        show(t);
    }
    let own: Vec<&targets::Target> = rep.all.iter().filter(|t| t.mine && !rep.picks.contains(&t.symbol)).collect();
    if !own.is_empty() {
        println!("\n{}", "My stocks".bold());
        for t in own {
            show(t);
        }
    }
    eprintln!("{}", "Rule-based signals from news, earnings, analysts and price; not investment advice. Confirm on the chart; you place every trade.".dimmed());
    Ok(())
}

pub fn ai_opts(cfg: &Config) -> ai::AiOptions {
    ai::AiOptions::from_cfg(&cfg.ai)
}

async fn analyze(cfg: &Config, symbol: &str, skill: Option<String>, ask: Option<String>, dry_run: bool) -> Result<()> {
    let sc = Scanner::new()?;
    let sym = resolve_symbol(cfg, symbol).await?;
    let r = research::run(&sc, &cfg.news_sources, &sym, bars::Timeframe::Daily).await?;
    let all = skills::discover(&cfg.claude);
    let want = skill.unwrap_or_else(|| if cfg.ai.skill.is_empty() { cfg.claude.default_skill.clone() } else { cfg.ai.skill.clone() });
    let sk = if want.trim().is_empty() { None } else { skills::find(&all, &want) };
    let body = match sk {
        Some(s) => Some((s.name.clone(), s.body()?)),
        None => None,
    };
    let question = ask.unwrap_or_else(|| format!("Analyse {} for a breakout trade today.", r.ticker));
    if dry_run {
        println!("skill: {}\nquestion: {question}\n{}", body.as_ref().map(|b| b.0.as_str()).unwrap_or("none"), serde_json::to_string_pretty(&r.context())?);
        return Ok(());
    }
    eprintln!("{} {} with {}{} …", "analyze".bold(), r.ticker.cyan(), ai::provider(&cfg.ai.provider).name, body.as_ref().map(|b| format!(" + skill {}", b.0)).unwrap_or_default());
    let rep = ai::analyze(sc.http(), &ai_opts(cfg), body.as_ref().map(|(n, b)| (n.as_str(), b.as_str())), &r.context(), &question).await?;
    println!("{}", rep.text);
    if !rep.sources.is_empty() {
        println!("\nSources:");
        for s in &rep.sources {
            println!("  {s}");
        }
    }
    eprintln!("{}", format!("[{} · {} in / {} out tokens]", rep.model, rep.input_tokens, rep.output_tokens).dimmed());
    Ok(())
}

// ───────────────────────────── agents & ML ─────────────────────────────

async fn train_cmd(cfg: &Config, symbols: Option<usize>) -> Result<()> {
    let sc = Scanner::new()?;
    let n = symbols.unwrap_or(cfg.pool.train_symbols);
    let t0 = Instant::now();
    let tickers = pool::training_universe(&sc, &cfg.daily.universe, n).await?;
    eprintln!("Training on 5 years of daily bars for {} stocks…", tickers.len());
    let m = ml::train_from_market(sc.http(), &tickers, &ml::ForestParams::default(), |d, t| {
        if d % 25 == 0 || d == t {
            eprintln!("  downloaded {d}/{t}");
        }
    })
    .await?;
    let p = m.save()?;
    print_report(&m.report);
    println!("\nSaved {} ({:.0}s)", p.display(), t0.elapsed().as_secs_f64());
    Ok(())
}

fn print_report(r: &ml::TrainReport) {
    let d = |t: i64| chrono::DateTime::from_timestamp(t, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
    println!("{}", "Model (random forest, 2:1 ATR triple barrier, 10 bars)".bold());
    println!(
        "  {} labelled bars from {} stocks · trained on {} · tested on {} unseen bars ({} → {})",
        r.samples, r.symbols, r.train_samples, r.test_samples, d(r.test_from), d(r.test_to)
    );
    for (name, s) in [("Long ", &r.long), ("Short", &r.short)] {
        println!(
            "  {name}: AUC {:.3} · base hit rate {:.1}% · model's top 10% hit {:.1}% · avg R top 10% {:+.3} vs all {:+.3}",
            s.auc, s.base_rate * 100.0, s.top_decile_hit_rate * 100.0, s.top_decile_avg_r, s.all_avg_r
        );
    }
    if !r.folds.is_empty() {
        println!("\n{}", "Walk-forward: each year tested on a model trained only on earlier data".bold());
        println!("  {:<26} {:>9} {:>10} {:>14} {:>14} {:>14}", "Test period", "Long AUC", "Short AUC", "Rules R/trade", "ML top10% R", "Rules+ML R");
        for f in &r.folds {
            println!(
                "  {:<26} {:>9.3} {:>10.3} {:>+14.3} {:>+14.3} {:>+14.3}",
                format!("{} → {}", d(f.test_from), d(f.test_to)), f.long_auc, f.short_auc, f.rules_long_r, f.ml_top_long_r, f.rules_ml_long_r
            );
        }
        let (al, as_) = r.mean_auc();
        println!("  {:<26} {:>9.3} {:>10.3}", "Average", al, as_);
        println!();
    }
    println!("  Most useful features: {}", r.top_features.iter().take(8).map(|(f, v)| format!("{f} {:.0}%", v * 100.0)).collect::<Vec<_>>().join(", "));
    println!("\n{}", "Out-of-sample backtest, latest test year (R per trade, after costs)".bold());
    println!("  {:<24} {:<6} {:>7} {:>8} {:>8} {:>9} {:>7} {:>8}", "Strategy", "Side", "Trades", "Win %", "Avg R", "Total R", "PF", "Max DD");
    for b in &r.backtest {
        let avg = format!("{:+.3}", b.avg_r);
        let avg = if b.avg_r > 0.0 { avg.green() } else { avg.red() };
        println!(
            "  {:<24} {:<6} {:>7} {:>7.1}% {:>8} {:>9.1} {:>7.2} {:>8.1}",
            b.name, b.side, b.trades, b.win_rate * 100.0, avg, b.total_r, b.profit_factor, b.max_drawdown_r
        );
    }
    for n in &r.notes {
        println!("  {}", n.dimmed());
    }
}

fn print_entry(e: &pool::Entry) {
    let side = if e.side == "LONG" { e.side.green().bold() } else { e.side.red().bold() };
    if e.proposed {
        println!(
            "{} {} {}  conf {:.2}  {} sh @ {:.2}  stop {:.2}  target {:.2}  risk ${:.0}",
            "PROPOSAL".yellow().bold(), side, e.symbol.bold(), e.confidence, e.shares, e.entry, e.stop, e.target, e.risk_usd
        );
    } else {
        println!("{} {} {}  conf {:.2}  ({})", "pass".dimmed(), side, e.symbol, e.confidence, e.vetoes.join("; ").dimmed());
    }
    for v in &e.votes {
        println!("    {:<13} {:+.2}  {}", v.role.label(), v.score, v.note.dimmed());
    }
    if let Some(t) = &e.thesis {
        println!("    Strategist (Claude): {}", e.claude_verdict.clone().unwrap_or_default());
        for l in t.lines().take(8) {
            println!("      {l}");
        }
    }
}

async fn pool_cmd(cfg: &Config, watch: bool, all: bool, json: bool) -> Result<()> {
    let sc = Scanner::new()?;
    let p = pool::Pool::new(sc, &cfg.pool);
    if p.model.read().map(|m| m.is_none()).unwrap_or(true) {
        eprintln!("{}", "No ML model yet: the Quant agent will abstain. Run `tvscan train` once (about a minute).".yellow());
    }
    loop {
        let chart = tokio::task::spawn_blocking({
            let bc = cfg.browser.clone();
            move || browser::find_chart_tab().map(|t| browser::read_chart(&bc, t)).and_then(|c| c.symbol)
        })
        .await
        .ok()
        .flatten();
        let t0 = Instant::now();
        let mut es = p.cycle(cfg, chart).await;
        es.sort_by(|a, b| b.proposed.cmp(&a.proposed).then(b.confidence.abs().partial_cmp(&a.confidence.abs()).unwrap()));
        if json {
            println!("{}", serde_json::to_string_pretty(&es)?);
        } else {
            let w = p.journal.lock().unwrap().weights.clone();
            println!(
                "{} {} evaluated in {:.1}s · weights: {}",
                "agent pool".bold(),
                es.len(),
                t0.elapsed().as_secs_f64(),
                w.iter().map(|(r, v)| format!("{} {v:.2}", r.label())).collect::<Vec<_>>().join(", ")
            );
            let shown: Vec<&pool::Entry> = es.iter().filter(|e| all || e.proposed).collect();
            if shown.is_empty() {
                println!("No proposals this cycle. Use --all to see why each candidate was passed.");
            }
            for e in shown {
                print_entry(e);
            }
            println!("{}", "Proposals are suggestions. Nothing is traded: review one in the app's Trade tab.".dimmed());
        }
        if !watch {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(cfg.pool.interval_min.max(1) * 60)).await;
    }
}

async fn learn_cmd(cfg: &Config, retrain: bool) -> Result<()> {
    let p = pool::Pool::new(Scanner::new()?, &cfg.pool);
    let n = p.learn().await?;
    println!("Graded {n} new calls.");
    {
        let j = p.journal.lock().unwrap();
        let graded: Vec<&pool::Entry> = j.entries.iter().filter(|e| e.outcome.is_some()).collect();
        let props: Vec<&&pool::Entry> = graded.iter().filter(|e| e.proposed).collect();
        let r: f64 = props.iter().map(|e| {
            let o = e.outcome.as_ref().unwrap();
            if e.side == "LONG" { o.r_long } else { o.r_short }
        }).sum();
        println!(
            "Journal: {} evaluations, {} graded, {} graded proposals, total {:+.1}R ({:+.2}R each)",
            j.entries.len(), graded.len(), props.len(), r, if props.is_empty() { 0.0 } else { r / props.len() as f64 }
        );
        for role in pool::Role::VOTERS {
            let s = j.stats.get(&role).cloned().unwrap_or_default();
            println!(
                "  {:<13} weight {:.2} · {} graded votes · {:.0}% right · {:+.2}R avg",
                role.label(), j.weight(role), s.calls,
                if s.calls > 0 { s.correct as f64 / s.calls as f64 * 100.0 } else { 0.0 },
                if s.calls > 0 { s.sum_r / s.calls as f64 } else { 0.0 }
            );
        }
    }
    if retrain || p.model_stale(&cfg.pool) {
        p.retrain(cfg).await?;
        if let Some(m) = p.model.read().unwrap().as_ref() {
            print_report(&m.report);
        }
    }
    Ok(())
}

async fn idea_cmd(cfg: &Config, symbol: &str) -> Result<()> {
    let sc = tvscan::scanner::Scanner::new()?;
    let i = tvscan::alerts::idea(&sc, &cfg.news_sources, symbol).await?;
    println!("{} {} — {} @ {}", i.symbol, i.company, i.verdict, tvscan::quant::fmt_px(i.price));
    println!("{}", i.summary);
    if let Some(a) = &i.alert {
        println!("\n{}\n{}\nExit: {}", a.title(), a.body(), a.exit);
    }
    println!("\nEvidence:");
    for e in &i.evidence {
        let t = match e.tone { 1 => "+", -1 => "-", _ => " " };
        println!("  {t} [{}] {}", e.kind, e.text);
    }
    println!("\nStrategies on this stock (2 years):");
    for b in &i.backtests {
        let now = i.strategy_now.iter().find(|x| x.0 == b.name).map(|x| x.1.as_str()).unwrap_or("");
        println!("  {}{:<30} {:>7.1}%  {:>3} trades  win {:>3.0}%  PF {:>5.2}  [{now}]", if b.recommended { "★ " } else { "  " }, b.name, b.total_ret_pct, b.trades, b.win_rate * 100.0, b.profit_factor);
    }
    Ok(())
}

async fn algo_cmd(cfg: &Config, symbols: Vec<String>, strategies: Option<String>, years: u32, capital: f64, list: bool) -> Result<()> {
    use tvscan::algo;
    if list {
        for s in algo::STRATEGIES {
            println!("{} ({}) — {} · {}\n  {}\n  Rules: {}\n  Best in: {}\n", s.name, s.key, s.style, s.tf.label(), s.what, s.rules, s.best_in);
        }
        return Ok(());
    }
    let syms = if symbols.is_empty() { cfg.my_stocks() } else { symbols };
    if syms.is_empty() {
        anyhow::bail!("give some stocks, or add stocks to My stocks");
    }
    let keys: Vec<String> = match strategies {
        Some(s) => s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        None => algo::STRATEGIES.iter().map(|s| s.key.to_string()).collect(),
    };
    let sc = tvscan::scanner::Scanner::new()?;
    let res = algo::backtest_all(sc.http(), &keys, &syms, years.clamp(1, 2), capital).await;
    println!("Backtest on {} over {} year(s), {:.0} capital split evenly:\n", syms.join(", "), years, capital);
    println!("  {:<32} {:>8} {:>8} {:>7} {:>6} {:>6} {:>7} {:>7} {:>8} {:>8}", "strategy", "return", "buy&hold", "trades", "win%", "PF", "maxDD", "sharpe", "1st 2/3", "last 1/3");
    for r in &res {
        println!(
            "{} {:<32} {:>7.1}% {:>7.1}% {:>7} {:>5.0}% {:>6.2} {:>6.1}% {:>7.2} {:>7.1}% {:>7.1}%",
            if r.recommended { "★" } else if r.validated { "✓" } else { " " },
            r.name, r.total_ret_pct, r.buy_hold_pct, r.trades, r.win_rate * 100.0, r.profit_factor, r.max_dd_pct, r.sharpe, r.first_part_pct, r.last_part_pct
        );
        for e in r.errors.iter().take(3) {
            println!("      ! {e}");
        }
    }
    println!("\n★ recommended (validated, best risk-adjusted)  ✓ validated (profitable in both parts)");
    Ok(())
}

fn passphrase(confirm: bool) -> Result<String> {
    if let Ok(p) = std::env::var("TVSCAN_BACKUP_PASSPHRASE") {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    let p = rpassword::prompt_password("Backup passphrase: ")?;
    if confirm && rpassword::prompt_password("Repeat passphrase: ")? != p {
        anyhow::bail!("the two passphrases differ");
    }
    Ok(p)
}

fn human_bytes(b: u64) -> String {
    match b {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b => format!("{:.0} KB", b as f64 / 1024.0),
    }
}

fn backup_cmd(out: Option<std::path::PathBuf>, with_keys: bool) -> Result<()> {
    let out = out.or_else(tvscan::backup::default_out_dir).context("no home directory")?;
    let pass = passphrase(true)?;
    let (file, m) = tvscan::backup::backup(&out, &pass, with_keys)?;
    let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
    println!("Backed up {} files ({} before compression) to\n  {}\n  ({} encrypted)", m.files, human_bytes(m.bytes), file.display(), human_bytes(size));
    if with_keys {
        println!("Included {} Keychain item(s): {}", m.keys.len(), m.keys.join(", "));
    }
    println!("Keep the passphrase safe: without it the backup cannot be opened. Restore with `tvscan restore <file>`.");
    Ok(())
}

fn restore_cmd(file: &std::path::Path, check: bool, force: bool) -> Result<()> {
    let pass = passphrase(false)?;
    if check {
        let m = tvscan::backup::inspect(file, &pass)?;
        println!("OK: backup from {} (tvscan {}), {} files, {}{}.", m.created, m.tvscan_version, m.files, human_bytes(m.bytes), if m.with_keys { format!(", with {} Keychain item(s)", m.keys.len()) } else { String::new() });
        return Ok(());
    }
    if !force && tvscan::backup::app_recently_active(120) {
        anyhow::bail!("tvscan looks like it is running (the algo saved its state in the last 2 minutes). Quit it first, or pass --force.");
    }
    let r = tvscan::backup::restore(file, &pass)?;
    println!("Restored {} files into {}.", r.files, r.data_dir.display());
    if let Some(p) = r.previous {
        println!("The previous data folder was kept at {}.", p.display());
    }
    if r.keys > 0 {
        println!("Put {} item(s) back in the Keychain.", r.keys);
    }
    Ok(())
}

fn history_cmd(cfg: &Config) -> Result<()> {
    let p = tvscan::store::db_path().context("no home directory")?;
    println!("History database: {}", p.display());
    for (k, n) in tvscan::store::summary()? {
        println!("  {k:<22} {n:>10}");
    }
    let (spent, calls) = tvscan::store::ai_spend_today();
    let budget = cfg.ai.daily_budget_usd;
    println!(
        "AI today: ${spent:.2} estimated over {calls} call(s){}",
        if budget > 0.0 { format!(" (background budget ${budget:.2})") } else { String::new() }
    );
    Ok(())
}
