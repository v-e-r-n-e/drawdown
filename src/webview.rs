//! The app's two web views: the popover under the menu bar item and the dashboard window. Both
//! show the page the binary embeds, served in-process from the custom scheme
//! `drawdown://localhost/` by `server::Embedded`; nothing listens on a port.
//!
//! The rules (which addresses a web view may load, what a page may send, where the popover goes,
//! the app's icon) are plain functions, tested on every platform. The AppKit and WebKit code is in
//! `mac`, and `menubar::gui` drives it from its event loop.

/// The scheme, and the one origin it answers.
#[cfg(target_os = "macos")]
pub const SCHEME: &str = "drawdown";
pub const ORIGIN: &str = "drawdown://localhost";

/// The popover's page: the compact view.
#[cfg(target_os = "macos")]
pub const POPOVER_URL: &str = "drawdown://localhost/?shell=popover#glance";

/// The dashboard window's page at a view.
#[cfg(target_os = "macos")]
pub fn window_url(view: &str) -> String {
    format!("{ORIGIN}/?shell=window#{view}")
}

/// The popover's width, and the range its height may take, in points. It is as tall as the page
/// says its content is, within these and within the screen (`popover_frame`).
pub const POPOVER_WIDTH: f64 = 400.0;
pub const POPOVER_MIN_HEIGHT: f64 = 240.0;
pub const POPOVER_MAX_HEIGHT: f64 = 860.0;
/// The least of the screen's visible height left below the popover.
const POPOVER_SPARE: f64 = 48.0;

/* -------------------------------------------------------------- navigation */

/// Where a web view asked to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    /// The app's own page: load it.
    Inside,
    /// An ordinary web or mail address: hand it to the default browser or mail app.
    Outside,
    /// Anything else: refuse.
    Refused,
}

/// Whether `url` is on the app's own origin (any path, query or fragment on it).
pub fn is_inside(url: &str) -> bool {
    url.get(..ORIGIN.len()).is_some_and(|o| o.eq_ignore_ascii_case(ORIGIN))
        && matches!(url.as_bytes().get(ORIGIN.len()), None | Some(b'/' | b'?' | b'#'))
}

/// A web view may load only the app's own page. A link to an `http(s)` or `mailto:` address opens
/// in the default app instead; everything else (`file:`, `data:`, `javascript:`, other schemes,
/// look-alike hosts) is refused.
pub fn navigation(url: &str) -> Nav {
    if is_inside(url) {
        return Nav::Inside;
    }
    let lower = url.trim_start().to_ascii_lowercase();
    if ["https://", "http://", "mailto:"].iter().any(|p| lower.starts_with(p) && lower.len() > p.len()) {
        Nav::Outside
    } else {
        Nav::Refused
    }
}

/// What a request to the app's scheme asks for (path and query, as in an HTTP request line), if
/// it may be answered: only `drawdown://localhost`, and only for the app's own pages. A request
/// carrying any other `Origin` is refused, so nothing cross-origin can read the answers.
pub fn scheme_target(uri: &str, origin: Option<&str>) -> Option<String> {
    if origin.is_some_and(|o| !o.trim().eq_ignore_ascii_case(ORIGIN)) || !is_inside(uri) {
        return None;
    }
    let rest = &uri[ORIGIN.len()..];
    let target = rest.split('#').next().unwrap_or_default();
    Some(match target.as_bytes().first() {
        None => "/".to_string(),
        Some(b'?') => format!("/{target}"),
        _ => target.to_string(),
    })
}

/* ----------------------------------------------------------- page -> shell */

/// A message from a page (`window.ipc.postMessage`), as the contract in WEBVIEW.md has them.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// Open the dashboard window at this view, and close the popover.
    Open(String),
    /// Take a fresh reading now.
    Read,
    /// Put this text on the clipboard.
    Copy(String),
    /// The popover's content is this tall, in CSS pixels.
    Size(f64),
    /// Close the popover.
    Close,
    /// Quit drawdown.
    Quit,
}

/// The longest text `copy` takes.
const COPY_LIMIT: usize = 1 << 20;

/// Reads one message; anything that is not one of the contract's, or carries a bad value, is
/// `None` and ignored.
pub fn parse_message(raw: &str) -> Option<Message> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    match v.get("do")?.as_str()? {
        "open" => {
            let view = match v.get("view") {
                None | Some(serde_json::Value::Null) => "overview",
                Some(view) => view.as_str()?,
            };
            view_name_ok(view).then(|| Message::Open(view.to_string()))
        }
        "read" => Some(Message::Read),
        "copy" => v.get("text")?.as_str().filter(|t| t.len() <= COPY_LIMIT).map(|t| Message::Copy(t.to_string())),
        "size" => v.get("height")?.as_f64().filter(|h| h.is_finite() && *h >= 0.0).map(Message::Size),
        "close" => Some(Message::Close),
        "quit" => Some(Message::Quit),
        _ => None,
    }
}

