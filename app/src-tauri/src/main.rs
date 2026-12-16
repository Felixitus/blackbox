//! Blackbox desktop app: tray icon, background service and the commands the
//! web UI calls. All logic lives in `blackbox-core`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use blackbox_core::analysis::AnalysisConfig;
use blackbox_core::config::{Config, Paths};
use blackbox_core::i18n::{self, t};
use blackbox_core::model::{Category, ChangeEvent, Fact};
use blackbox_core::monitor::MonitorEvent;
use blackbox_core::report::{self, GameReport};
use blackbox_core::service::{Service, ServiceEvent};
use blackbox_core::store::Store;
use blackbox_core::system::{self, CaptureRights};
use blackbox_core::tr;
use blackbox_core::vault::{self, FileDiff, GameVault, ImportItem, KnownDirs, Profile, RestoreOutcome, Vault};
use serde::Serialize;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};

/// How far back the change journal shown in the UI reaches.
const JOURNAL_DAYS: i64 = 180;
const UPDATED_EVENT: &str = "blackbox-updated";

#[derive(Debug, Clone, Default, Serialize)]
struct Status {
    /// Name of the game currently being recorded.
    active_game: Option<String>,
    active_game_id: Option<String>,
    /// Whether frames are captured for the active session.
    capturing: bool,
    last_scan_at: Option<i64>,
    /// Last error of the background service, if it is currently failing.
    error: Option<String>,
}

struct Shared {
    paths: Paths,
    status: Mutex<Status>,
    scan_requested: AtomicBool,
    reload_requested: AtomicBool,
    stop: AtomicBool,
    worker: Mutex<Option<JoinHandle<()>>>,
    /// Determined once: group membership only changes with a new sign-in.
    capture_rights: CaptureRights,
    /// Tray menu entries, relabelled when the language changes.
    tray_items: Mutex<Vec<MenuItem<tauri::Wry>>>,
    /// Serialises load-change-save of the configuration: the commands run
    /// on worker threads and may otherwise overwrite each other's change.
    config_lock: Mutex<()>,
    /// Last dashboard error that was logged: a failure repeats on every
    /// refresh and is logged once, not every minute.
    dashboard_error: Mutex<Option<String>>,
}

impl Shared {
    fn store(&self) -> blackbox_core::Result<Store> {
        Store::open(&self.paths.database)
    }

    /// Load, change and save the configuration as one step.
    fn update_config(&self, change: impl FnOnce(&mut Config) -> Result<(), String>) -> Result<Config, String> {
        let _guard = self.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut config = Config::load(&self.paths.config_file).map_err(|e| e.to_string())?;
        change(&mut config)?;
        config.save(&self.paths.config_file).map_err(|e| e.to_string())?;
        Ok(config)
    }
}

#[derive(Serialize)]
struct Dashboard {
    games: Vec<GameReport>,
    /// Newest first.
    changes: Vec<ChangeEvent>,
    state: Vec<Fact>,
    vault: Vec<GameVault>,
    vault_enabled: bool,
    status: Status,
    /// Path set by the user, if any.
    presentmon_path: Option<String>,
    /// PresentMon shipped with the installer, if present.
    presentmon_bundled: Option<String>,
    /// Whether the configured PresentMon file exists.
    presentmon_ok: bool,
    category_labels: BTreeMap<&'static str, &'static str>,
    database: String,
    log_dir: String,
    autostart: bool,
    capture_rights: CaptureRights,
    notifications: bool,
    /// Language in use (`de`/`en`), the stored setting (`auto`/`de`/`en`) and
    /// the locale for dates and numbers.
    language: &'static str,
    language_setting: String,
    locale: &'static str,
    /// Additional vault paths per game id, as configured by the user.
    vault_custom_paths: BTreeMap<String, Vec<String>>,
    min_active_secs: u64,
    /// The configuration file could not be read; defaults are in use.
    config_error: Option<String>,
    /// The vault could not be read; everything else is shown anyway.
    vault_error: Option<String>,
}

