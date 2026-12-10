//! Orders & positions: connection panels for moomoo, Tiger Brokers and Saxo.
//! You enter your own ids and keys and sign in on the broker's own page; tvscan keeps secrets
//! in the system keychain only.

use super::*;

impl App {
    pub(crate) fn ui_api_broker_connect(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        match self.edit.broker.kind.as_str() {
            "moomoo" => self.ui_moomoo(ui, ctx),
            "tiger" => self.ui_tiger(ui, ctx),
            "saxo" => self.ui_saxo(ui, ctx),
            _ => {}
        }
    }

    fn save_broker(&mut self) {
        self.cfg.lock().unwrap().broker = self.edit.broker.clone();
        let _ = self.cfg().save_user();
        let mut g = lock(&self.s);
        g.ib_status = None;
        g.ib_positions.clear();
        g.ib_orders.clear();
    }

    /// Run a browser sign-in in the background, then load the account.
    fn sign_in_task<F>(&self, ctx: &egui::Context, who: &'static str, f: F)
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let (s, c2) = (self.s.clone(), ctx.clone());
        {
            let mut g = lock(&s);
            g.busy.ibkr = true;
            g.ib_msg = format!("Finish signing in to {who} in your browser (waiting up to 5 minutes)…");
        }
        self.spawn(async move {
            let r = f.await;
            let mut g = lock(&s);
            g.busy.ibkr = false;
            g.ib_msg = match r {
                Ok(_) => format!("Signed in to {who}. Press Connect / refresh."),
                Err(e) => format!("{who} sign-in failed: {e:#}"),
            };
            c2.request_repaint();
        });
    }

    fn busy_spinner(&self, ui: &mut egui::Ui) {
        if lock(&self.s).busy.ibkr {
            ui.spinner();
        }
    }

    fn ui_moomoo(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(RichText::new(
            "Step 1: pick Paper or Live. Step 2: Sign in. moomoo's own page opens in your browser: log in there and tick the account(s) tvscan may use. \
             Step 3: Connect. moomoo's API can't attach a stop or target to an order: for manual orders set them in the moomoo app; the auto-trader watches its stops itself while tvscan is open.",
        ).weak());
        ui.horizontal_wrapped(|ui| {
            let before = self.edit.broker.moomoo_paper;
            ui.selectable_value(&mut self.edit.broker.moomoo_paper, true, "Paper (simulated, US only)");
            ui.selectable_value(&mut self.edit.broker.moomoo_paper, false, RichText::new("Live money").color(RED));
            if before != self.edit.broker.moomoo_paper {
                self.save_broker();
            }
            ui.separator();
            let signed = tvscan::moomoo::signed_in();
            ui.label(if signed { RichText::new("● signed in").color(GREEN) } else { RichText::new("● not signed in").color(RED) });
            if ui.button(if signed { "Sign in again" } else { "Sign in to moomoo" }).on_hover_text("Opens moomoo's sign-in page in your browser. tvscan never sees your password.").clicked() {
                let http = self.sc.http().clone();
                self.sign_in_task(ctx, "moomoo", async move { tvscan::moomoo::sign_in(&http).await });
            }
            if signed && ui.small_button("Sign out").clicked() {
                tvscan::moomoo::sign_out();
                self.save_broker();
            }
            if ui.button("Connect / refresh").clicked() {
                self.api_refresh(ctx);
            }
            self.busy_spinner(ui);
            ui.hyperlink_to("moomoo OpenAPI", "https://open.moomoo.com/");
        });
        ui.label(RichText::new("ASX orders through moomoo's API are not confirmed by moomoo's documentation: try a small order first, or use the moomoo app for ASX.").small().color(AMBER));
    }

