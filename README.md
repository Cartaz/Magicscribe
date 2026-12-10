# MagicScribe

MagicScribe is a lightweight, native Rust screen annotation tool for **KDE Plasma on native Wayland**. It provides pen, smooth-stroke, line, rectangle, circle and eraser tools, undo/redo (50 operations, clear-screen included), show/hide, global shortcuts through the XDG portal and a system tray icon.

## Supported platform

MagicScribe 1.x has one production platform contract: **KDE Plasma on native Wayland**. It talks directly to the compositor via `smithay-client-toolkit` (`zwlr_layer_shell_v1`, `zxdg_output_manager_v1`, `wp_fractional_scale_manager_v1`, `wp_viewporter`, `wp_cursor_shape_manager_v1`) and draws strokes with Vulkan (`wgpu`), falling back to the CPU (`tiny-skia`) on any monitor where Vulkan is unavailable or fails. X11/XWayland is not supported and exits explicitly with code `2`.

## Usage

| Action | Default shortcut | Scope |
|---|---|---|
| Toggle drawing | `F9` | global (XDG portal), toolbar fallback |
| Show/hide annotations | `Ctrl+Shift+F9` | global (XDG portal), toolbar fallback |
| Clear screen | `Shift+F9` | global (XDG portal), toolbar fallback |
| Undo / redo | `F8` / `Shift+F8` | global (XDG portal), toolbar fallback |
| Minimize toolbar | `Ctrl+M` | toolbar focused |
| Quit | `Ctrl+Q` | toolbar focused |

On first start KDE asks to confirm the global shortcuts; if the portal is unavailable or declined, the same shortcuts work while the toolbar has focus. `Ctrl+C` or `SIGTERM` trigger a clean shutdown (closing the portal session, flushing settings atomically, and releasing the single-instance lock). The exit code is `1` if the compositor goes away.

Good to know:

- Annotations cover everything, fullscreen windows included, and the toolbar stays above them.
- Annotations live in memory only: they are lost when MagicScribe exits.
- Hovering a toolbar button shows its name and shortcut.
- Click the logo to shrink the toolbar to a floating icon (drag either one to move it); click the icon to get the toolbar back.
- Starting MagicScribe again while it is running brings the toolbar back.
- If the monitor showing the toolbar is disconnected, the toolbar moves to another one.
- Only mouse-like pointers draw; touch and pressure are not supported.
- The toolbar is operated with the pointer: apart from the shortcuts, its buttons cannot be reached from the keyboard or by screen readers.

## Workspace architecture

```text
crates/
├── ms-core/     # Pure domain: tools, strokes, undo history, settings schema, toolbar layout,
│                # tooltip texts, point simplification and smoothing
├── ms-infra/    # XDG paths, settings file, single instance, logging, global shortcuts, tray
├── ms-render/   # Vulkan (wgpu) and tiny-skia stroke engines, per-monitor canvas caches with
│                # partial repaints, eraser cursor, toolbar/palette/tooltip renderer
└── ms-wayland/  # `magicscribe` binary: layer-shell surfaces, frame pacing, input handling
```

The shared crates `suite-platform` and `suite-dbus` come from [rust-suite-common](https://github.com/Cartaz/rust-suite-common), pinned by revision in `Cargo.toml`. To work on a local checkout, override them without committing the change:

```toml
[patch."https://github.com/Cartaz/rust-suite-common"]
suite-platform = { path = "../rust-suite-common/crates/suite-platform" }
suite-dbus = { path = "../rust-suite-common/crates/suite-dbus" }
```

## Development & checks

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked
cargo run --release -p ms-render --bin bench_renderer
shellcheck install.sh scripts/*.sh
scripts/smoke_kwin.sh   # end-to-end test in a virtual KWin, isolated from your session
```

## Installation

```bash
bash install.sh
```

Compiles the stripped `--release` binary, installs it to `~/.local/bin/magicscribe`, installs the SVG icon to `~/.local/share/icons/hicolor/scalable/apps/magicscribe.svg`, and writes `~/.local/share/applications/magicscribe.desktop`.

## Compatibility

Files used (the same as MagicScribe 1.x):
- `$XDG_CONFIG_HOME/magicscribe/settings.json` (1.x `#aarrggbb` / `rgba(...)` colors are migrated; an invalid file is kept as `settings.json.bak`)
- `$XDG_RUNTIME_DIR/magicscribe/runtime.lock`
- `$XDG_STATE_HOME/magicscribe/magicscribe.log`

## License

MagicScribe is released under the **MIT License**. See [LICENSE](LICENSE).
