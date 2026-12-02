//! Production Wayland SCTK entrypoint for MagicScribe 2.0 (KDE Plasma / native Wayland only).

mod app;
mod wayland_ext;

use std::process::ExitCode;

use calloop::EventLoop;
use calloop::channel;
use calloop::signals::{Signal, Signals};
use ms_core::AppMeta;
use ms_infra::logging::init_logging;
use ms_infra::{AppPaths, GlobalShortcutService, SettingsStore, SingleInstanceGuard, spawn_tray};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use tracing::{error, info, warn};
use wayland_client::Connection;
use wayland_client::globals::registry_queue_init;

use crate::app::{ExternalEvent, WaylandApp};

fn is_wayland_session() -> bool {
    let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    let wayland_display = std::env::var_os("WAYLAND_DISPLAY")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    session_type.eq_ignore_ascii_case("wayland") || wayland_display
}

fn configure_runtime_budget() {
    // SAFETY: Called at the very beginning of `main()` while the process is strictly
    // single-threaded, before any worker thread, Tokio runtime, or D-Bus client starts.
    unsafe {
        if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
            std::env::set_var("TOKIO_WORKER_THREADS", "2");
        }
        if std::env::var_os("RAYON_NUM_THREADS").is_none() {
            std::env::set_var("RAYON_NUM_THREADS", "2");
        }
        if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
            std::env::set_var("MALLOC_ARENA_MAX", "2");
        }
    }
}

fn main() -> ExitCode {
    configure_runtime_budget();

    let paths = AppPaths::resolve();
    init_logging(&paths);
    info!("Avvio {} v{}", AppMeta::NAME, AppMeta::VERSION);

    // 1. Single-instance lock
    let mut instance_guard = SingleInstanceGuard::new(Some(paths.runtime_lock.clone()));
    if !instance_guard.acquire() {
        warn!("{} è già in esecuzione", AppMeta::NAME);
        return ExitCode::SUCCESS;
    }

    // 2. Strict native Wayland enforcement (no X11/XWayland fallback; exit code 2)
    if !is_wayland_session() {
        error!(
            "MagicScribe 2.x richiede KDE Plasma su Wayland nativo; sessione={}",
            std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "sconosciuta".into())
        );
        return ExitCode::from(2);
    }

    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(err) => {
            error!("Connessione al compositor Wayland fallita: {err}");
            return ExitCode::from(2);
        }
    };
    info!("Backend Wayland nativo attivo (SCTK)");

    // 3. Block SIGINT/SIGTERM via signalfd BEFORE spawning any worker thread
    // (settings writer, portal D-Bus, ksni tray) so every child thread inherits
    // the blocked mask and only the main calloop loop receives termination signals.
    let signals_source = match Signals::new(&[Signal::SIGINT, Signal::SIGTERM]) {
        Ok(s) => s,
        Err(err) => {
            error!("Registrazione segnali POSIX fallita: {err}");
            return ExitCode::from(1);
        }
    };

    let (globals, mut event_queue) = match registry_queue_init::<WaylandApp>(&conn) {
        Ok(pair) => pair,
        Err(err) => {
            error!("Inizializzazione registry Wayland fallita: {err}");
            return ExitCode::from(1);
        }
    };
    let qh = event_queue.handle();

    let mut event_loop: EventLoop<'static, WaylandApp> = match EventLoop::try_new() {
        Ok(el) => el,
        Err(err) => {
            error!("Creazione event loop calloop fallita: {err}");
            return ExitCode::from(1);
        }
    };

    if let Err(err) = event_loop
        .handle()
        .insert_source(signals_source, |event, _, app| {
            info!("Segnale {:?} ricevuto: chiusura ordinata", event.signal());
            app.exit = true;
        })
    {
        error!("Inserimento sorgente segnali in calloop fallito: {err}");
        return ExitCode::from(1);
    }

    let mut settings_store = SettingsStore::new(Some(paths.settings_file.clone()), true);
    settings_store.load();

    let mut app = match WaylandApp::new(&globals, qh, event_loop.handle(), settings_store) {
        Ok(a) => a,
        Err(err) => {
            error!("Wayland layer-shell non disponibile: {err}");
            return ExitCode::from(1);
        }
    };

    // Perform initial roundtrips so OutputState receives zxdg_output logical geometry
    // before we map the overlay and control panel surfaces.
    if let Err(err) = event_queue.roundtrip(&mut app) {
        error!("Roundtrip iniziale Wayland fallito: {err}");
        return ExitCode::from(1);
    }
    if let Err(err) = event_queue.roundtrip(&mut app) {
        error!("Secondo roundtrip Wayland fallito: {err}");
        return ExitCode::from(1);
    }

    app.bootstrap_surfaces();
    let _ = conn.flush();

    // Channel bridging D-Bus GlobalShortcuts & ksni Tray into the single calloop thread.
    let (ext_tx, ext_rx) = channel::channel::<ExternalEvent>();
    if let Err(err) = event_loop.handle().insert_source(ext_rx, |ev, _, app| {
        if let channel::Event::Msg(msg) = ev {
            app.handle_external_event(msg);
        }
    }) {
        error!("Registrazione canale eventi esterni fallita: {err}");
        return ExitCode::from(1);
    }

    let shortcut_tx = ext_tx.clone();
    let mut global_shortcuts = GlobalShortcutService::start(move |action| {
        let _ = shortcut_tx.send(ExternalEvent::Shortcut(action));
    });

    let tray_tx = ext_tx;
    let mut tray = spawn_tray(move |action| {
        let _ = tray_tx.send(ExternalEvent::Tray(action));
    });

    // Plug Wayland event queue directly into calloop.
    if let Err(err) = WaylandSource::new(conn.clone(), event_queue).insert(event_loop.handle()) {
        error!("Inserimento WaylandSource in calloop fallito: {err}");
        return ExitCode::from(1);
    }

    // Main event loop
    while !app.exit {
        if let Err(err) = event_loop.dispatch(None, &mut app) {
            error!("Errore event loop: {err}");
            break;
        }
        let _ = conn.flush();
    }

    // Clean teardown in exact reverse ownership order
    global_shortcuts.shutdown();
    tray.shutdown();
    app.shutdown();
    let _ = conn.flush();
    instance_guard.release();

    info!("Applicazione terminata (codice 0)");
    ExitCode::SUCCESS
}
