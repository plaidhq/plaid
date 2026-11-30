//! Settings window ("edge light", dark): a header with the page pills, one page, a status line. Pages read settings live
//! from settings.json and the dictation history from disk (refreshed when records.jsonl changes); anything that
//! changes records goes to the controller as a `Msg`, which owns the store while the app runs.
pub mod assets;
mod board;
mod commands;
mod dictionary;
mod general;
mod history;
mod key_field;
pub mod mav;
pub mod onboarding;
mod overview;
mod perf;
mod refine;
#[cfg(all(feature = "snapshot", any(target_os = "macos", target_os = "linux")))]
pub mod snapshot;

use crate::{config, hotkey, secret};
use gpui_kit::base::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use mav::*;
use plaid_core::dictation::Msg;
use plaid_core::store::Store;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

actions!(plaid, [CloseWindow, Minimize, Quit]);

/// Standard window shortcuts for the settings and onboarding windows. The app has no main menu (it is a menu bar
/// app), so AppKit supplies none of these. Text fields keep their own bindings (gpui-base input).
pub fn bind_keys(cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("cmd-q", Quit, None),
    ]);
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([KeyBinding::new("ctrl-w", CloseWindow, None)]);
    // The global handlers only mark the action handled; the keystroke observer then acts on the window that
    // received the key (App alone does not know it, and active_window is the platform's key window).
    cx.on_action(|_: &CloseWindow, _| {});
    cx.on_action(|_: &Minimize, _| {});
    cx.observe_keystrokes(|e, window, _| match e.action.as_deref() {
        Some(a) if a.as_any().is::<CloseWindow>() => window.remove_window(),
        Some(a) if a.as_any().is::<Minimize>() => window.minimize_window(),
        _ => {}
    })
    .detach();
    cx.on_action(|_: &Quit, cx| cx.quit());
}

/// Registers the bundled fonts and the dark palette the kit's text input draws with. Call after `gpui_kit::init`.
pub fn init(cx: &mut App) {
    let fonts: [&'static [u8]; 5] = [
        include_bytes!("../../resources/fonts/SpaceGrotesk-Regular.ttf"),
        include_bytes!("../../resources/fonts/SpaceGrotesk-Medium.ttf"),
        include_bytes!("../../resources/fonts/SpaceGrotesk-Bold.ttf"),
        include_bytes!("../../resources/fonts/JetBrainsMono-Regular.ttf"),
        include_bytes!("../../resources/fonts/JetBrainsMono-SemiBold.ttf"),
    ];
    let fonts = fonts.into_iter().map(std::borrow::Cow::Borrowed).collect();
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        crate::trace::log(&format!("fonts: {e}"));
    }
    let theme = gpui_kit::base::Theme::global_mut(cx);
    theme.appearance = gpui_kit::base::ThemeAppearance::Dark;
    let c = &mut theme.tokens.colors;
    c.foreground = hex(TEXT);
    c.muted_foreground = hex(TEXT3);
    c.surface = hex(WELL);
    c.background = hex(BG);
    c.border = hexa(LINE2);
    c.accent = hex(0x2f6f8c);
    c.selection = tint(CYAN, 0x55);
    // gpui-component's root plugin fills every kit window with its own theme's background, white by default,
    // under whatever the window paints. Each window paints its own ground, and the settings window's must let
    // the blurred desktop through.
    let t = gpui_kit::component::Theme::global_mut(cx);
    let clear = transparent_black();
    t.tokens.background = gpui_kit::component::ThemeToken::new(clear, clear.into());
    t.colors.background = clear;
}

/// What the running app hands the settings window: the controller's inbox and the hotkey hook's state.
pub struct Live {
    pub tx: async_channel::Sender<Msg>,
    pub keys: Arc<hotkey::State>,
}

impl Global for Live {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    /// 概览: usage over a picked range, then the 性能 diagnostics for the same range.
    Overview,
    History,
    /// 鲸喷榜: Cloud users' leaderboard; its tab shows only while signed in to Cloud.
    Board,
    /// 设置 → 通用: talk keys, microphone and recording, the HUD.
    General,
    /// 设置 → 服务: which services run recognition and the LLM, and their keys (Volcengine, the LLM endpoint and
    /// prompts). The place a Plaid Cloud / BYOK switch will go.
    Service,
    /// 设置 → 润色: how text is polished (local rules, levels, apps, styles, context); the endpoint is on 服务.
    Refine,
    Dictionary,
    Commands,
    /// 设置 → 数据: data folder, kept recordings, privacy note.
    Data,
    /// 设置 → 关于: version and updates, diagnostics, links.
    About,
}

