//! Order flow page: estimated footprint candles, volume profile, VWAP, big-trader zones and
//! rule-based entry / exit advice, intraday (minute candles) or interday (daily candles).

use super::*;
use license_ui::{BRAND_BLUE, BRAND_SKY};
use tvscan::orderflow::{self, Mode, Read, Stance, ZoneKind};

type Slot = Arc<Mutex<Option<Result<Read, String>>>>;

pub(crate) struct FlowUi {
    sym: String,
    mode: Mode,
    minutes: i64,
    auto: bool,
    busy: Arc<std::sync::atomic::AtomicBool>,
    out: Slot,
    last_fetch: Option<std::time::Instant>,
    fetched_for: String,
    /// How many footprint candles to show (most recent).
    show: usize,
    pos_long: bool,
    pos_entry: String,
}

impl Default for FlowUi {
    fn default() -> Self {
        Self {
            sym: String::new(),
            mode: Mode::Intraday,
            minutes: 5,
            auto: true,
            busy: Default::default(),
            out: Default::default(),
            last_fetch: None,
            fetched_for: String::new(),
            show: 10,
            pos_long: true,
            pos_entry: String::new(),
        }
    }
}

fn px(p: f64) -> String {
    tvscan::quant::fmt_px(p)
}

fn human(v: f64) -> String {
    let a = v.abs();
    let s = if a >= 1e6 {
        format!("{:.1}M", a / 1e6)
    } else if a >= 1e3 {
        format!("{:.0}K", a / 1e3)
    } else {
        format!("{a:.0}")
    };
    if v < 0.0 {
        format!("-{s}")
    } else {
        s
    }
}

fn zone_color(k: ZoneKind) -> Color32 {
    match k.bias() {
        Some(true) => GREEN,
        Some(false) => RED,
        None => match k {
            ZoneKind::Vwap => BRAND_SKY,
            ZoneKind::StopsAbove | ZoneKind::StopsBelow => AMBER,
            _ => BRAND_BLUE,
        },
    }
}

impl App {
    pub(crate) fn flow_read(&self) -> Option<Read> {
        self.flow.out.lock().unwrap().as_ref().and_then(|r| r.as_ref().ok().cloned())
    }

    fn flow_fetch(&mut self, ctx: &egui::Context) {
        let f = &mut self.flow;
        if f.busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let sym = f.sym.trim().to_uppercase();
        f.fetched_for = format!("{sym}|{:?}|{}", f.mode, f.minutes);
        f.last_fetch = Some(std::time::Instant::now());
        let (http, out, busy, ctx, mode, minutes) = (self.sc.http().clone(), f.out.clone(), f.busy.clone(), ctx.clone(), f.mode, f.minutes);
        self.rt.spawn(async move {
            let r = orderflow::fetch(&http, &sym, mode, minutes).await.map_err(|e| e.to_string());
            *out.lock().unwrap() = Some(r);
            busy.store(false, std::sync::atomic::Ordering::SeqCst);
            ctx.request_repaint();
        });
    }

