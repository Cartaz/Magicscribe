//! MagicScribe entry point (KDE Plasma on native Wayland only).

mod app;
mod buffers;
mod drawing;
mod handlers;
mod input;
mod surfaces;

use std::process::ExitCode;

use calloop::EventLoop;
use calloop::channel;
use calloop::signals::{Signal, Signals};
use ms_core::AppMeta;
use ms_infra::logging::init_logging;
use ms_infra::{
    AcquireError, AppPaths, GlobalShortcutService, SettingsStore, SingleInstanceGuard, TrayAction,
    spawn_tray, wake_running_instance,
};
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

fn main() -> ExitCode {
    let paths = AppPaths::resolve();
    init_logging(&paths);
    info!("Avvio {} v{}", AppMeta::NAME, AppMeta::VERSION);

    // Signals are blocked before anything else: worker threads must inherit the mask, and
    // another instance may send SIGUSR1 as soon as the lock is ours.
    let signals_source = match Signals::new(&[Signal::SIGINT, Signal::SIGTERM, Signal::SIGUSR1]) {
        Ok(s) => s,
        Err(err) => {
            error!("Registrazione segnali POSIX fallita: {err}");
            return ExitCode::FAILURE;
        }
    };

    let _instance_guard = match SingleInstanceGuard::acquire(&paths.runtime_lock) {
        Ok(guard) => guard,
        Err(AcquireError::AlreadyRunning) => {
            warn!("{} è già in esecuzione", AppMeta::NAME);
            if let Err(err) = wake_running_instance(&paths.runtime_lock) {
                warn!("Impossibile richiamare l'istanza in esecuzione: {err}");
            }
            return ExitCode::SUCCESS;
        }
        Err(AcquireError::Io(err)) => {
            error!(
                "Lock {} non utilizzabile: {err}",
                paths.runtime_lock.display()
            );
            return ExitCode::FAILURE;
        }
    };

    // No X11/XWayland fallback: exit code 2.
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

    let (globals, mut event_queue) = match registry_queue_init::<WaylandApp>(&conn) {
        Ok(pair) => pair,
        Err(err) => {
            error!("Inizializzazione registry Wayland fallita: {err}");
            return ExitCode::FAILURE;
        }
    };
    let qh = event_queue.handle();

    let mut event_loop: EventLoop<'static, WaylandApp> = match EventLoop::try_new() {
        Ok(el) => el,
        Err(err) => {
            error!("Creazione event loop calloop fallita: {err}");
            return ExitCode::FAILURE;
        }
    };

    let signals_token = match event_loop
        .handle()
        .insert_source(signals_source, |event, _, app| {
            if event.signal() == Signal::SIGUSR1 {
                info!("Richiamato da un altro avvio");
                app.handle_external_event(ExternalEvent::Tray(TrayAction::ShowWindow));
            } else {
                info!("Segnale {:?} ricevuto: chiusura ordinata", event.signal());
                app.exit = true;
            }
        }) {
        Ok(token) => token,
        Err(err) => {
            error!("Inserimento sorgente segnali in calloop fallito: {err}");
            return ExitCode::FAILURE;
        }
    };

    let settings_store = SettingsStore::load(paths.settings_file.clone());

    let display_ptr = conn.backend().display_ptr().cast::<std::ffi::c_void>();
    let mut app = match WaylandApp::new(
        &globals,
        qh,
        event_loop.handle(),
        settings_store,
        display_ptr,
    ) {
        Ok(a) => a,
        Err(err) => {
            error!("Wayland layer-shell non disponibile: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Perform initial roundtrips so OutputState receives zxdg_output logical geometry
    // before we map the overlay and control panel surfaces.
    if let Err(err) = event_queue.roundtrip(&mut app) {
        error!("Roundtrip iniziale Wayland fallito: {err}");
        return ExitCode::FAILURE;
    }
    if let Err(err) = event_queue.roundtrip(&mut app) {
        error!("Secondo roundtrip Wayland fallito: {err}");
        return ExitCode::FAILURE;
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
        return ExitCode::FAILURE;
    }

    let shortcut_tx = ext_tx.clone();
    let mut global_shortcuts = GlobalShortcutService::start(move |action| {
        let _ = shortcut_tx.send(ExternalEvent::Shortcut(action));
    });

    let tray_tx = ext_tx;
    let tray = spawn_tray(move |action| {
        let _ = tray_tx.send(ExternalEvent::Tray(action));
    });

    // Plug Wayland event queue directly into calloop.
    if let Err(err) = WaylandSource::new(conn.clone(), event_queue).insert(event_loop.handle()) {
        error!("Inserimento WaylandSource in calloop fallito: {err}");
        return ExitCode::FAILURE;
    }

    let mut exit_code = ExitCode::SUCCESS;
    while !app.exit {
        if let Err(err) = event_loop.dispatch(None, &mut app) {
            error!("Errore event loop: {err}");
            exit_code = ExitCode::FAILURE;
            break;
        }
        let _ = conn.flush();
    }

    app.shutdown();
    let _ = conn.flush();
    // Nothing is left to lose: from here on a second signal may end the process, should a
    // D-Bus service not answer.
    event_loop.handle().remove(signals_token);
    global_shortcuts.shutdown();
    tray.shutdown();

    info!("Applicazione terminata");
    exit_code
}