impl Page {
    #[cfg_attr(not(feature = "snapshot"), allow(dead_code))]
    pub const ALL: [Page; 10] = [
        Page::Overview,
        Page::History,
        Page::Board,
        Page::General,
        Page::Service,
        Page::Refine,
        Page::Dictionary,
        Page::Commands,
        Page::Data,
        Page::About,
    ];

    /// The header tabs; 设置 stands for the settings pages.
    const TOP: [Page; 4] = [Page::Overview, Page::History, Page::Board, Page::General];

    /// The 设置 sidebar, in order; a rule goes before 数据 and 关于.
    const SETTINGS: [Page; 7] = [
        Page::General,
        Page::Service,
        Page::Refine,
        Page::Dictionary,
        Page::Commands,
        Page::Data,
        Page::About,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Page::Overview => "概览",
            Page::History => "历史",
            Page::Board => "鲸喷榜",
            Page::General => "通用",
            Page::Service => "服务",
            Page::Refine => "润色",
            Page::Dictionary => "词典",
            Page::Commands => "命令",
            Page::Data => "数据",
            Page::About => "关于",
        }
    }

    fn is_setting(self) -> bool {
        Page::SETTINGS.contains(&self)
    }

    /// The header tab this page lights up.
    fn top(self) -> Page {
        if self.is_setting() {
            Page::General
        } else {
            self
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Page::Overview => "overview",
            Page::History => "history",
            Page::Board => "board",
            Page::Service => "service",
            Page::Refine => "refine",
            Page::Dictionary => "dictionary",
            Page::Commands => "commands",
            Page::General => "general",
            Page::Data => "data",
            Page::About => "about",
        }
    }
}

/// A connected input device: (cpal id, name).
pub type Mic = (String, String);

/// Facts from the OS that pages show. Snapshot runs use a fixture instead of touching the keychain or audio.
#[derive(Clone)]
pub struct Facts {
    pub volc_key: bool,
    /// A Plaid Cloud device token is stored (or given by PLAID_CLOUD_TOKEN).
    pub cloud_token: bool,
    pub mics: Vec<Mic>,
    pub default_mic: Option<String>,
    pub trusted: bool,
    /// Snapshot runs: never touch the keychain.
    pub fixture: bool,
}

impl Facts {
    pub fn load() -> Facts {
        let (mics, default_mic) = mics();
        Facts {
            volc_key: secret::get("apiKey").ok().flatten().is_some(),
            cloud_token: secret::cloud_token().is_ok(),
            mics,
            default_mic,
            trusted: trusted(),
            fixture: false,
        }
    }
}

pub fn trusted() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::mac::trusted()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Input devices without opening any stream.
fn mics() -> (Vec<Mic>, Option<String>) {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let name = |d: &cpal::Device| d.description().map(|d| d.to_string()).ok();
    let list = host
        .input_devices()
        .map(|ds| {
            ds.filter_map(|d| Some((d.id().ok()?.id().to_string(), name(&d)?)))
                .filter(|(_, n)| {
                    !n.starts_with("CADefaultDeviceAggregate")
                        && !n.starts_with("VPAUAggregateAudioDevice")
                })
                .collect()
        })
        .unwrap_or_default();
    (list, host.default_input_device().as_ref().and_then(name))
}

/// Shared state of the settings window: history from disk, OS facts. Pages observe it; `notify` re-renders all.
pub struct Model {
    pub store: Store,
    stamp: Option<SystemTime>,
    pub facts: Facts,
}

impl Model {
    pub fn new(facts: Facts) -> Model {
        let dir = config::data_dir();
        Model {
            stamp: stamp(),
            store: Store::load(&dir),
            facts,
        }
    }