/// A view goes into the window's address after `#`: lower-case letters, digits, `-`, `_` and `/`.
fn view_name_ok(view: &str) -> bool {
    (1..=64).contains(&view.len())
        && view.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'/'))
}

/* -------------------------------------------------------------- placement */

/// A rectangle in AppKit screen coordinates: points, y upwards, the main display's bottom-left
/// corner at 0,0 (a display to its left or below it has negative coordinates).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Space between the menu bar item and the popover's top edge, and the least space kept between
/// the popover and the edges of the screen.
const GAP: f64 = 4.0;
const MARGIN: f64 = 8.0;

/// Where the popover goes: centred under the menu bar item (`item`, its frame), its top `GAP`
/// under the item, moved sideways to stay `MARGIN` inside `visible` (the visible frame of the
/// screen the item is on, which leaves out the menu bar and the Dock). Its height is the page's
/// `height`, at least the minimum, at most the maximum or the visible height less
/// `POPOVER_SPARE`, whichever is less, and never more than fits below the item. The edges fall
/// on whole device pixels of that screen (`scale` pixels per point).
pub fn popover_frame(item: Frame, visible: Frame, height: f64, scale: f64) -> Frame {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let snap = |v: f64| (v * scale).round() / scale;
    let w = POPOVER_WIDTH.min(visible.w - 2.0 * MARGIN).max(0.0);
    let top = snap(item.y.min(visible.y + visible.h) - GAP);
    let room = (top - visible.y - MARGIN).max(0.0);
    let cap = POPOVER_MAX_HEIGHT.min(visible.h - POPOVER_SPARE).max(POPOVER_MIN_HEIGHT);
    let h = snap(height.max(POPOVER_MIN_HEIGHT).min(cap).min(room));
    let centred = item.x + item.w / 2.0 - w / 2.0;
    let x = centred.min(visible.x + visible.w - MARGIN - w).max(visible.x + MARGIN);
    Frame { x: snap(x), y: top - h, w, h }
}

/* --------------------------------------------------------------- app icon */

/// The app's icon while the dashboard window is open (a bare binary has none): the mark from the
/// page (the water-level symbol: a triangle in the level blue, its tip on a line, two shorter
/// lines under it, in ink) on the dashboard's black ground, in the rounded square macOS gives app
/// icons, with a hairline edge so it shows on a dark Dock. `side` pixels square; RGBA with
/// premultiplied alpha, as `NSBitmapImageRep` takes it.
pub fn app_icon(side: usize) -> Vec<u8> {
    // Colours from the page: ground, rule-2, level, ink.
    const GROUND: [f64; 3] = [5.0, 6.0, 8.0];
    const EDGE: [f64; 3] = [48.0, 55.0, 70.0];
    const LEVEL: [f64; 3] = [59.0, 147.0, 255.0];
    const INK: [f64; 3] = [243.0, 242.0, 237.0];
    // On Apple's 1024-unit icon grid: the body is 824 square with rounded corners.
    let k = side as f64 / 1024.0;
    let (lo, hi, radius, edge) = (100.0 * k, 924.0 * k, 185.0 * k, 8.0 * k);
    // The mark's 24-unit grid (as in the page's SVG), its 20-unit width a little over half the body.
    let unit = 22.0 * k;
    let origin = 512.0 * k - 12.0 * unit;
    let grid = |x: f64, y: f64| ((x - origin) / unit, (y - origin) / unit);
    let in_round = |x: f64, y: f64, inset: f64| {
        let (a, b, r) = (lo + inset, hi - inset, radius - inset);
        let dx = (a + r - x).max(x - (b - r)).max(0.0);
        let dy = (a + r - y).max(y - (b - r)).max(0.0);
        (a..=b).contains(&x) && (a..=b).contains(&y) && dx * dx + dy * dy <= r * r
    };
    let colour_at = |x: f64, y: f64| -> Option<[f64; 3]> {
        if !in_round(x, y, 0.0) {
            return None;
        }
        let (gx, gy) = grid(x, y);
        // The triangle: from (6,2)-(18,2) down to its tip at (12,12).
        let t = (gy - 2.0) / 10.0;
        if (0.0..=1.0).contains(&t) && (gx - 12.0).abs() <= 6.0 * (1.0 - t) {
            return Some(LEVEL);
        }
        let lines = [(2.0, 22.0, 12.0), (6.0, 18.0, 16.0), (9.0, 15.0, 20.0)];
        if lines.iter().any(|&(l, r, top)| (l..r).contains(&gx) && (top..top + 2.0).contains(&gy)) {
            return Some(INK);
        }
        Some(if in_round(x, y, edge) { GROUND } else { EDGE })
    };

    const N: usize = 4; // samples per pixel side
    let mut out = vec![0u8; side * side * 4];
    for py in 0..side {
        for px in 0..side {
            let mut acc = [0.0f64; 4];
            for sy in 0..N {
                for sx in 0..N {
                    let x = px as f64 + (sx as f64 + 0.5) / N as f64;
                    let y = py as f64 + (sy as f64 + 0.5) / N as f64;
                    if let Some(c) = colour_at(x, y) {
                        acc[0] += c[0];
                        acc[1] += c[1];
                        acc[2] += c[2];
                        acc[3] += 255.0;
                    }
                }
            }
            let n = (N * N) as f64;
            let i = (py * side + px) * 4;
            for c in 0..4 {
                out[i + c] = (acc[c] / n).round() as u8;
            }
        }
    }
    out
}