    fn ui_tiger(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(RichText::new(
            "On developer.itigerup.com (log in with your Tiger account): register as a developer, then copy your Tiger ID and account number, \
             and click Generate Key and copy the private key (private_key_pk8). Use the 17-digit paper account number to practise first. \
             ASX needs a Prime account, and paper accounts can't trade ASX.",
        ).weak());
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Tiger ID");
            changed |= ui.add(egui::TextEdit::singleline(&mut self.edit.broker.tiger_id).desired_width(110.0).hint_text("2015…")).lost_focus();
            ui.label("Account");
            changed |= ui.add(egui::TextEdit::singleline(&mut self.edit.broker.tiger_account).desired_width(170.0).hint_text("live or 17-digit paper")).lost_focus();
            let a = &self.edit.broker.tiger_account;
            if !a.is_empty() {
                if a.len() >= 17 && a.chars().all(|c| c.is_ascii_digit()) {
                    chip(ui, "paper", PURPLE);
                } else {
                    chip(ui, "LIVE", RED);
                }
            }
        });
        if changed {
            self.save_broker();
        }
        let has = tvscan::tiger::private_key().is_some();
        ui.horizontal_wrapped(|ui| {
            ui.label("Private key");
            ui.add(egui::TextEdit::singleline(&mut self.tiger_key_input).password(true).desired_width(260.0).hint_text(if has { "saved in keychain" } else { "paste private_key_pk8" }));
            if ui.button(format!("Save to {}", tvscan::platform::KEY_STORE_SHORT)).clicked() {
                match tvscan::tiger::save_private_key(&self.tiger_key_input) {
                    Ok(_) => {
                        self.tiger_key_input.clear();
                        self.api_refresh(ctx);
                    }
                    Err(e) => lock(&self.s).ib_msg = format!("Could not save the key: {e:#}"),
                }
            }
            if ui.button("Connect / refresh").clicked() {
                self.api_refresh(ctx);
            }
            self.busy_spinner(ui);
            ui.hyperlink_to("Tiger developer page", "https://developer.itigerup.com/profile");
        });
    }

    fn ui_saxo(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(RichText::new(
            "On developer.saxo: create a free SIM account and an app with grant type PKCE, redirect URL http://localhost/tvscan, and trading allowed. \
             Paste its App Key here and sign in. For live money, request a LIVE app on the same site once SIM works.",
        ).weak());
        ui.label(RichText::new("Saxo Australia became Totality in Aug 2025 and reportedly turned off API access for Australian accounts. SIM works for everyone; LIVE needs a direct Saxo account with API access.").small().color(AMBER));
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            let before = self.edit.broker.saxo_live;
            ui.selectable_value(&mut self.edit.broker.saxo_live, false, "SIM (practice)");
            ui.selectable_value(&mut self.edit.broker.saxo_live, true, RichText::new("LIVE money").color(RED));
            changed |= before != self.edit.broker.saxo_live;
            ui.label("App Key");
            changed |= ui.add(egui::TextEdit::singleline(&mut self.edit.broker.saxo_app_key).desired_width(240.0).hint_text("from developer.saxo")).lost_focus();
            ui.label("Redirect");
            changed |= ui.add(egui::TextEdit::singleline(&mut self.edit.broker.saxo_redirect).desired_width(220.0)).lost_focus();
        });
        if changed {
            self.save_broker();
        }
        ui.horizontal_wrapped(|ui| {
            let live = self.edit.broker.saxo_live;
            let signed = tvscan::saxo::signed_in(live);
            ui.label(if signed { RichText::new("● signed in").color(GREEN) } else { RichText::new("● not signed in").color(RED) });
            if ui.button(if signed { "Sign in again" } else { "Sign in to Saxo" }).on_hover_text("Opens Saxo's sign-in page in your browser. tvscan never sees your password.").clicked() {
                let (http, key, redir) = (self.sc.http().clone(), self.edit.broker.saxo_app_key.clone(), self.edit.broker.saxo_redirect.clone());
                self.sign_in_task(ctx, "Saxo", async move { tvscan::saxo::sign_in(&http, &key, &redir, live).await });
            }
            if signed && ui.small_button("Sign out").clicked() {
                tvscan::saxo::sign_out(live);
                self.save_broker();
            }
            if ui.button("Connect / refresh").clicked() {
                self.api_refresh(ctx);
            }
            self.busy_spinner(ui);
            ui.hyperlink_to("developer.saxo", "https://www.developer.saxo/openapi/appmanagement");
        });
    }
}
