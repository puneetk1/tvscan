# tvscan: core engine upgrade and autonomous agents (plan, December 2026)

This plan comes from a full read of the engine (v0.9.5, commit ca52b0f) plus research on published intraday strategies, prop-firm risk rules and multi-agent LLM trading systems.

The account behind tvscan is **live IBKR money**. So the order of work is fixed:

1. Make execution safe.
2. Make the evidence honest.
3. Make the agents autonomous.

No edge survives an engine that can leave a position without a stop.

---

## 1. Where the engine stands

### Strong already
- **Day Trader (`daytrade.rs`)**:
  - pure `decide` / `Step` logic;
  - order-id and fill tracking (`place_tracked`);
  - partial fills, and steps confirmed twice before acting;
  - early-close aware;
  - a backtest gate before a setup goes live;
  - a daily loss limit, a profit lock and a losing-streak stop.
- **Quant Lab (`quant.rs`)**: the right strategy families (ORB, noise boundary, VWAP, gap, last half hour, RSI(2)), with memory and forward grading.
- **ML (`ml.rs`)**: walk-forward with an embargo, and honest about a weak AUC (0.525).
- **LLM layer (`ai.rs`)**: many providers, a daily budget, a response cache and prompt caching.

### Must fix (verified in code)

| # | Problem | Where | Risk |
|---|---|---|---|
| S1 | The Algo `close()` cancels the stop and target, *then* sends the exit. If the exit fails, the position is left with no stop. | autotrade.rs:658-688 | Naked live position |
| S2 | The Algo sells its planned `p.qty`, not the filled quantity. A partial entry fill followed by a close opens an unintended short. | autotrade.rs:663-683 | Unintended short |
| S3 | The Algo uses `Tws::place`: a 4 s timeout is logged as "rejected", but the bracket may be live at IBKR and is then untracked. | autotrade.rs:1411, tws.rs:455 | Orphan position, never flattened |
| S4 | The Algo cancels **every** order in the symbol from every client, including your manual orders and the Day Trader's stops. | autotrade.rs:664, 1076 | Strips other stops |
| S5 | The Algo uses a fixed 16:00 close and ignores early closes. **Thu 24 Dec closes at 13:00.** | market.rs:94, autotrade.rs:148, algo.rs:1301 | Held past the close |
| S6 | `algo_state.json` is written non-atomically, and a bad parse starts from empty state. A crash between sending an order and saving can lead to duplicate orders. | autotrade.rs:361-368 | Forgotten positions |
| S7 | A partial `Tws::orders` list on timeout makes a working entry look unfilled, and it is dropped. | tws.rs:262, autotrade.rs:1081 | Orphan order |
| S8 | No PDT check, no account NetLiq or buying power, no cross-engine risk cap, no global kill switch, no auto-reconnect. | — | Limits can be exceeded |
| S9 | The Day Trader is briefly naked while closing (cancel, then escalating close, 30-60 s). | daytrade.rs:1362-1387 | Short naked window |

### Evidence is weaker than it looks
- **Quant Lab confidence is in-sample.** The strategy, side and variant are chosen and then scored on the same 60 days. That is 32 variants × 2 sides with no deflation, and the eligibility floor is n ≥ 6 (quant.rs:1383-1518).
- **Fills are optimistic.** On the entry bar a stop triggers only on a close through it (quant.rs:396-408). Stops fill at the exact price. The cost is 2 bp per side.
- **The noise-boundary R calculation is inconsistent** (quant.rs:556-562).
- **Look-ahead and skew.** The SPY regime is keyed by UTC day, which is look-ahead for ASX (ml.rs:93). Live inference sees a partial bar. Top-decile thresholds come from the test set (backtest.rs:91).
- **The "agent pool" is a daily, 10-day swing system.** It runs on weekends too. Its journal overwrites each `symbol:day` every 15 minutes (pool.rs:621), and its open cap ignores today's proposals (pool.rs:589).
- **The LLM cache almost never hits**, because `as_of: now()` is in the prompt (research.rs:72).

---

## 2. Target design: agents around a deterministic core

Research consensus (TradingAgents, FinMem, FINSABER, "Profit Mirage"): LLM agents add no edge in honest backtests. They are slow (seconds), they invent numbers, and their reported results suffer from look-ahead.

So:
- **Code computes every number and makes every order decision.**
- **LLMs read text and explain.** Their output is bounded to *veto* or *conviction ≤ 1.0* and has a timeout. If it times out, the system proceeds as if there were no LLM input.