/// An error the user can act on. Database damage gets an explanation instead
/// of SQLite's own message.
fn explain(e: &blackbox_core::Error, file: &std::path::Path) -> String {
    if !e.is_damaged_database() {
        return e.to_string();
    }
    let file = file.display();
    tr!(
        "Die Datenbank {file} ist beschädigt ({e}). Blackbox zeichnet weiter auf, kann sie aber nicht anzeigen. Bitte Blackbox beenden, den Ordner sichern und den Fehler mit den Logs melden.",
        "The database {file} is damaged ({e}). Blackbox keeps recording but cannot show it. Please quit Blackbox, back up the folder and report the error with the logs."
    )
}

fn build_dashboard(shared: &Shared) -> Result<Dashboard, String> {
    let db = &shared.paths.database;
    build_from_store(shared).map_err(|e| explain(&e, db))
}

fn build_from_store(shared: &Shared) -> blackbox_core::Result<Dashboard> {
    let store = shared.store()?;
    // A damaged settings file must not lock the user out of the window:
    // show the defaults and offer a reset.
    let (config, config_error) = match Config::load(&shared.paths.config_file) {
        Ok(c) => (c, None),
        Err(e) => (Config::default(), Some(e.to_string())),
    };
    let now = blackbox_core::now();
    let mut changes = store.changes_between(now - JOURNAL_DAYS * 86_400, now)?;
    changes.reverse();
    // Texts are rendered in the current language here, so the UI receives
    // ready-to-show labels for journal entries, facts and session notes.
    let mut games = report::game_reports(&store, &AnalysisConfig::default())?;
    for g in &mut games {
        for r in &mut g.sessions {
            r.session.capture_note = r.session.capture_note.as_deref().map(i18n::capture_note);
            for s in &mut r.suspects {
                s.change = i18n::display_change(&s.change);
            }
        }
    }
    let vault_db = shared.paths.vault_dir.join("vault.db");
    let (vault, vault_error) = if config.vault_enabled {
        match Vault::open(&shared.paths.vault_dir).and_then(|v| v.overview()) {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(explain(&e, &vault_db))),
        }
    } else {
        (Vec::new(), None)
    };
    let lang = i18n::lang();
    Ok(Dashboard {
        games,
        changes: changes.iter().map(i18n::display_change).collect(),
        state: store.current_state()?.iter().map(i18n::display_fact).collect(),
        vault,
        vault_error,
        vault_enabled: config.vault_enabled,
        status: shared.status.lock().unwrap().clone(),
        presentmon_ok: config.resolve_presentmon().is_some(),
        presentmon_bundled: blackbox_core::config::bundled_presentmon().map(|p| p.to_string_lossy().into_owned()),
        presentmon_path: config.presentmon_path.map(|p| p.to_string_lossy().into_owned()),
        category_labels: Category::ALL.iter().map(|c| (c.as_str(), c.label())).collect(),
        database: shared.paths.database.to_string_lossy().into_owned(),
        log_dir: shared.paths.log_dir.to_string_lossy().into_owned(),
        autostart: system::read_run_entry(system::RUN_KEY, system::RUN_VALUE).is_some(),
        capture_rights: shared.capture_rights,
        notifications: config.notifications,
        language: lang.code(),
        language_setting: config.language.clone(),
        vault_custom_paths: config
            .vault_custom_paths
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().map(|p| p.to_string_lossy().into_owned()).collect()))
            .collect(),
        min_active_secs: config.min_active_secs,
        config_error,
        locale: lang.locale(),
    })
}

fn tray_labels() -> [&'static str; 3] {
    [t("Blackbox öffnen", "Open Blackbox"), t("Jetzt scannen", "Scan now"), t("Beenden", "Quit")]
}

// Commands that touch files, the database or other processes are declared
// `async`: Tauri then runs them on a worker thread instead of the main thread,
// so the window keeps reacting while they work.

