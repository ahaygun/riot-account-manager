// No console window in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use quickswitch_core::{Applied, Env, Error, Game, GameSettings, Gate, HttpTransport, LocalApi, LoginOutcome, NetSettings, Purpose, Refreshed, Switcher, SysProcs, View, WindowTyper};
use serde::Serialize;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent, Wry};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use tauri_plugin_notification::NotificationExt as _;
use tauri_plugin_updater::{Update, UpdaterExt};

const TRAY_ID: &str = "main";
const TICK: Duration = Duration::from_secs(3);
/// Upkeep (filing sessions, reading rank) runs every this many ticks.
const UPKEEP_EVERY: u32 = 5;
/// A newer version is looked for shortly after start and then this often.
const UPDATE_FIRST_TICK: u32 = 4;
const UPDATE_EVERY: u32 = 6 * 60 * 60 / 3;
/// How long one look at the client's state serves everyone who asks. A
/// change is announced to the window and the tray together, and each asks
/// for the state; this keeps that to one round of questions to the client.
const VIEW_TTL: Duration = Duration::from_secs(1);

/// Set once the app is up; lets core callbacks reach the window.
static APP: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

/// What a switch is doing right now, for the window to show.
fn on_step(step: &'static str, account: &str) {
    if let Some(app) = APP.get() {
        let _ = app.emit("switch-step", Step { step, account: account.to_string() });
    }
}

#[derive(Clone, serde::Serialize)]
struct Step {
    step: &'static str,
    account: String,
}

/// The switch that was being followed is over, one way or another.
fn step_over(app: &AppHandle, step: &'static str, account: &str) {
    let _ = app.emit("switch-step", Step { step, account: account.to_string() });
}

/// Windows would not let us bring Riot Client forward for a typed login:
/// ask the user to click it, and put the request away afterwards.
fn ask_for_focus(on: bool) {
    let Some(app) = APP.get() else { return };
    if on {
        show_window(app);
        let _ = app.emit(
            "notice",
            Notice {
                text: "Riot Client penceresinin başlığına bir kez tıkla; giriş bilgilerini ben yazacağım.".into(),
                error: false,
                kind: Some("click_riot".into()),
                account: None,
            },
        );
    } else {
        let _ = app.emit("notice", Notice { text: String::new(), error: false, kind: Some("click_riot_done".into()), account: None });
    }
}

struct Shared {
    sw: Arc<Switcher>,
    /// Held for anything that closes the client or moves session files, so
    /// two of those never overlap.
    ops: Mutex<()>,
    /// Bumped by every switch; a login watcher from an older switch stops
    /// when it sees the number has moved on.
    generation: AtomicU64,
    /// Account to switch to once the running match ends.
    pending: Mutex<Option<String>>,
    /// Registered account hotkeys: shortcut id to account id.
    hotkeys: Mutex<HashMap<u32, String>>,
    /// This build can update itself: it was made with a signing key, so
    /// the updater is configured. Builds without one never go online.
    can_update: bool,
    /// A newer version that was found and is waiting for the user's go.
    update: Mutex<Option<Update>>,
    /// The last look at the state and when it was taken (see `VIEW_TTL`).
    view: Mutex<Option<(Instant, View)>>,
    /// The tray menu as last built, so it is replaced only when it differs.
    tray_items: Mutex<Vec<(String, String)>>,
    /// When the user last did something with the app; the lock closes
    /// itself some time after that.
    last_use: Mutex<Instant>,
    /// Sign-ins being followed right now. They need the stored password,
    /// so the lock does not close under them.
    watchers: AtomicU32,
}

/// Notes that the user is using the app.
fn touch(app: &AppHandle) {
    *lock(&app.state::<Shared>().last_use) = Instant::now();
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Error shape the window receives: a stable `kind` to branch on and a
/// message to show.
#[derive(Debug, Clone, Serialize)]
struct CmdError {
    kind: String,
    message: String,
}

impl From<Error> for CmdError {
    fn from(e: Error) -> Self {
        CmdError { kind: e.kind().into(), message: e.to_string() }
    }
}

fn other(message: impl Into<String>) -> CmdError {
    CmdError { kind: "other".into(), message: message.into() }
}

type CmdResult<T> = Result<T, CmdError>;

/// The state, taken now or within the last `VIEW_TTL`. The lock is held
/// while the client is asked, so callers that arrive together share one
/// answer instead of each asking.
fn current_view(app: &AppHandle) -> Result<View, Error> {
    let shared = app.state::<Shared>();
    let mut cached = lock(&shared.view);
    if let Some((taken, view)) = cached.as_ref() {
        if taken.elapsed() < VIEW_TTL {
            return Ok(view.clone());
        }
    }
    let view = shared.sw.view()?;
    *cached = Some((Instant::now(), view.clone()));
    Ok(view)
}

/// Tells the window and the tray that something they show has changed.
fn changed(app: &AppHandle) {
    *lock(&app.state::<Shared>().view) = None;
    let _ = app.emit("state-changed", ());
    refresh_tray(app);
}

#[derive(Clone, Serialize)]
struct Notice {
    text: String,
    error: bool,
    /// Set for a refused switch, so the window can offer to queue it.
    kind: Option<String>,
    account: Option<String>,
}

fn notice(app: &AppHandle, text: impl Into<String>, error: bool) {
    let _ = app.emit("notice", Notice { text: text.into(), error, kind: None, account: None });
}

/// Something went wrong with a switch after the window was put away. It is
/// said in the window, where it stays until read, and, with the window
/// hidden, by Windows too. The window is not brought up for it: the sign-in
/// it asks for is done in Riot Client, which it would cover.
fn notice_outside(app: &AppHandle, account: &str, title: &str, text: &str) {
    notice(app, text, true);
    let shown = app.get_webview_window("main").is_some_and(|w| w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false));
    if shown {
        return;
    }
    let shared = app.state::<Shared>();
    let title = match shared.sw.account_name(account) {
        Some(name) => format!("{name}: {title}"),
        None => title.to_string(),
    };
    if app.notification().builder().title(title).body(text).show().is_err() {
        shared.sw.log("switch: Windows did not take the notification; showing the window instead");
        show_window(app);
    }
}

