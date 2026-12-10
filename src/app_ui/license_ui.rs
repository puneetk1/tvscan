//! Licence page (users: trial, request, activate) and the owner's Admin panel (issue and
//! extend licences), plus the Rekognition brand marks used across the app.

use super::*;
use tvscan::license::{self, Status};

pub(crate) const BRAND_NAVY: Color32 = Color32::from_rgb(27, 42, 94);
pub(crate) const BRAND_SKY: Color32 = Color32::from_rgb(79, 195, 247);
pub(crate) const BRAND_BLUE: Color32 = Color32::from_rgb(59, 130, 246);

#[derive(Default)]
pub(crate) struct LicUi {
    shield: Option<egui::TextureHandle>,
    name: String,
    email: String,
    key: String,
    msg: Option<(bool, String)>,
    // Owner's admin panel.
    admin: Option<bool>,
    req: String,
    a_name: String,
    a_email: String,
    a_machine: String,
    a_months: Option<u32>,
    a_months_set: bool,
    a_out: String,
    a_msg: Option<(bool, String)>,
}

fn load_png(bytes: &[u8]) -> egui::ColorImage {
    let img = image::load_from_memory(bytes).map(|i| i.to_rgba8()).unwrap_or_else(|_| image::RgbaImage::new(1, 1));
    egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw())
}

/// Thin sky-to-blue line, as under the Rekognition wordmark.
pub(crate) fn brand_rule(ui: &mut egui::Ui, width: f32, thick: f32) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(width, thick), egui::Sense::hover());
    let mut mesh = egui::Mesh::default();
    let i = mesh.vertices.len() as u32;
    mesh.colored_vertex(r.left_top(), BRAND_SKY);
    mesh.colored_vertex(r.right_top(), BRAND_BLUE);
    mesh.colored_vertex(r.right_bottom(), BRAND_BLUE);
    mesh.colored_vertex(r.left_bottom(), BRAND_SKY);
    mesh.add_triangle(i, i + 1, i + 2);
    mesh.add_triangle(i, i + 2, i + 3);
    ui.painter().add(egui::Shape::mesh(mesh));
}

impl App {
    /// The Rekognition shield (cached texture).
    pub(crate) fn shield(&mut self, ctx: &egui::Context) -> egui::TextureHandle {
        if self.lic.shield.is_none() {
            let img = load_png(include_bytes!("../../assets/rekognition-shield.png"));
            self.lic.shield = Some(ctx.load_texture("rekognition-shield", img, egui::TextureOptions::LINEAR));
        }
        self.lic.shield.clone().unwrap()
    }

