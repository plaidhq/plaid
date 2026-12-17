//! In-app updates. A check runs shortly after launch and every 30 min (failures only logged), or from 设置 › 关于
//! (failures shown). On macOS a newer release is downloaded, verified against GitHub's digest and unpacked in
//! the background, then installed without asking: once the Mac has had no input for 5 min, nothing is being
//! dictated and no settings window is open (updateAuto, on unless "0"), or on 退出 from the tray. The footer, the
//! tray and 关于 install it right away; that relaunch reopens the settings window on the same page. Either way the
//! next settings window says which version was installed, with its changelog (the release notes above `---`).
//! Where the app can't replace itself (Windows for now, a bare binary, a translocated or read-only bundle) the
//! release page is opened instead.
use crate::ui::Page;
use crate::{config, os, trace};
use gpui_kit::*;
use plaid_core::update::{self, Release};
use std::path::{Path, PathBuf};
use std::time::Duration;

const FIRST_CHECK: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(30 * 60);
/// How often a staged update looks for its moment to install.
const POLL: Duration = Duration::from_secs(2);
/// Input idle time before a staged update installs on its own.
const IDLE_SECS: f64 = 5. * 60.;

#[derive(Clone, Debug, Default)]
pub enum State {
    #[default]
    Idle,
    Checking,
    /// A manual check found nothing newer.
    Latest,
    /// Newer, but installed by hand from the release page.
    Available(Release),
    Downloading(Release),
    /// Unpacked and verified; installing swaps this bundle in.
    Ready(Release, PathBuf),
    /// A manual check, a download or an install failed.
    Failed(String),
}

#[derive(Default)]
pub struct Updater {
    pub state: State,
    /// Install was clicked during a dictation: installs when it ends, then reopens this page.
    pub queued: Option<Page>,
    /// Installing: the window is about to close.
    pub restarting: bool,
    /// The changelog of this version when the updater installed it (may be empty).
    pub installed: Option<String>,
    /// The settings window hasn't yet said "已更新到" for this version.
    pub unseen: bool,
    /// This copy can replace itself (`bundle()`), so 自动安装 applies.
    pub can_install: bool,
}

impl Global for Updater {}

impl Updater {
    /// The version an update is offered for, if any.
    pub fn offer(&self) -> Option<&str> {
        match &self.state {
            State::Available(r) | State::Ready(r, _) => Some(&r.version),
            _ => None,
        }
    }
}

/// Installs staged updates on their own (default on).
pub fn auto() -> bool {
    crate::ui::on_unless_zero("updateAuto")
}

/// Starts the periodic check and the watch for a moment to install. `reopen` is the page a manual install asked
/// the new process to open (`--updated <page>`).
pub fn start(reopen: Option<&str>, cx: &mut App) {
    let current = env!("CARGO_PKG_VERSION");
    let installed = config::raw("updatedTo").as_deref() == Some(current);
    let app = bundle();
    cx.set_global(Updater {
        installed: installed.then(|| config::raw("updateNotes").unwrap_or_default()),
        unseen: installed && config::raw("updateSeen").as_deref() != Some(current),
        can_install: app.is_some(),
        ..Default::default()
    });
    if let Some(app) = app {
        // The previous version, moved aside by the install; kept until this one has started.
        cx.background_executor()
            .spawn(async move {
                let _ = std::fs::remove_dir_all(old_path(&app));
            })
            .detach();
    }
    if let Some(page) = reopen.and_then(Page::from_slug) {
        crate::ui::open(page, cx);
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(FIRST_CHECK).await;
        loop {
            cx.update(|cx| check(false, cx));
            cx.background_executor().timer(EVERY).await;
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(POLL).await;
            cx.update(tick);
        }
    })
    .detach();
}

/// The settings window that showed "已更新到" closed, or its × was clicked: don't say it again.
pub fn seen(cx: &mut App) {
    let u = cx.default_global::<Updater>();
    if !u.unseen {
        return;
    }
    u.unseen = false;
    if let Err(e) = config::set("updateSeen", env!("CARGO_PKG_VERSION").into()) {
        trace::log(&format!("settings: updateSeen: {e}"));
    }
    cx.refresh_windows();
}