/// Store and apply the language (`auto`, `de` or `en`).
#[tauri::command(async)]
fn set_language(app: AppHandle, shared: State<'_, Arc<Shared>>, language: String) -> Result<(), String> {
    let language = language.trim().to_ascii_lowercase();
    if !["auto", "de", "en"].contains(&language.as_str()) {
        return Err(tr!("Unbekannte Sprache `{language}`.", "Unknown language `{language}`."));
    }
    let config = shared.update_config(|c| {
        c.language = language;
        Ok(())
    })?;
    i18n::set_lang(config.lang());
    for (item, label) in shared.tray_items.lock().unwrap().iter().zip(tray_labels()) {
        let _ = item.set_text(label);
    }
    let _ = app.emit(UPDATED_EVENT, ());
    Ok(())
}

#[tauri::command(async)]
fn dashboard(shared: State<'_, Arc<Shared>>) -> Result<Dashboard, String> {
    let result = build_dashboard(&shared);
    let problem = match &result {
        Ok(d) => d.vault_error.clone(),
        Err(e) => Some(e.clone()),
    };
    let mut last = shared.dashboard_error.lock().unwrap_or_else(|e| e.into_inner());
    if *last != problem {
        match &problem {
            Some(e) => tracing::error!(error = %e, "dashboard failed"),
            None => tracing::info!("dashboard works again"),
        }
        *last = problem;
    }
    result
}

#[tauri::command(async)]
fn vault_diff(shared: State<'_, Arc<Shared>>, snapshot_id: i64) -> Result<FileDiff, String> {
    Vault::open(&shared.paths.vault_dir).and_then(|v| v.diff_with_previous(snapshot_id)).map_err(|e| e.to_string())
}

#[tauri::command(async)]
fn vault_restore(
    shared: State<'_, Arc<Shared>>,
    snapshot_id: i64,
    personal_only: bool,
) -> Result<RestoreOutcome, String> {
    let run = || -> blackbox_core::Result<RestoreOutcome> {
        let mut v = Vault::open(&shared.paths.vault_dir)?;
        let (game_id, game_name) = v.snapshot_owner(snapshot_id)?;
        // Any running process of the game counts, not only a recorded session.
        let games = blackbox_core::launchers::installed_games()?;
        if blackbox_core::monitor::running_game_ids(&games)?.contains(&game_id) {
            return Err(blackbox_core::Error::Other(tr!(
                "{game_name} läuft gerade. Bitte das Spiel zuerst beenden – es würde die Datei beim Beenden wieder überschreiben.",
                "{game_name} is running. Please close the game first – it would overwrite the file again when it exits."
            )));
        }
        let store = shared.store()?;
        vault::restore_and_journal(&mut v, &store, snapshot_id, personal_only, blackbox_core::now())
    };
    run().map_err(|e| {
        tracing::warn!(error = %e, snapshot_id, "restore failed");
        e.to_string()
    })
}

/// Write the personal settings of all games to `path` (chosen by the user
/// in a save dialog). Returns the number of exported files.
#[tauri::command(async)]
fn vault_export(shared: State<'_, Arc<Shared>>, path: String) -> Result<usize, String> {
    let run = || -> blackbox_core::Result<usize> {
        let profile = Vault::open(&shared.paths.vault_dir)?.export_profile(&[], blackbox_core::now())?;
        let files = profile.games.iter().map(|g| g.files.len()).sum();
        if files == 0 {
            return Err(blackbox_core::Error::Other(
                t("Keine exportierbaren Einstellungen gefunden.", "No exportable settings found.").into(),
            ));
        }
        let json = serde_json::to_string_pretty(&profile).map_err(|e| blackbox_core::Error::Other(e.to_string()))?;
        std::fs::write(&path, json)?;
        tracing::info!(files, "profile exported");
        Ok(files)
    };
    run().map_err(|e| e.to_string())
}

/// Larger files are refused as profiles.
const MAX_PROFILE_BYTES: u64 = 16 * 1024 * 1024;

