//! Directory of brokers tvscan knows about: how it connects to each one, which markets it
//! covers, and what you set up on your side.
//!
//! Three ways to connect:
//! - **Direct (API)**: tvscan reads the account and sends orders you confirm (and the
//!   auto-trader, after you press Start). Interactive Brokers, Alpaca, moomoo, Tiger, Saxo.
//! - **Prepared order**: the broker has no trading API for customers. tvscan builds and checks
//!   the order (size, stop, target, max loss), copies it and opens the broker's trading page so
//!   you place it there. CommSec, nabtrade, CMC Invest, SelfWealth, Stake, Robinhood, …
//!
//! Every connection follows the same rules: nothing is ordered without your confirmation
//! (except the auto-trader after Start), keys and logins stay in the system keychain or in the
//! broker's own app, and the auto-trader never touches positions it did not open.

/// How tvscan talks to a broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Link {
    /// Orders go straight to the broker through its API.
    Api,
    /// No customer trading API: tvscan prepares the order, you place it in the broker's app.
    Prepared,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct Broker {
    /// Config key ("ibkr", "moomoo", "other:CommSec" style for prepared ones).
    pub key: &'static str,
    pub name: &'static str,
    /// "AU", "US" or "Global".
    pub region: &'static str,
    pub link: Link,
    /// Markets tvscan can trade there: US and/or ASX shares.
    pub us: bool,
    pub asx: bool,
    /// Has a practice (paper / simulated) account for testing.
    pub paper: bool,
    /// One line on what you need, e.g. "IB Gateway running and logged in".
    pub needs: &'static str,
    /// Page to open: the trading page (prepared) or the developer / API page (direct).
    pub url: &'static str,
}

impl Broker {
    pub fn markets(&self) -> String {
        match (self.us, self.asx) {
            (true, true) => "US + ASX".into(),
            (true, false) => "US".into(),
            (false, true) => "ASX".into(),
            _ => "–".into(),
        }
    }
}

const fn api(key: &'static str, name: &'static str, region: &'static str, us: bool, asx: bool, paper: bool, needs: &'static str, url: &'static str) -> Broker {
    Broker { key, name, region, link: Link::Api, us, asx, paper, needs, url }
}

const fn prep(name: &'static str, region: &'static str, us: bool, asx: bool, url: &'static str) -> Broker {
    Broker { key: "other", name, region, link: Link::Prepared, us, asx, paper: false, needs: "Log in to the broker's app or website; tvscan prepares and copies the order.", url }
}

/// Every broker in the picker, direct ones first.
pub const BROKERS: &[Broker] = &[
    api("ibkr", "Interactive Brokers", "Global", true, true, true, "IB Gateway or Trader Workstation running and logged in on this Mac.", "https://www.interactivebrokers.com.au/en/trading/ib-api.php"),
    api("moomoo", "moomoo", "Global", true, true, true, "Sign in once on moomoo's own page in your browser and tick the account tvscan may use. No stop/target attached by the API.", "https://open.moomoo.com/"),
    api("tiger", "Tiger Brokers", "Global", true, true, true, "Open API switched on in your Tiger account: your Tiger ID, account number and private key.", "https://www.itiger.com/openapi/info"),
    api("saxo", "Saxo", "Global", true, true, true, "A free app on developer.saxo (its App Key), then sign in on Saxo's page. Australian (Totality) accounts reportedly lost API access in 2025.", "https://www.developer.saxo/accounts/sim/signup"),
    api("alpaca", "Alpaca", "US", true, false, true, "API key id and secret from your Alpaca dashboard (paper keys are separate).", "https://app.alpaca.markets/"),
    // Australia: no customer trading API.
    prep("CommSec", "AU", true, true, "https://www2.commsec.com.au/"),
    prep("nabtrade", "AU", true, true, "https://www.nabtrade.com.au/"),
    prep("CMC Invest", "AU", true, true, "https://www.cmcinvest.com/en-au/"),
    prep("CMC Markets (CFDs)", "AU", true, true, "https://www.cmcmarkets.com/en-au/"),
    prep("SelfWealth", "AU", true, true, "https://www.selfwealth.com.au/"),
    prep("Stake", "AU", true, true, "https://hellostake.com/au"),
    prep("Superhero", "AU", true, true, "https://www.superhero.com.au/"),
    prep("Pearler", "AU", true, true, "https://pearler.com/"),
    prep("Bell Direct", "AU", false, true, "https://www.belldirect.com.au/"),
    prep("Westpac Share Trading", "AU", true, true, "https://www.westpac.com.au/personal-banking/share-trading/"),
    prep("ANZ Share Investing", "AU", true, true, "https://www.anz.com.au/personal/investing-super/share-investing/"),
    prep("Webull Australia", "AU", true, true, "https://www.webull.com.au/"),
    // US.
    prep("Robinhood", "US", true, false, "https://robinhood.com/"),
    prep("Charles Schwab / thinkorswim", "US", true, false, "https://client.schwab.com/app/trade/tom/"),
    prep("Fidelity", "US", true, false, "https://digital.fidelity.com/ftgw/digital/trade-equity"),
    prep("E*TRADE", "US", true, false, "https://us.etrade.com/etx/hw/v2/accountshome"),
    prep("Webull (US)", "US", true, false, "https://app.webull.com/trade"),
    prep("tastytrade", "US", true, false, "https://trade.tastytrade.com/"),
    prep("Tradier", "US", true, false, "https://dash.tradier.com/"),
    prep("Firstrade", "US", true, false, "https://invest.firstrade.com/"),
];