### Runtime
- **Event bus.** A new `src/bus.rs` built on tokio, which the app already runs:
  - `broadcast<Event>` for facts;
  - `watch` for the latest `SessionPhase`, `Regime` and `RiskBudget`;
  - one `mpsc<Cmd>` inbox per agent.
- **Supervision.** Each agent implements `async fn run(self, bus)` and runs under a `JoinSet` supervisor with restart and backoff.
- **Persistence.** One SQLite writer task replaces the global mutex. Every event is mirrored to the `events` table. New tables:
  - `proposals`, `outcomes` and `agent_weights`, which replace `journal.json`;
  - `beliefs`, a per-symbol blackboard.

### Agent roster

| # | Agent | Kind | Job | Session |
|---|---|---|---|---|
| 1 | **Clock** | code | Publishes the session phase (premarket, open, midday, power hour, close, post, overnight) for US and ASX, including early closes and holidays. Every agent is gated by it. | always |
| 2 | **Data Integrity** | code | Checks bars and quotes for staleness, gaps and time-zone errors, comparing Yahoo/TradingView with IBKR. Halts trading on bad data. | in session |
| 3 | **Regime** | code (+LLM one-liner) | Reads VIX level and VIX/VIX3M, SPY/QQQ 5m trend against VWAP, ADX, Choppiness, efficiency ratio and RSP/SPY breadth. Outputs `trend`, `chop` or `stress` plus a size multiplier. | every 5 min |
| 4 | **Stocks-in-Play Scout** | code | Scans S&P 1500 premarket. Ranks by opening-5m relative volume × ATR%, with liquidity floors. Keeps the top 20 (Zarattini-Barbon-Aziz). | 08:00-10:00 |
| 5 | **Catalyst Analyst** | LLM (Haiku) + EDGAR | Classifies each name's catalyst: earnings, guidance, M&A, analyst, none. Can veto or tag a name, never create a trade. Results are cached per headline. | premarket and on news |
| 6 | **Key Levels** | code | Premarket high/low, prior-day high/low/close, opening range, VWAP ±σ, anchored VWAP, POC. Used as stops and targets. | on bar close |
| 7 | **Strategy Engines** | code | ORB (5m), noise boundary, VWAP trend, gap go/fade, last-half-hour momentum, regime-gated mean reversion. Each emits a `Signal` with entry, stop, target and expiry. | on bar close |
| 8 | **Signal Reviewer** | LLM (optional) | Bull/bear check against the catalyst. Can only lower conviction or skip. Has a 10 s timeout. | per signal |
| 9 | **Risk Manager** | code, cannot be overridden | Applies all limits in §3. Its veto is final. | every signal |
| 10 | **Execution** | code | One order lifecycle for both engines: `place_tracked`, orderRef `tvscan:<engine>:<id>`, fill-based quantity and price, never naked, reconcile at start. | always |
| 11 | **Position Monitor / Kill Switch** | code | Stop to breakeven at +1R, ⅓ off at 1.5R, ATR trailing stop, flat by close (early-close aware), a watchdog on the IB Gateway connection, the global kill switch. | in session |
| 12 | **Journal and Post-mortem** | code stats + LLM write-up | Graded R per trade, slippage in R, commissions, mistake tags, a daily report. | after close |
| 13 | **Research / Validation** | code (+LLM proposals) | Walk-forward, Deflated Sharpe, PBO. Proposes parameter changes. Only validated changes ship, and **you approve each promotion** to paper, then quarter size, then full size. | overnight and weekends |
| 14 | **LLM Gateway** | code | Priority queue, atomic budget reservation, feature-hash cache keys, Haiku for triage and escalation to larger models, the Batches API for post-market work. | always |

### A US trading day (ET)

| Time | What happens |
|---|---|
| **04:00-09:25** | Scout, Catalyst and Key Levels build the day's in-play list. One batched LLM brief. Regime sets the day's size multiplier. |
| **09:30-09:35** | No entries. The opening range forms. |
| **09:35-10:30** | ORB and gap engines on 1m/5m bar closes. Risk is tightest here. |
| **10:30-11:30** | VWAP trend, and noise-boundary checks every half hour. |
| **11:30-13:30** | Lunch: no new momentum entries. Mean reversion only if Regime says chop. |
| **13:30-15:30** | Continuation setups. |
| **15:30-15:50** | Last-half-hour momentum only, and only when VIX is above 20. |
| **15:50-15:55** | Flat by close. On early-close days this moves to 12:50-12:55. |
| **16:00-17:00** | Grade, journal, update agent weights by context (role × phase × regime). |
| **Overnight** | Retrain, walk-forward, research proposals, daily swing pool. |