    /// Reloads the history when records.jsonl or commands.jsonl changed on disk.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let s = stamp();
        if s != self.stamp {
            self.stamp = s;
            self.store = Store::load(&config::data_dir());
            cx.notify();
        }
    }

    /// Writes a setting and re-renders the pages.
    pub fn set(&mut self, key: &str, v: impl Into<serde_json::Value>, cx: &mut Context<Self>) {
        if let Err(e) = config::set(key, v.into()) {
            crate::trace::log(&format!("settings: {key}: {e}"));
        }
        cx.notify();
    }
}

/// Latest change to records.jsonl or commands.jsonl.
fn stamp() -> Option<SystemTime> {
    ["records.jsonl", plaid_core::store::COMMANDS]
        .iter()
        .filter_map(|f| {
            std::fs::metadata(config::data_dir().join(f))
                .and_then(|m| m.modified())
                .ok()
        })
        .max()
}

/// Bool settings the Swift app reads as `!= "0"` (unset = on).
pub fn on_unless_zero(key: &str) -> bool {
    config::value(key).as_deref() != Some("0")
}

/// Bool settings the Swift app reads as `== "1"` (unset = off).
pub fn on_if_one(key: &str) -> bool {
    config::value(key).as_deref() == Some("1")
}

pub fn bool_str(on: bool) -> &'static str {
    if on { "1" } else { "0" }
}

/// Posts to the controller when the app is running (not in snapshot runs).
pub fn send(m: Msg, cx: &App) {
    if let Some(l) = cx.try_global::<Live>() {
        let _ = l.tx.try_send(m);
    }
}

/// Opens a URL in the default browser.
pub fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(windows)]
    let r = std::process::Command::new("cmd")
        .args(["/c", "start", "", url])
        .spawn();
    #[cfg(not(any(target_os = "macos", windows)))]
    let r: std::io::Result<()> = Ok(());
    if let Err(e) = r {
        crate::trace::log(&format!("open {url}: {e}"));
    }
}

/// Reveals a path in Finder / Explorer.
pub fn reveal(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn();
    #[cfg(windows)]
    let r = std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .spawn();
    #[cfg(not(any(target_os = "macos", windows)))]
    let r: std::io::Result<()> = Ok(());
    if let Err(e) = r {
        crate::trace::log(&format!("reveal: {e}"));
    }
}

/// The label for buttons that call `reveal`.
pub fn reveal_label() -> &'static str {
    if cfg!(windows) {
        "在资源管理器中显示"
    } else {
        "在访达中显示"
    }
}

/// The data folder as the user knows it.
pub fn data_dir_label() -> String {
    let d = config::data_dir().display().to_string();
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && d.starts_with(&h) => format!("~{}", &d[h.len()..]),
        _ => d,
    }
}

/// A text field in the square bezel; the editor is the kit's unstyled input.
pub fn field(state: &Entity<InputState>, width: f32, window: &Window, cx: &App) -> Div {
    let focused = state.read(cx).focus_handle(cx).is_focused(window);
    field_frame(focused)
        .w(px(width))
        .h(px(30.))
        .px(px(10.))
        .child(div().flex_1().min_w_0().child(Input::new(state)))
}

