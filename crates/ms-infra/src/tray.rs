//! StatusNotifierItem system tray for MagicScribe (`ksni` via `suite-dbus`).

use std::sync::{Arc, OnceLock};
use std::thread;

use ms_core::{AppMeta, HotkeyDefaults};
use suite_dbus::tray::ksni::blocking::TrayMethods;
use suite_dbus::tray::{ksni, rasterize_svg_argb32};
use tracing::warn;

const APP_ICON_SVG: &[u8] = include_bytes!("../../../assets/icons/magicscribe.svg");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    ToggleDrawing,
    ToggleVisibility,
    ClearScreen,
    Quit,
}

struct MagicScribeTray {
    icons: Vec<ksni::Icon>,
    callback: Arc<dyn Fn(TrayAction) + Send + Sync>,
}

impl ksni::Tray for MagicScribeTray {
    fn id(&self) -> String {
        AppMeta::ORG_NAME.to_owned()
    }

    fn title(&self) -> String {
        AppMeta::NAME.to_owned()
    }

    fn icon_name(&self) -> String {
        AppMeta::ORG_NAME.to_owned()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icons.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            icon_name: AppMeta::ORG_NAME.to_owned(),
            icon_pixmap: Vec::new(),
            title: "MagicScribe — Annotazioni sullo schermo".to_owned(),
            description: String::new(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        (self.callback)(TrayAction::ShowWindow);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        vec![
            StandardItem {
                label: "Mostra finestra".to_owned(),
                activate: Box::new(|this: &mut Self| (this.callback)(TrayAction::ShowWindow)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: format!("Attiva/Disattiva disegno ({})", HotkeyDefaults::TOGGLE_DRAW),
                activate: Box::new(|this: &mut Self| (this.callback)(TrayAction::ToggleDrawing)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: format!(
                    "Mostra/Nascondi annotazioni ({})",
                    HotkeyDefaults::TOGGLE_VISIBILITY
                ),
                activate: Box::new(|this: &mut Self| (this.callback)(TrayAction::ToggleVisibility)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: format!("Cancella schermo ({})", HotkeyDefaults::CLEAR),
                activate: Box::new(|this: &mut Self| (this.callback)(TrayAction::ClearScreen)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: format!("Esci da {}", AppMeta::NAME),
                activate: Box::new(|this: &mut Self| (this.callback)(TrayAction::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub struct TrayHandle {
    handle: Arc<OnceLock<ksni::blocking::Handle<MagicScribeTray>>>,
}

impl TrayHandle {
    pub fn shutdown(&self) {
        if let Some(handle) = self.handle.get() {
            handle.shutdown();
        }
    }
}

/// Registers the tray icon in the background: an unresponsive D-Bus service must not block the
/// application. The icon appears whenever a tray host does.
pub fn spawn_tray<F>(on_action: F) -> TrayHandle
where
    F: Fn(TrayAction) + Send + Sync + 'static,
{
    let handle = Arc::new(OnceLock::new());
    let slot = Arc::clone(&handle);
    let spawned = thread::Builder::new()
        .name("magicscribe-tray".into())
        .spawn(move || {
            let tray = MagicScribeTray {
                icons: [24u32, 32, 64]
                    .into_iter()
                    .filter_map(|size| rasterize_svg_argb32(APP_ICON_SVG, size))
                    .collect(),
                callback: Arc::new(on_action),
            };
            match tray.assume_sni_available(true).spawn() {
                Ok(handle) => {
                    let _ = slot.set(handle);
                }
                Err(err) => warn!("System tray non disponibile: {err}"),
            }
        });
    if let Err(err) = spawned {
        warn!("System tray non disponibile: {err}");
    }
    TrayHandle { handle }
}
