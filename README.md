# Findit

![Findit for Omarchy Linux](share/screenshot.png)

Findit is a local-first file search window for [Omarchy](https://github.com/omacom/omarchy) (Arch Linux and Hyprland). The index stays on this computer. Findit is [MIT](LICENSE) licensed.

## Install

From the AUR, install one of:

- `findit-bin` — prebuilt `x86_64` and `aarch64` release
- `findit` — built from the latest release source tag

`findit-bin` provides `findit` and conflicts with the source package. On Omarchy, `omarchy update` upgrades AUR packages, including Findit once it is installed.

```bash
yay -S findit-bin
# or, to compile from source:
yay -S findit
```

## Run

`findit` opens the search window. `findit --toggle` shows or hides it (the desktop entry and the Hyprland binding use this). `findit --background` starts the index and overlay without showing the window.

The systemd user service is `findit.service` (`ExecStart=/usr/bin/findit --background`):

```bash
systemctl --user enable --now findit.service
```

## Hyprland

Add the binding from [`share/hyprland-example.lua`](share/hyprland-example.lua) to `~/.config/hypr/bindings.lua`:

```lua
-- Conflict-free shortcut on stock Omarchy:
o.bind("SUPER + SLASH", "Findit", "findit --toggle")

-- Or replace Omarchy's default ALT + SPACE dictation toggle:
-- o.rebind("ALT + SPACE", "Findit", "findit --toggle")
```

A window rule is optional.

## Command line

`findit search`, `pick`, `status`, `snippets`, `link`, `origin`, and `--index` exec the bundled helper at `/usr/lib/findit/findit-cli`. Anything else launches the window.

```bash
findit search notes
findit pick report
findit status
findit snippets ./notes.txt notes
findit link search budget
findit link open ./notes.txt
findit link reveal ./notes.txt
findit origin ./download.pdf
findit --index
```

## Shortcuts

| Keys | Action |
| --- | --- |
| Down, Ctrl+N | Next result |
| Up, Ctrl+P | Previous result |
| Enter | Open |
| Ctrl+Enter | Open in the editor |
| Ctrl+Shift+Enter | Reveal in the file manager |
| Ctrl+E | Edit the preview |
| Ctrl+S | Save the preview |
| Ctrl+I | Why this result ranked here |
| F1 | Help |
| Escape | Close a dialog, ask about unsaved edits, clear the query, hide a resident window, or quit |
| Ctrl+Q | Quit (asks first when the preview has unsaved edits) |

## Data

The index lives in `$XDG_DATA_HOME/findit`, or `~/.local/share/findit` when that variable is unset. Settings live in `$XDG_CONFIG_HOME/findit/settings.json` (usually `~/.config/findit/settings.json`).

## Screenshot

![Findit search window](share/screenshot.png)
