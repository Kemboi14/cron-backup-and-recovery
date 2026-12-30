//! The desktop app: a window of its own for the dashboard of `cbr` on this computer or on others.
//! Backups do not depend on it. They run in the background service, also when it is closed.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod computers;
mod local;
mod tunnel;

use computers::{Computers, Opened};
use serde::Deserialize;
use std::cell::RefCell;
use std::rc::Rc;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Icon, WindowBuilder};
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

const PAGE: &str = include_str!("start.html");
/// Windows shows pages of an app under an address of this form.
const START: &str = if cfg!(windows) { "http://cbrapp.localhost/" } else { "cbrapp://localhost/" };

/// What the pages may ask for.
#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
enum Ask {
    /// The start page is ready.
    Ready,
    /// Back to the start page. The only one that the dashboard may send.
    Choose,
    /// With the fingerprint that the person has just compared, if any.
    Open { address: String, approve: Option<String> },
    Remove { address: String },
    Local,
    Start,
    Account { name: String, password: String },
}

enum Message {
    Ask(Ask),
    Go(String),
    /// Tell the start page something, as JSON.
    Show(serde_json::Value),
    /// Let the person compare the fingerprint of a computer.
    Compare(serde_json::Value),
    Downloaded(Option<std::path::PathBuf>),
}

/// Scheme, host and port of an address.
fn origin(url: &str) -> &str {
    let from = url.find("://").map_or(0, |i| i + 3);
    url[from..].find(['/', '?', '#']).map_or(url, |i| &url[..from + i])
}

fn work(proxy: &EventLoopProxy<Message>, job: impl FnOnce() -> Message + Send + 'static) {
    let proxy = proxy.clone();
    std::thread::spawn(move || {
        let _ = proxy.send_event(job());
    });
}

/// Where to go first: straight to this computer, unless there is something to choose or to do.
fn first(choose: bool) -> Message {
    let computers = Computers::load();
    let state = local::state();
    if !choose && computers.list.is_empty() {
        if let Some(link) = &state.link {
            return Message::Go(link.clone());
        }
    }
    show(&computers, &state, None)
}

fn show(computers: &Computers, state: &local::State, problem: Option<String>) -> Message {
    Message::Show(serde_json::json!({
        "computers": computers.list,
        "local": state.kind,
        "address": state.address,
        "windows": cfg!(windows),
        "problem": problem,
    }))
}

fn failed(problem: String) -> Message {
    show(&Computers::load(), &local::state(), Some(problem))
}

