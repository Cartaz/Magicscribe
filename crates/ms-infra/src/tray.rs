//! StatusNotifierItem system tray for MagicScribe (`ksni` via `suite-dbus`).

use std::sync::Arc;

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
        AppMeta::DISPLAY_NAME.to_owned()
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
                label: "Esci da MagicScribe".to_owned(),
                activate: Box::new(|this: &mut Self| (this.callback)(TrayAction::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub struct TrayHandle {
    handle: Option<ksni::blocking::Handle<MagicScribeTray>>,
}

impl TrayHandle {
    pub fn shutdown(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown();
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn spawn_tray<F>(on_action: F) -> TrayHandle
where
    F: Fn(TrayAction) + Send + Sync + 'static,
{
    let mut icons = Vec::new();
    for size in [24u32, 32, 64] {
        if let Some(icon) = rasterize_svg_argb32(APP_ICON_SVG, size) {
            icons.push(icon);
        }
    }

    let tray = MagicScribeTray {
        icons,
        callback: Arc::new(on_action),
    };

    match tray.spawn() {
        Ok(handle) => TrayHandle {
            handle: Some(handle),
        },
        Err(err) => {
            warn!("System tray non disponibile: {err}");
            TrayHandle { handle: None }
        }
    }
}