---

## 3. Risk rules (Risk Manager defaults, all configurable)

| Rule | Default |
|---|---|
| Risk per trade | 0.5% of IBKR NetLiq (not a config number) |
| Daily loss limit | 2% NetLiq or 3R, whichever comes first. Hitting it flattens both engines and disarms them until tomorrow. |
| Weekly loss limit | 5% |
| Losing streak | Stop after 3 losses in a row, or after giving back 50% of the day's peak profit |
| Trade count | Max 6 trades a day, max 2 attempts per symbol |
| Open risk | Max 2% total. Positions with correlation ρ > 0.7, or in the same sector, count as one position. |
| Size caps | ≤ 1% of the symbol's average daily volume, ≤ 20% of NetLiq per name |
| Spread | Skip when the spread is above 0.15% or above 0.1R |
| Shorts | Must be shortable, with no short-sale restriction (SSR) day |
| PDT | Count day trades when NetLiq < $25k |
| Events | ±15 min around FOMC and CPI: no entries |
| Size scaling | Regime multiplier: stress × 0.5. After a losing week: × 0.5. |

---

## 4. Honest validation (gate for every strategy)

- **Walk-forward:** choose on days [0..k], score on [k..n], rolling. Confidence comes from the out-of-sample mean R, deflated by the number of variants tried.
- **Realistic fills:**
  - intrabar stop on the entry bar;
  - slippage = max(1 tick, ½ spread, 0.05 × ATR5m);
  - IBKR per-share commission.
- **Promotion criteria:**
  - ≥ 200 out-of-sample trades;
  - net profit factor ≥ 1.3;
  - Deflated Sharpe ≥ 0.95;
  - survives 2× costs and parameters ±20%.
- **Path to full size:**
  1. ≥ 2 months or ≥ 60 trades on IBKR paper, with paper slippage within 25% of the model.
  2. Quarter size for 1 month.
  3. Full size.
- **Live kill rule:** stop a strategy if its drawdown exceeds 1.5× the backtest maximum, or its rolling 50-trade expectancy falls below 0.
- **More history:** persist the 5m bars already archived in `bars`, so tests are not capped at Yahoo's 60 days.

---

## 5. Phases

| Phase | Scope | Size |
|---|---|---|
| **1. Safety (do first, before 24 Dec)** | Fix S1-S7: early close in autotrade; never-naked close; fill-based quantity; `place_tracked` plus orderRef; cancel only our own orders; atomic state; a complete order list or no action. Tests for each. | 1-2 days |
| **2. Risk core** | Shared `risk.rs` pre-trade gate with IBKR account data (NetLiq, P&L, PDT, shortable, spread), a cross-engine cap, a global kill switch, auto-reconnect and a watchdog. | 2-3 days |
| **3. Bus and Clock** | `bus.rs`, a supervisor, the Clock agent, a single SQLite writer; Day Trader and Algo emit and consume events. | 3-4 days |
| **4. Edge** | Regime agent, Stocks-in-Play scout, Key Levels, walk-forward Quant Lab, realistic fills, intraday grading. | 1-2 weeks |
| **5. LLM agents** | LLM Gateway, Catalyst Analyst (with EDGAR 8-Ks), Signal Reviewer, Journal and Post-mortem, Research proposals. | 1 week |
| **6a. Engine (Dec 2026)** | `score.rs` multi-factor entry score (skip/shrink only, learned per setup from graded trades), live IBKR bid/ask for the spread check (`Tws::quote`), archived 5m bars merged into backtests, fill-based targets and entry-bar target rule in all simulators, ASX regime (^AXJO, ^AXVI, MVW.AX). | done |
| **6. Paper run** | 2+ months on IBKR paper against the promotion gates, before any live size. | calendar time |

**What this can and can't promise.** The plan can make tvscan trade with a professional's discipline: a fixed process, hard limits, honest statistics and daily review. It can't promise a profit every day. Even good intraday systems have losing days and weeks. The published ORB edge comes from a few large winners with win rates below 50%. Some headline results, such as VWAP trend, did not survive independent replication with costs. Profitability has to be shown on paper with this engine before money goes behind it.