// ---- switching ---------------------------------------------------------------

/// The one place a switch happens, whoever asked for it.
/// `game` overrides the account's own game for this one switch.
/// `force` overrides only an unreadable League client state.
fn do_switch(app: &AppHandle, target: &str, game: Option<Game>, force: bool) -> CmdResult<String> {
    touch(app);
    let shared = app.state::<Shared>();
    // A second click on an account whose password is being typed right now
    // would cancel the typing and start over; it is let through instead.
    if !force && shared.sw.typing_for().as_deref() == Some(target) {
        if let Some(name) = shared.sw.account_name(target) {
            return Ok(name);
        }
    }
    let (result, generation) = {
        let _ops = lock(&shared.ops);
        let generation = shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
        (shared.sw.switch_with(target, game, force), generation)
    };
    changed(app);
    let switched = match result {
        Ok(switched) => switched,
        Err(e) => {
            // Whatever steps were shown, the switch ends here.
            step_over(app, "stopped", target);
            return Err(e.into());
        }
    };
    *lock(&shared.pending) = None;
    if switched.watch_login {
        watch_login(app.clone(), switched.account.id.clone(), game, generation);
    } else {
        step_over(app, "done", &switched.account.id);
    }
    Ok(switched.account.name)
}

/// Follows the sign-in after a switch on its own thread: flags an expired
/// session, types the password if one is stored, and keeps watching for a
/// sign-in by hand.
fn watch_login(app: AppHandle, id: String, game: Option<Game>, generation: u64) {
    std::thread::spawn(move || {
        let shared = app.state::<Shared>();
        // Counted for as long as this thread follows the sign-in.
        struct Watching<'a>(&'a AtomicU32);
        impl Drop for Watching<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        shared.watchers.fetch_add(1, Ordering::SeqCst);
        let _watching = Watching(&shared.watchers);
        let cancelled = || shared.generation.load(Ordering::SeqCst) != generation;
        let outcome = shared.sw.await_login(&id, game, &cancelled);
        shared.sw.log(&format!("switch: sign-in {}", match &outcome {
            Ok(LoginOutcome::SignedIn) => "accepted".to_string(),
            Ok(LoginOutcome::NeedsLogin(_)) => "needs a manual sign-in".to_string(),
            Ok(LoginOutcome::Unknown) => "not confirmed (cancelled or client closed)".to_string(),
            Err(e) => format!("failed: {}", e.kind()),
        }));
        if !cancelled() {
            step_over(&app, if matches!(outcome, Ok(LoginOutcome::SignedIn)) { "done" } else { "stopped" }, &id);
        }
        match outcome {
            Ok(LoginOutcome::NeedsLogin(why)) => {
                changed(&app);
                notice_outside(&app, &id, "elle giriş gerekli", &why);
                let _ = shared.sw.await_manual_login(&id, &cancelled);
                changed(&app);
            }
            Ok(_) => changed(&app),
            Err(e) => notice_outside(&app, &id, "giriş tamamlanmadı", &e.to_string()),
        }
    });
}

/// Switch asked for outside the window (tray, hotkey, command line). There
/// is nowhere else to show a problem, so the window comes up with it.
fn switch_in_background(app: &AppHandle, target: String) {
    let app = app.clone();
    std::thread::spawn(move || {
        if let Err(e) = do_switch(&app, &target, None, false) {
            show_window(&app);
            let _ = app.emit("notice", Notice { text: e.message, error: true, kind: Some(e.kind), account: Some(target) });
        }
    });
}

// ---- commands called from the window -----------------------------------------

#[derive(Serialize)]
struct AppView {
    #[serde(flatten)]
    view: View,
    pending: Option<String>,
    autostart: bool,
    version: &'static str,
    update: UpdateView,
    /// Global hotkey that opens the window.
    window_hotkey: String,
}

#[derive(Serialize)]
struct UpdateView {
    /// This build is able to update itself.
    supported: bool,
    /// The user has left update checks on.
    enabled: bool,
    /// Version waiting to be installed.
    available: Option<String>,
}

#[tauri::command(async)]
fn get_state(app: AppHandle) -> CmdResult<AppView> {
    let shared = app.state::<Shared>();
    let pending = lock(&shared.pending).clone();
    let available = lock(&shared.update).as_ref().map(|u| u.version.clone());
    let config = shared.sw.config().ok();
    Ok(AppView {
        view: current_view(&app)?,
        pending,
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        version: env!("CARGO_PKG_VERSION"),
        update: UpdateView {
            supported: shared.can_update,
            enabled: config.as_ref().map(|c| c.check_updates).unwrap_or(true),
            available,
        },
        window_hotkey: config.map(|c| c.window_hotkey).unwrap_or_default(),
    })
}

#[tauri::command(async)]
fn switch_account(app: AppHandle, id: String, game: Option<Game>, force: Option<bool>) -> CmdResult<String> {
    let name = do_switch(&app, &id, game, force.unwrap_or(false))?;
    hide_window(&app);
    Ok(name)
}