/// Preview (`apply == false`) or apply a profile file.
#[tauri::command(async)]
fn vault_import(shared: State<'_, Arc<Shared>>, path: String, apply: bool) -> Result<Vec<ImportItem>, String> {
    let run = || -> blackbox_core::Result<Vec<ImportItem>> {
        // Profiles may come from forums; a real one is a few hundred KB.
        if std::fs::metadata(&path)?.len() > MAX_PROFILE_BYTES {
            return Err(blackbox_core::Error::Other(
                t("Die Datei ist zu groß für ein Blackbox-Profil.", "The file is too large for a Blackbox profile.")
                    .into(),
            ));
        }
        let text = std::fs::read_to_string(&path)?;
        let profile: Profile = serde_json::from_str(&text).map_err(|_| {
            blackbox_core::Error::Other(
                t("Die Datei ist kein gültiges Blackbox-Profil.", "The file is not a valid Blackbox profile.").into(),
            )
        })?;
        // Any running process of a game counts, also ignored or unrecognised
        // ones (as for restores): a running game overwrites the files on exit.
        let games = blackbox_core::launchers::installed_games()?;
        let running = blackbox_core::monitor::running_game_ids(&games)?;
        if let Some(g) = profile.games.iter().find(|g| running.contains(&g.game_id)) {
            let name = &g.game_name;
            return Err(blackbox_core::Error::Other(tr!(
                "{name} läuft gerade. Bitte das Spiel zuerst beenden.",
                "{name} is running. Please close the game first."
            )));
        }
        let config = Config::load(&shared.paths.config_file)?;
        let store = shared.store()?;
        let mut v = Vault::open(&shared.paths.vault_dir)?;
        // The vault must know this PC's files and their current state.
        vault::check_and_journal(
            &mut v,
            &store,
            &games,
            &KnownDirs::detect(),
            &config.vault_custom_paths,
            None,
            blackbox_core::now(),
        )?;
        if apply {
            vault::import_and_journal(&mut v, &store, &profile, blackbox_core::now())
        } else {
            v.import_profile(&profile, false, blackbox_core::now())
        }
    };
    run().map_err(|e| e.to_string())
}

#[tauri::command(async)]
fn set_session_excluded(shared: State<'_, Arc<Shared>>, session_id: i64, excluded: bool) -> Result<(), String> {
    let store = shared.store().map_err(|e| e.to_string())?;
    match store.set_excluded(session_id, excluded) {
        Ok(true) => Ok(()),
        Ok(false) => Err(tr!("Session #{session_id} existiert nicht.", "Session #{session_id} does not exist.")),
        Err(e) => Err(e.to_string()),
    }
}

/// Markdown report of a session for forums or support.
#[tauri::command(async)]
fn session_report(shared: State<'_, Arc<Shared>>, session_id: i64) -> Result<String, String> {
    shared
        .store()
        .and_then(|s| report::session_report_text(&s, session_id, &AnalysisConfig::default()))
        .map_err(|e| e.to_string())
}

/// Accept a slow session as the new normal (or undo that).
#[tauri::command(async)]
fn set_session_rebaseline(shared: State<'_, Arc<Shared>>, session_id: i64, rebaseline: bool) -> Result<(), String> {
    let store = shared.store().map_err(|e| e.to_string())?;
    match store.set_rebaseline(session_id, rebaseline) {
        Ok(true) => Ok(()),
        Ok(false) => Err(tr!("Session #{session_id} existiert nicht.", "Session #{session_id} does not exist.")),
        Err(e) => Err(e.to_string()),
    }
}

