# audioswitch

A tiny (~330 KB), invisible Windows utility that cycles the **default audio
input** (microphone) and **output** (speakers/headphones) devices with two
global hotkeys. No window, no tray icon, <1 MB memory.

## Download & run

Grab `audioswitch.exe` from
[Releases](https://github.com/sreenisatish/audioswitch/releases) and run it.
Fully **portable**: no installer, no runtime dependencies (Windows 10/11
x64), all state lives in `audioswitch.json` next to the exe, and deleting
the exe removes it completely.

## Usage

1. Run `audioswitch.exe`. On first run it creates `audioswitch.json` next to
   the exe, listing every input and output device Windows can see.
2. Edit the JSON (see below), save, and you're done — device and popup
   changes apply on the **next hotkey press**, no restart needed.
3. Press the input hotkey to cycle the default microphone, the output
   hotkey to cycle the default speakers/headphones. Each switch shows a
   small translucent popup (bottom-center, volume-OSD style) that fades out
   after ~1.4 s; it never takes focus and leaves no trace in the system tray.

Only one copy runs at a time — launching another exe **replaces** the
running one, so re-running after hotkey edits applies them immediately.
Stop it via Task Manager or `taskkill /im audioswitch.exe`. To start it at
every login, put a shortcut in `shell:startup` (Win+R).

## Configuration

`audioswitch.json` (created automatically on first run):

```json
{
  "show_osd": true,
  "hotkeys": {
    "input":  { "modifiers": ["ctrl", "alt"], "key": "F12" },
    "output": { "modifiers": ["ctrl", "alt"], "key": "F11" }
  },
  "inputs":  [ { "id": "<device id>", "name": "Microphone", "enabled": true } ],
  "outputs": [ { "id": "<device id>", "name": "Speakers",  "enabled": true } ]
}
```

| Property | Meaning |
|---|---|
| `show_osd` | `true` (default) shows the popup after every switch and at launch; `false` runs fully silently. Changes apply immediately. |
| `hotkeys.input` / `hotkeys.output` | Hotkey per direction. Modifiers: `ctrl`, `alt`, `shift`, `win`. Keys: `F1`–`F24`, a single letter, a single digit, or `space`. **Changing hotkeys requires a restart** — just re-run the exe. |
| `inputs` / `outputs` | Device lists. `enabled: true` includes a device in its cycle. Inactive/disconnected devices are listed but never join the cycle; new devices are added automatically on launch *and* on the next switch of that direction (so a reconnecting headset rejoins without a restart), and stale duplicates are pruned. Older capture-only configs (`"hotkey"` + `"devices"`) migrate automatically. |

Don't hand-edit `id` values — they identify endpoints to Windows and change
when hardware reconnects; the app maintains them itself.

## Command-line helpers

```
audioswitch.exe --list           configured devices, active state, current default
audioswitch.exe --switch-input   perform one input switch and print the result
audioswitch.exe --switch-output  perform one output switch and print the result
audioswitch.exe --devices        raw endpoint inventory (both directions) with states
```

## Building

Requires Rust (MSVC toolchain):

    cargo build --release   # -> target\release\audioswitch.exe
    cargo test              # unit tests: hotkey parsing, config, device sync

Pushing a `v*` tag triggers GitHub Actions, which builds the exe and
attaches it to a GitHub Release.

## Technical notes

- Switching uses the private `IPolicyConfig` COM interface — the only way to
  set the default audio device programmatically. On current Windows 11
  builds `SetDefaultEndpoint` sits at vtable slot 13.
- Hotkeys come from one message-only window with two `RegisterHotKey`
  registrations — no visible UI. Rapid presses are coalesced to one switch.
- `panic = "abort"`, `lto`, `opt-level = "z"` and a statically linked CRT
  keep the binary small and dependency-free; the working set is trimmed
  back to the OS after startup.
- The private API could change in a future Windows update; a failed switch
  just reports an error, and manual selection in Windows sound settings
  always remains possible.

## License

[MIT](LICENSE) — free for any use.