#[tauri::command(async)]
fn queue_switch(app: AppHandle, id: String) -> CmdResult<()> {
    let shared = app.state::<Shared>();
    if shared.sw.account_name(&id).is_none() {
        return Err(Error::UnknownAccount(id).into());
    }
    *lock(&shared.pending) = Some(id);
    changed(&app);
    Ok(())
}

#[tauri::command(async)]
fn cancel_queue(app: AppHandle) {
    *lock(&app.state::<Shared>().pending) = None;
    changed(&app);
}

/// Stops following the sign-in of the last switch: no password is typed
/// from here on and nothing more is waited for. Riot Client is left as it is.
#[tauri::command(async)]
fn cancel_switch(app: AppHandle) {
    let shared = app.state::<Shared>();
    shared.generation.fetch_add(1, Ordering::SeqCst);
    shared.sw.log("switch: following the sign-in was cancelled by the user");
    step_over(&app, "cancelled", "");
    changed(&app);
}

/// The saved copies of League's in-game settings, and whether the League
/// client can take or give one right now.
#[tauri::command(async)]
fn game_settings(app: AppHandle) -> CmdResult<GameSettings> {
    Ok(app.state::<Shared>().sw.game_settings()?)
}

/// Something to do with the settings of whoever is signed in: not while a
/// switch is changing who that is. It does not end a sign-in that is being
/// followed, which `exclusive` would.
fn with_league<T>(app: &AppHandle, f: impl FnOnce(&Switcher) -> quickswitch_core::switcher::Result<T>) -> CmdResult<T> {
    touch(app);
    let shared = app.state::<Shared>();
    let _ops = lock(&shared.ops);
    Ok(f(&shared.sw)?)
}

#[tauri::command(async)]
fn save_game_settings(app: AppHandle, name: String) -> CmdResult<()> {
    with_league(&app, |sw| sw.save_game_settings(&name))
}

#[tauri::command(async)]
fn apply_game_settings(app: AppHandle, id: String) -> CmdResult<Applied> {
    with_league(&app, |sw| sw.apply_game_settings(&id))
}

#[tauri::command(async)]
fn rename_game_settings(app: AppHandle, id: String, name: String) -> CmdResult<()> {
    touch(&app);
    Ok(app.state::<Shared>().sw.rename_game_settings(&id, &name)?)
}

#[tauri::command(async)]
fn remove_game_settings(app: AppHandle, id: String) -> CmdResult<()> {
    touch(&app);
    Ok(app.state::<Shared>().sw.remove_game_settings(&id)?)
}

/// Runs one operation that may close the client or move session files.
fn exclusive<T>(app: &AppHandle, f: impl FnOnce(&Switcher) -> quickswitch_core::switcher::Result<T>) -> CmdResult<T> {
    touch(app);
    let shared = app.state::<Shared>();
    let result = {
        let _ops = lock(&shared.ops);
        // Any login watcher belongs to a session that is about to go away.
        shared.generation.fetch_add(1, Ordering::SeqCst);
        f(&shared.sw)
    };
    changed(app);
    Ok(result?)
}

/// Runs one small edit of the account list.
fn edit<T>(app: &AppHandle, f: impl FnOnce(&Switcher) -> quickswitch_core::switcher::Result<T>) -> CmdResult<T> {
    touch(app);
    let result = f(&app.state::<Shared>().sw);
    changed(app);
    Ok(result?)
}

#[tauri::command(async)]
fn begin_add(app: AppHandle) -> CmdResult<()> {
    exclusive(&app, |sw| sw.new_login())
}

#[tauri::command(async)]
fn capture_account(app: AppHandle, name: String, game: Game) -> CmdResult<String> {
    exclusive(&app, |sw| sw.capture_new(&name, game)).map(|a| a.id)
}

#[tauri::command(async)]
fn add_with_password(app: AppHandle, name: String, username: String, password: String, game: Game) -> CmdResult<String> {
    edit(&app, |sw| sw.add_with_credentials(&name, &username, &password, game)).map(|a| a.id)
}

/// Adds the accounts of a file exported by League Accounts. The window
/// hands over the file's text; it is not kept anywhere.
#[tauri::command(async)]
fn import_league_accounts(app: AppHandle, json: String) -> CmdResult<quickswitch_core::Imported> {
    edit(&app, |sw| sw.import_league_accounts(&json))
}

// ---- the internet ---------------------------------------------------------------
//
// The window itself cannot reach the network (see the content security
// policy in tauri.conf.json). Everything it shows from outside was fetched
// here, through the core's gate, and is handed over as data.

/// Stores the user's choices about going online; calling it is the answer
/// to the question the app asks once.
#[tauri::command(async)]
fn set_net(app: AppHandle, settings: NetSettings) -> CmdResult<()> {
    edit(&app, |sw| sw.set_net_settings(settings))
}

/// Looks up the public League profile of one account (`id`) or of all.
/// Runs outside the lock a switch holds: it reads the internet, not Riot Client.
#[tauri::command(async)]
fn refresh_ranks(app: AppHandle, id: Option<String>) -> CmdResult<Refreshed> {
    touch(&app);
    let done = app.state::<Shared>().sw.refresh_ranks(id.as_deref(), id.is_none())?;
    changed(&app);
    Ok(done)
}

#[tauri::command(async)]
fn set_lookup(app: AppHandle, id: String, riot_id: String, region: String) -> CmdResult<()> {
    edit(&app, |sw| sw.set_lookup(&id, &riot_id, &region))
}

