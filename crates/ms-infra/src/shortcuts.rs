//! MagicScribe global shortcuts service backed by `suite_dbus::global_shortcuts`.

use ms_core::{AppMeta, HotkeyDefaults};
use suite_dbus::global_shortcuts::{
    GlobalShortcutEvent, GlobalShortcutsPortal, ShortcutSpec, qt_to_xdg_trigger,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutAction {
    RegistrationFinished { success: bool, message: String },
    ToggleDraw,
    ToggleVisibility,
    ClearScreen,
    Undo,
    Redo,
}

pub fn canonical_shortcuts() -> Vec<ShortcutSpec> {
    vec![
        ShortcutSpec::new(
            "toggle_draw",
            "Attiva o disattiva il disegno",
            qt_to_xdg_trigger(HotkeyDefaults::TOGGLE_DRAW),
        ),
        ShortcutSpec::new(
            "toggle_visibility",
            "Mostra o nascondi le annotazioni",
            qt_to_xdg_trigger(HotkeyDefaults::TOGGLE_VISIBILITY),
        ),
        ShortcutSpec::new(
            "clear_screen",
            "Cancella tutte le annotazioni",
            qt_to_xdg_trigger(HotkeyDefaults::CLEAR),
        ),
        ShortcutSpec::new(
            "undo",
            "Annulla l'ultimo tratto",
            qt_to_xdg_trigger(HotkeyDefaults::UNDO),
        ),
        ShortcutSpec::new(
            "redo",
            "Ripristina l'ultimo tratto annullato",
            qt_to_xdg_trigger(HotkeyDefaults::REDO),
        ),
    ]
}

pub fn map_shortcut_id(id: &str) -> Option<ShortcutAction> {
    match id {
        "toggle_draw" => Some(ShortcutAction::ToggleDraw),
        "toggle_visibility" => Some(ShortcutAction::ToggleVisibility),
        "clear_screen" => Some(ShortcutAction::ClearScreen),
        "undo" => Some(ShortcutAction::Undo),
        "redo" => Some(ShortcutAction::Redo),
        _ => None,
    }
}

pub struct GlobalShortcutService {
    portal: Option<GlobalShortcutsPortal>,
}

impl GlobalShortcutService {
    pub fn start<F>(on_action: F) -> Self
    where
        F: Fn(ShortcutAction) + Send + 'static,
    {
        let portal = GlobalShortcutsPortal::start(
            AppMeta::ORG_NAME,
            canonical_shortcuts(),
            "",
            move |event| match event {
                GlobalShortcutEvent::RegistrationFinished { success, message } => {
                    on_action(ShortcutAction::RegistrationFinished { success, message });
                }
                GlobalShortcutEvent::Activated(id) => {
                    if let Some(action) = map_shortcut_id(&id) {
                        on_action(action);
                    }
                }
            },
        );
        Self {
            portal: Some(portal),
        }
    }

    pub fn shutdown(&mut self) {
        if let Some(mut portal) = self.portal.take() {
            portal.shutdown();
        }
    }
}

impl Drop for GlobalShortcutService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_shortcuts_match_exact_ids_and_triggers() {
        let specs = canonical_shortcuts();
        let ids: Vec<&str> = specs.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "toggle_draw",
                "toggle_visibility",
                "clear_screen",
                "undo",
                "redo"
            ]
        );
        assert_eq!(specs[0].preferred_trigger, "F9");
        assert_eq!(specs[1].preferred_trigger, "CTRL+SHIFT+F9");
        assert_eq!(specs[2].preferred_trigger, "SHIFT+F9");
        assert_eq!(specs[3].preferred_trigger, "F8");
        assert_eq!(specs[4].preferred_trigger, "SHIFT+F8");
    }

    #[test]
    fn unknown_shortcut_id_is_ignored() {
        assert_eq!(
            map_shortcut_id("toggle_draw"),
            Some(ShortcutAction::ToggleDraw)
        );
        assert_eq!(map_shortcut_id("unknown"), None);
    }
}