/// A pop-up button with its drawn menu. The page keeps which menu is open (`open`), toggles it on click, and
/// gets `pick(index)`; clicking outside closes it through `close`.
#[allow(clippy::too_many_arguments)]
pub fn pick_list(
    id: &'static str,
    width: f32,
    current: impl Into<SharedString>,
    items: Vec<MenuEntry>,
    open: bool,
    toggle: impl Fn(&mut Window, &mut App) + 'static,
    close: impl Fn(&mut Window, &mut App) + 'static,
    pick: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> Div {
    drop_menu(
        id,
        popup(id, current, width),
        width,
        items,
        open,
        toggle,
        close,
        pick,
    )
}

/// `pick_list` with any face: the menu named `{id}-menu` opens over `face`.
#[allow(clippy::too_many_arguments)]
pub fn drop_menu(
    id: impl Into<SharedString>,
    face: Stateful<Div>,
    width: f32,
    items: Vec<MenuEntry>,
    open: bool,
    toggle: impl Fn(&mut Window, &mut App) + 'static,
    close: impl Fn(&mut Window, &mut App) + 'static,
    pick: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> Div {
    let id: SharedString = id.into();
    div()
        .flex()
        .flex_col()
        .child(face.on_click(move |_, w, cx| toggle(w, cx)))
        .when(open, |d| {
            // The menu opens with the checked item over the button face.
            let lift = items.iter().position(|i| i.checked).unwrap_or(0) as f32 * MENU_ROW + 5.;
            d.child(deferred(
                anchored().snap_to_window_with_margin(px(8.)).child(
                    menu(SharedString::from(format!("{id}-menu")), width, items, pick)
                        .mt(px(-lift))
                        .on_mouse_down_out(move |_, w, cx| close(w, cx)),
                ),
            ))
        })
}

pub struct Settings {
    page: Page,
    model: Entity<Model>,
    pages: Vec<(Page, AnyView)>,
    /// 词典 suggestions waiting for a decision (sidebar badge); recounted when the model or hotwords.txt changes.
    pending: usize,
    /// The page shown before the last switch: the header pill slides from its tab, the sidebar pill from its row.
    from: Option<Page>,
    /// The settings page 设置 reopens.
    setting: Page,
    /// Each tab's (left, width) inside the nav row, measured while painting; the pill slides between them.
    tabs: Rc<RefCell<Vec<(Page, f32, f32)>>>,
    nav_x: Rc<Cell<f32>>,
}

impl Settings {
    pub fn new(
        page: Page,
        model: Entity<Model>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Settings {
        cx.observe(&model, |this, _, cx| this.count_pending(cx))
            .detach();
        cx.observe_window_activation(window, |_, window, cx| {
            // Shortcut recording only while the window is frontmost: otherwise the hook would swallow and bind the
            // next key typed in another app. Closing the recorder's channel ends the page's recording state.
            if !window.is_window_active()
                && let Some(l) = cx.try_global::<Live>()
            {
                l.keys.stop_recording();
            }
            cx.notify();
        })
        .detach();
        let pending = dictionary::pending(model.read(cx));
        Settings {
            page,
            model,
            pages: vec![],
            pending,
            from: None,
            setting: if page.is_setting() {
                page
            } else {
                Page::General
            },
            tabs: Rc::default(),
            nav_x: Rc::default(),
        }
    }

    fn count_pending(&mut self, cx: &mut Context<Self>) {
        self.pending = dictionary::pending(self.model.read(cx));
        cx.notify();
    }

    pub fn show(&mut self, page: Page, cx: &mut Context<Self>) {
        if page != self.page {
            self.from = Some(self.page);
        }
        self.page = page;
        if page.is_setting() {
            self.setting = page;
        }
        self.shown(page, cx);
        cx.notify();
    }

    /// Tells a cached page it is in view again (a new one is told when created).
    fn shown(&self, page: Page, cx: &mut Context<Self>) {
        let view = self.pages.iter().find(|(p, _)| *p == page);
        let Some((_, v)) = view else { return };
        if let Ok(r) = v.clone().downcast::<refine::Refine>() {
            r.update(cx, |r, cx| r.shown(cx));
        } else if let Ok(b) = v.clone().downcast::<board::Board>() {
            b.update(cx, |b, cx| b.shown(cx));
        } else if let Ok(d) = v.clone().downcast::<dictionary::Dictionary>() {
            d.update(cx, |d, cx| d.shown(cx));
        }
    }

    fn view(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) -> AnyView {
        if let Some((_, v)) = self.pages.iter().find(|(p, _)| *p == page) {
            return v.clone();
        }
        let m = self.model.clone();
        let v: AnyView = match page {
            Page::General | Page::Data | Page::About => cx
                .new(|cx| general::General::new(m, page, window, cx))
                .into(),
            Page::History => {
                let s = cx.entity().downgrade();
                let go = move |p: Page, _: &mut Window, cx: &mut App| {
                    let _ = s.update(cx, |s, cx| s.show(p, cx));
                };
                cx.new(|cx| history::History::new(m, go, window, cx)).into()
            }
            Page::Service | Page::Refine => {
                let nav = cx.entity().downgrade();
                cx.new(|cx| refine::Refine::new(m, page, nav, window, cx))
                    .into()
            }
            Page::Commands => cx.new(|cx| commands::Commands::new(m, window, cx)).into(),
            Page::Overview => cx.new(|cx| overview::Overview::new(m, window, cx)).into(),
            Page::Board => cx.new(|cx| board::Board::new(m, window, cx)).into(),
            Page::Dictionary => {
                let nav = cx.entity().downgrade();
                cx.new(|cx| dictionary::Dictionary::new(m, nav, window, cx))
                    .into()
            }
        };
        self.pages.push((page, v.clone()));
        self.shown(page, cx);
        v
    }

    /// The page area. In the app a page switch fades the new page in while it settles 6 px up; snapshot runs draw
    /// it at rest so shots never catch the fade.
    fn page_frame(&self, page: AnyView, cx: &App) -> AnyElement {
        let frame = div().flex_1().min_h_0().min_w_0().relative().child(page);
        if cx.try_global::<Live>().is_none() {
            return frame.into_any_element();
        }
        frame
            .with_animation(
                ElementId::Name(format!("page-{}", self.page.slug()).into()),
                Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint()),
                |d, t| d.opacity(t).top(px((1. - t) * 6.)),
            )
            .into_any_element()
    }

    /// 56 px header: window lights, wordmark, page pills. Only the wordmark and the empty space drag the window,
    /// so the pills keep their clicks (Windows hit-tests drag areas natively).
    fn header(&self, active: bool, cx: &mut Context<Self>) -> Div {
        let pending = self.pending;
        let tabs = self.tabs.clone();
        let nav_x = self.nav_x.clone();
        let spot = |p: Page| {
            let x0 = nav_x.get();
            tabs.borrow()
                .iter()
                .find(|t| t.0 == p)
                .map(|t| (t.1 - x0, t.2))
        };
        // Live only (snapshots draw the pill on the tab): slide from the previous tab once both are measured.
        let top = self.page.top();
        let slide = cx
            .try_global::<Live>()
            .and(self.from.map(Page::top))
            .filter(|&f| f != top)
            .and_then(|f| Some((f, spot(f)?, spot(top)?)));
        let mut nav = div()
            .relative()
            .flex()
            .items_center()
            .gap(px(2.))
            .ml(px(10.))
            .child(
                canvas(move |b, _, _| nav_x.set(b.origin.x.into()), |_, _, _, _| {})
                    .absolute()
                    .inset_0(),
            );
        if let Some((from, a, b)) = slide {
            nav = nav.child(
                div()
                    .absolute()
                    .top_0()
                    .h(px(30.))
                    .rounded_full()
                    .bg(hexa(0xffffff17))
                    .with_animation(
                        ElementId::Name(format!("tab-pill-{}-{}", from.slug(), top.slug()).into()),
                        Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()),
                        move |d, t| {
                            d.left(px(a.0 + (b.0 - a.0) * t))
                                .w(px(a.1 + (b.1 - a.1) * t))
                        },
                    ),
            );
        }
        let cloud = self.model.read(cx).facts.cloud_token;
        for p in Page::TOP {
            if p == Page::Board && !cloud {
                continue;
            }
            if p == Page::General {
                nav = nav.child(div().w(px(1.)).h(px(14.)).mx(px(8.)).bg(hexa(LINE3)));
            }
            let on = p == top;
            let measure = {
                let tabs = tabs.clone();
                canvas(
                    move |b, _, _| {
                        let mut t = tabs.borrow_mut();
                        t.retain(|x| x.0 != p);
                        t.push((p, b.origin.x.into(), b.size.width.into()));
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0()
            };
            let count = (p == Page::General && pending > 0).then(|| count_badge(pending));
            let (id, title, go) = if p == Page::General {
                ("settings", "设置", self.setting)
            } else {
                (p.slug(), p.title(), p)
            };
            nav = nav.child(
                hit(id)
                    .flex()
                    .items_center()
                    .h(px(30.))
                    .px(px(12.))
                    .rounded_full()
                    .map(|d| {
                        if on && slide.is_some() {
                            d.text_color(hex(TEXT))
                        } else if on {
                            d.bg(hexa(0xffffff17)).text_color(hex(TEXT))
                        } else {
                            d.text_color(hex(TEXT2))
                                .hover(|s| s.text_color(hex(TEXT)).bg(hexa(0xffffff0a)))
                        }
                    })
                    .child(measure)
                    .child(title)
                    .children(count)
                    .on_click(cx.listener(move |this, _, _, cx| this.show(go, cx))),
            );
        }
        div()
            .h(px(56.))
            .flex_none()
            .flex()
            .items_center()
            .child(div().pl(px(20.)).pr(px(22.)).child(lights(active)))
            .child(
                drag_area()
                    .flex()
                    .items_center()
                    .h_full()
                    .text_size(px(19.))
                    .line_height(px(24.))
                    .font_weight(bold())
                    .child("plaid"),
            )
            .child(nav)
            .child(drag_area().flex_1().h_full())
            .children(update_offer(cx))
    }

    /// 设置's page list. In the app the pill slides between rows when the previous page was a settings page too.
    fn sidebar(&self, cx: &mut Context<Self>) -> Div {
        const ROW: f32 = 34.;
        const GAP: f32 = 2.;
        const RULE: f32 = 17.;
        let y = |p: Page| {
            let i = Page::SETTINGS.iter().position(|&s| s == p).unwrap_or(0);
            i as f32 * (ROW + GAP)
                + if p as usize >= Page::Data as usize {
                    RULE
                } else {
                    0.
                }
        };
        let slide = cx
            .try_global::<Live>()
            .and(self.from)
            .filter(|f| f.is_setting() && *f != self.page)
            .map(|f| (f, y(f), y(self.page)));
        let mut list = div().relative().flex().flex_col().gap(px(GAP));
        if let Some((from, a, b)) = slide {
            list = list.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .h(px(ROW))
                    .rounded(px(9.))
                    .bg(hexa(0xffffff12))
                    .with_animation(
                        ElementId::Name(
                            format!("side-pill-{}-{}", from.slug(), self.page.slug()).into(),
                        ),
                        Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()),
                        move |d, t| d.top(px(a + (b - a) * t)),
                    ),
            );
        }
        for p in Page::SETTINGS {
            if p == Page::Data {
                list = list.child(div().h(px(1.)).mx(px(12.)).my(px(8.)).bg(hexa(LINE)));
            }
            let on = p == self.page;
            let count = (p == Page::Dictionary && self.pending > 0)
                .then(|| div().ml_auto().child(count_badge(self.pending)));
            list = list.child(
                hit(p.slug())
                    .flex()
                    .items_center()
                    .h(px(ROW))
                    .px(px(12.))
                    .rounded(px(9.))
                    .text_size(px(14.))
                    .map(|d| {
                        if on && slide.is_some() {
                            d.text_color(hex(TEXT))
                        } else if on {
                            d.bg(hexa(0xffffff12)).text_color(hex(TEXT))
                        } else {
                            d.text_color(hex(TEXT2))
                                .hover(|s| s.text_color(hex(TEXT)).bg(hexa(0xffffff0a)))
                        }
                    })
                    .child(p.title())
                    .children(count)
                    .on_click(cx.listener(move |this, _, _, cx| this.show(p, cx))),
            );
        }
        div()
            .w(px(SIDEBAR_W))
            .flex_none()
            .pt(px(6.))
            .pl(px(20.))
            .pr(px(4.))
            .child(list)
    }

    /// 40 px mono status line, then the 2 px cyan→violet edge light along the window's bottom.
    fn footer(&self, cx: &mut Context<Self>) -> Div {
        let facts = &self.model.read(cx).facts;
        let volc_key = facts.volc_key;
        // Cloud mode needs no Volcengine key of its own.
        let cloud = crate::config::cloud();
        let needs_service = if cloud { !facts.cloud_token } else { !volc_key };
        let (status, text) = if needs_service {
            (
                Status::Warn,
                if cloud {
                    "Cloud 未登录"
                } else {
                    "未设置火山 API Key"
                },
            )
        } else if !facts.trusted {
            (Status::Warn, "需要辅助功能权限")
        } else if cloud {
            (Status::Ok, "就绪 · Cloud")
        } else {
            (Status::Ok, "就绪 · 火山引擎")
        };
        let words = self.model.read(cx).store.all.len();
        div()
            .relative()
            .h(px(40.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(18.))
            .px(px(22.))
            .font(mono())
            .text_size(px(11.))
            .text_color(hex(TEXT2))
            .child(
                hit("footer-status")
                    .child(badge(status, text))
                    .when(needs_service, |d| {
                        d.hover(|s| s.opacity(0.8))
                            .on_click(cx.listener(|this, _, _, cx| this.show(Page::Service, cx)))
                    }),
            )
            .child(format!("{words} 条记录"))
            .child(div().ml_auto())
            // The header offers it; after 稍后 this is the quiet way back (none for a skipped version).
            .when_some(
                cx.try_global::<crate::update::Updater>()
                    .filter(|u| u.prompt().is_none())
                    .and_then(|u| u.offer())
                    .filter(|v| config::raw("updateSkip").as_deref() != Some(*v))
                    .map(str::to_owned),
                |d, v| {
                    d.child(
                        hit("footer-update")
                            .text_color(hex(CYAN))
                            .hover(|s| s.text_color(hex(TEXT)))
                            .child(format!("更新到 {v}"))
                            .on_click(|_, _, cx| crate::update::apply(cx)),
                    )
                },
            )
            .child(
                hit("footer-version")
                    .hover(|s| s.text_color(hex(TEXT)))
                    .child(format!("Plaid {}", env!("CARGO_PKG_VERSION")))
                    .on_click(cx.listener(|this, _, _, cx| this.show(Page::About, cx))),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(2.))
                    .flex()
                    .shadow(vec![shadow(0., -4., 18., 0., 0x7fd8ff59, false)])
                    .child(div().flex_1().h_full().bg(hgrada(0x7fd8ff00, 0x7fd8ffff)))
                    .child(div().flex_1().h_full().bg(hgrada(0x7fd8ffff, 0xb59cffff)))
                    .child(div().flex_1().h_full().bg(hgrada(0xb59cffff, 0xb59cff00))),
            )
    }
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.view(self.page, window, cx);
        root()
            .bg(transparent_black())
            .id("settings")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(backdrop())
            .child(gpui_kit::base::TextSelectionLayer)
            .child(self.header(window.is_window_active(), cx))
            .map(|d| {
                if self.page.is_setting() {
                    d.child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .child(self.sidebar(cx))
                            .child(self.page_frame(page, cx)),
                    )
                } else {
                    d.child(self.page_frame(page, cx))
                }
            })
            .child(self.footer(cx))
    }
}