    pub(crate) fn ui_flow(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.flow.sym.is_empty() {
            self.flow.sym = self.cfg().my_stocks().first().map(|t| tvscan::market::qsym(t)).unwrap_or_else(|| "NVDA".into());
        }
        let busy = self.flow.busy.load(std::sync::atomic::Ordering::SeqCst);
        // Controls.
        let mut go = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Stock");
            let r = ui.add(egui::TextEdit::singleline(&mut self.flow.sym).desired_width(90.0).hint_text("NVDA"));
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                go = true;
            }
            let mine = self.cfg().my_stocks();
            egui::ComboBox::from_id_salt("flow_pick").selected_text("My stocks").width(100.0).show_ui(ui, |ui| {
                for t in mine.iter().take(60) {
                    let q = tvscan::market::qsym(t);
                    if ui.selectable_label(self.flow.sym == q, &q).clicked() {
                        self.flow.sym = q;
                        go = true;
                    }
                }
            });
            ui.separator();
            for (m, l, tip) in [(Mode::Intraday, "Intraday", "Minute footprint candles for today's session"), (Mode::Interday, "Interday", "Daily footprint candles over the last 20 sessions")] {
                if ui.selectable_label(self.flow.mode == m, l).on_hover_text(tip).clicked() && self.flow.mode != m {
                    self.flow.mode = m;
                    go = true;
                }
            }
            if self.flow.mode == Mode::Intraday {
                ui.separator();
                ui.label("Candle");
                for m in [1i64, 5, 15, 30] {
                    if ui.selectable_label(self.flow.minutes == m, format!("{m}m")).clicked() && self.flow.minutes != m {
                        self.flow.minutes = m;
                        go = true;
                    }
                }
            }
            ui.separator();
            if ui.add_enabled(!busy, egui::Button::new("⟳ Read order flow")).clicked() {
                go = true;
            }
            ui.checkbox(&mut self.flow.auto, "Auto-refresh").on_hover_text("Every 30 seconds for intraday, every 10 minutes for interday");
            if busy {
                ui.spinner();
            }
        });
        let key = format!("{}|{:?}|{}", self.flow.sym.trim().to_uppercase(), self.flow.mode, self.flow.minutes);
        let every = if self.flow.mode == Mode::Intraday { 30 } else { 600 };
        let stale = self.flow.last_fetch.map(|t| t.elapsed().as_secs() >= every).unwrap_or(true);
        if !busy && (go || self.flow.last_fetch.is_none() || (self.flow.auto && stale && self.flow.fetched_for == key)) {
            self.flow_fetch(ctx);
        }
        if self.flow.auto {
            ctx.request_repaint_after(Duration::from_secs(5));
        }
        about(
            ui,
            "Reads where big traders are buying and selling from the volume at each price. Each footprint candle shows, per price, the volume that \
             sold (left) × bought (right); green / red cells are imbalances where one side outgunned the other 3:1 (stacked ones show initiative). \
             Under each candle: delta (buying minus selling) and volume. On the right is the volume profile with its point of control (POC) and \
             70% value area; the dashed sky line is VWAP. Coloured bands are big-trader zones: heavy volume, absorption, demand / supply blocks \
             and resting stops. The advice applies fixed order-flow rules (listed below) and always gives an entry, a stop and two targets.\n\n\
             Free data has no bid/ask tape, so buying and selling are estimated from each 1-minute (or 1-hour) bar's range, close and volume. \
             They track a real footprint well on liquid stocks but are not exchange prints. Research only, not financial advice: you decide and \
             place any trade yourself.",
        );
        let res = self.flow.out.lock().unwrap().clone();
        let r = match res {
            None => {
                ui.add_space(20.0);
                ui.label(RichText::new("Reading the order flow…").weak());
                return;
            }
            Some(Err(e)) => {
                ui.colored_label(RED, format!("Could not read order flow: {e}"));
                return;
            }
            Some(Ok(r)) => r,
        };
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            self.flow_advice(ui, &r);
            ui.add_space(8.0);
            self.flow_chart(ui, &r);
            ui.add_space(8.0);
            ui.columns(2, |cols| {
                Self::flow_zones(&mut cols[0], &r);
                self.flow_manage(&mut cols[1], &r);
            });
            ui.add_space(6.0);
            egui::CollapsingHeader::new(RichText::new("The order-flow rules used").strong()).id_salt("flow_rules").show(ui, |ui| {
                for (name, text) in orderflow::RULES {
                    ui.label(RichText::new(*name).strong());
                    ui.label(RichText::new(*text).weak());
                    ui.add_space(3.0);
                }
            });
            for n in &r.notes {
                ui.label(RichText::new(n).weak().small());
            }
            ui.label(RichText::new("Research only, not financial advice. tvscan never places a trade from this page.").weak().small());
        });
    }

    fn flow_advice(&mut self, ui: &mut egui::Ui, r: &Read) {
        let a = &r.advice;
        let (tag, col) = match a.stance {
            Stance::Long => ("LONG", GREEN),
            Stance::Short => ("SHORT", RED),
            Stance::Wait => ("WAIT", NEUTRAL),
        };
        Self::card(ui, col, |ui| {
            ui.horizontal_wrapped(|ui| {
                badge(ui, tag, col);
                ui.label(RichText::new(format!("{} · {}", r.symbol, a.setup)).strong().size(17.0));
                if a.stance != Stance::Wait {
                    ui.label(RichText::new(format!("score {:.0}/100", a.score)).weak());
                }
                ui.label(RichText::new(format!("last {} · VWAP {} · POC {} · value {}–{}", px(r.last), px(r.vwap), px(r.profile.poc), px(r.profile.val), px(r.profile.vah))).weak());
            });
            ui.add_space(4.0);
            if a.stance != Stance::Wait {
                ui.horizontal_wrapped(|ui| {
                    for (k, v, c) in [("Entry", a.entry, BRAND_BLUE), ("Stop", a.stop, RED), ("Target 1", a.t1, GREEN), ("Target 2", a.t2, GREEN)] {
                        egui::Frame::new().stroke(egui::Stroke::new(1.0_f32, c)).corner_radius(8).inner_margin(egui::Margin::symmetric(10, 5)).show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new(k).small().weak());
                                ui.label(RichText::new(px(v)).strong().size(16.0).color(c));
                            });
                        });
                    }
                    ui.label(RichText::new(format!("reward / risk {:.1}", a.rr)).strong());
                });
                ui.label(RichText::new(&a.entry_how).strong());
                for w in &a.why {
                    ui.label(format!("• {w}"));
                }
                ui.add_space(3.0);
                ui.label(RichText::new("When to get out").strong());
                for e in &a.exit {
                    ui.label(format!("• {e}"));
                }
            } else {
                for w in &a.why {
                    ui.label(w);
                }
                if !a.watch.is_empty() {
                    ui.add_space(3.0);
                    ui.label(RichText::new("What would make it a trade").strong());
                    for w in &a.watch {
                        ui.label(format!("• {w}"));
                    }
                }
            }
        });
    }

    fn flow_chart(&mut self, ui: &mut egui::Ui, r: &Read) {
        let dark = ui.visuals().dark_mode;
        ui.horizontal(|ui| {
            ui.label(RichText::new(if r.mode == Mode::Intraday { format!("Footprint · {}-minute candles", self.flow.minutes) } else { "Footprint · daily candles".into() }).strong());
            ui.label(RichText::new("sell × buy at each price").weak());
            ui.add(egui::Slider::new(&mut self.flow.show, 3..=30).text("candles"));
        });
        let n = r.bars.len().min(self.flow.show).max(1);
        let bars = &r.bars[r.bars.len() - n..];
        // Display row: group price rows so each is tall enough for its numbers.
        let base = r.profile.row.max(1e-6);
        let span = bars.iter().map(|b| b.h).fold(f64::MIN, f64::max) - bars.iter().map(|b| b.l).fold(f64::MAX, f64::min);
        let k = ((span / base + 1.0) * 16.0 / 560.0).ceil().max(1.0);
        let row = base * k;
        let snapk = |p: f64| ((p / row).floor() * row * 1e6).round() / 1e6;
        let grouped: Vec<(Vec<orderflow::Cell>, f64)> = bars
            .iter()
            .map(|b| {
                let mut m: std::collections::BTreeMap<i64, orderflow::Cell> = Default::default();
                for c in &b.cells {
                    let e = m.entry((snapk(c.px) / row).round() as i64).or_insert(orderflow::Cell { px: snapk(c.px), buy: 0.0, sell: 0.0, buy_imb: false, sell_imb: false });
                    e.buy += c.buy;
                    e.sell += c.sell;
                    e.buy_imb |= c.buy_imb;
                    e.sell_imb |= c.sell_imb;
                }
                (m.into_values().rev().collect(), snapk(b.poc))
            })
            .collect();
        let hi = bars.iter().map(|b| b.h).fold(f64::MIN, f64::max);
        let lo = bars.iter().map(|b| b.l).fold(f64::MAX, f64::min);
        let (top, bot) = ((hi / row).floor() * row + row, (lo / row).floor() * row);
        let rows = (((top - bot) / row).round() as usize).max(1);
        let h = 560.0f32;
        let row_h = (h / rows as f32).max(2.0);
        let h = row_h * rows as f32;
        let w = ui.available_width();
        let (resp, p) = ui.allocate_painter(egui::vec2(w, h + 44.0), egui::Sense::hover());
        let rect = resp.rect;
        let bg = if dark { Color32::from_rgb(12, 18, 38) } else { Color32::from_rgb(250, 251, 254) };
        p.rect_filled(rect, 8.0, bg);
        let axis_w = 62.0;
        let prof_w = 130.0;
        let plot = egui::Rect::from_min_max(rect.min + egui::vec2(4.0, 4.0), egui::pos2(rect.max.x - axis_w - prof_w - 8.0, rect.min.y + 4.0 + h));
        let y_of = |price: f64| plot.top() + ((top - price) / row) as f32 * row_h;
        let text_col = if dark { Color32::from_rgb(214, 222, 240) } else { Color32::from_rgb(20, 30, 62) };
        let weak = if dark { Color32::from_rgb(120, 136, 170) } else { Color32::from_rgb(110, 120, 140) };
        let font = egui::FontId::monospace((row_h * 0.72).clamp(8.0, 12.0));
        // Zones (behind everything).
        for z in r.zones.iter().filter(|z| z.hi >= bot && z.lo <= top) {
            let c = zone_color(z.kind);
            let (y1, y2) = (y_of(z.hi.min(top)), y_of(z.lo.max(bot)) .max(y_of(z.hi.min(top)) + 2.0));
            let zr = egui::Rect::from_min_max(egui::pos2(plot.left(), y1), egui::pos2(rect.max.x - axis_w - 4.0, y2));
            p.rect_filled(zr, 0.0, c.gamma_multiply(if z.kind.bias().is_some() { 0.10 } else { 0.06 }));
        }
        // Candles.
        let col_w = plot.width() / n as f32;
        let max_cell = grouped.iter().flat_map(|g| g.0.iter().map(|c| c.buy + c.sell)).fold(1.0, f64::max);
        let show_text = row_h >= 10.0 && col_w >= 70.0;
        for (i, b) in bars.iter().enumerate() {
            let x0 = plot.left() + i as f32 * col_w;
            let body = egui::Rect::from_min_max(egui::pos2(x0 + 3.0, y_of(b.o.max(b.c)).min(y_of(b.o.min(b.c)) - 1.0)), egui::pos2(x0 + 7.0, y_of(b.o.min(b.c))));
            let up = b.c >= b.o;
            let cc = if up { GREEN } else { RED };
            p.line_segment([egui::pos2(x0 + 5.0, y_of(b.h)), egui::pos2(x0 + 5.0, y_of(b.l))], egui::Stroke::new(1.0_f32, cc));
            p.rect_filled(body, 1.0, cc);
            let cx0 = x0 + 10.0;
            let cw = col_w - 14.0;
            let (cells, poc) = &grouped[i];
            for c in cells {
                let y1 = y_of(c.px + row);
                let cr = egui::Rect::from_min_size(egui::pos2(cx0, y1 + 0.5), egui::vec2(cw, row_h - 1.0));
                let tot = c.buy + c.sell;
                let d = if tot > 0.0 { (c.buy - c.sell) / tot } else { 0.0 };
                let k = ((tot / max_cell).sqrt() as f32 * 0.55 + 0.08).min(0.7);
                let base = if d >= 0.0 { GREEN } else { RED };
                p.rect_filled(cr, 1.5, base.gamma_multiply(k * (d.abs() as f32 * 0.7 + 0.3)));
                if (c.px - *poc).abs() < row * 0.5 {
                    p.rect_stroke(cr, 1.5, egui::Stroke::new(1.2_f32, BRAND_SKY), egui::StrokeKind::Inside);
                }
                if show_text {
                    let sc = if c.sell_imb { RED } else { text_col };
                    let bc = if c.buy_imb { GREEN } else { text_col };
                    let mid = cr.center().x;
                    p.text(egui::pos2(mid - 4.0, cr.center().y), egui::Align2::RIGHT_CENTER, human(c.sell), font.clone(), sc);
                    p.text(egui::pos2(mid, cr.center().y), egui::Align2::CENTER_CENTER, "×", font.clone(), weak);
                    p.text(egui::pos2(mid + 4.0, cr.center().y), egui::Align2::LEFT_CENTER, human(c.buy), font.clone(), bc);
                } else if c.buy_imb || c.sell_imb {
                    let ic = if c.buy_imb { GREEN } else { RED };
                    p.rect_stroke(cr, 1.5, egui::Stroke::new(1.0_f32, ic), egui::StrokeKind::Inside);
                }
            }
            // Delta / volume / time under the candle.
            let yb = plot.bottom() + 4.0;
            let dc = if b.delta >= 0.0 { GREEN } else { RED };
            let small = egui::FontId::proportional(11.0);
            p.text(egui::pos2(x0 + col_w / 2.0, yb), egui::Align2::CENTER_TOP, format!("Δ {}", human(b.delta)), small.clone(), dc);
            let mk = tvscan::market::Market::of(&r.symbol);
            let t = mk.at(b.t);
            let tl = if r.mode == Mode::Intraday { t.format("%H:%M").to_string() } else { t.format("%d %b").to_string() };
            p.text(egui::pos2(x0 + col_w / 2.0, yb + 14.0), egui::Align2::CENTER_TOP, format!("{tl} · {}", human(b.v)), small.clone(), weak);
            p.text(egui::pos2(x0 + col_w / 2.0, yb + 28.0), egui::Align2::CENTER_TOP, format!("cum {}", human(b.cum_delta)), small, weak);
            if i > 0 {
                p.line_segment([egui::pos2(x0, plot.top()), egui::pos2(x0, plot.bottom())], egui::Stroke::new(0.5_f32, weak.gamma_multiply(0.3)));
            }
        }
        // VWAP path.
        let pts: Vec<egui::Pos2> = bars.iter().enumerate().filter(|(_, b)| b.vwap <= top && b.vwap >= bot).map(|(i, b)| egui::pos2(plot.left() + (i as f32 + 0.5) * col_w, y_of(b.vwap))).collect();
        if pts.len() >= 2 {
            p.add(egui::Shape::dashed_line(&pts, egui::Stroke::new(1.6_f32, BRAND_SKY), 6.0, 4.0));
        }
        // Volume profile.
        let px0 = plot.right() + 6.0;
        let mut lv: std::collections::BTreeMap<i64, f64> = Default::default();
        for (lp, v) in &r.profile.levels {
            *lv.entry((snapk(*lp) / row).round() as i64).or_default() += v;
        }
        let levels: Vec<(f64, f64)> = lv.into_iter().map(|(k, v)| (k as f64 * row, v)).collect();
        let max_v = levels.iter().map(|l| l.1).fold(1.0, f64::max);
        let poc_row = snapk(r.profile.poc);
        for (lp, v) in levels.iter().filter(|l| l.0 >= bot && l.0 < top) {
            let y1 = y_of(lp + row);
            let in_va = *lp >= r.profile.val && *lp < r.profile.vah;
            let c = if (*lp - poc_row).abs() < row * 0.5 { BRAND_SKY } else if in_va { BRAND_BLUE.gamma_multiply(0.75) } else { weak.gamma_multiply(0.45) };
            let wv = (*v / max_v) as f32 * (prof_w - 8.0);
            p.rect_filled(egui::Rect::from_min_size(egui::pos2(px0, y1 + 0.5), egui::vec2(wv.max(1.0), (row_h - 1.0).max(1.0))), 1.0, c);
        }
        // Axis and level labels.
        let ax = rect.max.x - axis_w;
        let step = ((14.0 / row_h).ceil() as usize).max(1);
        for k in (0..=rows).step_by(step) {
            let price = top - k as f64 * row;
            p.text(egui::pos2(ax + 4.0, y_of(price)), egui::Align2::LEFT_CENTER, px(price), egui::FontId::monospace(10.0), weak);
        }
        let tag = |price: f64, label: &str, c: Color32| {
            if price <= top && price >= bot {
                let y = y_of(price);
                p.line_segment([egui::pos2(plot.left(), y), egui::pos2(ax, y)], egui::Stroke::new(0.8_f32, c.gamma_multiply(0.7)));
                let tr = egui::Rect::from_min_size(egui::pos2(ax, y - 8.0), egui::vec2(axis_w - 2.0, 16.0));
                p.rect_filled(tr, 3.0, c);
                p.text(tr.center(), egui::Align2::CENTER_CENTER, format!("{label} {}", px(price)), egui::FontId::proportional(10.0), Color32::WHITE);
            }
        };
        tag(r.profile.vah, "VAH", BRAND_BLUE);
        tag(r.profile.val, "VAL", BRAND_BLUE);
        tag(r.vwap, "VWAP", Color32::from_rgb(2, 132, 199));
        tag(r.last, "", Color32::from_rgb(27, 42, 94));
        let a = &r.advice;
        if a.stance != Stance::Wait {
            tag(a.entry, "IN", BRAND_BLUE);
            tag(a.stop, "SL", RED);
            tag(a.t1, "T1", GREEN);
            tag(a.t2, "T2", GREEN);
        }
        // Hover: zone under the mouse.
        if let Some(pos) = resp.hover_pos() {
            let price = top - ((pos.y - plot.top()) / row_h) as f64 * row;
            let hits: Vec<String> = r.zones.iter().filter(|z| price >= z.lo - row && price <= z.hi + row).map(|z| format!("{}: {}", z.kind.label(), z.note)).collect();
            let txt = if hits.is_empty() { format!("{}", px(price)) } else { format!("{}\n{}", px(price), hits.join("\n")) };
            resp.on_hover_text_at_pointer(txt);
        }
    }

    fn flow_zones(ui: &mut egui::Ui, r: &Read) {
        ui.label(RichText::new("Where the big traders are").strong().size(15.0));
        ui.label(RichText::new("Nearest to the price first. Green zones tend to hold price up, red ones cap it, amber ones hold stops that big traders hunt.").weak().small());
        egui::Grid::new("flow_zones").striped(true).num_columns(3).spacing([10.0, 4.0]).show(ui, |ui| {
            for z in r.zones.iter().take(14) {
                let c = zone_color(z.kind);
                let rng = if (z.hi - z.lo).abs() < 1e-9 { px(z.lo) } else { format!("{}–{}", px(z.lo), px(z.hi)) };
                ui.label(RichText::new(rng).monospace().color(c));
                ui.label(RichText::new(z.kind.label()).strong()).on_hover_text(&z.note);
                ui.add(egui::ProgressBar::new((z.strength / 100.0) as f32).desired_width(60.0).fill(c));
                ui.end_row();
            }
        });
    }

    fn flow_manage(&mut self, ui: &mut egui::Ui, r: &Read) {
        ui.label(RichText::new("Already in a trade?").strong().size(15.0));
        ui.label(RichText::new("Enter your side and price to see where to keep the stop and where to take profit.").weak().small());
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.flow.pos_long, true, "Long");
            ui.selectable_value(&mut self.flow.pos_long, false, "Short");
            ui.label("at");
            ui.add(egui::TextEdit::singleline(&mut self.flow.pos_entry).desired_width(80.0).hint_text(px(r.last)));
        });
        if let Ok(e) = self.flow.pos_entry.trim().trim_start_matches('$').parse::<f64>() {
            for l in orderflow::manage(r, self.flow.pos_long, e) {
                ui.label(format!("• {l}"));
            }
        }
    }
}