/// The user undid a suspected change; the next session decides whether it was the cause.
#[tauri::command(async)]
fn add_countertest(
    shared: State<'_, Arc<Shared>>,
    session_id: i64,
    category: String,
    key: String,
    label: String,
) -> Result<(), String> {
    let category = Category::parse(&category)
        .ok_or_else(|| tr!("Unbekannte Kategorie `{category}`.", "Unknown category `{category}`."))?;
    shared
        .store()
        .and_then(|s| s.add_countertest(session_id, category, &key, &label, blackbox_core::now()))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
fn remove_countertest(shared: State<'_, Arc<Shared>>, id: i64) -> Result<(), String> {
    shared.store().and_then(|s| s.remove_countertest(id)).map(|_| ()).map_err(|e| e.to_string())
}

#[derive(Serialize)]
struct GameEntry {
    id: String,
    name: String,
    launcher: &'static str,
    ignored: bool,
}

/// Installed games of all launchers, for the settings lists.
#[tauri::command(async)]
fn installed_games(shared: State<'_, Arc<Shared>>) -> Result<Vec<GameEntry>, String> {
    let config = Config::load(&shared.paths.config_file).map_err(|e| e.to_string())?;
    let games = blackbox_core::launchers::installed_games().map_err(|e| e.to_string())?;
    Ok(games
        .into_iter()
        .map(|g| GameEntry {
            launcher: blackbox_core::launchers::launcher_name(&g.id),
            ignored: config.ignored_game_ids.contains(&g.id),
            id: g.id,
            name: g.name,
        })
        .collect())
}

fn change_config(shared: &Shared, change: impl FnOnce(&mut Config) -> Result<(), String>) -> Result<(), String> {
    shared.update_config(change)?;
    // The background service picks the change up as soon as no game runs.
    shared.reload_requested.store(true, Ordering::SeqCst);
    Ok(())
}

/// Ignored entries never open a session (tools that live in a game library).
#[tauri::command(async)]
fn set_game_ignored(shared: State<'_, Arc<Shared>>, game_id: String, ignored: bool) -> Result<(), String> {
    change_config(&shared, |c| {
        c.ignored_game_ids.retain(|id| *id != game_id);
        if ignored {
            c.ignored_game_ids.push(game_id);
        }
        Ok(())
    })
}

/// Track an additional settings file or folder of a game in the vault.
#[tauri::command(async)]
fn vault_add_path(shared: State<'_, Arc<Shared>>, game_id: String, path: String) -> Result<(), String> {
    let path = PathBuf::from(path.trim().trim_matches('"'));
    if !path.exists() {
        return Err(t("Die Datei oder der Ordner wurde nicht gefunden.", "The file or folder was not found.").into());
    }
    change_config(&shared, |c| {
        let list = c.vault_custom_paths.entry(game_id).or_default();
        if !list.contains(&path) {
            list.push(path);
        }
        Ok(())
    })?;
    shared.scan_requested.store(true, Ordering::SeqCst);
    Ok(())
}

#[tauri::command(async)]
fn vault_remove_path(shared: State<'_, Arc<Shared>>, game_id: String, path: String) -> Result<(), String> {
    change_config(&shared, |c| {
        if let Some(list) = c.vault_custom_paths.get_mut(&game_id) {
            list.retain(|p| p.to_string_lossy() != path);
            if list.is_empty() {
                c.vault_custom_paths.remove(&game_id);
            }
        }
        Ok(())
    })
}

#[tauri::command(async)]
fn set_notifications(shared: State<'_, Arc<Shared>>, enabled: bool) -> Result<(), String> {
    shared
        .update_config(|c| {
            c.notifications = enabled;
            Ok(())
        })
        .map(|_| ())
}

#[tauri::command(async)]
fn set_autostart(shared: State<'_, Arc<Shared>>, enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let command = system::autostart_command(&exe);
    system::write_run_entry(system::RUN_KEY, system::RUN_VALUE, enabled.then_some(command.as_str()))
        .map_err(|e| e.to_string())?;
    // Remembered so the entry can be restored after an installer update.
    shared.update_config(|c| {
        c.autostart = Some(enabled);
        Ok(())
    })?;
    tracing::info!(enabled, "autostart changed");
    Ok(())
}

/// Shows the Windows UAC prompt; runs off the main thread so the window
/// stays responsive while the prompt is open.
#[tauri::command(async)]
fn request_capture_rights() -> Result<(), String> {
    system::request_capture_rights().map_err(|e| e.to_string())
}

#[tauri::command]
fn scan_now(shared: State<'_, Arc<Shared>>) {
    shared.scan_requested.store(true, Ordering::SeqCst);
}

/// Store the path to PresentMon. An empty path disables frame capture.
#[tauri::command(async)]
fn set_presentmon(shared: State<'_, Arc<Shared>>, path: String) -> Result<(), String> {
    let path = path.trim().trim_matches('"');
    let presentmon_path = if path.is_empty() {
        None
    } else {
        let path = PathBuf::from(path);
        // This file gets executed, so accept nothing that is not plausibly
        // PresentMon itself.
        let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if !path.is_file() {
            return Err(t("Die Datei wurde nicht gefunden.", "The file was not found.").into());
        }
        if !(name.starts_with("presentmon") && name.ends_with(".exe")) {
            return Err(t("Erwartet wird die Datei PresentMon-…exe.", "Expected a file named PresentMon-…exe.").into());
        }
        // The name alone proves nothing; PresentMon is signed by Intel.
        if !system::is_signed_by_intel(&path) {
            return Err(t(
                "Die Datei trägt keine gültige Signatur von Intel und wird deshalb nicht verwendet.",
                "The file has no valid signature by Intel and is therefore not used.",
            )
            .into());
        }
        Some(path)
    };
    change_config(&shared, |c| {
        c.presentmon_path = presentmon_path;
        Ok(())
    })
}

/// Replace a damaged settings file with the defaults. The damaged file is
/// kept next to it as `config.broken-<time>.json`.
#[tauri::command(async)]
fn reset_config(shared: State<'_, Arc<Shared>>) -> Result<(), String> {
    let _guard = shared.config_lock.lock().unwrap_or_else(|e| e.into_inner());
    let file = &shared.paths.config_file;
    if file.exists() {
        let backup = file.with_file_name(format!("config.broken-{}.json", blackbox_core::now()));
        std::fs::rename(file, &backup).map_err(|e| e.to_string())?;
        tracing::warn!(backup = %backup.display(), "damaged configuration replaced by the defaults");
    }
    Config::default().save(file).map_err(|e| e.to_string())?;
    shared.reload_requested.store(true, Ordering::SeqCst);
    Ok(())
}

/// Show Windows notifications for regressions and settings resets.
fn send_notices(app: &AppHandle, shared: &Shared, events: &[ServiceEvent]) {
    use tauri_plugin_notification::NotificationExt;
    if events.is_empty() || !Config::load(&shared.paths.config_file).map(|c| c.notifications).unwrap_or(true) {
        return;
    }
    let notices = shared.store().and_then(|s| blackbox_core::notify::notices_for(&s, events));
    match notices {
        Ok(list) => {
            for n in list {
                if let Err(e) = app.notification().builder().title(&n.title).body(&n.body).show() {
                    tracing::warn!(error = %e, "notification failed");
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "notices could not be computed"),
    }
}

fn start_service(shared: &Shared) -> blackbox_core::Result<(Service, Duration)> {
    // Recording goes on with the defaults; the window offers to reset the file.
    let config = Config::load(&shared.paths.config_file).unwrap_or_else(|e| {
        tracing::error!(error = %e, "configuration unreadable, using the defaults");
        Config::default()
    });
    let store = shared.store()?;
    let service = Service::new(store, &config, &shared.paths)?;
    Ok((service, Duration::from_secs(config.poll_interval_secs)))
}

/// Background loop: owns the service, publishes status, notifies the UI.
fn worker(app: AppHandle, shared: Arc<Shared>) {
    let mut service: Option<(Service, Duration)> = None;
    while !shared.stop.load(Ordering::SeqCst) {
        let mut notify = false;

        // (Re)start the service; a broken config must not kill the app, so
        // failures are shown in the UI and retried.
        let idle = service.as_ref().is_none_or(|(s, _)| s.active_game().is_none());
        if service.is_none() || (idle && shared.reload_requested.swap(false, Ordering::SeqCst)) {
            match start_service(&shared) {
                Ok(s) => {
                    service = Some(s);
                    shared.status.lock().unwrap().error = None;
                }
                Err(e) => {
                    tracing::error!(error = %e, "service could not start");
                    shared.status.lock().unwrap().error = Some(e.to_string());
                    service = None;
                }
            }
            notify = true;
        }

        let mut pause = Duration::from_secs(5);
        if let Some((svc, poll_every)) = service.as_mut() {
            pause = *poll_every;
            if shared.scan_requested.swap(false, Ordering::SeqCst) {
                svc.request_scan();
                notify = true;
            }
            match svc.tick() {
                Ok(events) => {
                    send_notices(&app, &shared, &events);
                    let mut status = shared.status.lock().unwrap();
                    if status.error.take().is_some() {
                        notify = true;
                    }
                    for e in &events {
                        notify = true;
                        match e {
                            ServiceEvent::Changes(_) => {}
                            ServiceEvent::Session(MonitorEvent::SessionStarted { game, capturing, .. }) => {
                                status.active_game = Some(game.name.clone());
                                status.active_game_id = Some(game.id.clone());
                                status.capturing = *capturing;
                            }
                            ServiceEvent::Session(MonitorEvent::SessionEnded { .. }) => {
                                status.active_game = None;
                                status.active_game_id = None;
                                status.capturing = false;
                            }
                        }
                    }
                    if status.last_scan_at != svc.last_scan_at() {
                        status.last_scan_at = svc.last_scan_at();
                        notify = true;
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "service tick failed");
                    shared.status.lock().unwrap().error = Some(e.to_string());
                    notify = true;
                }
            }
        }

        if notify {
            let _ = app.emit(UPDATED_EVENT, ());
        }
        let wake = Instant::now() + pause;
        while Instant::now() < wake
            && !shared.stop.load(Ordering::SeqCst)
            && !shared.scan_requested.load(Ordering::SeqCst)
            && !shared.reload_requested.load(Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    if let Some((mut svc, _)) = service {
        if let Err(e) = svc.shutdown() {
            tracing::error!(error = %e, "shutdown failed");
        }
    }
}

fn build_tray(app: &AppHandle, shared: &Arc<Shared>) -> tauri::Result<()> {
    let [open_label, scan_label, quit_label] = tray_labels();
    let open = MenuItem::with_id(app, "open", open_label, true, None::<&str>)?;
    let scan = MenuItem::with_id(app, "scan", scan_label, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", quit_label, true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &scan, &quit])?;
    let mut tray = TrayIconBuilder::new()
        .tooltip("Blackbox")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event({
            let shared = shared.clone();
            move |app, event| match event.id.as_ref() {
                "open" => show_main_window(app),
                "scan" => shared.scan_requested.store(true, Ordering::SeqCst),
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    *shared.tray_items.lock().unwrap() = vec![open, scan, quit];
    Ok(())
}

/// Try again to create the tray icon for about a minute. If it never
/// works, the window is shown so Blackbox is not running invisibly.
fn retry_tray(app: AppHandle, shared: Arc<Shared>, started_hidden: bool) {
    std::thread::spawn(move || {
        for attempt in 1..=20 {
            std::thread::sleep(Duration::from_secs(3));
            let (tx, rx) = std::sync::mpsc::channel();
            let (handle, shared) = (app.clone(), shared.clone());
            // Tray icons must be created on the main thread.
            let _ = app.run_on_main_thread(move || {
                let _ = tx.send(build_tray(&handle, &shared).map_err(|e| e.to_string()));
            });
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Ok(())) => {
                    tracing::info!(attempt, "tray icon created");
                    return;
                }
                Ok(Err(e)) => tracing::warn!(attempt, error = %e, "tray icon still not created"),
                Err(_) => tracing::warn!(attempt, "tray icon attempt timed out"),
            }
        }
        tracing::error!("tray icon could not be created");
        if started_hidden {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || show_main_window(&handle));
        }
    });
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    // The hidden window skipped its refreshes; let it catch up now.
    let _ = app.emit(UPDATED_EVENT, ());
}

fn init_logging(paths: &Paths) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;

    std::fs::create_dir_all(&paths.log_dir).ok()?;
    let file = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("blackbox-app")
        .filename_suffix("log")
        .max_log_files(7)
        .build(&paths.log_dir)
        .ok()?;
    let (writer, guard) = tracing_appender::non_blocking(file);
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_ansi(false)
                .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
        )
        .init();
    Some(guard)
}

fn main() {
    let paths = Paths::default_locations().expect("user profile directory must exist");
    i18n::set_lang(Config::load(&paths.config_file).map(|c| c.lang()).unwrap_or_else(|_| i18n::system_lang()));
    let _log_guard = init_logging(&paths);
    let start_hidden = std::env::args().any(|a| a == system::HIDDEN_ARG);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), hidden = start_hidden, "blackbox started");

    // A crash must leave a trace: without a console the default panic
    // message goes nowhere. The file is written directly because the
    // buffered log may not be flushed when the process dies.
    let crash_file = paths.log_dir.join("crash.log");
    std::panic::set_hook(Box::new(move |info| {
        let line = format!("{} blackbox-app {} panicked: {info}\n", blackbox_core::now(), env!("CARGO_PKG_VERSION"));
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&crash_file) {
            use std::io::Write;
            let _ = f.write_all(line.as_bytes());
        }
        tracing::error!("{line}");
    }));

    let shared = Arc::new(Shared {
        paths,
        status: Mutex::new(Status::default()),
        scan_requested: AtomicBool::new(false),
        reload_requested: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        worker: Mutex::new(None),
        capture_rights: system::capture_rights(),
        tray_items: Mutex::new(Vec::new()),
        config_lock: Mutex::new(()),
        dashboard_error: Mutex::new(None),
    });

    let app = tauri::Builder::default()
        // Two instances would record every session twice.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(shared.clone())
        .invoke_handler(tauri::generate_handler![
            dashboard,
            scan_now,
            set_presentmon,
            vault_diff,
            vault_restore,
            vault_export,
            vault_import,
            set_autostart,
            request_capture_rights,
            set_session_excluded,
            session_report,
            set_notifications,
            set_language,
            set_session_rebaseline,
            add_countertest,
            remove_countertest,
            installed_games,
            set_game_ignored,
            vault_add_path,
            vault_remove_path,
            reset_config
        ])
        .setup({
            let shared = shared.clone();
            move |app| {
                if let Err(e) = build_tray(app.handle(), &shared) {
                    // Right after sign-in the notification area may not be
                    // ready yet. Blackbox keeps recording and tries again.
                    tracing::warn!(error = %e, "tray icon not created, retrying");
                    retry_tray(app.handle().clone(), shared.clone(), start_hidden);
                }

                // Keep the autostart entry pointing at this executable (e.g.
                // after an update installed to another folder) and bring it
                // back if an installer update removed it: the Tauri
                // uninstaller that runs before an upgrade deletes it.
                let chosen = Config::load(&shared.paths.config_file).ok().and_then(|c| c.autostart);
                let current = system::read_run_entry(system::RUN_KEY, system::RUN_VALUE);
                if let (true, Ok(exe)) = (current.is_some() || chosen == Some(true), std::env::current_exe()) {
                    let wanted = system::autostart_command(&exe);
                    if current.as_deref() != Some(wanted.as_str()) {
                        match system::write_run_entry(system::RUN_KEY, system::RUN_VALUE, Some(&wanted)) {
                            Ok(()) => tracing::info!(restored = current.is_none(), "autostart entry updated"),
                            Err(e) => tracing::warn!(error = %e, "autostart entry not updated"),
                        }
                    }
                }
                if !start_hidden {
                    show_main_window(app.handle());
                }

                let handle = app.handle().clone();
                let worker_shared = shared.clone();
                let join = std::thread::Builder::new()
                    .name("blackbox-service".into())
                    .spawn(move || worker(handle, worker_shared))?;
                *shared.worker.lock().unwrap() = Some(join);
                Ok(())
            }
        })
        .on_window_event(|window, event| {
            // Closing the window keeps Blackbox recording in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .build(tauri::generate_context!());
    let app = match app {
        Ok(app) => app,
        Err(e) => {
            tracing::error!(error = %e, "blackbox could not start");
            std::thread::sleep(Duration::from_millis(300)); // let the log writer flush
            std::process::exit(1);
        }
    };

    app.run(move |_app, event| {
        if let RunEvent::Exit = event {
            // Let the worker close a running session before the process ends.
            shared.stop.store(true, Ordering::SeqCst);
            if let Some(join) = shared.worker.lock().unwrap().take() {
                let _ = join.join();
            }
        }
    });
}