/// Profile icon pictures as `data:` addresses the window can show, keyed
/// by icon number. Ones that are not here and may not be fetched are left out.
#[tauri::command(async)]
fn icons(app: AppHandle, numbers: Vec<u32>) -> std::collections::HashMap<u32, String> {
    let shared = app.state::<Shared>();
    numbers
        .into_iter()
        .take(64)
        .filter_map(|n| shared.sw.icon_png(n).map(|png| (n, format!("data:image/png;base64,{}", base64(&png)))))
        .collect()
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16 | u32::from(*chunk.get(1).unwrap_or(&0)) << 8 | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Everything that went out, or was stopped from going out: newest first.
#[tauri::command(async)]
fn net_ledger(app: AppHandle) -> Vec<quickswitch_core::net::Entry> {
    let mut ledger = app.state::<Shared>().sw.net.ledger();
    ledger.reverse();
    ledger
}

#[tauri::command(async)]
fn clear_net_ledger(app: AppHandle) {
    app.state::<Shared>().sw.net.clear_ledger();
}

/// Opens an account's public profile page in the user's own browser. The
/// address is built here from the stored Riot ID; the window cannot open
/// addresses of its choosing.
#[tauri::command(async)]
fn open_profile(app: AppHandle, id: String) -> CmdResult<()> {
    let shared = app.state::<Shared>();
    let account = shared.sw.accounts()?.into_iter().find(|a| a.id == id).ok_or_else(|| other("Hesap bulunamadı."))?;
    let region = account.region.clone().or_else(|| account.riot_id.as_deref().and_then(quickswitch_core::opgg::region_from_tag).map(str::to_string));
    let url = region
        .zip(account.riot_id.as_deref())
        .and_then(|(region, riot_id)| quickswitch_core::opgg::profile_url(&region, riot_id))
        .ok_or_else(|| other("Bu hesabın Riot ID'si ya da bölgesi bilinmiyor."))?;
    if cfg!(windows) {
        std::process::Command::new("explorer.exe").arg(&url).spawn().map(|_| ()).map_err(|e| other(e.to_string()))
    } else {
        Err(other(url))
    }
}

/// Writes the diagnostic bundle to Downloads and shows it. See
/// `diagnose.rs` for what is and is not in it.
#[tauri::command(async)]
fn save_diagnostics(app: AppHandle) -> CmdResult<String> {
    touch(&app);
    let version = app.package_info().version.to_string();
    let bundle = app.state::<Shared>().sw.diagnostics(&version);
    let text = serde_json::to_string_pretty(&bundle).map_err(|e| other(e.to_string()))?;
    save_export(&app, "QuickSwitch-tani", "json", &text)
}

/// The last part of the diagnostic log, for the window to show.
#[tauri::command(async)]
fn read_log(app: AppHandle) -> String {
    app.state::<Shared>().sw.log_tail(96 * 1024)
}

#[tauri::command(async)]
fn set_note(app: AppHandle, id: String, note: String) -> CmdResult<()> {
    edit(&app, |sw| sw.set_note(&id, &note))
}

/// Adds accounts from pasted lines; with `dry_run` only says what would be added.
#[tauri::command(async)]
fn bulk_add(app: AppHandle, lines: String, dry_run: bool) -> CmdResult<quickswitch_core::Imported> {
    edit(&app, |sw| sw.bulk_add(&lines, dry_run))
}

#[tauri::command(async)]
fn import_backup(app: AppHandle, file: String, password: String, dry_run: bool) -> CmdResult<quickswitch_core::Imported> {
    edit(&app, |sw| sw.import_backup(&file, &password, dry_run))
}

/// Writes `text` into the user's Downloads folder (the data folder if there
/// is none) under a name that says when it was made, shows it in Explorer,
/// and returns where it is.
fn save_export(app: &AppHandle, stem: &str, extension: &str, text: &str) -> CmdResult<String> {
    let dir = app.path().download_dir().unwrap_or_else(|_| app.state::<Shared>().sw.env.data_dir.clone());
    std::fs::create_dir_all(&dir).map_err(|e| other(e.to_string()))?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let path = dir.join(format!("{stem}-{stamp}.{extension}"));
    quickswitch_core::store::write_synced(&path, text.as_bytes()).map_err(|e| other(e.to_string()))?;
    if cfg!(windows) {
        let _ = std::process::Command::new("explorer.exe").arg("/select,").arg(&path).spawn();
    }
    Ok(path.display().to_string())
}

/// An encrypted backup of every account, opened only with `password`.
#[tauri::command(async)]
fn export_backup(app: AppHandle, master: Option<String>, password: String) -> CmdResult<String> {
    touch(&app);
    let file = app.state::<Shared>().sw.export_backup(master.as_deref(), &password)?;
    save_export(&app, "QuickSwitch-yedek", "qsbackup", &file)
}

/// The accounts with their passwords in plain text, as League Accounts reads them.
#[tauri::command(async)]
fn export_plain(app: AppHandle, master: Option<String>, region: String) -> CmdResult<String> {
    touch(&app);
    let file = app.state::<Shared>().sw.export_plain(master.as_deref(), &region)?;
    save_export(&app, "QuickSwitch-hesaplar-ACIK-SIFRELI", "json", &file)
}

/// How long a copied password stays on the clipboard.
const CLIPBOARD_SECONDS: u64 = 30;

/// Copies an account's password to the clipboard, kept out of the clipboard
/// history, and takes it off again after `CLIPBOARD_SECONDS` unless
/// something else was copied meanwhile. The password never reaches the window.
#[tauri::command(async)]
fn copy_password(app: AppHandle, id: String, master: Option<String>) -> CmdResult<u64> {
    touch(&app);
    let password = app.state::<Shared>().sw.password_for_clipboard(&id, master.as_deref())?;
    let ticket = quickswitch_core::clipboard::set_private_text(&password).map_err(|e| other(format!("Panoya yazılamadı: {e}")))?;
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(CLIPBOARD_SECONDS));
        quickswitch_core::clipboard::clear_if_still_ours(ticket);
    });
    Ok(CLIPBOARD_SECONDS)
}