/// On a Mac the keys for copy, paste and quit only work with a menu that has them.
#[cfg(target_os = "macos")]
fn menu() -> Result<muda::Menu, muda::Error> {
    use muda::{Menu, PredefinedMenuItem as Item, Submenu};
    let line = Item::separator;
    let app = Submenu::with_items("Backup and Recovery", true, &[&Item::hide(None), &Item::hide_others(None), &line(), &Item::quit(None)])?;
    let edit = Submenu::with_items("Edit", true, &[&Item::undo(None), &Item::redo(None), &line(), &Item::cut(None), &Item::copy(None), &Item::paste(None), &Item::select_all(None)])?;
    let window = Submenu::with_items("Window", true, &[&Item::minimize(None), &Item::fullscreen(None), &Item::close_window(None)])?;
    let menu = Menu::with_items(&[&app, &edit, &window])?;
    menu.init_for_nsapp();
    Ok(menu)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut choose = std::env::args().any(|a| a == "--choose");
    let event_loop = EventLoopBuilder::<Message>::with_user_event().build();
    #[cfg(target_os = "macos")]
    let _menu = menu()?;
    let proxy = event_loop.create_proxy();
    let icon = Icon::from_rgba(include_bytes!("../icons/cbr-64.rgba").to_vec(), 64, 64).ok();
    let window = WindowBuilder::new()
        .with_title("Backup and Recovery")
        .with_inner_size(LogicalSize::new(1240.0, 840.0))
        .with_min_inner_size(LogicalSize::new(380.0, 480.0))
        .with_window_icon(icon)
        .build(&event_loop)?;

    // The one place that the window may show besides the start page.
    let allowed = Rc::new(RefCell::new(String::new()));
    let mut context = WebContext::new(Some(computers::folder().join("web")));
    let (ipc, downloads, may) = (proxy.clone(), proxy.clone(), allowed.clone());
    let builder = WebViewBuilder::new_with_web_context(&mut context)
        .with_custom_protocol("cbrapp".into(), |_, _| {
            let policy = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'";
            wry::http::Response::builder()
                .header("Content-Type", "text/html; charset=utf-8")
                .header("Content-Security-Policy", policy)
                .body(PAGE.as_bytes().into())
                .expect("a fixed answer")
        })
        .with_initialization_script("window.cbrDesktop = true;")
        .with_url("cbrapp://localhost/")
        .with_ipc_handler(move |request| {
            let own = origin(&request.uri().to_string()) == origin(START);
            match serde_json::from_str(request.body()) {
                Ok(ask) if own || matches!(ask, Ask::Choose) => {
                    let _ = ipc.send_event(Message::Ask(ask));
                }
                _ => {}
            }
        })
        .with_navigation_handler(move |url| origin(&url) == origin(START) || origin(&url) == may.borrow().as_str() || url == "about:blank" || url.starts_with("blob:"))
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_download_started_handler(|_, _| true)
        .with_download_completed_handler(move |_, path, ok| {
            let _ = downloads.send_event(Message::Downloaded(path.filter(|_| ok)));
        })
        .with_clipboard(true);
    #[cfg(any(windows, target_os = "macos"))]
    let webview = builder.build(&window);
    #[cfg(not(any(windows, target_os = "macos")))]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().ok_or("the window has no content")?)
    };
    let webview = match webview {
        Ok(w) => w,
        Err(e) => {
            local::alarm(&format!("The window could not be opened: {e}.\n\nOn Windows this needs the WebView2 Runtime from Microsoft. The dashboard also works in a browser: http://127.0.0.1:8484"));
            return Err(e.into());
        }
    };

    event_loop.run(move |event, _, control| {
        *control = ControlFlow::Wait;
        let _ = &context;
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => *control = ControlFlow::Exit,
            Event::UserEvent(Message::Go(url)) => {
                *allowed.borrow_mut() = origin(&url).to_string();
                if webview.load_url(&url).is_err() {
                    let _ = webview.load_url(START);
                }
            }
            Event::UserEvent(Message::Show(state)) => {
                let _ = webview.evaluate_script(&format!("show({state})"));
            }
            Event::UserEvent(Message::Compare(what)) => {
                let _ = webview.evaluate_script(&format!("compare({what})"));
            }
            Event::UserEvent(Message::Downloaded(path)) => {
                let text = path.map_or("The download failed".into(), |p| format!("Saved: {}", p.display()));
                let _ = webview.evaluate_script(&format!("window.toast?.({})", serde_json::Value::from(text)));
            }
            Event::UserEvent(Message::Ask(ask)) => match ask {
                Ask::Ready => {
                    let now = std::mem::replace(&mut choose, true);
                    work(&proxy, move || first(now));
                }
                Ask::Choose => {
                    choose = true;
                    let _ = webview.load_url(START);
                }
                Ask::Local => work(&proxy, || {
                    let state = local::state();
                    match &state.link {
                        Some(link) => Message::Go(link.clone()),
                        None => show(&Computers::load(), &state, None),
                    }
                }),
                Ask::Open { address, approve } => work(&proxy, move || match computers::open(&address, approve) {
                    Ok(Opened::Go(url)) => Message::Go(url),
                    Ok(Opened::Compare(address, fingerprint)) => Message::Compare(serde_json::json!({ "address": address, "fingerprint": fingerprint })),
                    Err(e) => failed(e),
                }),
                Ask::Remove { address } => work(&proxy, move || {
                    let mut all = Computers::load();
                    all.list.retain(|a| *a != address);
                    all.approved.remove(&address);
                    match all.save() {
                        Ok(()) => show(&all, &local::state(), None),
                        Err(e) => failed(e),
                    }
                }),
                Ask::Start => work(&proxy, || match local::start() {
                    Ok(()) => first(false),
                    Err(e) => failed(e),
                }),
                Ask::Account { name, password } => work(&proxy, move || match local::add_account(&name, &password) {
                    Ok(()) => first(false),
                    Err(e) => failed(e),
                }),
            },
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::origin;

    #[test]
    fn origins() {
        assert_eq!(origin("http://127.0.0.1:8484/#token=1"), "http://127.0.0.1:8484");
        assert_eq!(origin("https://a.example?x=http://b/"), "https://a.example");
        assert_eq!(origin("http://a.example@evil/x"), "http://a.example@evil");
        assert_eq!(origin("blob:"), "blob:");
    }
}
