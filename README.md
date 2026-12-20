# cosmic-win-tab

A fast, zero-bloat **Windows-11-style live window thumbnail `Alt+Tab` switcher** for the **Pop!_OS COSMIC Wayland** desktop, written in pure Rust.

COSMIC's stock `Alt+Tab` shows a text-only vertical list of windows. `cosmic-win-tab` replaces it with a hardware-crisp dark acrylic `wlr-layer-shell` overlay featuring live per-window thumbnails captured directly from the COSMIC compositor, freedesktop app icons, MRU focus ordering, keyboard navigation (`Alt+Tab`, `Alt+Shift+Tab`, arrow keys, `Enter`, `Esc`), click-to-activate / hover selection, and **in-switcher window closing** (click the per-card `×` button, middle-click any card, or press `W` / `Q` / `Delete` / `Backspace` / `F4` while holding `Alt` to close clutter windows without leaving the `Alt+Tab` screen).

## Architecture

- **Pure Wayland client (`wayland-client` + `cosmic-protocols`):**
  - Enumerates and activates windows via `zcosmic_toplevel_info_v1` / `ext_foreign_toplevel_list_v1` and `zcosmic_toplevel_manager_v1`.
  - Captures live window thumbnails via `ext_image_copy_capture_manager_v1` + `zcosmic_toplevel_image_capture_source_manager_v1` into reusable `wl_shm` buffers (`0` external screenshot subprocesses, `0` GPU VRAM overhead).
  - Renders the card grid onto an `Overlay`-layer `zwlr_layer_shell_v1` surface with exclusive keyboard interactivity while open, plus an automatic 850 ms fast-tap fallback when `Alt` is released before keyboard focus enters the surface.
- **IPC Daemon + Instant CLI Trigger:**
  - `cosmic-win-tab daemon` runs in the background (auto-discovering active `$XDG_RUNTIME_DIR/wayland-*` sockets across session restarts and exiting cleanly on `POLLHUP` so `systemd --user` seamlessly re-attaches).
  - `cosmic-win-tab next` / `cosmic-win-tab prev` sends a single byte over `$XDG_RUNTIME_DIR/cosmic-win-tab.sock` (`<0.2 ms` trigger latency).

## Build & Install

```bash
cargo build --release
install -Dm755 target/release/cosmic-win-tab ~/.local/bin/cosmic-win-tab
```

### 1. Enable the `systemd --user` Daemon

Create `~/.config/systemd/user/cosmic-win-tab.service`:

```ini
[Unit]
Description=Windows-11-style Live Thumbnail Alt+Tab Switcher for COSMIC Wayland
After=graphical-session.target

[Service]
Type=simple
ExecStart=%h/.local/bin/cosmic-win-tab daemon
Restart=always
RestartSec=1

[Install]
WantedBy=default.target
```

Enable and start it:

```bash
systemctl --user daemon-reload
systemctl --user enable --now cosmic-win-tab.service
```

### 2. Bind `Alt+Tab` & `Alt+Shift+Tab` in COSMIC Shortcuts

In **COSMIC Settings -> Keyboard -> Custom Shortcuts** (or `~/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/`), bind:
- `Alt+Tab` -> `~/.local/bin/cosmic-win-tab next`
- `Alt+Shift+Tab` -> `~/.local/bin/cosmic-win-tab prev`

You can also test the overlay without releasing keyboard focus via:

```bash
cosmic-win-tab preview
```

## License

MIT + NO CLAUDE License (`MITNC-1.0` / `LicenseRef-MITNC-1.0`) — see [`LICENSE`](./LICENSE).