#[tauri::command(async)]
fn remove_account(app: AppHandle, id: String) -> CmdResult<()> {
    edit(&app, |sw| sw.remove(&id))?;
    register_hotkeys(&app);
    Ok(())
}

#[tauri::command(async)]
fn rename_account(app: AppHandle, id: String, name: String) -> CmdResult<()> {
    edit(&app, |sw| sw.rename(&id, &name))
}

#[tauri::command(async)]
fn reorder_accounts(app: AppHandle, ids: Vec<String>) -> CmdResult<()> {
    edit(&app, |sw| sw.reorder(&ids))
}

#[tauri::command(async)]
fn set_game(app: AppHandle, id: String, game: Game) -> CmdResult<()> {
    edit(&app, |sw| sw.set_game(&id, game))
}

#[tauri::command(async)]
fn set_credentials(app: AppHandle, id: String, username: String, password: String) -> CmdResult<()> {
    edit(&app, |sw| sw.set_credentials(&id, &username, &password))
}

#[tauri::command(async)]
fn clear_credentials(app: AppHandle, id: String) -> CmdResult<()> {
    edit(&app, |sw| sw.clear_credentials(&id))
}

#[tauri::command(async)]
fn set_hotkey(app: AppHandle, id: String, hotkey: Option<String>) -> CmdResult<()> {
    let hotkey = hotkey.filter(|h| !h.trim().is_empty());
    if let Some(h) = &hotkey {
        check_hotkey(h, &window_hotkey(&app)).map_err(other)?;
    }
    edit(&app, |sw| sw.set_hotkey(&id, hotkey.as_deref()))?;
    register_hotkeys(&app);
    Ok(())
}

#[tauri::command(async)]
fn create_shortcut(app: AppHandle, id: String) -> CmdResult<()> {
    let name = app.state::<Shared>().sw.account_name(&id).ok_or(Error::UnknownAccount(id.clone()))?;
    let exe = std::env::current_exe().map_err(|e| other(e.to_string()))?;
    quickswitch_core::shortcut::create_desktop_shortcut(&exe, &id, &name).map_err(|e| other(format!("Kısayol oluşturulamadı: {e}")))
}

#[tauri::command(async)]
fn set_autostart(app: AppHandle, enabled: bool) -> CmdResult<()> {
    let auto = app.autolaunch();
    let result = if enabled { auto.enable() } else { auto.disable() };
    changed(&app);
    result.map_err(|e| other(format!("Otomatik başlatma ayarlanamadı: {e}")))
}

// ---- app lock and data --------------------------------------------------------

#[tauri::command(async)]
fn unlock(app: AppHandle, password: String) -> CmdResult<()> {
    touch(&app);
    let ok = app.state::<Shared>().sw.unlock(&password)?;
    changed(&app);
    if ok { Ok(()) } else { Err(Error::WrongPassword.into()) }
}

#[tauri::command(async)]
fn lock_now(app: AppHandle) {
    app.state::<Shared>().sw.lock_now();
    changed(&app);
}

/// The window reports that the user is doing something in it (a key, a
/// click), so the lock does not close while they are looking at the list.
#[tauri::command(async)]
fn still_here(app: AppHandle) {
    touch(&app);
}

/// Minutes without use before the lock closes itself; zero for never.
#[tauri::command(async)]
fn set_auto_lock(app: AppHandle, minutes: u32) -> CmdResult<()> {
    edit(&app, |sw| sw.set_auto_lock_minutes(minutes))
}

/// Turns the app lock on, off, or changes its password.
#[tauri::command(async)]
fn set_lock(app: AppHandle, current: Option<String>, new: Option<String>) -> CmdResult<()> {
    exclusive(&app, |sw| sw.set_lock(current.as_deref(), new.as_deref()))
}

/// Deletes everything the app has stored and returns it to a first run.
#[tauri::command(async)]
fn wipe_all(app: AppHandle) -> CmdResult<()> {
    *lock(&app.state::<Shared>().pending) = None;
    exclusive(&app, |sw| sw.wipe_all())?;
    let _ = app.autolaunch().disable();
    register_hotkeys(&app);
    changed(&app);
    Ok(())
}

/// Shows the data folder in Explorer, so the user can see what is stored.
#[tauri::command(async)]
fn open_data_dir(app: AppHandle) -> CmdResult<()> {
    let dir = app.state::<Shared>().sw.env.data_dir.clone();
    let _ = std::fs::create_dir_all(&dir);
    if cfg!(windows) {
        std::process::Command::new("explorer.exe").arg(&dir).spawn().map(|_| ()).map_err(|e| other(e.to_string()))
    } else {
        Err(other(dir.display().to_string()))
    }
}

// ---- updates --------------------------------------------------------------------
//
// The updater downloads `latest.json` from the project's GitHub releases,
// and installs a newer installer only if its signature matches the public
// key built into this app. Nothing is installed without the user's click.