/// The directory entry for a config `kind` (and, for prepared orders, the broker's name).
pub fn find(kind: &str, other_name: &str) -> Option<&'static Broker> {
    if kind == "other" {
        BROKERS.iter().find(|b| b.link == Link::Prepared && b.name == other_name)
    } else {
        BROKERS.iter().find(|b| b.key == kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory() {
        assert_eq!(find("ibkr", "").unwrap().link, Link::Api);
        assert_eq!(find("other", "CommSec").unwrap().link, Link::Prepared);
        assert!(find("other", "Nope").is_none());
        // Every direct broker has a unique key; prepared ones share "other".
        let mut keys: Vec<&str> = BROKERS.iter().filter(|b| b.link == Link::Api).map(|b| b.key).collect();
        let n = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), n);
    }
}

/// One of the API brokers added beside IBKR and Alpaca, behind one interface.
#[derive(Clone)]
pub enum Api {
    Moomoo(crate::moomoo::Moomoo),
    Tiger(crate::tiger::Tiger),
    Saxo(crate::saxo::Saxo),
}

impl Api {
    /// The connection for the broker set on the Trade tab, if it is one of these.
    /// `manual`: orders are confirmed by a person (false for the auto-trader).
    pub fn from_cfg(http: &reqwest::Client, c: &crate::config::BrokerCfg, manual: bool) -> Option<Result<Api, String>> {
        Some(match c.kind.as_str() {
            "moomoo" => crate::moomoo::Moomoo::new(http.clone(), c.moomoo_paper).map(Api::Moomoo),
            "tiger" => crate::tiger::Tiger::new(http.clone(), c).map(Api::Tiger),
            "saxo" => crate::saxo::Saxo::new(http.clone(), c.saxo_live, manual).map(Api::Saxo),
            _ => return None,
        })
    }
    pub fn paper(&self) -> bool {
        match self {
            Api::Moomoo(m) => m.paper,
            Api::Tiger(t) => t.paper(),
            Api::Saxo(s) => !s.live,
        }
    }
    pub fn name(&self) -> String {
        let p = if self.paper() { "paper" } else { "LIVE" };
        match self {
            Api::Moomoo(_) => format!("moomoo {p}"),
            Api::Tiger(_) => format!("Tiger {p}"),
            Api::Saxo(_) => format!("Saxo {}", if self.paper() { "SIM" } else { "LIVE" }),
        }
    }
    /// Can a stop-loss / take-profit ride along with the entry order?
    pub fn brackets(&self) -> bool {
        !matches!(self, Api::Moomoo(_))
    }
    pub async fn summary(&self) -> anyhow::Result<String> {
        match self {
            Api::Moomoo(m) => m.summary().await,
            Api::Tiger(t) => t.summary().await,
            Api::Saxo(s) => s.summary().await,
        }
    }
    pub async fn positions(&self) -> anyhow::Result<Vec<crate::ibkr::Position>> {
        match self {
            Api::Moomoo(m) => m.positions().await,
            Api::Tiger(t) => t.positions().await,
            Api::Saxo(s) => s.positions().await,
        }
    }
    pub async fn orders(&self) -> anyhow::Result<Vec<crate::ibkr::LiveOrder>> {
        match self {
            Api::Moomoo(m) => m.orders().await,
            Api::Tiger(t) => t.orders().await,
            Api::Saxo(s) => s.orders().await,
        }
    }
    pub async fn place(&self, t: &crate::ibkr::Ticket) -> anyhow::Result<crate::ibkr::Outcome> {
        if crate::futures::is_future(&t.symbol) {
            anyhow::bail!("{} can't trade futures in tvscan: connect IB Gateway or TWS for futures", self.name());
        }
        match self {
            Api::Moomoo(m) => m.place(t).await,
            Api::Tiger(x) => x.place(t).await,
            Api::Saxo(s) => s.place(t).await,
        }
    }
    pub async fn cancel(&self, id: &str) -> anyhow::Result<()> {
        match self {
            Api::Moomoo(m) => m.cancel(id).await,
            Api::Tiger(t) => t.cancel(id).await,
            Api::Saxo(s) => s.cancel(id).await,
        }
    }
}