/// The header's update offer, right of the tabs: 忽略此版本 / 稍后 / 更新 (restart into the staged bundle, or the
/// release page where the app can't replace itself).
fn update_offer(cx: &App) -> Option<Div> {
    let u = cx.try_global::<crate::update::Updater>()?;
    let v = u.prompt()?.to_owned();
    let ready = matches!(u.state, crate::update::State::Ready(..));
    let note = if u.busy_note {
        "听写结束后再点更新".to_string()
    } else {
        format!("新版本 {v}")
    };
    Some(
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .pr(px(18.))
            .child(
                div()
                    .size(px(6.))
                    .rounded_full()
                    .bg(hex(CYAN))
                    .shadow(vec![glow(CYAN, 8., 0x80)]),
            )
            .child(div().mr(px(4.)).text_color(hex(TEXT2)).child(note))
            .child(
                hit("update-skip")
                    .px(px(6.))
                    .text_size(px(12.))
                    .text_color(hex(TEXT3))
                    .hover(|s| s.text_color(hex(TEXT)))
                    .child("忽略此版本")
                    .on_click(|_, _, cx| crate::update::skip(cx)),
            )
            .child(small_button("update-later", "稍后", |_, _, cx| {
                crate::update::later(cx)
            }))
            .child(
                default_button(
                    "update-now",
                    if ready { "更新" } else { "下载" },
                    |_, _, cx| crate::update::apply(cx),
                )
                .h(px(24.))
                .px(px(12.))
                .text_size(px(12.)),
            ),
    )
}