fn set(state: State, cx: &mut App) {
    let u = cx.default_global::<Updater>();
    u.state = state;
    u.queued = None;
    u.restarting = false;
    let offer = u.offer().map(str::to_owned);
    let ready = matches!(u.state, State::Ready(..));
    crate::tray::offer_update(offer.as_deref(), ready, cx);
    cx.refresh_windows();
}

/// Looks for a newer release; `manual` shows "已是最新" and failures. A found update is kept across checks.
pub fn check(manual: bool, cx: &mut App) {
    let prior = cx.default_global::<Updater>().state.clone();
    match &prior {
        State::Checking | State::Downloading(_) | State::Ready(..) => return,
        _ => {}
    }
    if manual {
        set(State::Checking, cx);
    }
    let task = cx
        .background_executor()
        .spawn(async move { update::check(os::proxy().as_ref()) });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| match result {
            Ok(r) if update::newer(&r.version, env!("CARGO_PKG_VERSION")) => {
                trace::log(&format!("update: {} available", r.version));
                fetch(r, cx);
            }
            Ok(_) if manual => set(State::Latest, cx),
            Ok(_) => {}
            Err(e) => {
                trace::log(&format!("update check: {e}"));
                if manual {
                    set(State::Failed(format!("检查失败：{e}")), cx);
                } else if matches!(prior, State::Failed(_) | State::Latest) {
                    set(State::Idle, cx);
                }
            }
        });
    })
    .detach();
}

/// Downloads and unpacks `r` when this app can replace itself, else offers the release page.
fn fetch(r: Release, cx: &mut App) {
    let (Some(app), Some(asset)) = (bundle(), r.asset.clone()) else {
        return set(State::Available(r), cx);
    };
    set(State::Downloading(r.clone()), cx);
    let version = r.version.clone();
    let task = cx.background_executor().spawn(async move {
        let dir = std::env::temp_dir().join("plaid-update");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let zip = dir.join("update.zip");
        update::download(&asset, &zip, os::proxy().as_ref())?;
        let staged = stage(&zip, &dir.join("unpacked"), &app, &version);
        let _ = std::fs::remove_file(&zip);
        staged
    });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| match result {
            Ok(staged) => {
                trace::log(&format!("update: {} ready", r.version));
                set(State::Ready(r, staged), cx);
            }
            Err(e) => {
                trace::log(&format!("update download: {e}"));
                set(State::Failed(format!("下载 {} 失败：{e}", r.version)), cx);
            }
        });
    })
    .detach();
}

/// The controller's flag for "esc would cancel something": recording, finishing, refining, or a command
/// confirmation on screen.
fn busy(cx: &App) -> bool {
    cx.try_global::<crate::ui::Live>()
        .is_some_and(|l| l.keys.busy())
}

#[cfg(target_os = "macos")]
fn idle_secs() -> f64 {
    os::idle_secs()
}

#[cfg(not(target_os = "macos"))]
fn idle_secs() -> f64 {
    0.
}

/// Every POLL while an update is staged: a queued install once the dictation is over; otherwise, with
/// updateAuto, a silent one once the user is away.
fn tick(cx: &mut App) {
    let u = cx.default_global::<Updater>();
    if !matches!(u.state, State::Ready(..)) || u.restarting || busy(cx) {
        return;
    }
    if let Some(page) = cx.default_global::<Updater>().queued.take() {
        return install(Then::Reopen(page), cx);
    }
    if auto() && !crate::ui::is_open(cx) && idle_secs() >= IDLE_SECS {
        install(Then::Relaunch, cx);
    }
}

/// The footer / tray / 关于 action: restart into the staged update (now, or once the dictation ends), or open
/// the release page.
pub fn apply(cx: &mut App) {
    let u = cx.default_global::<Updater>();
    if u.restarting {
        return;
    }
    match u.state.clone() {
        State::Available(r) => crate::ui::open_url(&r.page),
        State::Ready(..) => {
            let page = crate::ui::current_page(cx).unwrap_or(Page::About);
            if busy(cx) {
                cx.default_global::<Updater>().queued = Some(page);
                cx.refresh_windows();
                return;
            }
            install(Then::Reopen(page), cx);
        }
        _ => {}
    }
}

/// Tray 退出: install a staged update on the way out (the next launch runs it), then quit.
pub fn quit(cx: &mut App) {
    let u = cx.default_global::<Updater>();
    if matches!(u.state, State::Ready(..)) && !u.restarting {
        return install(Then::Quit, cx);
    }
    cx.quit();
}

