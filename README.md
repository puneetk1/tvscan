# tvscan

<img src="assets/rekognition-logo.png" alt="Rekognition" width="360">

**tvscan is proprietary software of Rekognition Pty Ltd. All rights reserved.** Use requires a licence: each installation is free for the first 4 months, then a licence key from Rekognition is needed (see *Licence* in the app). See [LICENSE](LICENSE).

A fast market scanner and trading assistant for US stocks, written in Rust. You can use it as a **desktop app for Mac and Windows** or as a **command-line tool** (`tvscan`). **[Download the latest version](https://github.com/puneetk1/tvscan/releases/latest)**: the Windows installer (`…-windows-x64-setup.exe`), a Windows `.zip`, or the Mac `.dmg`. It:

- **Reads the TradingView chart open in your browser** (Chrome, Brave, Edge, Arc or Safari on macOS), or opens TradingView for you if no chart is open. On Windows it opens TradingView in your default browser and shows TradingView's live chart in its own window.
- **Runs a pool of six cooperating agents** (Scout, Technician, Quant, News Analyst, Risk Manager, Learner) on a shared pool of worker slots. They vote on each candidate, the Risk Manager sizes and vetoes trades, and the Learner grades every call afterwards and shifts weight to the agents that were right.
- **Learns with machine learning:** a random-forest model trained on 5 years of S&P 500 / NASDAQ-100 history, validated walk-forward on three years it never saw, with S&P 500 regime and relative-strength features, backtested against the rule-based strategy, and retrained weekly.
- **Runs an AI agent on that chart.** It pulls the price history, applies EMA 20/50/200, RSI, MACD, ADX, Choppiness, Bollinger Bands, ATR and volume, and signals **breakouts to buy, breakdowns to sell, setups to watch and areas to avoid**. Each signal comes with an entry, stop and target.
- **Analyses any stock you pick:** a candlestick chart with indicators, support/resistance and avoid zones, the signal, headlines, analyst consensus, investor mood, and an optional write-up from Claude.
- **Finds the stocks that can move today**, every weekday before the open, because of **earnings, deals, analyst calls, regulatory news, guidance or unusual volume**. For each one it shows **what investors currently think**: headline tone, analyst ratings and targets, and the move.
- **Keeps scanning the S&P 500 and NASDAQ-100** (or the Dow 30, the whole US market, or your own list) for the most active stocks, movers, gappers, breakouts, oversold names and upcoming earnings.
- **Takes news from any source you add:** TradingView, Yahoo Finance, CNBC, MarketWatch and Nasdaq are built in, and you can add any RSS/Atom feed.
- **Works with the AI you choose**: Claude, OpenAI, Google Gemini, xAI, DeepSeek, Mistral, Groq, OpenRouter, any OpenAI-compatible API, or a local model in Ollama or LM Studio, on Mac and Windows.
- **Uses your installed Claude skills**, such as `tradingview-breakout-alerts`, `trader-news` or `intraday-trading-playbook`, through the Claude API (with web search) or the Claude Code CLI.
- **Trades through Interactive Brokers, only when you ask.** It connects to the IBKR Client Portal Gateway, shows PAPER or LIVE for the account, and sends limit/market and bracket orders only after you review and confirm each one. The agent never trades on its own.
- **Can be customised**: price, volume, relative volume, % change, gap, market cap, P/E, RSI, moving averages, 52-week high/low, earnings dates, sectors, technical rating, plus any raw TradingView screener filter.

One scan of the S&P 500 + NASDAQ-100 (about 517 stocks) takes about 300 ms. The daily movers scan, with news and analyst data, takes about 5 s.

> Market data comes from TradingView's public screener/news endpoints and Yahoo Finance, which are unofficial and may change. Prices can be delayed. Signals are rule-based and Claude can be wrong: this is a research tool, not investment advice.

---

## Contents

1. [Desktop app](#desktop-app)
1. [Agent pool and machine learning](#agent-pool-and-machine-learning)
2. [Install](#install)
3. [Quick start](#quick-start)
4. [Commands](#commands)
5. [Breakout signals](#breakout-signals)
6. [Today's targets: intraday BUY and SHORT signals](#todays-targets-intraday-buy-and-short-signals)
6. [Quant Lab: tested intraday plans from research agents](#quant-lab-tested-intraday-plans-from-research-agents)
6. [ASX stocks (Australia)](#asx-stocks-australia)
6. [Trade alerts and trade ideas](#trade-alerts-and-trade-ideas)
6. [Algo trading: strategies, backtests and the auto-trader](#algo-trading-strategies-backtests-and-the-auto-trader)
6. [Today's movers and investor mood](#todays-movers-and-investor-mood)
7. [News sources](#news-sources)
8. [AI analysis: Claude, OpenAI, Gemini or a local model](#ai-analysis-claude-openai-gemini-or-a-local-model)
8. [My stocks and trade plans](#my-stocks-and-trade-plans)
9. [Trading with Interactive Brokers](#trading-with-interactive-brokers)
9. [Other brokers (Alpaca and more)](#other-brokers-alpaca-and-more)
9. [TipRanks analyst data](#tipranks-analyst-data)
10. [Customising scans](#customising-scans)
11. [Price-level alerts](#price-level-alerts)
12. [Reading the TradingView chart](#reading-the-tradingview-chart)
13. [Using Claude skills](#using-claude-skills)
14. [Exporting results](#exporting-results)
15. [Troubleshooting](#troubleshooting)
16. [Project layout](#project-layout)

---

## Desktop app

### Install on Windows

1. Download `tvscan-<version>-windows-x64-setup.exe` from the [latest release](https://github.com/puneetk1/tvscan/releases/latest) and run it. It installs for your user only and needs no admin rights. Or download the `.zip`, unzip it anywhere and run `tvscan-app.exe`.
2. The app isn't code-signed, so Windows SmartScreen may say *Windows protected your PC*. Click **More info**, then **Run anyway**.
3. Start **tvscan** from the Start menu.

Works on Windows 10 and 11 (64-bit). The live chart window uses Microsoft Edge WebView2, which Windows 11 includes; on Windows 10 install the [WebView2 Runtime](https://developer.microsoft.com/microsoft-edge/webview2/) if the chart window stays blank. API keys are saved in **Windows Credential Manager**, settings in `%USERPROFILE%\.config\tvscan\config.toml`. **Start IB Gateway** finds IB Gateway or TWS installed under `C:\Jts`.

Differences from the Mac version: tvscan can't read or switch a chart tab already open in your browser (that uses AppleScript on the Mac). Use **📈 Live chart** instead, which works the same on both.

To build it yourself on Windows, install [Rust](https://rustup.rs) (with the Visual Studio C++ build tools it offers) and run `.\scripts\package-windows.ps1`. It writes the `.zip` to `dist\`, and the installer too if [Inno Setup](https://jrsoftware.org/isinfo.php) is installed.

### Install on Mac

Download the `.dmg` from the [latest release](https://github.com/puneetk1/tvscan/releases/latest) (Apple silicon), or build the app and the disk image (needs Rust, see [Install](#install)):

```bash
./scripts/bundle-mac.sh             # makes dist/tvscan.app and dist/tvscan-<version>.dmg
./scripts/bundle-mac.sh --install   # also copies tvscan.app into /Applications
```

Or open `dist/tvscan-<version>.dmg` and drag **tvscan** onto **Applications**. The app is ad-hoc signed, not notarised. If macOS refuses to open it the first time, right-click it, choose **Open**, then **Open** again. The first time it reads your browser, macOS asks whether tvscan may control Chrome/Safari: click **OK**.

### What's in it

The menu on the left groups the pages the way a trading day runs: **Market** (Scanner, News), **Intraday** (Today, Quant Lab), **Research** (Stock research, Analyst ideas), **Trade** (Alerts, Orders & positions, Algo trading) and **Agents** (Agent pool), with Settings at the bottom. On a small screen it folds to icons (or press « / »). The top bar shows the page, whether its trades are **INTRADAY** (flat by the close) or **SWING** (held for days), the US and ASX market status, Ask AI and the theme switch.

**How long to hold.** Every recommendation says which kind it is:

| Kind | Where | Bars | How long |
|---|---|---|---|
| Intraday | Today › Intraday targets, Quant Lab, hourly algo strategies, Full chart analysis on 1H / 15m / 5m | 5-minute, hourly, intraday | Same day: enter after the opening range, out at the stop or target, flat before the close (15:55 ET). DAY orders. |
| Swing | Scanner plans, Stock research, Movers cards, Chart-breakout and Agent-pool alerts, Full chart analysis on 1D | Daily | Up to 10 trading days: out at the stop, the target, a daily close below the exit level, or after 10 days. GTC orders. |
| Swing (strategy) | Daily algo strategies | Daily | Until the strategy's exit rule or stop (RSI(2) at most 10 days, Bollinger 15 days). GTC orders. |

The order ticket shows the holding rule of the plan that filled it, and sets DAY or GTC to match.

| Page | What you get |
|---|---|
| **Scanner** | Live scanner table (choose a profile, refreshes every 30 s, `NEW` badge for names that just entered), plus the AI agent's current signal for your TradingView chart. A category bar (Tech, Mining & materials, Energy, Health, Retail, Consumer, Finance, Industrials, Communications, Utilities, Other) narrows the list; each row shows its category, the analyst consensus and the next earnings date with ☀ before the open or 🌙 after the close. Each row also shows a **Call** (STRONG BUY or STRONG SELL for a confirmed breakout or breakdown that TradingView's technical rating agrees with, otherwise the technical rating: Strong Buy … Strong Sell), whether the stock **can go** long, short, either or neither, and the entry, stop and target for that side. Click any symbol to analyse it, or right-click for Analyze / Live chart / Add to My stocks. |
| **Quant Lab** | Six research agents test published intraday strategies on each stock you select from My stocks, using its last 60 days of 5-minute bars, and give today's side, entry, stop, target and exit time. They keep a memory, check their earlier plans against what happened, and update the playbook. See [Quant Lab](#quant-lab-tested-intraday-plans-from-research-agents). |
| **Today › Intraday targets** | Intraday **BUY**, **SHORT** and **WATCH** signals for stocks with a reason to move today (earnings beats and misses, analyst calls, regulators, debt and offerings, deals, guidance), spread across sectors. Refreshed before the open and after the close; the picks go into My stocks marked AUTO. See [Today's targets](#todays-targets-intraday-buy-and-short-signals). |
| **Today › Movers & mood** | Stocks likely to move today and why: catalyst (Earnings, Deal/M&A, Analyst, Regulatory, Guidance…), pre-market move, gap, relative volume, investor mood, and headlines with links. Runs on its own every weekday at 08:45 New York time. **✨ AI morning brief** asks Claude for a ranked summary. |
| **Stock research › Full chart analysis** | Type a ticker or a company name: suggestions appear as you type (↑/↓ and Enter to pick). Choose 1D / 1H / 15m / 5m. You get candles with EMA 20/50/200 and Bollinger Bands, breakout and breakdown lines, support/resistance, shaded avoid zones, entry/stop/target, and an RSI pane. Alongside: the signal and the reasons for it, an indicator table, investor mood, analysts, headlines, and **✨ AI analysis**, where you can ask your own question. **Show on TradingView** switches your browser chart, **Copy Pine Script** gives you the same levels as a TradingView indicator, and **Trade this plan** fills in the order ticket. **📈 Live chart** opens TradingView's own live chart in a separate window (sign in to TradingView there once to use your subscription); it follows the stock you analyse. The **Analysts & earnings** card shows the consensus, average target, next earnings date and time, expected EPS and revenue, and, with a TipRanks key, the Smart Score, top-analyst view, beat record and typical earnings move. |
| **News** | Turn sources on or off, add any RSS/Atom feed (a URL with `{symbol}` becomes a per-stock feed), and read market or per-stock headlines tagged by catalyst and tone. |
| **Stock research › Browse & ask the AI** | Pick a market (NASDAQ 100, S&P 500, ASX 200, ASX 300), or search any US or ASX stock by ticker or name in the search box: it filters the list and, as you type, lists every other matching listing under **All US and ASX stocks** (press Enter to open what you typed). Click a stock: the agent shows its signal, the call (Strong Buy … Strong Sell), the trade plan with entry, stop and target, the indicators, news and analysts. Ask the AI anything about that stock, and press **Watch** to let the agent re-check it every few minutes (otherwise it follows the chart open on tradingview.com). Set how often it checks, optionally ask the AI to confirm each BUY/SELL, and see the signal log. A desktop notification fires when a BUY or SELL signal appears. |
| **Analyst ideas** | TipRanks' top-rated, trending and top Smart Score stocks, filtered by category. Needs a TipRanks API key. |
| **Agent pool › Agents at work** | A live activity feed of what each agent fetched, read, voted, decided and learned (filter by agent or kind), cards showing what each agent is doing right now, its trust weight, jobs and errors, and counters of everything fetched since start; today's proposals with each agent's vote, size, entry/stop/target and (optionally) Claude's thesis; the candidates the pool passed on and why; **Review trade** fills the order ticket. Settings for interval, threshold, account size, risk per trade and watchlist. |
| **Agent pool › How they learn** | "Is it getting better at picking stocks?": hit rate, last-20 hit rate, average R and AUC over time, each agent's trust weight over time, and the latest lessons. Below that, the ML model's out-of-sample scores, the backtest table and equity curves (rules vs ML vs rules + ML), feature importance, each agent's track record and every graded call. **Retrain model now** and **Grade past calls** buttons. |
| **Orders & positions** | Choose a broker: Interactive Brokers, Alpaca (paper or live) or another broker. For IBKR, connect to the gateway, pick an account (PAPER or LIVE MONEY badge), fill an order ticket (limit/market, optional stop-loss and take-profit bracket, DAY/GTC), review it and confirm. Also shows positions and open orders, with cancel. |
| **Settings** | ☀ Light / 🌙 Dark theme (also in the top bar), TipRanks API key, Anthropic API key (stored in your macOS Keychain or Windows Credential Manager), model, effort, web search, the default Claude skill, daily scan time, refresh rate, notifications, browser. |

Settings are saved to `~/.config/tvscan/config.toml`, the same file the CLI uses.

---

## Agent pool and machine learning

### The agents

| Agent | Job |
|---|---|
| **Scout** | Picks up to 12 candidates per cycle: the symbol on your TradingView chart, your watchlist, today's movers and the breakout scan. |
| **Technician** | Rule-based read: breakout/breakdown, EMA trend, RSI, MACD, ADX/Choppiness, Bollinger, **Parabolic SAR** (0.02/0.2) flips and **candlestick patterns** (abandoned baby, morning/evening star, engulfing, hammer, shooting star). Votes −1 (short) to +1 (long). |
| **Quant (ML)** | Random-forest probability that a 2:1 long or short works from here, compared with the base rate and scaled by how well the model ranked unseen data (a weak model gets a quiet vote). |
| **News Analyst** | Catalysts and investor mood: headline tone, analyst consensus, the move; fresh, important catalysts (earnings, deals) count more. |
| **Risk Manager** | Combines the votes using the learned weights. Vetoes when confidence is below the threshold, the chart says avoid, the agents disagree, earnings are within 3 days, volume is thin, ATR is above 8% of price, too many proposals are open, or the backtest says that side (e.g. shorts) has been losing. Sizes the position: risk per trade ÷ 1 ATR stop, capped at the max position. |
| **Learner** | Every hour, grades calls whose 10-day window has ended (did +2 ATR come before −1 ATR?), updates each voter's weight with multiplicative weights (agents that were right gain weight, wrong ones lose it, within 0.2–3.0), and retrains the model when it is older than `retrain_days`. |

A Claude **Strategist** can also write a thesis for each proposal, reading the votes and model probabilities (`use_claude = true`). The agents share `workers` (default 6, minimum 5) concurrent slots, so they run in parallel without hammering the data sources. Every evaluation is journaled in `~/.config/tvscan/journal.json`, and the model is saved in `~/.config/tvscan/models/daily.json`.

**The pool proposes; you decide.** A proposal never becomes an order unless you open it with **Review trade** and confirm it on the Trade tab.

### How the model learns

1. **Data**: 5 years of daily bars for the 150 most liquid S&P 500 / NASDAQ-100 stocks (~150,000 labelled bars).
2. **Features**: 30 per bar. From the stock's own chart (24): distances to EMA 20/50/200 and to the 20-bar high/low in ATR units, returns over 1/5/20 days, RSI, MACD histogram, ADX, Choppiness, Bollinger %B and width, relative volume, ATR %, gap, Parabolic SAR state and bars since the last flip, candlestick pattern flags. From the market (6, using SPY): the S&P 500's 20-day return, its distance from its 200-day EMA, its volatility (ATR %), and the stock's strength against it over 5, 20 and 60 days. Everything is scaled by ATR or price so a $20 stock and a $900 stock look alike.
3. **Labels** (triple barrier): from the close, is +2 ATR hit before −1 ATR within 10 bars? Longs and shorts are labelled separately.
4. **Model**: a random forest (80 trees, depth 7, quantile-binned features), written in plain Rust. Training takes about 10 seconds and gives the same model for the same data.
5. **Validation**: walk-forward over three separate test years. Each is scored by a model trained only on earlier data, with an embargo gap so labels can't leak. The Quant's voting strength uses the AUC **averaged over the three years**, so one lucky year can't make it loud. The deployed model is then refit on everything.
6. **Backtest** on the latest unseen year, in R after 0.05% cost per side: every bar, rule-based breakouts, rules only when SPY is above its 200-day EMA, the ML top 10%, and rules filtered by ML, for both longs and shorts.

Results on 150 stocks (December 2026), each year tested on a model that never saw it:

| Test year | Long AUC | Short AUC | Rules: breakout, R/trade | ML top 10% long, R/trade | Rules + ML filter, R/trade |
|---|---|---|---|---|---|
| Oct 2023 – Nov 2024 | 0.517 | 0.553 | +0.31 | +0.32 | +0.27 |
| Nov 2024 – Nov 2025 | 0.516 | 0.533 | +0.18 | +0.15 | +0.34 |
| Nov 2025 – Nov 2026 | 0.543 | 0.537 | +0.17 | +0.21 | +0.18 |
| **Average** | **0.525** | **0.541** | | | |

Adding the market features raised long AUC in all three years, but only by 0.007 to 0.022. They did not make trading results consistently better. In the latest year alone the model looked much better (AUC 0.543, ML top 10% +0.21R against +0.14R without market features). The year before, its top 10% did worse (+0.15R against +0.23R). That is why the report shows every year and the Quant uses the average. The market features are now the model's top three, so it is partly timing the S&P 500 rather than picking stocks.

What this means:
- **The model on its own is weak.** It averages an AUC of 0.525, where 0.5 is a coin flip. Daily stock direction is hard to predict, and anyone claiming 70% win rates from SAR or candlestick agents should show their out-of-sample data.
- **The pool uses it as one vote among several**, mainly as a filter on rule-based breakouts.
- **A simple "only buy breakouts when SPY is above its 200-day EMA" rule did not help in any test year**, so the Risk Manager doesn't use it.
- **Shorts are blocked.** They lost money in the latest year, so the Risk Manager blocks them until a short strategy shows a profit out-of-sample.
- **Candlestick patterns did almost nothing.** SAR flips were mildly useful, and candlestick patterns (including the abandoned baby, which is rare on liquid daily charts) were nearly useless.

These numbers change with every retrain and market regime. Past results do not guarantee future ones.

```bash
tvscan train            # ~10 s: download, train, report, save
tvscan backtest         # show the report again
tvscan pool --all       # one cycle, every candidate and why
tvscan learn            # grade calls, update weights, show the track record
```

### Why not reinforcement learning or an LSTM?

Both need far more data than one market's daily bars to beat a well-validated simpler model, and both overfit easily: a backtest that looks great and then fails live. The design here learns in two safer ways. Supervised learning (the forest) is refreshed weekly and judged only on data it never saw. A bandit-style weight update learns which agents to trust from their real, graded calls. Both can be measured in the Learning tab.

---

## Install

### 1. Install Rust (one time)

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Open a new terminal afterwards, or run `source "$HOME/.cargo/env"`.

### 2. Build tvscan

```bash
git clone https://github.com/puneetk1/tvscan.git
cd tvscan
cargo build --release
```

The binary is `target/release/tvscan`. To run it from anywhere, install it:

```bash
cargo install --path .
```

This puts `tvscan` in `~/.cargo/bin`, which is already on your PATH.

### 3. Build the desktop app (optional)

```bash
./scripts/bundle-mac.sh --install
```

On Windows, in PowerShell: `.\scripts\package-windows.ps1` (see [Install on Windows](#install-on-windows)).

### 4. Set up an AI provider (optional, for the AI features)

Claude is the default; you can also use OpenAI, Gemini, other providers or a local model (see [AI analysis](#ai-analysis-claude-openai-gemini-or-a-local-model)). For Claude:

```bash
ant auth login   # or set ANTHROPIC_API_KEY, or paste a key into the app's Settings tab
```

`ant auth login` signs in through your browser with a Claude Console account, so you don't need to create an API key. If Claude Code warns that its own `/login` is expiring or has ended, run `/login` in Claude Code before you go on. Without any credentials, tvscan falls back to the Claude Code CLI (`claude -p`) if it is installed and logged in.

---

## Quick start

```bash
tvscan init                     # writes ./tvscan.toml with all options documented
tvscan scan                     # most active S&P 500 + NASDAQ-100 stocks
tvscan scan -p movers           # biggest % movers on heavy volume
tvscan watch -p movers          # live dashboard: chart + scan + news + alerts
tvscan chart                    # what is on my TradingView chart right now?
tvscan signal chart             # BUY/SELL/WATCH/AVOID for the chart's symbol, with levels
tvscan signal NVDA -t 1H --pine # 1-hour signal + a Pine Script for TradingView
tvscan movers                   # stocks that can move today, with catalysts and investor mood
tvscan analyze NVDA             # Claude's take: signal + news + analysts + web search + a skill
open /Applications/tvscan.app   # the desktop app
```

Example output:

```
scan movers  31 matches, showing 4  (318 ms)
┌───┬────────┬────────┬─────────┬─────────┬────────┬────────┬────────┬──────┬─────────────┬──────────┬───────────────────┬───────────┐
│ # ┆ Symbol ┆ Price  ┆ Chg%    ┆ Gap%    ┆ Volume ┆ RelVol ┆ MCap   ┆ RSI  ┆ Rating      ┆ Earnings ┆ Sector            ┆ Flags     │
╞═══╪════════╪════════╪═════════╪═════════╪════════╪════════╪════════╪══════╪═════════════╪══════════╪═══════════════════╪═══════════╡
│ 1 ┆ BIIB   ┆ 308.25 ┆ +18.71% ┆  +5.86% ┆   5.8M ┆   4.92 ┆ 45.57B ┆ 76.9 ┆ Strong Buy  ┆ Feb 17   ┆ Health Technology ┆ NEWS 52wH │
│ 2 ┆ FFIV   ┆ 391.90 ┆ +18.14% ┆  +7.32% ┆   2.9M ┆   3.81 ┆ 22.31B ┆ 66.0 ┆ Buy         ┆ Jan 26   ┆ Technology Svcs   ┆ NEWS      │
│ 3 ┆ DXCM   ┆  71.54 ┆ -15.92% ┆ -13.84% ┆  17.7M ┆   4.86 ┆ 26.68B ┆ 33.2 ┆ Strong Sell ┆ Feb 11   ┆ Health Technology ┆ NEWS      │
└───┴────────┴────────┴─────────┴─────────┴────────┴────────┴────────┴──────┴─────────────┴──────────┴───────────────────┴───────────┘
```

**Fits your window:** the table never wraps. In a narrow terminal it hides the least important columns first (Sector, then extra columns, Earnings, MCap, Gap%, Rating, RSI, Volume, RelVol). # / Symbol / Price / Chg% always stay. Set `TVSCAN_WIDTH=200` to force a width.

**Flags column:** `NEW` = just entered the scan (watch mode), `NEWS` = headline in the last `news_lookback_min` minutes, `EARN` = earnings within 7 days, `52wH` = within 2% of the 52-week high.

---

## Commands

| Command | What it does |
|---|---|
| `tvscan init [--global] [--force]` | Write a starter config to `./tvscan.toml` (or `~/.config/tvscan/config.toml` with `--global`). |
| `tvscan profiles` | List your scan profiles (`*` marks the default). |
| `tvscan scan [-p PROFILE] [flags]` | Run one scan and print a table. `--json` prints JSON, `--export file.csv/json` saves it. |
| `tvscan watch [-p PROFILE] [-i SECS] [flags]` | Live dashboard that refreshes every N seconds: the chart, scan results, alerts and news. Press Ctrl-C to quit. |
| `tvscan chart` | Find the TradingView chart tab (or open one) and print its symbol, price, indicators and the latest headlines. |
| `tvscan chart --set NVDA` | Switch the chart to another symbol. |
| `tvscan chart --watch 5` | Print the chart again every time it changes (checks every 5 s). |
| `tvscan news [SYMBOL] [-n 20] [--links]` | Market headlines, or headlines for one symbol. |
| `tvscan skills [FILTER]` | List the Claude skills installed on this computer and where the Claude CLI is. |
| `tvscan pool [--all] [--watch] [--json]` | Run the agent pool once (or every `interval_min` with `--watch`) and print proposals with every agent's vote. `--all` also shows passed candidates and why. |
| `tvscan train [-n 150]` | Train the Quant agent's random forest on 5 years of daily bars, print the out-of-sample report and backtest, save the model. |
| `tvscan backtest` | Show the saved model's out-of-sample report and backtest again. |
| `tvscan learn [--retrain]` | Grade past calls, update agent weights, print the track record; retrains the model if it is stale or with `--retrain`. |
| `tvscan signal [SYMBOL\|chart] [-t 1D\|1H\|15m\|5m] [--pine] [--json]` | Breakout signal: indicators, breakout/breakdown levels, support/resistance, avoid zones, entry/stop/target. `--pine` prints a TradingView Pine Script. |
| `tvscan movers [-n 20] [--ai] [--json]` | Stocks that can move today (earnings, deals, news, unusual activity) with investor mood. `--ai` adds Claude's morning brief. |
| `tvscan quant [TICKERS…] [--json] [--memory]` | Quant Lab: the research agents test six intraday strategies on each stock (default: the Quant Lab selection, or My stocks) and print today's plan. `--memory` shows the playbook, lessons and changelog. |
| `tvscan targets [--apply] [--session pre\|post] [--json]` | Today's intraday BUY / SHORT / WATCH signals, spread across sectors. `--apply` puts the picks into My stocks, replacing the previous automatic picks (your own stocks stay). |
| `tvscan stocks [add\|remove\|clear] [SYMBOLS]` | Show or change **My stocks**, your own list of tickers (commas or spaces: `tvscan stocks add AAPL nvda, MSFT`). |
| `tvscan plan [SYMBOLS] [--json]` | Trade plan for My stocks (or the symbols given): ENTER, UPCOMING, WAIT, STAY AWAY or EXIT, with entry, stop, target and trigger levels. |
| `tvscan analyze [SYMBOL\|chart] [-s SKILL] [-a "extra ask"] [--dry-run]` | Claude analysis of a stock (signal + headlines + analysts + web search + a skill). Prints a `VERDICT: BUY/SELL/WAIT/AVOID` and the reasons. |

Every command takes `-c/--config <file>`. Run `tvscan <command> --help` to see every flag.

### Watch-mode flags

| Flag | Meaning |
|---|---|
| `-i, --interval 15` | Refresh every 15 s (minimum 5). |
| `--no-chart` | Don't read the browser. |
| `--no-news` | Hide news. |
| `--follow` | Load the #1 result into your TradingView chart on each refresh. |
| `--export log.csv` | Append every refresh to a CSV file (or JSON Lines for `.json`). |

### Quick filter flags (work with `scan` and `watch`)

These override the selected profile for this run only:

```
--universe sp500,ndx100      --symbols AAPL,NVDA,TSLA
--min-price 10               --max-price 500
--min-volume 1000000         --min-rel-volume 1.5
--min-change 3               --max-change -3        (negative allowed)
--min-gap 2                  --min-mcap 50          (billions)
--min-rsi 50                 --max-rsi 70
--earnings-days 5            --near-high 3          (within 3% of the 52-week high)
--sort abs_change            --asc                  -l 30
```

Examples:

```bash
# NASDAQ-100 names up more than 3% today, best first
tvscan scan --universe ndx100 --min-change 3 --sort change

# Large caps down more than 4% on 2x volume
tvscan scan --min-mcap 100 --max-change -4 --min-rel-volume 2 --sort change --asc

# S&P 500 names reporting in the next 3 days, refreshed every minute
tvscan watch --universe sp500 --earnings-days 3 --sort earnings --asc -i 60

# My own list
tvscan watch --symbols AAPL,MSFT,NVDA,TSLA,AMD -i 10
```

---

## Breakout signals

`tvscan signal` (and the Analyze tab and the agent) work from daily, 1-hour, 15-minute or 5-minute bars:

| Indicator | Used for |
|---|---|
| EMA 20 / 50 / 200 | Trend direction and stacking. Price far above EMA20 (more than 3 ATR) means **extended**. |
| 20-bar high / low | **Breakout** level (close above the prior 20-bar high) and **breakdown** level. |
| Relative volume | A breakout needs at least 1.5x the 20-bar average volume. |
| RSI 14 | Momentum. 50–75 supports a breakout; overbought readings count against it. |
| MACD 12/26/9 | Momentum confirmation. |
| ADX 14 and Choppiness 14 | Trending or choppy. CHOP above 61.8 means range-bound, so avoid breakouts. |
| Bollinger Bands 20/2 | Squeeze and stretch. |
| ATR 14 | Stop distance and the "extended" test. |
| Pivots | Clustered support and resistance levels. |

The signal is one of **BUY BREAKOUT**, **SELL BREAKDOWN**, **WATCH** (close to triggering), **AVOID** (overbought, extended more than 3 ATR above EMA20, choppy, or earnings within 3 days) or **NEUTRAL**. It comes with a 0–100 score, the reasons, entry/stop/target (stop 1 ATR under the breakout level, or just under EMA20 when that is tighter; target at 2R), and **avoid zones** shown as shaded bands on the chart.

---

## Today's targets: intraday BUY and SHORT signals

The **Today's Targets** tab (and `tvscan targets`) looks for stocks with a reason to move today and gives each one an intraday signal:

| Signal | When |
|---|---|
| **BUY** | Good news and the price agrees: an earnings beat or raised outlook, an upgrade, an approval, a deal, with the stock up at least 0.75% pre-market or after hours (3% when there is no news). |
| **SHORT** | Bad news and the price agrees: earnings below expectations, a cut outlook, a downgrade, a regulator, probe or lawsuit, debt trouble, a share offering or dilution, with the stock down at least 0.75% (3% with no news). |
| **WATCH** | Earnings due today or tomorrow (stocks often drop hard on a miss, so wait for the number), or news and price that don't agree yet. |

Each card gives the reasons in plain words (with the headline and a link), a strength from 0 to 100, the sector, and how to trade it during the day: enter only on a break of the opening range, stop on the other side, out by the close. The picks come from the S&P 500 and NASDAQ-100, at most 2 per sector by default, so you get Finance, Health, Retail, Energy and the rest, not only tech. Your own stocks get signals too, shown under **Signals on My stocks** and as BUY / SHORT next to each stock on the dashboard.

**Automatic refresh.** On weekdays the list is rebuilt at 08:30 New York time (pre-market news and moves) and 16:20 (after the close, for earnings and news released after hours), and once when the app starts if the last refresh was missed. The new picks are added to **My stocks** marked AUTO; the previous automatic picks that are no longer targeted are taken out. Stocks you added yourself are never touched. Click 📌 **Keep** to make an automatic pick yours. Change the times, number of picks, picks per sector, or turn it off under **Settings → Today's targets** or in `[targets]` in the config.

The app has to be open for the automatic refresh. Without the app, schedule `tvscan targets --apply` yourself (cron or launchd on Mac, Task Scheduler on Windows).

These are rule-based signals from headlines, earnings, analysts and price moves, not investment advice. News can be wrong or already priced in: confirm on the chart before trading, and you place every trade yourself.

## Quant Lab: tested intraday plans from research agents

The **Quant Lab** tab (and `tvscan quant`) researches the stocks you pick from My stocks (click their names; "All of My stocks" is the default) and plans the session for each one.

**The agents.** Each one tests one published intraday strategy on the stock's own last ~60 trading days of 5-minute bars (Yahoo, delayed), with costs, and in several settings:

| Agent | Strategy | Source |
|---|---|---|
| Opening-Range | Breakout of the first 5, 15 or 30 minutes, in the direction that range closed; stop a fraction of the daily ATR; exit 15:55. Optionally only on "stocks in play" (opening volume above normal). | Zarattini, Barbon & Aziz (2024), *A Profitable Day Trading Strategy for the U.S. Equity Market* |
| Noise-Boundary | Trade when price leaves the "noise area" (open ± the average move by that time of day), checked every half hour, trailing stop at the boundary or VWAP. | Zarattini, Aziz & Barbon (2024, rev. 2025), *Beat the Market* |
| VWAP | Trade the side of VWAP from 10:00 or 10:30, exit on a close back through it. | Zarattini & Aziz (2023), *VWAP: The Holy Grail for Day Trading Systems* |
| Gap | Gaps of 1% or 2%: follow the gap on a break of the 15-minute range, or fade it back to yesterday's close. | Overnight-gap continuation and reversal studies |
| Close | At 15:30 trade with (momentum) or against (reversal) the move from yesterday's close to 10:00. | Gao, Han, Li & Zhou (2018), *Market Intraday Momentum*; end-of-day reversal studies |
| Mean-Reversion | Fade 5-minute RSI(2) extremes outside the Bollinger bands, exit at the middle band. | Connors-style short-term mean reversion |

Each agent writes down what it observed: win rate, average R, profit factor, the last 20 sessions against the whole period, whether longs or shorts work better (a side that loses is switched off for that stock), and whether another setting did better on that stock.

**The plan.** The lead agent ranks the strategies that have a positive, reliable record on the stock (enough trades, average above +0.05R, profit factor above 1.15, not falling apart in the last 20 sessions), weighted by what the agents have learned, and gives **BUY**, **SHORT**, **SETUP** (the side is decided at the open by the strategy's rule) or **NO TRADE**, with a confidence, the steps, entry, stop, target and exit time. Before the open the levels depend on the open, so the steps say exactly what to mark and where to enter; once the market is open the plans use today's bars and show **ARMED** (order levels set), **TRIGGERED** (in the trade) or **CLOSED**. Every day trade is flat by 15:55 New York time.

**Memory and learning** (`~/.config/tvscan/quant_memory.json`, shown under **Agents' memory & learning**):
- *Evidence*: every setting's backtested trades across all stocks studied; each run adds only sessions it has not counted yet.
- *Playbook*: the active setting of each strategy. It switches only when the evidence across all stocks says another setting is clearly better (at least 25 trades, shrunk toward zero), and every switch raises the **playbook version** and writes a changelog line. The plans always use the latest version.
- *Follow-ups*: every plan is checked after its session against what the stock actually did. A strategy whose live plans lose gets a lower weight; one whose plans win gets a higher weight (again with a version bump).
- *Lessons*, notes per stock, and a journal of every observation.

**When it runs.** On weekdays right after Today's targets (08:30 and 16:20 New York time by default), so the day's picks are included; once at startup if a run was missed; and whenever you press **Run research now**. Turn it off or change how many stocks it studies under **Settings → Quant Lab** or `[quant]` in the config.

R means multiples of the risk per share (entry to stop), after costs. Sixty days of delayed data is a small sample, and backtests flatter what live trading gets. This is research to help you decide, not investment advice: check the chart, size small, and place every trade yourself.

## ASX stocks (Australia)

tvscan scans and researches ASX stocks as well as US ones.

- **ASX trading tick box** (top of the Algo Trading and Day Trader tabs, one setting: `asx_mode = true` in the config). Ticked, both trade ASX stocks only. In the algo's own stock list a ticker without an exchange (`CBA`) means its ASX listing and US-exchange tickers are left out; from My stocks only tickers already marked ASX are used. The Day Trader scans ASX 300 movers (price floor capped at A$1 and volume floor at 300,000 shares a day) on Sydney hours: 10:00 open, first entry 10:15, last entry 15:15, flat by 15:50 (14:10 closes on Christmas Eve and New Year's Eve), with no after-hours trading, sized on the algo's A$ capital. Orders go to the ASX in AUD. The Day Trader takes live ASX 5-minute bars from a TradingView alert webhook (free ASX bars run 20 minutes late): the Pine script "tvscan ASX feed" on a TradingView account with live ASX data sends each closed bar of its 40 stocks to tvscan-web's `/tv/bars` (accepted only from TradingView's webhook addresses). In ASX mode it trades only stocks that feed covers; older bars come from Yahoo. The market never switches while a Day Trader trade is open: those trades are managed to the close first. The Day Trader's backtest gate keeps its last US result while ASX trading is on.
- **Write ASX stocks as `ASX:BHP` or `BHP.AX`.** A bare `BHP` means the US listing (here the NYSE ADR). ASX stocks are kept apart from US stocks everywhere: they are never looked up on NASDAQ or NYSE, so no agent uses a US namesake's prices, news or analyst data.
- **Scan profiles:** `asx_intraday` (stocks in play today), `asx_most_active`, `asx_movers` and `asx_gappers`, on the ASX 200 (`asx200`) or ASX 300 (`asx300`). Any profile can scan the ASX with `market = "asx"` or an ASX universe. Configs saved before this version get these profiles added automatically.
- **Quant Lab:** ASX stocks in My stocks are researched on ASX session times (10:00–16:00 Sydney, 72 five-minute bars; the 16:10 closing-auction bar is left out). Plans quote Sydney times and ASX price steps (half a cent under $2), and use a higher cost per side (0.05%). The ASX keeps its **own playbook** (`~/.config/tvscan/quant_memory_asx.json`), so what the agents learn on one market never changes the other.
- **Trade plans, Analyze and news** work with ASX codes (Yahoo `.AX` prices, TradingView ASX news).
- **Orders:** Interactive Brokers orders for ASX stocks go to the ASX in AUD, never to a US listing with the same code. Alpaca trades US stocks only and refuses ASX tickets.
- **US-only features** (Today's targets, movers, the agent pool's model, TipRanks) skip ASX stocks.

```bash
tvscan scan -p asx_intraday
tvscan quant ASX:BHP ASX:RMS SMI.AX
tvscan quant --memory --market asx
tvscan stocks add ASX:CBA
```

TradingView's ASX data is about 20 minutes delayed. The automatic Quant Lab runs at 08:30 and 16:20 New York time both fall before the 10:00 Sydney open, so ASX stocks get plans for their next session; press **Run research now** during the ASX session for live ARMED / TRIGGERED plans.

## Trade alerts and trade ideas

The **Alerts** tab collects one clear call per stock: **LONG or SHORT**, the entry, the stop, the target, the reward-to-risk, how to get out (for example "flat by 15:55 ET"), a confidence figure and the **track record** of the setup (for example "won 61% of 38 tested trades, avg +0.31R"). Each alert also lists its evidence, marked ▲ for long and ▼ for short. New alerts pop up in the notification area: Notification Centre on macOS, notifications on Windows.

Alerts come from:

- **Quant Lab:** a BUY / SHORT plan with levels. During the session the stocks with a plan are re-checked every 5 minutes, and you get an alert the moment a plan is armed or triggers.
- **Chart breakouts:** a stock in My stocks turns ENTER on its daily chart.
- **Agent pool:** trade proposals.
- **Algo:** every trade the auto-trader opens, and every close.
- **Trade ideas:** you ask about a stock.

**Ask about a stock.** Type any ticker or company (`NVDA`, `Tesla`, `ASX:BHP`) and press **Get trade idea**. tvscan looks at the stock from every angle and makes one call: LONG, SHORT or NO TRADE. It weighs:

- **Chart:** daily breakout or breakdown, trend, RSI, ADX and ATR.
- **Strategy tests:** every algo strategy replayed on the stock's last two years, and what each one says now. Strategies that held up count more.
- **Intraday:** the Quant Lab's study of 60 days of 5-minute bars.
- **News and investor mood:** headline tone and catalysts.
- **Earnings:** a report within 3 days lowers the confidence.
- **Analysts:** consensus rating and average price target.
- **Volume:** heavy buying or selling today.

Where the Quant Lab's intraday plan agrees with the call, the idea uses its levels. Otherwise it uses the best agreeing strategy's levels, or a stop 1.5 ATR away and a target at 2R. **Open order ticket** fills in the Trade tab for you to review. **Ask Claude for a second opinion** sends the whole case to your AI provider.

```bash
tvscan idea NVDA
tvscan idea ASX:BHP
```

Pick the sources, set a minimum confidence and turn notifications on or off under **Alert settings** on the Alerts tab, or in `[alerts]` in the config. If notifications don't show on macOS, allow them under **System Settings → Notifications**.

## Algo trading: strategies, backtests and the auto-trader

The **Algo Trading** tab trades a set amount on its own.

1. **Money and limits:** set the amount, the mode, the most positions at once, the most one trade may lose at its stop (% of the amount) and the daily loss limit.
2. **Stocks:** My stocks, or a list of your own.
3. **Strategies:** tick one or more from the library. Each one shows what it does, its exact rules and where it works best.
4. **Backtest:** replays every strategy on your stocks over the **last 1 or 2 years**, after costs, with an equity chart. A strategy is **validated** when it meets all three conditions:
   - it made money in the first two thirds of the period **and** in the last third (data it could not have been tuned on);
   - its profit factor is at least 1.1;
   - it made enough trades.

   Up to three validated strategies are **★ recommended**. **Use recommended** selects them.
5. **Start:** the algo checks every 30 seconds, then opens and closes trades by itself.

| Strategy | Style | Bars |
|---|---|---|
| EMA trend follower (20/50) | Trend following | Daily |
| 20-day breakout (Turtle) | Breakout | Daily |
| RSI(2) pullback (Connors) | Mean reversion | Daily |
| Bollinger band reversion | Mean reversion | Daily |
| MACD momentum | Momentum | Daily |
| Supertrend (ATR trailing stop) | Trend following | Daily |
| Opening-hour breakout | Intraday breakout | Hourly, flat by the close |
| Gap and go | Intraday momentum | Hourly, flat by the close |
| IBS reversion (Internal Bar Strength) | Mean reversion, long only | Daily |
| Double Seven (Connors) | Mean reversion, long only | Daily |
| Turn of the month | Seasonal, long only | Daily |

**The three newest strategies, tested (11 Dec 2026, after costs).** On 30 NASDAQ-100 stocks plus QQQ, Turn of the month was ★ recommended over both the last 1 and 2 years (profit factor 1.57 and 1.37), IBS was ★ recommended over 2 years and profitable over 1, and Double Seven was validated over 2 years and profitable over 1. On 20 large ASX stocks and ETFs none of them, and none of the older strategies, held up over 2 years; the hourly Opening-hour breakout and Gap and go lost money on the ASX in both periods. Four other candidates (NR7 breakout, Keltner breakout, volatility squeeze and an hourly VWAP trend) lost money on both markets and were left out. Past results do not guarantee future ones: backtest on your own stocks before trading.

Daily strategies are tested on 3 years of daily bars, one of them for warm-up. Intraday strategies use Yahoo's 730 days of hourly bars.

**Modes:**

- **Simulated:** fills at live prices inside tvscan, with no broker and no money.
- **Paper account:** real orders to Alpaca paper or an IBKR paper account through IB Gateway. It refuses a live account.
- **Live money:** only after you type `LIVE` on the tab to switch it on.

**Safety rules,** enforced in the trading engine:

- Every trade has a stop: a bracket order at the broker in regular hours, or watched by tvscan in the pre-market and after hours.
- Position size is cut so a stop-out loses no more than your limit.
- After the daily loss limit it closes everything and stops for the day.
- Intraday trades close 10 minutes before the close.
- It never trades a stock you already hold at the broker, and it only closes positions it opened itself.
- **Close all algo positions** flattens everything at once.

**When it trades:**

- Every 30 seconds it reads live prices, checks the stops and targets of open positions, then runs each strategy on each stock.
- Daily strategies use the last completed daily close, and each close is acted on once. In the regular session that is from 9:35 ET. With **pre-market and after hours** switched on (section 1, US stocks only), it acts from 16:15 ET on the day's close, or in the pre-market from 4:00 ET. A signal that arrives before its window opens waits for it.
- Hourly strategies trade in the regular session only.
- In the pre-market and after hours, brokers take limit orders only and do not trigger stop orders, so the algo sends a plain limit order and watches the stop and target itself. Keep tvscan open while it holds such a position.
- An entry order that has not filled after 30 minutes is cancelled, and no position is recorded.

**Live board:** the top of the tab shows every stock × strategy. For each one it shows the live price (pre-market or after-hours price in those hours), what the strategy reads now (RSI, bands, Supertrend line and how far away), whether there is a signal, and what the algo will do next. It also shows the market phase and when the next session opens. While the algo is stopped, the board is a preview of what it would do. Each row also has a **Call** (STRONG BUY / BUY / SELL / STRONG SELL when there is a signal, strong when TradingView's technical rating agrees; WAIT or HOLD otherwise), the side the strategy **can go** (long, short or either, which depends on the trend), the planned **entry, stop and target** (an entry marked `~` is approximate because the trigger is an indicator, not a price), and the stock's TradingView technical rating with the analysts' consensus on hover.

The algo runs while tvscan is open. Its positions and trade log are kept in `~/.config/tvscan/algo_state.json`.

```bash
tvscan algo --list                          # the strategy library
tvscan algo AAPL MSFT ASX:BHP --years 2     # backtest every strategy
tvscan algo NVDA --strategies rsi2,donchian --years 1
```

Backtests flatter what live trading gets, and none of this is investment advice. Run it in Simulated mode, then on a paper account, before you use real money.

## Today's movers and investor mood

`tvscan movers` and the **Today's Movers** tab scan the S&P 500 + NASDAQ-100 for:

- **Earnings** reported in the last day or due in the next 36 hours
- **Deals** (M&A, buyouts, spin-offs), **analyst** upgrades/downgrades/targets, **regulatory or legal** news (FDA, SEC, DOJ, lawsuits, tariffs), **guidance**, **product/contract** wins, insider and macro news
- **Unusual activity:** pre-market move, gap, % change and relative volume

Each stock gets a score, a main catalyst, the reasons, recent headlines and an **investor mood** from −100 to +100 (Bearish → Mixed → Bullish). The mood blends headline tone (45%), the analyst consensus from TradingView (35%: buy/hold/sell counts and the average target) and the move itself (20%). Ask Claude (the `--ai` flag or **✨ AI morning brief**) for a ranked brief that also searches the web for what investors are saying.

In `[daily]` in the config you set the automatic run time (`time_et = "08:45"`, New York time, weekdays), the universe, how many results, and whether to request the AI brief automatically.

---

## News sources

Built in: **TradingView** (market and per-symbol), **Yahoo Finance** per-stock RSS, **CNBC**, **MarketWatch**, **Nasdaq**. Add more in the app's News tab, or in the config:

```toml
[[news_sources]]
name = "Reuters Business"
kind = "rss"                 # "tradingview" or "rss" (RSS and Atom both work)
url = "https://example.com/business/rss"
enabled = true

[[news_sources]]
name = "Yahoo Finance (per stock)"
kind = "rss"
url = "https://feeds.finance.yahoo.com/rss/2.0/headline?s={symbol}&region=US&lang=en-US"   # {symbol} = per-stock feed
enabled = true
```

Tickers in headlines are detected (`$NVDA`, `(NVDA)`, `NASDAQ: NVDA`…) and matched to your scan universe. When you look up one stock, market-wide feeds only contribute headlines that name it.

---

## AI analysis: Claude, OpenAI, Gemini or a local model

The AI analyst (**✨ AI analysis**), the morning brief, the chart agent's confirmations and the agent pool's Strategist can use any of these. Pick one in **Settings > AI provider**:

| Provider | Key | Default address | Notes |
|---|---|---|---|
| **Anthropic (Claude)** | `ANTHROPIC_API_KEY` or saved key | `https://api.anthropic.com/v1` | Default. Adaptive thinking, effort and **web search** for what investors are saying, with source links. Without a key it uses `ant auth login`, then the Claude Code CLI. |
| **OpenAI** | `OPENAI_API_KEY` | `https://api.openai.com/v1` | Effort is sent as `reasoning_effort`. |
| **Google Gemini** | `GEMINI_API_KEY` | Gemini's OpenAI-compatible endpoint | |
| **xAI (Grok)**, **DeepSeek**, **Mistral**, **Groq** | `XAI_API_KEY`, `DEEPSEEK_API_KEY`, `MISTRAL_API_KEY`, `GROQ_API_KEY` | each provider's own | |
| **OpenRouter** | `OPENROUTER_API_KEY` | `https://openrouter.ai/api/v1` | Hundreds of models behind one key. |
| **Ollama** (local) | none | `http://localhost:11434/v1` | Runs on your Mac or PC: install Ollama, then e.g. `ollama pull llama3.1`. |
| **LM Studio** (local) | none | `http://localhost:1234/v1` | Start LM Studio's local server and load a model. |
| **Other OpenAI-compatible API** | `AI_API_KEY` (optional) | your server | vLLM, llama.cpp server, LocalAI, a company gateway, a model on another machine… |

How to set it up in the app:

1. Choose the **Provider**. tvscan fills in its address and a suggested model.
2. Paste the **API key** and click **Save to Keychain** (**Save to Credential Manager** on Windows). Local providers need no key. Keys are saved per provider, so you can switch back and forth.
3. Click **List models** and pick one, or type a model name.
4. Click **Test connection**. It sends a one-line prompt and shows the reply and how long it took.
5. Click **Save settings**.

To use a server on another computer, or a proxy, put its address in **API address**, for example `http://192.168.1.20:11434/v1`.

tvscan sends the model a compact JSON snapshot: quote, signal, indicators, levels, the last 10 bars, headlines, analyst consensus and mood, plus the chosen skill's `SKILL.md` as extra instructions (skills work with every provider). The model answers with `VERDICT: BUY | SELL | WAIT | AVOID`, then the setup, levels, catalysts, investor sentiment and risks. Web search is Claude only; other providers answer from the data tvscan sends. Local models are free and private but usually less sharp than the large hosted ones.

```toml
[ai]
provider = "anthropic"          # anthropic | openai | gemini | xai | deepseek | mistral | groq | openrouter | ollama | lmstudio | custom
base_url = ""                   # "" = provider default
model = "claude-opus-5-5"
effort = "medium"               # low | medium | high | xhigh | max
web_search = true               # Claude only
skill = "tradingview-breakout-alerts"
auto_agent = true               # run the chart agent in the app
agent_interval_min = 2
agent_uses_claude = false       # ask the AI to confirm each BUY/SELL the agent finds
```

The command line uses the same settings: `tvscan analyze NVDA` runs through whichever provider is set.

---

## My stocks and trade plans

Add your own tickers on the Dashboard (the **My stocks** strip: type `AAPL, NVDA msft` and press Enter) or with `tvscan stocks add`. They are saved in `[general] watchlist` in your config. Your stocks then:

- show in the scan table with a **MINE** badge, and **Scan only these** (or profile **My stocks**, `tvscan scan -p my_stocks`) scans just them;
- always appear in **Today's Movers** with a **MY STOCK** badge, even on a quiet day;
- get their own headlines on the **News** tab (**My stocks headlines**, **Only My stocks**);
- are watched by the agent pool's Scout.

Every stock in the app gets a **trade plan** from its daily chart, refreshed in the background:

| Plan | Meaning |
|---|---|
| **ENTER** | A breakout fired: entry, stop and target are shown. |
| **UPCOMING** | A setup is forming (near the breakout level, a squeeze, earnings in 3–10 days). Shows the trigger price and how far away it is. |
| **WAIT** | Nothing to do yet. |
| **STAY AWAY** | Earnings within 2 days, choppy, overextended, thin volume, a downtrend, or already below support. Says what has to change. |
| **EXIT** | Broke down: holders should get out below the level shown. |

Hover a plan tag for the full plan. The Analyze tab shows it in a box, and **Trade this plan** appears only on an ENTER. The plans are rules, not advice.

---

## Trading with Interactive Brokers

tvscan connects to **IB Gateway** or **Trader Workstation (TWS)** through their socket API (the default), or to the **Client Portal Gateway** web server.

### IB Gateway / TWS (recommended)

1. Start IB Gateway (the **Trade (IBKR)** tab has a **Start IB Gateway** button) and log in there with your own username and password. Use a **paper** login first. tvscan never sees your password.
2. In IB Gateway, go to **Configure > Settings > API > Settings**: tick **Enable ActiveX and Socket Clients**, keep `127.0.0.1` in **Trusted IPs**, and untick **Read-Only API** if you want to place orders.
3. tvscan checks ports 4001 (Gateway live), 4002 (Gateway paper), 7496 (TWS live) and 7497 (TWS paper) every 20 seconds and connects to whichever is open. You can also set host, port and client id on the tab (`[ibkr] tws_host`, `tws_port`, `tws_client_id`). The client id (default 77) must differ from other programs on the same gateway.
4. Your accounts, positions and open orders appear. `DU…` accounts are marked **PAPER**, anything else **LIVE MONEY**.
5. Fill in the ticket, or click **Trade this plan** on the Analyze tab, then **Review order…**. Check the summary, tick the confirmation box and click **Place order**.

### Client Portal Gateway (web)

Pick **Client Portal Gateway (web)** on the Trade tab (or `[ibkr] mode = "web"`). Download it from IBKR, start it with `bin/run.sh root/conf.yaml`, log in at <https://localhost:5000>, then click **Connect / refresh**. On a Mac, AirPlay Receiver also uses port 5000: turn it off in System Settings > General > AirDrop & Handoff, or change the gateway's `listenPort`.

Bracket orders send the entry plus a take-profit limit and a stop-loss as children, cancelling each other.

**tvscan never places an order on its own.** The AI agent and Claude only suggest trades.

---

## Other brokers (Alpaca and more)

On the **Trade** tab, pick the broker at the top.

- **Alpaca**: create API keys in your Alpaca dashboard (paper keys first), paste the key ID and secret on the Trade tab and click **Save to Keychain** (**Save to Credential Manager** on Windows). They go into your macOS Keychain or Windows Credential Manager (or set `ALPACA_KEY_ID` / `ALPACA_SECRET_KEY`). Switch between **Paper** and **Live** with the toggle; each has its own keys. You see the account, positions and open orders, and orders go through the same review and confirm step as IBKR. A stop-loss plus a take-profit is sent as a bracket order; just one of them as a one-triggers-other order.
- **Other brokers** (Schwab, Fidelity, E*TRADE, Robinhood, Webull, moomoo, tastytrade, Tradier, Firstrade, or any URL): tvscan has no API connection to these. It builds and checks the order, copies it to the clipboard and opens the broker's site, where you place it yourself.

Saved in `[broker]` in the config file (`kind = "ibkr" | "alpaca" | "other"`).

---

## TipRanks analyst data

tvscan uses TipRanks' official API (its MCP server at `https://mcp.tipranks.com/mcp/`) with your own key. It does not log in to the TipRanks website or scrape it.

1. Get a key at <https://mcp.tipranks.com/dev/keys> while signed in to your TipRanks account (Premium or Ultimate).
2. Paste it in **Settings > TipRanks** and click **Save to Keychain** (or set `TIPRANKS_API_KEY`).
3. On the Analyze tab click **Load TipRanks** (or tick *Load TipRanks data automatically when I open a stock* in Settings, 2 calls per stock). The **Stock Ideas** tab loads lists on demand.

Each lookup uses API calls from your monthly quota (about 100 on Premium, 200 on Ultimate), so tvscan only calls when you ask, caches results in memory for a few hours (`[tipranks] cache_hours`), and shows your remaining usage. Per TipRanks' terms the data is shown with "Data by TipRanks", kept in memory only, and never used to train or grade the agents.

Without a key you still get TradingView's analyst consensus, average price target, earnings date and time, and expected EPS and revenue.

---

## Customising scans

`tvscan init` writes a fully commented `tvscan.toml`. tvscan looks for its config in this order:

1. `--config <path>`
2. `./tvscan.toml`
3. `~/.config/tvscan/config.toml`
4. built-in defaults (the same file as [`tvscan.example.toml`](tvscan.example.toml))

### A profile

```toml
[profiles.momentum]
description          = "Strong trend, heavy volume, near highs"
universe             = ["sp500", "ndx100"]   # sp500 | ndx100 | dow30 | all | custom
min_price            = 20
max_price            = 1000
min_volume           = 1_000_000
min_rel_volume       = 1.5        # 1.5x the 10-day average
min_change_pct       = 1
min_market_cap_b     = 10         # $10B+
above_sma50          = true
above_sma200         = true
min_rsi              = 55
max_rsi              = 80
within_pct_of_52w_high = 5
earnings_within_days = 30
min_rating           = 0.1        # TradingView technical rating: Buy or better
sectors              = ["Electronic Technology", "Technology Services"]
exclude              = ["TSLA"]
sort_by              = "rel_volume"
sort_desc            = true
limit                = 25
extra_columns        = ["VWAP", "ATR", "Perf.W"]
```

Run it with `tvscan scan -p momentum` or `tvscan watch -p momentum`. Set `default_profile = "momentum"` under `[general]` to make it the default.

### All filter fields

| Field | Meaning |
|---|---|
| `universe` | Any of `sp500`, `ndx100`, `dow30`, `all` (every US stock), `custom` (uses `symbols`). Several lists are combined. |
| `symbols` | Your tickers, for `custom`. |
| `min_price`, `max_price` | Last price. |
| `min_volume`, `min_avg_volume` | Today's volume / 10-day average volume. |
| `min_rel_volume` | Today's volume ÷ the 10-day average. |
| `min_change_pct`, `max_change_pct` | Today's % change. |
| `min_abs_change_pct` | Moved at least this much, up or down. |
| `min_gap_pct`, `max_gap_pct` | Opening gap %. |
| `min_premarket_change_pct`, `max_premarket_change_pct` | Pre-market % change. |
| `min_market_cap_b`, `max_market_cap_b` | Market cap in billions of dollars. |
| `min_pe`, `max_pe` | P/E (TTM). |
| `min_rsi`, `max_rsi` | Daily RSI(14). |
| `above_sma50`, `above_sma200`, `above_ema20` | `true` = price above the average, `false` = below. |
| `within_pct_of_52w_high`, `within_pct_of_52w_low` | Distance from the 52-week extremes. |
| `earnings_within_days` | Next earnings date between today and N days out. |
| `min_rating`, `max_rating` | TradingView technical rating, from -1 (strong sell) to +1 (strong buy). |
| `sectors`, `exclude` | Include only these sectors / drop these tickers. |
| `sort_by` | `volume`, `change`, `abs_change`, `rel_volume`, `gap`, `market_cap`, `rsi`, `price`, `earnings`, `rating`, `premarket`, or any TradingView field. |
| `sort_desc`, `limit` | Sort direction and number of rows. |
| `extra_filters` | Raw TradingView screener filters (see below). |
| `extra_columns` | Extra TradingView fields to show as columns. |

### Anything else: raw TradingView filters

Any field from TradingView's stock screener works in `extra_filters`:

```toml
extra_filters = [
  { left = "close",       operation = "greater",       right = "VWAP" },        # above VWAP
  { left = "MACD.macd",   operation = "crosses_above", right = "MACD.signal" }, # MACD bullish cross
  { left = "Perf.W",      operation = "greater",       right = 5 },             # up 5%+ this week
  { left = "dividend_yield_recent", operation = "egreater", right = 2 },
]
```

Operations: `greater`, `egreater` (>=), `less`, `eless` (<=), `equal`, `nequal`, `in_range`, `not_in_range`, `crosses`, `crosses_above`, `crosses_below`. `right` can be a number, a list or another field name.

Useful field names: `close`, `open`, `high`, `low`, `volume`, `VWAP`, `ATR`, `ADX`, `RSI`, `RSI7`, `Stoch.K`, `MACD.macd`, `MACD.signal`, `EMA5/10/20/50/100/200`, `SMA5…SMA200`, `BB.upper`, `BB.lower`, `Perf.W`, `Perf.1M`, `Perf.3M`, `Perf.YTD`, `Volatility.D`, `beta_1_year`, `price_earnings_ttm`, `earnings_per_share_diluted_ttm`, `dividend_yield_recent`, `float_shares_outstanding`, `Recommend.All`, `Recommend.MA`, `Recommend.Other`.

---

## Price-level alerts

Add levels to the config. Watch mode checks them on every refresh and alerts once when each level is crossed:

```toml
[[levels]]
symbol = "NVDA"
above  = 160.0
note   = "Breakout over resistance"

[[levels]]
symbol = "TSLA"
below  = 400.0
note   = "Lost support"
```

Alerts show in the **Alerts** panel and, if `notify = true`, as a desktop notification with a terminal bell. The watch dashboard also alerts when:

- a stock **enters** the scan (`NEW`), and
- a **new headline** appears for a stock in the scan.

---

## Reading the TradingView chart

`tvscan chart` and `tvscan watch` use AppleScript to look through the tabs of running browsers (Chrome, Brave, Edge, Arc, Safari) for a `tradingview.com/chart` page. If none is open and `auto_open = true`, it opens `chart_url` in the browser set in `[browser]` (or your default browser) and waits for the tab.

From the tab title it reads the **symbol, exchange, last price and % change** (for example `SNDK 101.12 ▲ +12.27% NASDAQ`). It then adds the full scanner snapshot (volume, relative volume, RSI, SMA50/200, 52-week high, ATR, rating, earnings date) and the latest headlines.

**First run:** macOS asks whether your terminal may control the browser. Click **OK**. If you clicked "Don't Allow", turn it back on in **System Settings → Privacy & Security → Automation**.

**Optional: read the chart legend (OHLC and indicator values).** Set `read_js = true` under `[browser]`, then:

- Chrome / Brave / Edge: menu **View → Developer → Allow JavaScript from Apple Events**
- Safari: **Settings → Advanced → Show features for web developers**, then **Develop → Allow JavaScript from Apple Events**

---

## Using Claude skills

tvscan finds every installed skill (any folder with a `SKILL.md`) in:

- `~/.claude/skills` and `~/.claude/plugins` (Claude Code)
- `~/Library/Application Support/Claude/local-agent-mode-sessions` (skills and plugins added in the Claude desktop app)
- `./.claude/skills` and any folders in `[claude] skill_dirs`

```bash
tvscan skills                     # list them
tvscan skills trader              # filter
```

`tvscan analyze` (and **✨ AI analysis** in the app) gathers the signal, the latest headlines, the analyst consensus and the investor mood for the symbol, adds the skill's `SKILL.md` to Claude's system prompt, and calls the Claude API (see [AI analysis](#ai-analysis-claude-openai-gemini-or-a-local-model)), or the Claude Code CLI if no API credentials are set.

```bash
tvscan analyze chart                                  # whatever is on your chart, default skill
tvscan analyze NVDA -s trader-news                    # why is it moving?
tvscan analyze AAPL -s trader-analyst                 # earnings breakdown
tvscan analyze TSLA -s tradingview-breakout-alerts -a "Also suggest alert levels"
tvscan analyze MSFT -s intraday-trading-playbook --dry-run   # show the prompt only
```

Settings (in `tvscan.toml`):

```toml
[claude]
bin = ""                                   # empty = auto-detect
default_skill = "tradingview-breakout-alerts"
extra_args = ["--model", "claude-opus-5-5"]  # any extra `claude` CLI flags
prompt_template = """ ... {symbol} ... {context} ... """
```

The CLI must be logged in. If you see `Not logged in · Please run /login`, run `claude` once in a terminal and type `/login`, or set `ANTHROPIC_API_KEY`. If the CLI isn't on your PATH, tvscan uses the copy bundled with the Claude desktop app; set `bin` to use a different one.

---

## Exporting results

```bash
tvscan scan -p breakout --export breakout.csv        # one snapshot
tvscan scan -p breakout --json > breakout.json
tvscan watch -p movers --export movers-log.csv       # appends every refresh, with a timestamp
tvscan watch -p movers --export movers-log.json      # JSON Lines, one refresh per line
```

---

### Ask AI on every tab

Press **Ask AI** at the top right to open a chat panel beside any tab. Each question carries what is on the tab you are on (the scan, Quant Lab plans, the Order flow chart with its candles, delta, VWAP, value area, big-trader zones, current plan and every long / short signal, positions and orders, alerts, the auto-trader's state and backtests, and so on), a summary of your setup (My stocks, broker and mode, algo-trading settings, alerts, Quant Lab and AI settings) and the trading playbook the app runs on: the order-flow rules, the algo strategies, the risk rules and the glossary.

The AI answers as a trading coach. It quotes the numbers on your screen and never makes prices up, works through trend, VWAP, who is in control and which rule applies, and says when the honest answer is to wait. For a trade it gives LONG, SHORT or WAIT, the entry trigger, stop-loss, both targets, reward / risk, a position-size example, how to manage the trade and what would cancel it. It explains every piece of jargon in plain words, so someone who has never traded can follow. Follow-ups remember the last six answers. API keys, account numbers and TipRanks data are never sent. If no Claude key is saved, the panel says so and links to Settings.

### Order flow: when to go long or short

The **Order flow** page reads estimated footprint candles, the volume profile, VWAP and big-trader zones, and turns fixed order-flow rules into a trade plan, intraday (1–30 minute candles) or interday (daily candles).

- **The plan box** at the top says LONG, SHORT or WAIT, with the entry, stop-loss, target 1, target 2 and reward / risk. Hover any box for what it means.
- **How to take this trade, step by step**: type how many dollars you are willing to lose and it lists every step: wait for the trigger, the order to place and how many shares, where the stop-loss goes, selling half at target 1 and moving the stop to break-even, selling the rest at target 2, and when to get out early.
- **On the chart**: a ▲ LONG or ▼ SHORT marker under or over each candle where a set-up appeared, outlined green if it reached a target, red if it was stopped out and grey if it never triggered, with dashed entry, stop and target lines for as long as the trade lasted. To the right of the last candle, the current plan is drawn as a box: green is the profit zone (entry to target 2), red is the loss zone (entry to the stop), with an arrow toward the target. Hover a marker for the set-up, its levels and what happened.
- **Long and short signals on this chart**: a table of every set-up the rules gave on these candles and how it played out. Each one only used what was known at that candle.
- **New to trading?** A glossary explains every term on the page: long, short, entry, stop-loss, targets, reward / risk, position size, delta, imbalances, POC, value area, VWAP, absorption, liquidity and more.
- **✨ Explain with AI** opens Ask AI and has it walk through the chart and the plan in plain words.

From the terminal: `tvscan flow NVDA` (add `--interday` for daily candles, `--json` for everything, signals included).

## Troubleshooting

| Problem | Fix |
|---|---|
| `could not read Google Chrome tabs` | Allow your terminal under System Settings → Privacy & Security → Automation. |
| Chart symbol is wrong | tvscan reads the tab title. Make sure the chart tab is the first TradingView chart tab, or close the others. |
| `scanner error` | TradingView may be rate-limiting you. Use a longer `-i` interval. Check field names in `extra_filters`. |
| Empty scan | Filters are too strict, or the market is closed and fields like `gap` or `premarket_change` are empty. |
| `Claude Code CLI not found` | Install it (see [Install](#install)) or set `[claude] bin`. |
| `Not logged in` from Claude | Run `ant auth login` (or set `ANTHROPIC_API_KEY`, or save a key in the app's Settings). The CLI fallback needs `claude` then `/login`. |
| "tvscan can't be opened" | Right-click tvscan.app, choose **Open**, then **Open**. |
| Agent shows no chart | Open a chart on tradingview.com. Allow tvscan under System Settings → Privacy & Security → Automation. |
| IBKR "Not connected" | Start the Client Portal Gateway and log in at https://localhost:5000 first. |
| IBKR orders rejected | Check the account has trading permissions for US stocks and market data; try a paper account. |

---

## Project layout

```
scripts/bundle-mac.sh   builds tvscan.app and the .dmg
scripts/package-windows.ps1  builds the Windows .zip and installer (packaging/windows/tvscan.iss)
.github/workflows/build.yml  builds Windows and Mac on GitHub; a v* tag publishes a release
src/
  bin/tvscan-app.rs  desktop app (egui): tabs, background agent, daily scheduler, brokers
  bin/tvscan-chart.rs live TradingView chart window (WebView helper)
  app_ui/      desktop app tabs: Alerts, Algo Trading, the Ask AI panel
  main.rs      CLI, watch loop, alerts, export
  bars.rs      Yahoo price history (1D / 1H / 15m / 5m)
  indicators.rs EMA, RSI, MACD, ATR, ADX, CHOP, Bollinger, pivots
  signals.rs   breakout/breakdown signal, levels, avoid zones, Pine Script export
  movers.rs    daily "can move today" scan
  quant.rs     Quant Lab: six strategy agents, 5-minute backtests, today's plans, learning memory
  alerts.rs    trade alerts (LONG / SHORT, entry, stop, target, evidence) and trade ideas
  algo.rs      algo strategy library, 1-2 year backtester, live strategy signals
  autotrade.rs auto-trader: sizing, stops, daily loss limit, broker orders
  targets.rs   today's targets: intraday BUY / SHORT / WATCH signals, sector spread, auto-refresh of My stocks
  sentiment.rs catalyst tagging, headline tone, analyst consensus, investor mood
  feeds.rs     news sources (TradingView + RSS/Atom)
  research.rs  everything about one stock, fetched concurrently
  ai.rs        AI client: Anthropic Messages + OpenAI-compatible providers, local models, CLI fallback
  ibkr.rs      IBKR Client Portal Gateway client
  platform.rs  macOS / Windows differences (links, notifications, key storage)
  alpaca.rs    Alpaca trading API client, other-broker list
  tipranks.rs  TipRanks API client (analysts, earnings, stock ideas)
  sectors.rs   friendly categories built on TradingView sectors
  pool.rs      six-agent pool, worker slots, journal, Learner (weights + grading)
  ml.rs        features, triple-barrier labels, random forest, walk-forward training
  backtest.rs  out-of-sample strategy comparison
  patterns.rs  Parabolic SAR and candlestick patterns
  config.rs    config file + profile model
  scanner.rs   TradingView screener client and filter builder
  news.rs      TradingView headlines
  browser.rs   find/open/read the TradingView chart (AppleScript)
  skills.rs    Claude skill discovery + Claude Code CLI runner
  display.rs   tables and formatting
tvscan.example.toml   documented default config (also built into the binary)
```

Run the tests with `cargo test`.

## License

MIT