/// The cyan count pill on 设置 and 词典 (词典 suggestions waiting for a decision).
fn count_badge(n: usize) -> Div {
    div()
        .ml(px(6.))
        .h(px(16.))
        .min_w(px(16.))
        .px(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(hex(CYAN))
        .text_color(hex(BG))
        .font(mono())
        .text_size(px(10.))
        .font_weight(bold())
        .child(n.to_string())
}

const SIDEBAR_W: f32 = 168.;

/// Scrolling page body with the canvas paddings.
pub fn page_body(id: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(14.))
        .pt(px(6.))
        .px(px(28.))
        .pb(px(24.))
}

pub const W: f32 = 1100.;
pub const H: f32 = 720.;

pub fn window_options(bounds: Option<Bounds<Pixels>>, show: bool) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds.unwrap_or(Bounds {
            origin: Default::default(),
            size: size(px(W), px(H)),
        }))),
        titlebar: Some(TitlebarOptions {
            title: Some("Plaid 设置".into()),
            appears_transparent: true,
            traffic_light_position: None,
        }),
        focus: show,
        show,
        window_min_size: Some(size(px(960.), px(600.))),
        window_background: if cfg!(target_os = "macos") {
            WindowBackgroundAppearance::Blurred
        } else {
            WindowBackgroundAppearance::Opaque
        },
        ..Default::default()
    }
}