enum Then {
    /// A manual install: the new process opens the settings window on this page.
    Reopen(Page),
    /// An automatic one: the new process stays in the menu bar.
    Relaunch,
    Quit,
}

/// Swaps the staged bundle in and quits (after a frame showing "正在重启…" when a window is open). A failed swap
/// leaves this version running and says why in 关于.
fn install(then: Then, cx: &mut App) {
    let State::Ready(r, staged) = cx.default_global::<Updater>().state.clone() else {
        return;
    };
    let Some(app) = bundle() else {
        return crate::ui::open_url(&r.page);
    };
    cx.default_global::<Updater>().restarting = true;
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        if matches!(then, Then::Reopen(_)) {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
        }
        cx.update(|cx| {
            if let Err(e) = swap(&app, &staged) {
                trace::log(&format!("update install: {e}"));
                return set(State::Failed(format!("安装失败：{e}")), cx);
            }
            trace::log(&format!("update: installing {}", r.version));
            let _ = config::set("updatedTo", r.version.clone().into());
            let _ = config::set("updateNotes", update::changelog(&r.notes).into());
            let page = match then {
                Then::Reopen(p) => Some(p.slug()),
                Then::Relaunch => None,
                Then::Quit => return cx.quit(),
            };
            if let Err(e) = relaunch(&app, page) {
                // Can't come back on its own: keep running (from the moved-aside bundle) rather than vanish.
                trace::log(&format!("update relaunch: {e}"));
                return set(
                    State::Failed(format!("已安装 {}，请退出后重新打开 Plaid", r.version)),
                    cx,
                );
            }
            cx.quit();
        });
    })
    .detach();
}

/// `plaid --update`: the same check, download and swap without the UI or a relaunch.
pub fn cli() -> Result<(), String> {
    let r = update::check(os::proxy().as_ref())?;
    let current = env!("CARGO_PKG_VERSION");
    if !update::newer(&r.version, current) {
        println!("up to date: {current} (latest {})", r.version);
        return Ok(());
    }
    let app = bundle().ok_or("not a replaceable app bundle")?;
    let asset = r
        .asset
        .as_ref()
        .ok_or("release has no asset with a digest for this platform")?;
    let dir = std::env::temp_dir().join("plaid-update-cli");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let zip = dir.join("update.zip");
    update::download(asset, &zip, os::proxy().as_ref())?;
    let staged = stage(&zip, &dir.join("unpacked"), &app, &r.version)?;
    let old = swap(&app, &staged)?;
    let _ = std::fs::remove_dir_all(&old);
    let _ = std::fs::remove_dir_all(&dir);
    println!("updated {} {current} -> {}", app.display(), r.version);
    Ok(())
}

/// The running app bundle, when it can be replaced in place: not translocated, in a writable folder.
#[cfg(target_os = "macos")]
pub fn bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let app = exe.parent()?.parent()?.parent()?;
    if app.extension()? != "app" || app.to_string_lossy().contains("/AppTranslocation/") {
        return None;
    }
    let probe = app
        .parent()?
        .join(format!(".plaid-write-{}", std::process::id()));
    std::fs::write(&probe, b"").ok()?;
    let _ = std::fs::remove_file(&probe);
    Some(app.to_owned())
}

#[cfg(not(target_os = "macos"))]
pub fn bundle() -> Option<PathBuf> {
    None
}

fn plist(app: &Path, key: &str) -> Option<String> {
    let out = std::process::Command::new("/usr/libexec/PlistBuddy")
        .arg("-c")
        .arg(format!("Print :{key}"))
        .arg(app.join("Contents/Info.plist"))
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Unzips into `dir` and returns the one .app inside, which must carry `app`'s bundle id and `version`.
pub fn stage(zip: &Path, dir: &Path, app: &Path, version: &str) -> Result<PathBuf, String> {
    let _ = std::fs::remove_dir_all(dir);
    let ok = std::process::Command::new("ditto")
        .args(["-x", "-k"])
        .arg(zip)
        .arg(dir)
        .status()
        .map_err(|e| e.to_string())?
        .success();
    if !ok {
        return Err("解压失败".into());
    }
    let mut apps = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "app"));
    let (Some(staged), None) = (apps.next(), apps.next()) else {
        return Err("压缩包里不是单个 .app".into());
    };
    let id = plist(&staged, "CFBundleIdentifier");
    if id.is_none() || id != plist(app, "CFBundleIdentifier") {
        return Err(format!("bundle id 不符：{id:?}"));
    }
    let v = plist(&staged, "CFBundleShortVersionString");
    if v.as_deref() != Some(version) {
        return Err(format!("版本不符：{v:?}"));
    }
    Ok(staged)
}

