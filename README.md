# MagicScribe

MagicScribe is an ultra-lightweight, native Rust screen annotation tool for **KDE Plasma on native Wayland**. It provides pen, smooth-stroke, line, rectangle, circle and eraser tools, plus undo/redo (50 operations including undoable clear-screen), visibility toggle, XDG GlobalShortcuts Portal integration, and a StatusNotifierItem system tray.

## Supported platform

MagicScribe 2.x has one production platform contract: **KDE Plasma on native Wayland**. It talks directly to the compositor via `smithay-client-toolkit` (`zwlr_layer_shell_v1`, `zxdg_output_manager_v1`, `wp_fractional_scale_manager_v1`, `wp_viewporter`, `wp_cursor_shape_manager_v1`) and renders via CPU SIMD (`tiny-skia`). X11/XWayland is not supported and exits explicitly with code `2`.

## Usage

| Action | Default shortcut | Scope |
|---|---|---|
| Toggle drawing | `F9` | global (XDG portal), toolbar fallback |
| Show/hide annotations | `Ctrl+Shift+F9` | global (XDG portal), toolbar fallback |
| Clear screen | `Shift+F9` | global (XDG portal), toolbar fallback |
| Undo / redo | `F8` / `Shift+F8` | global (XDG portal), toolbar fallback |
| Minimize toolbar | `Ctrl+M` | toolbar focused |
| Quit | `Ctrl+Q` | toolbar focused |

On first start KDE asks to confirm the global shortcuts; if the portal is unavailable or declined, the same shortcuts work while the toolbar has focus. `Ctrl+C` or `SIGTERM` trigger a clean shutdown (closing the portal session, flushing settings atomically, and releasing the single-instance lock).

## Workspace architecture

```text
crates/
├── ms-core/     # Pure domain (zero UI/OS/Wayland/D-Bus): TOOL_SPECS, StrokeManager,
│                # ToolManager, AppController, SettingsData + 1.x color migration,
│                # append-stable Smooth math, 1:1 toolbar/floating layout geometry
├── ms-infra/    # XDG paths, atomic JSON SettingsStore with coalescing writer,
│                # SingleInstanceGuard (flock + PID), rotating log, XDG GlobalShortcuts, ksni tray
├── ms-render/   # tiny-skia stroke engine (BlendMode::Clear eraser), two-tier per-monitor
│                # layer cache, HiDPI double-ring eraser cursor, Dark Neumorphism chrome renderer
└── ms-wayland/  # `magicscribe` binary: SCTK + calloop multi-output layer-shell runtime
```

## Development & checks

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo build --release --locked
cargo run --release -p ms-render --bin bench_renderer
bash -n install.sh
```

## Installation

```bash
bash install.sh
```

Compiles the stripped `--release` binary, installs it to `~/.local/bin/magicscribe`, installs the SVG icon to `~/.local/share/icons/hicolor/scalable/apps/magicscribe.svg`, and writes `~/.local/share/applications/magicscribe.desktop`.

## Compatibility

Existing user configuration and runtime paths are preserved 100%:
- `$XDG_CONFIG_HOME/magicscribe/settings.json` (including automatic 1.x `#aarrggbb` / `rgba(...)` migration)
- `$XDG_RUNTIME_DIR/magicscribe/runtime.lock`
- `$XDG_STATE_HOME/magicscribe/magicscribe.log`

## License

MagicScribe is released under the **MIT License**. See [LICENSE](LICENSE).