struct Open(AnyWindowHandle, Entity<Settings>);

impl Global for Open {}

/// Opens the settings window on `page`, or brings the open one forward.
/// The app was launched again while running: front the open window as it is, else open 概览.
pub fn reopen(cx: &mut App) {
    if let Some(Open(handle, _)) = cx.try_global::<Open>()
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        os_activate(true);
        return;
    }
    open(Page::Overview, cx);
}

pub fn open(page: Page, cx: &mut App) {
    if let Some(Open(handle, view)) = cx.try_global::<Open>() {
        let (handle, view) = (*handle, view.clone());
        let alive = handle
            .update(cx, |_, window, cx| {
                view.update(cx, |s, cx| s.show(page, cx));
                window.activate_window();
            })
            .is_ok();
        if alive {
            os_activate(true);
            return;
        }
    }
    let bounds = cx.primary_display().map(|d| {
        let b = d.bounds();
        Bounds::centered_at(b.center(), size(px(W), px(H)))
    });
    os_activate(true);
    let model = cx.new(|_| Model::new(Facts::load()));
    let poll = model.downgrade();
    let opened = open_window(window_options(bounds, true), cx, |window, cx| {
        native_chrome(window);
        cx.new(|cx| Settings::new(page, model, window, cx))
    });
    match opened {
        Ok((handle, view)) => {
            cx.set_global(Open(handle, view));
            cx.on_window_closed(move |cx, id| {
                if id != handle.window_id() {
                    return;
                }
                cx.remove_global::<Open>();
                os_activate(false);
                if let Some(l) = cx.try_global::<Live>() {
                    l.keys.stop_recording();
                }
            })
            .detach();
            poll_facts(poll, cx);
        }
        Err(e) => crate::trace::log(&format!("settings window: {e}")),
    }
}