/// Moves `app` aside and copies `staged` in its place; on failure puts `app` back. Returns the moved-aside path.
pub fn swap(app: &Path, staged: &Path) -> Result<PathBuf, String> {
    let old = old_path(app);
    let _ = std::fs::remove_dir_all(&old);
    std::fs::rename(app, &old).map_err(|e| e.to_string())?;
    let copied = std::process::Command::new("ditto")
        .arg(staged)
        .arg(app)
        .status()
        .map(|s| s.success());
    if copied.as_ref().is_ok_and(|&ok| ok) {
        let _ = std::fs::remove_dir_all(staged);
        return Ok(old);
    }
    let _ = std::fs::remove_dir_all(app);
    std::fs::rename(&old, app).map_err(|e| format!("恢复旧版本失败：{e}"))?;
    Err(format!("复制失败：{copied:?}"))
}

/// Where `swap` moves the running bundle: `.Plaid.app.old` next to it.
fn old_path(app: &Path) -> PathBuf {
    let name = app.file_name().unwrap_or_default().to_string_lossy();
    app.with_file_name(format!(".{name}.old"))
}

/// Once this process has exited, opens the new bundle with `--updated [page]`. Its own process group and no
/// inherited stdio, so nothing ties it to this process.
#[cfg(unix)]
fn relaunch(app: &Path, page: Option<&str>) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"while kill -0 "$1" 2>/dev/null; do sleep 0.1; done; shift; exec /usr/bin/open "$0" --args --updated "$@""#)
        .arg(app)
        .arg(std::process::id().to_string())
        .args(page)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(drop)
}

#[cfg(not(unix))]
fn relaunch(_: &Path, _: Option<&str>) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    // Not `super::*`: gpui_kit's glob brings its own `test` attribute.
    use super::{stage, swap};
    use std::path::{Path, PathBuf};

    fn fake_app(dir: &Path, name: &str, id: &str, version: &str) -> PathBuf {
        let app = dir.join(name);
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/MacOS/plaid"), version).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{id}</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
</dict></plist>"#
            ),
        )
        .unwrap();
        app
    }

    fn zip(app: &Path, to: &Path) {
        assert!(
            std::process::Command::new("ditto")
                .args(["-c", "-k", "--keepParent"])
                .arg(app)
                .arg(to)
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn stage_and_swap() {
        let root = std::env::temp_dir().join(format!("plaid-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (apps, build) = (root.join("Applications"), root.join("build"));
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(&build).unwrap();
        let installed = fake_app(&apps, "Plaid.app", "x.plaid", "1.0.0");
        let next = fake_app(&build, "Plaid.app", "x.plaid", "1.0.1");
        let z = root.join("u.zip");
        zip(&next, &z);

        assert!(
            stage(&z, &root.join("s"), &installed, "1.0.2")
                .unwrap_err()
                .contains("版本")
        );
        let other = fake_app(&root.join("o"), "Other.app", "x.other", "1.0.1");
        let zo = root.join("o.zip");
        zip(&other, &zo);
        assert!(
            stage(&zo, &root.join("s"), &installed, "1.0.1")
                .unwrap_err()
                .contains("bundle id")
        );

        let staged = stage(&z, &root.join("s"), &installed, "1.0.1").unwrap();
        let old = swap(&installed, &staged).unwrap();
        assert_eq!(
            std::fs::read_to_string(installed.join("Contents/MacOS/plaid")).unwrap(),
            "1.0.1"
        );
        assert_eq!(
            std::fs::read_to_string(old.join("Contents/MacOS/plaid")).unwrap(),
            "1.0.0"
        );
        assert_eq!(old.file_name().unwrap(), ".Plaid.app.old");

        // A failed copy puts the old bundle back.
        let err = swap(&installed, &root.join("missing.app")).unwrap_err();
        assert!(err.contains("复制失败"), "{err}");
        assert_eq!(
            std::fs::read_to_string(installed.join("Contents/MacOS/plaid")).unwrap(),
            "1.0.1"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
