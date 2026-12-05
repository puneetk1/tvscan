// No console window behind the chart on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

//! Live TradingView chart window for tvscan.
//!
//! Opens tradingview.com/chart in a native web view, so you sign in once with your own
//! TradingView account and see live data, your layouts and your indicators. tvscan starts it
//! with the first symbol and then writes one symbol per line to its stdin to switch charts.
//!
//!   tvscan-chart NASDAQ:NVDA [interval]

use std::io::BufRead;
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

enum Msg {
    Symbol(String),
    Quit,
}

fn chart_url(symbol: &str, interval: &str) -> String {
    let enc: String = symbol.chars().map(|c| if c == ':' { "%3A".to_string() } else { c.to_string() }).collect();
    format!("https://www.tradingview.com/chart/?symbol={enc}&interval={interval}")
}

fn clean(s: &str) -> Option<String> {
    let s = s.trim();
    let ok = !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '-' | '_' | '!'));
    ok.then(|| s.to_uppercase())
}

fn main() -> wry::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let first = args.get(1).and_then(|s| clean(s)).unwrap_or_else(|| "AMEX:SPY".into());
    let interval = args.get(2).cloned().filter(|i| i.chars().all(|c| c.is_ascii_alphanumeric())).unwrap_or_else(|| "D".into());

    let event_loop = EventLoopBuilder::<Msg>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if let Some(s) = clean(&l) {
                        let _ = proxy.send_event(Msg::Symbol(s));
                    }
                }
                Err(_) => break,
            }
        }
        // tvscan closed: close the chart window too.
        let _ = proxy.send_event(Msg::Quit);
    });

    let window = WindowBuilder::new()
        .with_title(format!("tvscan · live chart · {first}"))
        .with_inner_size(LogicalSize::new(1280.0, 820.0))
        .build(&event_loop)
        .expect("chart window");
    // Keep the browser profile (your TradingView sign-in) in a folder we can write to: on
    // Windows the default is next to the .exe, which is read-only under Program Files.
    let data_dir = dirs::data_local_dir().map(|d| d.join("tvscan").join("chart-webview"));
    let mut web_context = wry::WebContext::new(data_dir);
    let webview = WebViewBuilder::new_with_web_context(&mut web_context).with_url(chart_url(&first, &interval)).build(&window)?;

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(Msg::Symbol(s)) => {
                let _ = webview.load_url(&chart_url(&s, &interval));
                window.set_title(&format!("tvscan · live chart · {s}"));
                window.set_focus();
            }
            Event::UserEvent(Msg::Quit) | Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => *flow = ControlFlow::Exit,
            _ => {}
        }
    });
}