    /// Shield + REKOGNITION wordmark + rule, in the theme's colours.
    pub(crate) fn brand_mark(&mut self, ui: &mut egui::Ui, h: f32) {
        let tex = self.shield(ui.ctx());
        let word = if ui.visuals().dark_mode { Color32::from_rgb(232, 238, 252) } else { BRAND_NAVY };
        ui.horizontal(|ui| {
            ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(h, h)));
            ui.vertical(|ui| {
                ui.add_space(h * 0.08);
                let r = ui.label(RichText::new("REKOGNITION").strong().size(h * 0.42).color(word).extra_letter_spacing(h * 0.02));
                brand_rule(ui, r.rect.width(), (h * 0.035).max(2.0));
                ui.label(RichText::new("Rekognition Pty Ltd").size(h * 0.17).color(ui.visuals().weak_text_color()));
            });
        });
    }

    pub(crate) fn ui_license(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let st = lock(&self.s).license.clone().unwrap_or_else(license::status);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.set_max_width(860.0);
            self.brand_mark(ui, 86.0);
            ui.add_space(6.0);
            ui.label(RichText::new(format!(
                "tvscan is proprietary software of {}. All rights reserved. Each computer needs a licence: the first {} months from installation are free, \
                 then Rekognition issues a licence key for your computer. Extensions are made the same way.",
                license::OWNER,
                license::TRIAL_MONTHS
            )).weak());
            ui.add_space(12.0);
            self.ui_lic_status(ui, &st);
            ui.add_space(12.0);
            self.ui_lic_request(ui, ctx, &st);
            ui.add_space(12.0);
            self.ui_lic_activate(ui);
            if self.lic.admin.is_none() {
                self.lic.admin = Some(license::is_admin());
            }
            if self.lic.admin == Some(true) {
                ui.add_space(16.0);
                self.ui_lic_admin(ui, ctx);
            }
            ui.add_space(20.0);
            ui.label(RichText::new(format!("© 2026 {}. tvscan {} · Machine code {}", license::OWNER, env!("CARGO_PKG_VERSION"), license::machine_code())).small().weak());
        });
    }

    pub(crate) fn card(ui: &mut egui::Ui, accent: Color32, add: impl FnOnce(&mut egui::Ui)) {
        let fill = if ui.visuals().dark_mode { Color32::from_rgb(20, 29, 56) } else { Color32::WHITE };
        egui::Frame::new().fill(fill).stroke(egui::Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color)).corner_radius(10).inner_margin(16).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let r = ui.max_rect();
            ui.painter().rect_filled(egui::Rect::from_min_size(r.left_top() - egui::vec2(16.0, 16.0), egui::vec2(4.0, r.height() + 32.0)), 2.0, accent);
            add(ui);
        });
    }

    fn ui_lic_status(&mut self, ui: &mut egui::Ui, st: &Status) {
        let (badge_txt, col) = match st {
            Status::Licensed { .. } => ("LICENSED", GREEN),
            Status::Trial { days_left, .. } if *days_left <= 14 => ("TRIAL ENDING", AMBER),
            Status::Trial { .. } => ("FREE TRIAL", BRAND_BLUE),
            Status::Locked { .. } => ("LICENCE NEEDED", RED),
        };
        Self::card(ui, col, |ui| {
            ui.horizontal_wrapped(|ui| {
                badge(ui, badge_txt, col);
                ui.label(RichText::new(st.short()).strong().size(17.0));
            });
            ui.add_space(4.0);
            match st {
                Status::Licensed { grant, .. } => {
                    egui::Grid::new("lic_grid").num_columns(2).spacing([18.0, 4.0]).show(ui, |ui| {
                        for (k, v) in [
                            ("Licensed to", format!("{}{}", grant.name, if grant.email.is_empty() { String::new() } else { format!(" ({})", grant.email) })),
                            ("Licence number", grant.id.clone()),
                            ("Issued", grant.issued.clone()),
                            ("Valid until", grant.expires.clone().unwrap_or_else(|| "no end date".into())),
                            ("This computer", grant.machine.clone()),
                        ] {
                            ui.label(RichText::new(k).weak());
                            ui.label(v);
                            ui.end_row();
                        }
                    });
                }
                Status::Trial { started, ends, days_left } => {
                    ui.label(format!("Installed {} · free until {} ({days_left} days left).", started.format("%-d %b %Y"), ends.format("%-d %b %Y")));
                    ui.label(RichText::new("Request your licence before the trial ends so there is no break.").weak());
                }
                Status::Locked { reason, .. } => {
                    ui.label(RichText::new(reason).color(RED));
                    ui.label(RichText::new("tvscan is locked until a licence key is added. Request one below; the Algo trader is paused and open positions keep their stops at your broker.").weak());
                }
            }
        });
    }

    fn ui_lic_request(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, st: &Status) {
        Self::card(ui, BRAND_SKY, |ui| {
            ui.label(RichText::new(if matches!(st, Status::Licensed { .. }) { "Extend your licence" } else { "Request a licence" }).strong().size(16.5));
            ui.label(RichText::new("Enter your name and email, then email the request to Rekognition. It includes this computer's machine code, which the licence is made for.").weak());
            ui.add_space(4.0);
            egui::Grid::new("lic_req").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Your name");
                ui.add(egui::TextEdit::singleline(&mut self.lic.name).desired_width(320.0));
                ui.end_row();
                ui.label("Your email");
                ui.add(egui::TextEdit::singleline(&mut self.lic.email).desired_width(320.0));
                ui.end_row();
                ui.label("Machine code");
                ui.horizontal(|ui| {
                    ui.label(RichText::new(license::machine_code()).monospace().strong());
                    if ui.small_button("Copy").clicked() {
                        ctx.copy_text(license::machine_code());
                    }
                });
                ui.end_row();
            });
            let text = license::request_text(&self.lic.name, &self.lic.email, st);
            let ready = !self.lic.name.trim().is_empty() && self.lic.email.contains('@');
            ui.horizontal_wrapped(|ui| {
                if let Some(to) = license::contact() {
                    if ui.add_enabled(ready, egui::Button::new(RichText::new("✉  Email request to Rekognition").color(Color32::WHITE)).fill(BRAND_BLUE)).on_disabled_hover_text("Enter your name and email first").clicked() {
                        ctx.open_url(egui::OpenUrl::new_tab(license::mailto(to, "tvscan licence request", &text)));
                        self.lic.msg = Some((true, format!("Your email app opened with the request to {to}. Send it, and paste the licence key below when it arrives.")));
                    }
                }
                if ui.add_enabled(ready, egui::Button::new("Copy request")).clicked() {
                    ctx.copy_text(text.clone());
                    self.lic.msg = Some((true, "Request copied: paste it into an email to Rekognition.".into()));
                }
            });
            if license::contact().is_none() {
                ui.label(RichText::new("Send the copied request to Rekognition Pty Ltd by email.").small().weak());
            }
        });
    }

    fn ui_lic_activate(&mut self, ui: &mut egui::Ui) {
        Self::card(ui, GREEN, |ui| {
            ui.label(RichText::new("Add your licence key").strong().size(16.5));
            ui.label(RichText::new("Paste the key from Rekognition's email (it starts with RKG1.). It only works on this computer.").weak());
            ui.add(egui::TextEdit::multiline(&mut self.lic.key).desired_rows(3).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace).hint_text("RKG1.…"));
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.lic.key.trim().is_empty(), egui::Button::new(RichText::new("Activate").color(Color32::WHITE)).fill(GREEN)).clicked() {
                    match license::activate(&self.lic.key) {
                        Ok(g) => {
                            self.lic.key.clear();
                            self.lic.msg = Some((true, format!("Activated: licensed to {} until {}.", g.name, g.expires.unwrap_or_else(|| "no end date".into()))));
                            lock(&self.s).license = Some(license::status());
                        }
                        Err(e) => self.lic.msg = Some((false, format!("{e:#}"))),
                    }
                }
            });
            if let Some((ok, m)) = &self.lic.msg {
                ui.label(RichText::new(m).color(if *ok { GREEN } else { RED }));
            }
        });
    }

    fn ui_lic_admin(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        Self::card(ui, BRAND_NAVY, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Owner: issue or extend a licence").strong().size(16.5));
                chip(ui, "ADMIN · owner's computer", PURPLE);
            });
            ui.label(RichText::new("Paste the user's request email (name, email and machine code are filled in), pick how long, then Issue. Email the key back to them. To extend, issue a new key with a later end date: it replaces the old one.").weak());
            if !self.lic.a_months_set {
                self.lic.a_months = Some(12);
                self.lic.a_months_set = true;
            }
            if ui.add(egui::TextEdit::multiline(&mut self.lic.req).desired_rows(4).desired_width(f32::INFINITY).hint_text("Paste the request email here…")).changed() {
                let (n, e, m) = license::parse_request(&self.lic.req);
                if !n.is_empty() {
                    self.lic.a_name = n;
                }
                if !e.is_empty() {
                    self.lic.a_email = e;
                }
                if !m.is_empty() {
                    self.lic.a_machine = m;
                }
            }
            egui::Grid::new("adm_grid").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut self.lic.a_name).desired_width(320.0));
                ui.end_row();
                ui.label("Email");
                ui.add(egui::TextEdit::singleline(&mut self.lic.a_email).desired_width(320.0));
                ui.end_row();
                ui.label("Machine code");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.lic.a_machine).desired_width(200.0).font(egui::TextStyle::Monospace).hint_text("XXXX-XXXX-XXXX-XXXX"));
                    if ui.small_button("This computer").on_hover_text("Licence this Mac (for you as the owner)").clicked() {
                        self.lic.a_machine = license::machine_code();
                        if self.lic.a_name.is_empty() {
                            self.lic.a_name = license::OWNER.into();
                        }
                    }
                });
                ui.end_row();
                ui.label("Length");
                ui.horizontal_wrapped(|ui| {
                    for (m, l) in [(Some(1), "1 month"), (Some(3), "3 months"), (Some(4), "4 months"), (Some(6), "6 months"), (Some(12), "1 year"), (Some(24), "2 years"), (None, "No end date")] {
                        ui.selectable_value(&mut self.lic.a_months, m, l);
                    }
                });
                ui.end_row();
            });
            let code = license::clean_code(&self.lic.a_machine);
            let ok = !self.lic.a_name.trim().is_empty() && code.len() == 19;
            if ui.add_enabled(ok, egui::Button::new(RichText::new("Issue licence key").color(Color32::WHITE)).fill(BRAND_NAVY)).on_disabled_hover_text("Needs a name and a 16-character machine code").clicked() {
                match license::admin_key() {
                    Some(k) => {
                        let g = license::new_grant(&self.lic.a_name, &self.lic.a_email, &code, self.lic.a_months, chrono::Utc::now());
                        match license::sign(&g, &k) {
                            Ok(key) => {
                                self.lic.a_out = key;
                                self.lic.a_msg = Some((true, format!("Issued {} for {} until {}.", g.id, g.name, g.expires.unwrap_or_else(|| "no end date".into()))));
                            }
                            Err(e) => self.lic.a_msg = Some((false, format!("{e:#}"))),
                        }
                    }
                    None => self.lic.a_msg = Some((false, "The signing key is not available (keychain access was refused?).".into())),
                }
            }
            if let Some((ok, m)) = &self.lic.a_msg {
                ui.label(RichText::new(m).color(if *ok { GREEN } else { RED }));
            }
            if !self.lic.a_out.is_empty() {
                ui.add(egui::TextEdit::multiline(&mut self.lic.a_out.clone()).desired_rows(3).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace));
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Copy key").clicked() {
                        ctx.copy_text(self.lic.a_out.clone());
                    }
                    if self.lic.a_email.contains('@') && ui.button("✉  Email key to user").clicked() {
                        let body = format!(
                            "Hello {},\n\nHere is your tvscan licence key from Rekognition Pty Ltd. Open tvscan, go to Licence, paste it under \"Add your licence key\" and press Activate.\n\n{}\n\nIt works on the computer with machine code {}.\n\nRegards,\nRekognition Pty Ltd",
                            self.lic.a_name, self.lic.a_out, code
                        );
                        ctx.open_url(egui::OpenUrl::new_tab(license::mailto(&self.lic.a_email, "Your tvscan licence key", &body)));
                    }
                    if code == license::machine_code() && ui.button("Activate on this computer").clicked() {
                        match license::activate(&self.lic.a_out) {
                            Ok(_) => {
                                lock(&self.s).license = Some(license::status());
                                self.lic.a_msg = Some((true, "This computer is now licensed.".into()));
                            }
                            Err(e) => self.lic.a_msg = Some((false, format!("{e:#}"))),
                        }
                    }
                });
            }
        });
    }
}