/// Looks for a newer version and remembers it. Returns its version.
///
/// Async on purpose: commands already run on the async runtime, and
/// blocking on a future from inside it aborts the task. The background
/// thread, which is not on the runtime, drives this with `block_on`.
async fn find_update(app: &AppHandle) -> Result<Option<String>, String> {
    if !app.state::<Shared>().can_update {
        return Ok(None);
    }
    let shared = app.state::<Shared>();
    // The update check is the one connection the gate does not make itself;
    // it obeys the same master switch and leaves its line in the same ledger.
    if !shared.sw.net_settings().allows(Purpose::Updates) {
        shared.sw.net.note(Purpose::Updates, "github.com", "off", 0);
        return Ok(None);
    }
    let updater = app.updater().map_err(|e| e.to_string())?;
    let found = match updater.check().await {
        Ok(found) => {
            shared.sw.net.note(Purpose::Updates, "github.com", "ok", 0);
            found
        }
        Err(e) => {
            shared.sw.net.note(Purpose::Updates, "github.com", "unreachable", 0);
            return Err(e.to_string());
        }
    };
    let version = found.as_ref().map(|u| u.version.clone());
    *lock(&app.state::<Shared>().update) = found;
    changed(app);
    Ok(version)
}

#[tauri::command]
async fn check_update_now(app: AppHandle) -> CmdResult<Option<String>> {
    if !app.state::<Shared>().sw.net_settings().allows(Purpose::Updates) {
        return Err(other("İnternet kapalı olduğu için güncelleme denetlenmedi. İnternet bölümünden açabilirsin."));
    }
    find_update(&app).await.map_err(|e| other(format!("Güncelleme denetlenemedi: {e}")))
}

#[tauri::command(async)]
fn set_update_checks(app: AppHandle, enabled: bool) -> CmdResult<()> {
    let shared = app.state::<Shared>();
    shared.sw.set_check_updates(enabled)?;
    if !enabled {
        *lock(&shared.update) = None;
    }
    changed(&app);
    Ok(())
}

#[derive(Clone, Serialize)]
struct UpdateProgress {
    /// 0 to 100, when the size is known.
    percent: Option<u8>,
    /// The download is done and the installer is starting.
    installing: bool,
}

/// Downloads the waiting update, verifies its signature, runs the
/// installer and restarts into the new version. Reports progress as
/// `update-progress` events.
#[tauri::command]
async fn install_update(app: AppHandle) -> CmdResult<()> {
    let update = lock(&app.state::<Shared>().update).clone();
    let Some(update) = update else {
        return Err(other("Kurulacak bir güncelleme yok."));
    };
    if app.state::<Shared>().sw.in_game() {
        return Err(other("Oyun açıkken güncelleme kurulmaz."));
    }
    let mut received: u64 = 0;
    let mut last_percent = None;
    let progress_app = app.clone();
    let done_app = app.clone();
    let done = update
        .download_and_install(
            move |chunk, total| {
                received += chunk as u64;
                let percent = total.filter(|t| *t > 0).map(|t| (received * 100 / t).min(100) as u8);
                if percent != last_percent {
                    last_percent = percent;
                    let _ = progress_app.emit("update-progress", UpdateProgress { percent, installing: false });
                }
            },
            move || {
                let _ = done_app.emit("update-progress", UpdateProgress { percent: Some(100), installing: true });
            },
        )
        .await;
    // The download is a connection like any other: it gets its line too.
    app.state::<Shared>().sw.net.note(Purpose::Updates, "github.com", if done.is_ok() { "ok" } else { "unreachable" }, 0);
    done.map_err(|e| other(format!("Güncelleme kurulamadı: {e}")))?;
    app.restart();
}

// ---- hotkeys -------------------------------------------------------------------

/// A hotkey must parse and must include Ctrl or Alt, so a plain letter can
/// never be taken away from every other program. (Whether Ctrl+Alt+key
/// types a character on the user's keyboard is checked by the window,
/// which sees the keyboard layout.)
fn parse_hotkey(text: &str) -> Result<Shortcut, String> {
    let has_modifier = text.split('+').any(|part| matches!(part.trim().to_ascii_lowercase().as_str(), "ctrl" | "control" | "alt"));
    if !has_modifier {
        return Err("Kısayolda Ctrl ya da Alt olmalı.".into());
    }
    Shortcut::from_str(text).map_err(|_| format!("Geçersiz kısayol: {text}"))
}

/// An account hotkey: valid, and not the one that opens the window.
fn check_hotkey(text: &str, window_hotkey: &str) -> Result<Shortcut, String> {
    let shortcut = parse_hotkey(text)?;
    if Shortcut::from_str(window_hotkey).is_ok_and(|w| w.id() == shortcut.id()) {
        return Err("Bu kısayol pencereyi açmak için kullanılıyor.".into());
    }
    Ok(shortcut)
}

fn window_hotkey(app: &AppHandle) -> String {
    app.state::<Shared>().sw.config().map(|c| c.window_hotkey).unwrap_or_default()
}

#[tauri::command(async)]
fn set_window_hotkey(app: AppHandle, hotkey: String) -> CmdResult<()> {
    parse_hotkey(&hotkey).map_err(other)?;
    edit(&app, |sw| sw.set_window_hotkey(&hotkey))?;
    register_hotkeys(&app);
    Ok(())
}