/// Picks up new dictations and facts that change while a window is open, until the model is dropped.
fn poll_facts(model: WeakEntity<Model>, cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(1))
                .await;
            let alive = cx.update(|cx| {
                model
                    .update(cx, |m, cx| {
                        m.refresh(cx);
                        let t = trusted();
                        if t != m.facts.trusted {
                            m.facts.trusted = t;
                            cx.notify();
                        }
                    })
                    .is_ok()
            });
            if !alive {
                break;
            }
        }
    })
    .detach();
}

/// Regular app (Dock icon, ⌘-tab) while the window is open; accessory again after it closes.
fn os_activate(regular: bool) {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(if regular {
                NSApplicationActivationPolicy::Regular
            } else {
                NSApplicationActivationPolicy::Accessory
            });
            if regular {
                app.activate();
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = regular;
}

/// macOS: hide the native traffic lights; the title bar draws its own.
fn native_chrome(window: &Window) {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSView, NSWindowButton};
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Ok(h) = HasWindowHandle::window_handle(window) else {
            return;
        };
        let RawWindowHandle::AppKit(h) = h.as_raw() else {
            return;
        };
        // SAFETY: GPUI's live NSView for this window; main thread.
        let view: &NSView = unsafe { h.ns_view.cast().as_ref() };
        let Some(w) = view.window() else { return };
        for b in [
            NSWindowButton::CloseButton,
            NSWindowButton::MiniaturizeButton,
            NSWindowButton::ZoomButton,
        ] {
            if let Some(b) = w.standardWindowButton(b) {
                b.setHidden(true);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = window;
}
