# tvscan review: usability, duplicates and trade timing (December 2026)

A review of the desktop app from a trader's point of view. Section 1 lists what was wrong. Section 2 lists what changed in this round. Section 3 lists what is still worth doing.

## 1. What was wrong

### Layout
- There were 14 tabs in one row. On a laptop screen the row wrapped onto two lines, and part of it fell off the screen.
- The tabs were in no particular order. Intraday tools, multi-day tools, settings-like pages and the broker sat side by side.
- Page titles didn't match the tab names, for example *Dashboard* opened "Live scanner".
- Most pages opened with a long paragraph of explanation before any data.
- Several pages were empty until something was set up or run, and said so only in small grey text.

### Duplicates
- **One stock was researched in four places:** Analyze, AI Agent, Alerts › Get trade idea, and the agents in the pool. They each fetched their own data, so the same stock could show different plans.
- **The daily trade plan appeared in seven places:** the Dashboard, My stocks, Today's Targets, Movers, News, Analyze and AI Agent.
- **Movers and Today's Targets were two tabs for one job.** Targets is built from the Movers scan.
- **Agent Pool and Learning were two tabs for one system.** They use the same agents, the same journal and the same model.

### Trade timing
Each recommendation is one of three kinds, and the app rarely said which:

| Kind | Where | Hold rule in the code | Shown before? |
|---|---|---|---|
| Intraday | Today's Targets, Quant Lab, hourly algo strategies | Flat by 15:55 ET | Yes |
| Daily plan | Dashboard, My stocks, Movers, News, Analyze, AI Agent | **None.** The only exit was "holders exit on a close below X". | No |
| About 10 trading days | Agent Pool | The agents grade each idea 10 daily bars later, with a 2 ATR target and a 1 ATR stop. | Only on the Learning tab |

Contradictions:
- An Agent Pool alert said "re-check before the close", but the pool's horizon is 10 days.
- A Today's Targets card (intraday) also showed the stock's daily plan, with no label saying which was which.
- "Trade this plan" and "Review trade" sent multi-day plans to the order ticket as **DAY** orders. A DAY order would have cancelled the stop and target at the end of the first session.

## 2. What changed

### Layout
- **Left menu instead of a row of tabs.**
  - It is grouped the way a trading day runs: Market › Intraday › Research › Trade › Agents, with Settings at the bottom.
  - It scrolls, and folds to icons when the window is narrower than 1180 px. You can also fold or unfold it with « / ».
- **Top bar:**
  - the page title;
  - an **INTRADAY** or **SWING** badge saying what kind of trades the page gives;
  - US and ASX market status, with the time to the next session on hover;
  - Ask AI, and the theme switch.
- **Fewer top-level pages, 14 down to 11.** Related pages share one menu entry, with buttons at the top of the page to switch between them:
  - **Today:** Intraday targets and Movers & mood.
  - **Stock research:** Browse & ask the AI, and Full chart analysis.
  - **Agent pool:** Agents at work, and How they learn.
- **Page text:**
  - Headings that repeated the top bar are gone.
  - The long explanations are folded under "How this page works", so the data comes first.

### Trade timing
Every daily-chart plan now carries a hold rule (`plan::hold_rule`):

| Kind | Hold rule | Order type |
|---|---|---|
| Swing | Up to 10 trading days. Out at the stop, the target, a daily close below the exit level, or after 10 days. | GTC |
| Intraday | Same day. Flat before the close. | DAY |

Where the hold rule now appears:
- the plan tooltip everywhere;
- the Scanner's entry/stop/target column;
- Full chart analysis (a **How long** row);
- Stock research (a SWING chip);
- Agent pool proposals (a SWING chip);
- chart-breakout and agent-pool alerts.

Other timing fixes:
- Agent pool alerts no longer say "re-check before the close".
- Today's intraday cards label the daily plan as "multi-day plan".
- "Trade this plan" and "Review trade" now set GTC for swing plans and DAY for intraday ones.
- The order ticket shows the holding rule of the plan that filled it.

## 3. Still worth doing

1. **One research engine per stock.**
   - Analyze, the AI agent, Get trade idea and the pool should share one cached `research::run` result per stock and timeframe, for about 5 minutes.
   - That would make them faster and stop one stock showing different numbers in different places.
2. **A real time exit for swing trades.**
   - Today "after 10 days" is advice.
   - The order ticket could add a reminder alert on day 10.
   - The auto-trader could close swing positions after N days for the EMA, Turtle, MACD and Supertrend strategies, which have no time limit today.
3. **Proper stop and target prices on intraday Targets.** Today they are only described in words ("below the range low"). Once the opening range is known, show the actual prices and an "Open ticket" button, as Quant Lab does.
4. **A narrower Scanner table.** It has 16 columns. Move Gap %, RelVol and Category into a hover or an expandable row, so it fits 1280 px without scrolling sideways.
5. **One Settings page for everything.**
   - Agent, pool and alert settings live inside their own pages; Settings holds the rest.
   - Keep quick toggles on the pages, but list every setting in Settings too.
6. **First-run checklist.** A short "Get started" card listing the steps still missing: add stocks, AI key, broker, TipRanks key. Each step links to the right place, so no page is a mystery when it is empty.