/// Drops every registered hotkey and registers the current set. A
/// combination another program already owns is skipped.
fn register_hotkeys(app: &AppHandle) {
    let shared = app.state::<Shared>();
    let shortcuts = app.global_shortcut();
    let _ = shortcuts.unregister_all();
    let window = window_hotkey(app);
    if let Ok(toggle) = Shortcut::from_str(&window) {
        let _ = shortcuts.register(toggle);
    }
    let mut map = HashMap::new();
    // Only the stored list is needed here, not what the client is doing.
    for a in shared.sw.accounts().unwrap_or_default() {
        let Some(shortcut) = a.hotkey.as_deref().and_then(|h| check_hotkey(h, &window).ok()) else { continue };
        if shortcuts.register(shortcut).is_ok() {
            map.insert(shortcut.id(), a.id);
        }
    }
    *lock(&shared.hotkeys) = map;
}

fn on_hotkey(app: &AppHandle, shortcut: &Shortcut) {
    let account = lock(&app.state::<Shared>().hotkeys).get(&shortcut.id()).cloned();
    match account {
        Some(id) => switch_in_background(app, id),
        None => toggle_window(app),
    }
}

// ---- window ----------------------------------------------------------------------

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn hide_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
}

fn toggle_window(app: &AppHandle) {
    match app.get_webview_window("main") {
        Some(w) if w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false) => {
            let _ = w.hide();
        }
        _ => show_window(app),
    }
}

// ---- tray --------------------------------------------------------------------------

/// The account entries of the tray menu: (menu id, label).
fn tray_items(app: &AppHandle) -> Vec<(String, String)> {
    let Ok(view) = current_view(app) else { return Vec::new() };
    view.accounts
        .iter()
        .map(|a| {
            let active = view.active.as_deref() == Some(a.account.id.as_str());
            let mut label = if active { format!("●  {}", a.account.name) } else { format!("     {}", a.account.name) };
            if a.account.needs_login {
                label.push_str("  (giriş gerekli)");
            }
            (format!("acc:{}", a.account.id), label)
        })
        .collect()
}

fn build_menu(app: &AppHandle, items: &[(String, String)]) -> tauri::Result<Menu<Wry>> {
    let mut menu = MenuBuilder::new(app);
    for (id, label) in items {
        menu = menu.item(&MenuItemBuilder::with_id(id, label).build(app)?);
    }
    if !items.is_empty() {
        menu = menu.separator();
    }
    menu.text("show", "Pencereyi aç").text("quit", "Çıkış").build()
}

/// Rebuilds the tray menu, unless it would come out the same.
fn refresh_tray(app: &AppHandle) {
    let items = tray_items(app);
    let shared = app.state::<Shared>();
    let mut shown = lock(&shared.tray_items);
    if *shown == items {
        return;
    }
    if let (Some(tray), Ok(menu)) = (app.tray_by_id(TRAY_ID), build_menu(app, &items)) {
        if tray.set_menu(Some(menu)).is_ok() {
            *shown = items;
        }
    }
}

// ---- background work ---------------------------------------------------------------

fn background_loop(app: AppHandle) {
    let shared = app.state::<Shared>();
    let mut tick: u32 = 0;
    // The match must be seen gone on two ticks in a row before a queued
    // switch runs, so the end-of-game screen is not cut off mid-load.
    let mut clear_ticks = 0;
    loop {
        std::thread::sleep(TICK);
        tick = tick.wrapping_add(1);

        let queued = lock(&shared.pending).clone();
        match queued {
            Some(id) if !shared.sw.in_game() => {
                clear_ticks += 1;
                if clear_ticks >= 2 {
                    clear_ticks = 0;
                    *lock(&shared.pending) = None;
                    if let Err(e) = do_switch(&app, &id, None, false) {
                        show_window(&app);
                        notice(&app, e.message, true);
                    }
                }
            }
            _ => clear_ticks = 0,
        }

        // Skipped while a switch is in progress: it changes who is signed in.
        if let Ok(_ops) = shared.ops.try_lock() {
            if shared.sw.observe_live().unwrap_or(false) {
                changed(&app);
            }
        }

        if shared.can_update && tick % UPDATE_EVERY == UPDATE_FIRST_TICK && shared.sw.config().map(|c| c.check_updates).unwrap_or(false) {
            // Offline or no release yet: simply try again next time.
            let _ = tauri::async_runtime::block_on(find_update(&app));
        }

        if tick % UPKEEP_EVERY == 0 {
            // Skip the round if a switch is in progress.
            let Ok(_ops) = shared.ops.try_lock() else { continue };
            let filed = shared.sw.sync_idle().ok().flatten().is_some();
            let ranked = shared.sw.refresh_league().unwrap_or(false);
            // The lock closes itself after going unused, but never under a
            // sign-in that is being followed or a switch that is waiting.
            let busy = shared.watchers.load(Ordering::SeqCst) > 0 || lock(&shared.pending).is_some();
            let idle = lock(&shared.last_use).elapsed();
            let locked = !busy && shared.sw.auto_lock_if_idle(idle);
            if filed || ranked || locked {
                changed(&app);
            }
        }
    }
}

// ---- command line ------------------------------------------------------------------