/* ------------------------------------------------------------------- macOS */

#[cfg(target_os = "macos")]
pub mod mac {
    use super::*;
    use crate::server::{Embedded, Reply};
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSBackingStoreType, NSBitmapImageFileType,
        NSBitmapImageRep, NSColor, NSDeviceRGBColorSpace, NSEvent, NSEventMask, NSEventModifierFlags, NSImage, NSPanel,
        NSPasteboard, NSPasteboardTypeString, NSPopUpMenuWindowLevel, NSResponder, NSView, NSWindow,
        NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use objc2_foundation::{NSArray, NSDictionary, NSPoint, NSRect, NSSize, NSString};
    use std::borrow::Cow;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::Arc;
    use wry::raw_window_handle::{
        AppKitWindowHandle, HandleError, HasWindowHandle, RawWindowHandle, WindowHandle,
    };
    use wry::{
        BackgroundThrottlingPolicy, NewWindowResponse, PageLoadEvent, WebView, WebViewBuilder, WebViewBuilderExtDarwin,
        WebViewExtMacOS,
    };

    /// Which web view something came from.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Surface {
        Popover,
        Window,
    }

    /// What the web views and the popover tell the event loop.
    #[derive(Debug)]
    pub enum Signal {
        Message(Surface, Message),
        /// A page has finished loading.
        Loaded(Surface),
        /// The popover stopped being the key window: the user clicked somewhere else.
        Resigned,
        /// Escape reached the popover itself.
        Escape,
    }

    /// Where signals go: the event loop's proxy, wrapped by the caller.
    pub type Sink = Rc<dyn Fn(Signal)>;

    /// The page's ground, dark and light.
    pub const GROUND_DARK: (u8, u8, u8) = (5, 6, 8);
    pub const GROUND_LIGHT: (u8, u8, u8) = (243, 242, 237);

    pub fn ground(light: bool) -> (u8, u8, u8) {
        if light {
            GROUND_LIGHT
        } else {
            GROUND_DARK
        }
    }

    fn ns_colour((r, g, b): (u8, u8, u8)) -> Retained<NSColor> {
        NSColor::colorWithSRGBRed_green_blue_alpha(r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0, 1.0)
    }

    /// Whether the system is in light mode: the page follows it unless the user picked a theme.
    pub fn system_is_light(mtm: MainThreadMarker) -> bool {
        let app = NSApplication::sharedApplication(mtm);
        // SAFETY: AppKit's appearance name constants.
        let names = unsafe { NSArray::from_slice(&[NSAppearanceNameAqua, NSAppearanceNameDarkAqua]) };
        let best = app.effectiveAppearance().bestMatchFromAppearancesWithNames(&names);
        // SAFETY: as above.
        best.is_some_and(|n| &*n == unsafe { NSAppearanceNameAqua })
    }

    /* ---------------------------------------------------------- popover panel */

    pub struct PanelIvars {
        sink: Sink,
    }

    define_class!(
        /// The popover's window: a borderless panel that takes key focus (so the keyboard and
        /// Escape work) without activating the app, so the app in front stays in front.
        #[unsafe(super(NSPanel, NSWindow, NSResponder, objc2_foundation::NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "DrawdownPopoverPanel"]
        #[ivars = PanelIvars]
        pub struct PopoverPanel;

        impl PopoverPanel {
            #[unsafe(method(canBecomeKeyWindow))]
            fn can_become_key_window(&self) -> bool {
                true
            }

            #[unsafe(method(canBecomeMainWindow))]
            fn can_become_main_window(&self) -> bool {
                false
            }

            #[unsafe(method(resignKeyWindow))]
            fn resign_key_window(&self) {
                // SAFETY: calling the superclass's own implementation.
                unsafe {
                    let _: () = msg_send![super(self), resignKeyWindow];
                }
                (self.ivars().sink)(Signal::Resigned);
            }

            #[unsafe(method(cancelOperation:))]
            fn cancel_operation(&self, _sender: Option<&AnyObject>) {
                (self.ivars().sink)(Signal::Escape);
            }
        }
    );

    thread_local! {
        /// The popover's panel, for `put_away`.
        static OPEN_PANEL: RefCell<Option<Retained<PopoverPanel>>> = const { RefCell::new(None) };
    }

    /// Takes the popover off the screen at once: the menu is opening, and the event loop hears
    /// of that only once the menu has closed.
    pub fn put_away() {
        OPEN_PANEL.with(|p| {
            if let Some(panel) = p.borrow().as_ref() {
                panel.orderOut(None);
            }
        });
    }

    /// A view's handle, for building a web view in a window wry does not know.
    struct ViewHandle(Retained<NSView>);

    impl HasWindowHandle for ViewHandle {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let view = std::ptr::NonNull::from(&*self.0).cast();
            let raw = RawWindowHandle::AppKit(AppKitWindowHandle::new(view));
            // SAFETY: the view is retained by `self`, which the handle borrows.
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    pub struct Popover {
        pub panel: Retained<PopoverPanel>,
        pub webview: WebView,
        /// The height the page asked for, kept within the limits.
        pub height: f64,
        sink: Sink,
        /// While it is open: told of every click in another app.
        monitor: Option<Retained<AnyObject>>,
    }

    impl Popover {
        /// Created once at start-up, hidden, with the page loading, so the first click is instant.
        pub fn new(mtm: MainThreadMarker, pages: &Arc<Embedded>, sink: Sink, light: bool, private: bool) -> wry::Result<Popover> {
            let height = 520.0;
            let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(POPOVER_WIDTH, height));
            let this = PopoverPanel::alloc(mtm).set_ivars(PanelIvars { sink: sink.clone() });
            let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
            // SAFETY: NSPanel's designated initialiser with valid arguments.
            let panel: Retained<PopoverPanel> = unsafe {
                msg_send![super(this), initWithContentRect: rect, styleMask: style, backing: NSBackingStoreType::Buffered, defer: false]
            };
            // SAFETY: the panel is kept in `Popover` for the life of the app; AppKit must not free it.
            unsafe { panel.setReleasedWhenClosed(false) };
            // Above other windows, like a menu, on whichever Space is current, over full-screen
            // apps too, and left out of Exposé and window cycling.
            panel.setLevel(NSPopUpMenuWindowLevel);
            panel.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::Transient
                    | NSWindowCollectionBehavior::IgnoresCycle,
            );
            panel.setHidesOnDeactivate(false);
            panel.setOpaque(true);
            panel.setHasShadow(true);
            panel.setBackgroundColor(Some(&ns_colour(ground(light))));

            OPEN_PANEL.with(|p| *p.borrow_mut() = Some(panel.clone()));
            let content = panel.contentView().expect("a panel has a content view");
            let webview = build(&ViewHandle(content), POPOVER_URL, Surface::Popover, pages, sink.clone(), light, false, private)?;
            Ok(Popover { panel, webview, height, sink, monitor: None })
        }

        pub fn is_visible(&self) -> bool {
            self.panel.isVisible()
        }

        /// Shown, or put away by `put_away` and not yet hidden here.
        pub fn is_open(&self) -> bool {
            self.monitor.is_some() || self.is_visible()
        }

        /// Shows it at `frame`, takes key focus (without activating the app) and tells the page.
        pub fn show(&mut self, frame: Frame) {
            self.place(frame, false);
            self.panel.makeKeyAndOrderFront(None);
            let _ = self.webview.focus();
            call(&self.webview, "shown()");
            // A click in another app closes it. Losing key focus does too (`resignKeyWindow`), but
            // an app that is not active is not always told; this hears every such click.
            if self.monitor.is_none() {
                let sink = self.sink.clone();
                let block = block2::RcBlock::new(move |_: std::ptr::NonNull<NSEvent>| sink(Signal::Resigned));
                let mask = NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::OtherMouseDown;
                self.monitor = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &block);
            }
        }

        pub fn place(&self, f: Frame, animate: bool) {
            let rect = NSRect::new(NSPoint::new(f.x, f.y), NSSize::new(f.w, f.h));
            self.panel.setFrame_display_animate(rect, true, animate);
        }

        pub fn hide(&mut self) {
            if let Some(monitor) = self.monitor.take() {
                // SAFETY: the object `addGlobalMonitorForEventsMatchingMask` returned.
                unsafe { NSEvent::removeMonitor(&monitor) };
            }
            self.panel.orderOut(None);
        }

        pub fn set_ground(&self, light: bool) {
            self.panel.setBackgroundColor(Some(&ns_colour(ground(light))));
            let (r, g, b) = ground(light);
            let _ = self.webview.set_background_color((r, g, b, 255));
        }
    }

    /* --------------------------------------------------------- the web view */

    /// One of the app's web views, on `host` (a window), at `url`. Every request to the
    /// `drawdown` scheme is answered by `pages`, off the main thread; it may load nothing but the
    /// app's own page; a link to the web or to mail opens in the default app; messages from the
    /// page and its loads go to `sink`. `focused` takes the keyboard (and activates the app);
    /// `private` keeps nothing on disk (the development aid).
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        host: &impl HasWindowHandle,
        url: &str,
        surface: Surface,
        pages: &Arc<Embedded>,
        sink: Sink,
        light: bool,
        focused: bool,
        private: bool,
    ) -> wry::Result<WebView> {
        let served = Arc::clone(pages);
        let messages = sink.clone();
        let loads = sink;
        let (r, g, b) = ground(light);
        let webview = WebViewBuilder::new()
            .with_url(url)
            .with_background_color((r, g, b, 255))
            .with_incognito(private)
            // Out of sight (the popover closed, the window hidden or covered), WebKit suspends the
            // page: no timers, no drawing. The snapshots are taken of pages never on screen.
            .with_background_throttling(if private { BackgroundThrottlingPolicy::Disabled } else { BackgroundThrottlingPolicy::Suspend })
            .with_focused(focused)
            .with_accept_first_mouse(true)
            .with_back_forward_navigation_gestures(false)
            .with_allow_link_preview(false)
            // The page's own scrolling stays inside it: no rubber band pulling the whole page
            // away from the popover's edges.
            .with_initialization_script_for_main_only(
                "document.documentElement.style.setProperty('overscroll-behavior', 'none');",
                true,
            )
            .with_asynchronous_custom_protocol(SCHEME.into(), move |_id, request, responder| {
                let origin = request.headers().get("origin").and_then(|v| v.to_str().ok());
                let Some(target) = scheme_target(&request.uri().to_string(), origin) else {
                    let refused = Reply {
                        status: 403,
                        content_type: "application/json",
                        body: Cow::Borrowed(br#"{"error":"This request did not come from the drawdown app."}"#),
                    };
                    responder.respond(response(refused));
                    return;
                };
                let method = request.method().to_string();
                served.answer_then(method, target, request.into_body(), move |reply| responder.respond(response(reply)));
            })
            .with_navigation_handler(|url| match navigation(&url) {
                Nav::Inside => true,
                Nav::Outside => {
                    open_outside(&url);
                    false
                }
                Nav::Refused => false,
            })
            // `window.open` and `target="_blank"`: never a second web view.
            .with_new_window_req_handler(|url, _| {
                if navigation(&url) == Nav::Outside {
                    open_outside(&url);
                }
                NewWindowResponse::Deny
            })
            .with_ipc_handler(move |request| {
                // Only the app's own page may send messages.
                if is_inside(&request.uri().to_string()) {
                    if let Some(m) = parse_message(request.body()) {
                        messages(Signal::Message(surface, m));
                    }
                }
            })
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, PageLoadEvent::Finished) {
                    loads(Signal::Loaded(surface));
                }
            })
            .build(host)?;
        // Tab moves through links as well as buttons and fields, as in Safari with the option on.
        // SAFETY: the web view's live preferences, changed on the main thread.
        unsafe { webview.webview().configuration().preferences().setTabFocusesLinks(true) };
        Ok(webview)
    }

    fn response(reply: Reply) -> wry::http::Response<Cow<'static, [u8]>> {
        let cache = reply.cache_control();
        wry::http::Response::builder()
            .status(reply.status)
            .header(wry::http::header::CONTENT_TYPE, reply.content_type)
            .header(wry::http::header::CACHE_CONTROL, cache)
            .body(reply.body)
            .unwrap_or_else(|_| wry::http::Response::new(Cow::Borrowed(&b""[..])))
    }

    /// Hands an address to the default browser or mail app. A click can arrive twice (the
    /// navigation and the new-window request for one `target="_blank"` link), so the same
    /// address within a second is opened once.
    fn open_outside(url: &str) {
        thread_local! {
            static LAST: RefCell<Option<(String, std::time::Instant)>> = const { RefCell::new(None) };
        }
        let repeat = LAST.with(|last| {
            let mut last = last.borrow_mut();
            let repeat = last.as_ref().is_some_and(|(u, at)| u == url && at.elapsed().as_millis() < 1000);
            *last = Some((url.to_string(), std::time::Instant::now()));
            repeat
        });
        if !repeat {
            let _ = std::process::Command::new("open").arg(url).spawn();
        }
    }

    /// Calls one of the page's functions (`report()`, `reading(true)`, `shown()`), if the page
    /// has it.
    pub fn call(webview: &WebView, call: &str) {
        let name = call.split('(').next().unwrap_or_default();
        let js = format!("window.drawdown && typeof window.drawdown.{name} === 'function' && window.drawdown.{call};");
        let _ = webview.evaluate_script(&js);
    }

    /// Puts text on the system pasteboard.
    pub fn copy_text(text: &str) {
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        // SAFETY: AppKit's string type constant.
        pasteboard.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
    }

    /// An `NSImage` from premultiplied RGBA pixels, `side` square, shown at `points` square.
    fn image(rgba: &[u8], side: usize, points: f64) -> Option<Retained<NSImage>> {
        // SAFETY: a null planes pointer makes AppKit allocate the buffer, which is then filled
        // with exactly `side * side * 4` bytes, the size the arguments describe.
        unsafe {
            let rep = NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                std::ptr::null_mut(),
                side as isize,
                side as isize,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                (side * 4) as isize,
                32,
            )?;
            let data = rep.bitmapData();
            if data.is_null() || rgba.len() != side * side * 4 {
                return None;
            }
            std::ptr::copy_nonoverlapping(rgba.as_ptr(), data, rgba.len());
            rep.setSize(NSSize::new(points, points));
            let img = NSImage::initWithSize(NSImage::alloc(), NSSize::new(points, points));
            img.addRepresentation(&rep);
            Some(img)
        }
    }

    /// Gives the app its icon for the Dock and the app switcher.
    pub fn set_app_icon(mtm: MainThreadMarker) {
        const SIDE: usize = 512;
        if let Some(img) = image(&app_icon(SIDE), SIDE, 512.0) {
            // SAFETY: setting the application's icon image on the main thread.
            unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&img)) };
        }
    }

    /// The menu bar while the dashboard window is open: without an Edit menu, copy and paste do
    /// not work in a web view. Kept for the life of the app once made.
    pub fn app_menu() -> Option<tray_icon::menu::Menu> {
        use tray_icon::menu::{Menu, PredefinedMenuItem as P, Submenu};
        let app = Submenu::with_items(
            "drawdown",
            true,
            &[&P::hide(None), &P::hide_others(None), &P::show_all(None), &P::separator(), &P::quit(None)],
        )
        .ok()?;
        let edit = Submenu::with_items(
            "Edit",
            true,
            &[&P::undo(None), &P::redo(None), &P::separator(), &P::cut(None), &P::copy(None), &P::paste(None), &P::select_all(None)],
        )
        .ok()?;
        let window = Submenu::with_items("Window", true, &[&P::minimize(None), &P::close_window(None)]).ok()?;
        let menu = Menu::with_items(&[&app, &edit, &window]).ok()?;
        menu.init_for_nsapp();
        window.set_as_windows_menu_for_nsapp();
        Some(menu)
    }

    /* ------------------------------------------------------- development aid */

    /// Development aid (`DRAWDOWN_SNAPSHOT`): saves a PNG of what a web view has drawn, using
    /// WebKit's own snapshot, then calls `done` with the outcome.
    pub fn snapshot(webview: &WebView, path: PathBuf, done: impl FnOnce(Result<(), String>) + 'static) {
        let done = RefCell::new(Some(done));
        let block = block2::RcBlock::new(move |img: *mut NSImage, _err: *mut objc2_foundation::NSError| {
            // SAFETY: WebKit passes a valid image or null.
            let png = unsafe { img.as_ref() }
                .and_then(|img| img.TIFFRepresentation())
                .and_then(|tiff| NSBitmapImageRep::imageRepWithData(&tiff))
                // SAFETY: an empty properties dictionary is valid.
                .and_then(|rep| unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) });
            let outcome = match png {
                Some(data) => std::fs::write(&path, data.to_vec()).map_err(|e| format!("{}: {e}", path.display())),
                None => Err("WebKit returned no image".into()),
            };
            if let Some(done) = done.borrow_mut().take() {
                done(outcome);
            }
        });
        // SAFETY: a nil configuration snapshots the visible bounds; the block lives until called.
        unsafe { webview.webview().takeSnapshotWithConfiguration_completionHandler(None, &block) };
    }

    /// Asks the page whether it has drawn a report: loaded, its fonts in, no loading screen up,
    /// something in it. `answer` gets the page's light or dark theme with it.
    pub fn page_drawn(webview: &WebView, answer: impl Fn(Option<bool>) + Send + 'static) {
        let js = "(() => { const l = document.getElementById('loader'); \
                  const ready = document.readyState === 'complete' && document.fonts.status === 'loaded' \
                  && (!l || l.hidden) && document.body && document.body.innerText.trim().length > 0; \
                  return ready ? document.documentElement.dataset.theme || 'dark' : ''; })()";
        let _ = webview.evaluate_script_with_callback(js, move |out| {
            let theme = out.trim_matches('"');
            answer(match theme {
                "" => None,
                t => Some(t == "light"),
            })
        });
    }

    /// Runs a script in a page; `answer` gets its value as JSON.
    pub fn eval(webview: &WebView, js: &str, answer: impl Fn(String) + Send + 'static) {
        let _ = webview.evaluate_script_with_callback(js, answer);
    }

    /// Asks the page for its theme (true for light).
    pub fn page_theme(webview: &WebView, answer: impl Fn(bool) + Send + 'static) {
        let js = "document.documentElement.dataset.theme || ''";
        let _ = webview.evaluate_script_with_callback(js, move |out| {
            match out.trim_matches('"') {
                "light" => answer(true),
                "dark" => answer(false),
                _ => {}
            }
        });
    }

    /// The window a web view is in.
    pub fn window_of(webview: &WebView) -> Retained<NSWindow> {
        webview.ns_window()
    }

    /// Sets a window's and its web view's ground.
    pub fn set_ground(window: &NSWindow, webview: &WebView, light: bool) {
        window.setBackgroundColor(Some(&ns_colour(ground(light))));
        let (r, g, b) = ground(light);
        let _ = webview.set_background_color((r, g, b, 255));
    }

    /// The app's `NSApplication`.
    pub fn app(mtm: MainThreadMarker) -> Retained<NSApplication> {
        NSApplication::sharedApplication(mtm)
    }

    /// Whether the event being handled is a control-click, which macOS treats as a right click.
    pub fn control_click(mtm: MainThreadMarker) -> bool {
        app(mtm).currentEvent().is_some_and(|e| e.modifierFlags().contains(NSEventModifierFlags::Control))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_views_load_only_the_apps_own_page() {
        assert_eq!(navigation("drawdown://localhost/"), Nav::Inside);
        assert_eq!(navigation("drawdown://localhost/?shell=window#limits"), Nav::Inside);
        assert_eq!(navigation("DRAWDOWN://LOCALHOST/api/report"), Nav::Inside);
        assert_eq!(navigation("drawdown://localhost"), Nav::Inside);
        // Ordinary links leave for the default browser or mail app.
        assert_eq!(navigation("https://example.com/docs"), Nav::Outside);
        assert_eq!(navigation("http://example.com"), Nav::Outside);
        assert_eq!(navigation("mailto:a@example.com"), Nav::Outside);
        // Everything else stays shut, including names made to look like the app's.
        for url in [
            "drawdown://localhost.example.com/",
            "drawdown://localhost:8080/",
            "drawdown://localhost@example.com/",
            "drawdown://evil/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "about:blank",
            "ftp://example.com/",
            "https://",
            "",
        ] {
            assert_eq!(navigation(url), Nav::Refused, "{url}");
        }
    }

    #[test]
    fn the_scheme_answers_its_own_origin_only() {
        assert_eq!(scheme_target("drawdown://localhost/api/report", None).as_deref(), Some("/api/report"));
        assert_eq!(scheme_target("drawdown://localhost/api/report?refresh=1", Some("drawdown://localhost")).as_deref(), Some("/api/report?refresh=1"));
        assert_eq!(scheme_target("drawdown://localhost", None).as_deref(), Some("/"));
        assert_eq!(scheme_target("drawdown://localhost?shell=popover#glance", None).as_deref(), Some("/?shell=popover"));
        assert_eq!(scheme_target("drawdown://localhost/#limits", None).as_deref(), Some("/"));
        // Another origin cannot read it.
        assert_eq!(scheme_target("drawdown://localhost/api/config", Some("https://example.com")), None);
        assert_eq!(scheme_target("drawdown://localhost/api/config", Some("null")), None);
        assert_eq!(scheme_target("drawdown://other/api/config", None), None);
        assert_eq!(scheme_target("drawdown://localhost.example.com/", None), None);
    }

    #[test]
    fn page_messages_are_read_and_junk_is_ignored() {
        assert_eq!(parse_message(r#"{"do":"open","view":"limits"}"#), Some(Message::Open("limits".into())));
        assert_eq!(parse_message(r#"{"do":"open"}"#), Some(Message::Open("overview".into())));
        assert_eq!(parse_message(r#"{"do":"read"}"#), Some(Message::Read));
        assert_eq!(parse_message(r#"{"do":"copy","text":"drawdown next"}"#), Some(Message::Copy("drawdown next".into())));
        assert_eq!(parse_message(r#"{"do":"size","height":520}"#), Some(Message::Size(520.0)));
        assert_eq!(parse_message(r#"{"do":"size","height":312.5}"#), Some(Message::Size(312.5)));
        assert_eq!(parse_message(r#"{"do":"close"}"#), Some(Message::Close));
        assert_eq!(parse_message(r#"{"do":"quit","extra":true}"#), Some(Message::Quit));
        for junk in [
            "",
            "close",
            "{}",
            "[]",
            "null",
            r#"{"do":"explode"}"#,
            r#"{"do":5}"#,
            r#"{"do":"open","view":"limits'); alert(1); ('"}"#,
            r#"{"do":"open","view":"Limits"}"#,
            r#"{"do":"open","view":""}"#,
            r#"{"do":"open","view":7}"#,
            r#"{"do":"copy"}"#,
            r#"{"do":"copy","text":12}"#,
            r#"{"do":"size"}"#,
            r#"{"do":"size","height":"520"}"#,
            r#"{"do":"size","height":-4}"#,
            r#"{"do":"size","height":1e999}"#,
            r#"{"do":"read""#,
        ] {
            assert_eq!(parse_message(junk), None, "{junk}");
        }
        let long = format!(r#"{{"do":"copy","text":"{}"}}"#, "x".repeat(COPY_LIMIT + 1));
        assert_eq!(parse_message(&long), None);
    }

    fn f(x: f64, y: f64, w: f64, h: f64) -> Frame {
        Frame { x, y, w, h }
    }

    #[test]
    fn the_popover_hangs_under_the_item_and_stays_on_its_screen() {
        // A 1512 x 982 point display with a 37-point menu bar; the item at x 1000, 40 wide.
        let visible = f(0.0, 0.0, 1512.0, 945.0);
        let item = f(1000.0, 945.0, 40.0, 37.0);
        let p = popover_frame(item, visible, 520.0, 2.0);
        assert_eq!(p, f(820.0, 945.0 - 4.0 - 520.0, 400.0, 520.0));
        // Near the right edge it moves left to stay 8 points inside.
        let p = popover_frame(f(1470.0, 945.0, 30.0, 37.0), visible, 520.0, 2.0);
        assert_eq!(p.x + p.w, 1512.0 - 8.0);
        // Its height is the page's, at least 240 and at most 860.
        assert_eq!(popover_frame(item, visible, 90.0, 2.0).h, 240.0);
        assert_eq!(popover_frame(item, visible, 1270.0, 2.0).h, 860.0);
        // On a shorter screen, at most the visible height less 48.
        let short = f(0.0, 0.0, 1280.0, 775.0);
        let p = popover_frame(f(600.0, 775.0, 30.0, 25.0), short, 1270.0, 1.0);
        assert_eq!((p.y, p.h), (775.0 - 4.0 - 727.0, 775.0 - 48.0));
        // And never more than fits under the item, if that is less.
        let p = popover_frame(f(600.0, 500.0, 30.0, 24.0), f(0.0, 0.0, 1280.0, 560.0), 1270.0, 1.0);
        assert_eq!((p.y, p.h), (8.0, 500.0 - 4.0 - 8.0));
        // Where the visible height less 48 is under the minimum, the minimum, as it fits.
        let p = popover_frame(f(600.0, 270.0, 30.0, 24.0), f(0.0, 0.0, 1280.0, 270.0), 1270.0, 1.0);
        assert_eq!(p.h, 240.0);
        // Edges land on whole device pixels: half points at 2x, whole points at 1x.
        let p = popover_frame(f(1000.3, 945.0, 41.0, 37.0), visible, 333.3, 2.0);
        assert_eq!(((p.x * 2.0).fract(), (p.h * 2.0).fract()), (0.0, 0.0));
        let p = popover_frame(f(1000.3, 945.0, 41.0, 37.0), visible, 333.3, 1.0);
        assert_eq!((p.x.fract(), p.h.fract()), (0.0, 0.0));
    }

    #[test]
    fn on_a_second_display_the_popover_uses_that_displays_frame() {
        // A 1920 x 1080 display to the left of the main one and lower: negative coordinates.
        let visible = f(-1920.0, -200.0, 1920.0, 1055.0);
        let item = f(-60.0, 855.0, 32.0, 25.0);
        let p = popover_frame(item, visible, 600.0, 1.0);
        // Pushed in from the display's right edge (at x 0), not the main display's.
        assert_eq!(p.x, -8.0 - 400.0);
        assert_eq!(p.y + p.h, 855.0 - 4.0);
        assert!(p.x >= visible.x + 8.0);
        // And one at the far left of that display.
        let p = popover_frame(f(-1915.0, 855.0, 32.0, 25.0), visible, 600.0, 1.0);
        assert_eq!(p.x, -1920.0 + 8.0);
    }

    #[test]
    fn the_app_icon_is_the_mark_on_the_ground() {
        let side = 128;
        let icon = app_icon(side);
        assert_eq!(icon.len(), side * side * 4);
        let px = |x: usize, y: usize| &icon[(y * side + x) * 4..(y * side + x) * 4 + 4];
        // Outside the rounded body: nothing.
        assert_eq!(px(0, 0), [0, 0, 0, 0]);
        assert_eq!(px(side - 1, side - 1), [0, 0, 0, 0]);
        // The triangle's middle is the level blue, the line under its tip ink, the body ground.
        let at = |u: f64| (u * side as f64 / 1024.0) as usize;
        // Grid point (12, 6) of the mark: unit 22 on 1024, origin 512 - 12 * 22 = 248.
        assert_eq!(px(at(248.0 + 12.0 * 22.0), at(248.0 + 6.0 * 22.0)), [59, 147, 255, 255]);
        assert_eq!(px(at(248.0 + 4.0 * 22.0), at(248.0 + 13.0 * 22.0)), [243, 242, 237, 255]);
        assert_eq!(px(at(200.0), at(200.0)), [5, 6, 8, 255]);
    }
}