/// `quickswitch.exe --switch <account name or id>`
fn switch_target(args: &[String]) -> Option<String> {
    let i = args.iter().position(|a| a == "--switch")?;
    args.get(i + 1).cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let start_target = switch_target(&args);
    let start_hidden = start_target.is_some() || args.iter().any(|a| a == "--hidden");

    let env = Env::from_system();
    let api = Arc::new(LocalApi::new(env.riot_games_dir.clone()));
    let mut switcher = Switcher::new(env, Arc::new(SysProcs::default()), api, Arc::new(WindowTyper));
    switcher.ask_for_focus = Arc::new(ask_for_focus);
    switcher.on_step = Arc::new(on_step);
    // The gate gets its way out. Without this line the app has no internet.
    if let Ok(transport) = HttpTransport::new(env!("CARGO_PKG_VERSION")) {
        switcher.net = Gate::new(Box::new(transport), switcher.env.data_dir.join("network.log"));
    }

    // The updater is only configured in release builds made with a signing
    // key (see .github/workflows/release.yml). Without that configuration
    // the plugin is not loaded at all.
    let context = tauri::generate_context!();
    let can_update = context.config().plugins.0.contains_key("updater");

    let mut builder = tauri::Builder::default();
    if can_update {
        builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
    }

    builder
        // Must be the first of the plugins below. A second launch hands its arguments to
        // the running app and exits, so desktop shortcuts stay instant.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| match switch_target(&argv) {
            Some(target) => switch_in_background(app, target),
            None => show_window(app),
        }))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--hidden"])))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        on_hotkey(app, shortcut);
                    }
                })
                .build(),
        )
        .manage(Shared {
            sw: Arc::new(switcher),
            ops: Mutex::new(()),
            generation: AtomicU64::new(0),
            pending: Mutex::new(None),
            hotkeys: Mutex::new(HashMap::new()),
            can_update,
            update: Mutex::new(None),
            view: Mutex::new(None),
            tray_items: Mutex::new(Vec::new()),
            last_use: Mutex::new(Instant::now()),
            watchers: AtomicU32::new(0),
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            switch_account,
            queue_switch,
            cancel_queue,
            begin_add,
            capture_account,
            add_with_password,
            import_league_accounts,
            read_log,
            set_net,
            refresh_ranks,
            set_lookup,
            icons,
            net_ledger,
            clear_net_ledger,
            open_profile,
            save_diagnostics,
            set_note,
            bulk_add,
            import_backup,
            export_backup,
            export_plain,
            copy_password,
            cancel_switch,
            game_settings,
            save_game_settings,
            apply_game_settings,
            rename_game_settings,
            remove_game_settings,
            remove_account,
            rename_account,
            reorder_accounts,
            set_game,
            set_credentials,
            clear_credentials,
            set_hotkey,
            set_window_hotkey,
            create_shortcut,
            set_autostart,
            unlock,
            lock_now,
            still_here,
            set_auto_lock,
            set_lock,
            wipe_all,
            open_data_dir,
            check_update_now,
            set_update_checks,
            install_update
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            let _ = APP.set(handle.clone());

            let items = tray_items(&handle);
            let mut tray = TrayIconBuilder::with_id(TRAY_ID)
                .tooltip("QuickSwitch")
                .menu(&build_menu(&handle, &items)?)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => show_window(app),
                    "quit" => app.exit(0),
                    id => {
                        if let Some(acc) = id.strip_prefix("acc:") {
                            switch_in_background(app, acc.to_string());
                        }
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        show_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            *lock(&handle.state::<Shared>().tray_items) = items;

            register_hotkeys(&handle);

            let loop_handle = handle.clone();
            std::thread::spawn(move || background_loop(loop_handle));

            // Ranks are looked up on a thread of their own: slow answers
            // from the internet must never hold up a switch. A few accounts
            // a minute, each no more often than the user's setting allows;
            // the core does nothing here unless the user has said yes.
            let rank_handle = handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(20));
                loop {
                    if let Ok(done) = rank_handle.state::<Shared>().sw.refresh_ranks(None, false) {
                        if done.changed + done.not_found > 0 {
                            changed(&rank_handle);
                        }
                    }
                    std::thread::sleep(Duration::from_secs(60));
                }
            });

            match start_target.clone() {
                Some(target) => switch_in_background(&handle, target),
                None if !start_hidden => show_window(&handle),
                None => {}
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps the app in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(context)
        .expect("error while running QuickSwitch");
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: &str = "Ctrl+Shift+Space";

    #[test]
    fn hotkeys_the_window_can_produce_are_accepted() {
        for ok in ["Ctrl+Alt+Digit1", "Ctrl+Shift+KeyA", "Alt+F5", "Ctrl+Alt+Numpad3", "Ctrl+Alt+Shift+KeyQ", "Ctrl+Shift+Space"] {
            assert!(parse_hotkey(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn unsafe_hotkeys_are_refused() {
        assert!(check_hotkey("KeyA", WINDOW).is_err(), "no modifier");
        assert!(check_hotkey("Shift+KeyA", WINDOW).is_err(), "shift alone would block typing a capital A");
        assert!(check_hotkey("Ctrl+Shift+Space", WINDOW).is_err(), "the window's own");
        assert!(check_hotkey("ctrl+shift+space", WINDOW).is_err(), "the window's own, spelled differently");
        assert!(check_hotkey("Ctrl+Alt+NotAKey", WINDOW).is_err());
    }

    #[test]
    fn distinct_hotkeys_get_distinct_ids() {
        let a = parse_hotkey("Ctrl+Alt+Digit1").unwrap();
        let b = parse_hotkey("Ctrl+Alt+Digit2").unwrap();
        assert_ne!(a.id(), b.id());
    }

    #[test]
    fn switch_argument() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(switch_target(&args(&["app.exe", "--switch", "Ana Hesap"])).as_deref(), Some("Ana Hesap"));
        assert_eq!(switch_target(&args(&["app.exe", "--hidden"])), None);
        assert_eq!(switch_target(&args(&["app.exe", "--switch"])), None);
    }
}
