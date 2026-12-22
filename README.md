# audioswitch

A tiny (~200 KB), invisible Windows utility that cycles the **default audio
input** (microphone) and **output** (speakers/headphones) devices with two
global hotkeys. No window, no tray icon, ~1.5 MB private memory.

## Download & run

Grab `audioswitch.exe` from
[Releases](https://github.com/sreenisatish/audioswitch/releases) and run it — that's
it. It is fully **portable**:

- no installer, no runtime dependencies, works on Windows 10/11 (x64)
- all state lives in `audioswitch.json` **next to the exe** — put the folder
  anywhere (Desktop, USB stick, a `Tools` folder) and it just works
- nothing to uninstall: delete the exe (and its json) to remove it completely

## Usage

1. Run `audioswitch.exe`. On first run it creates `audioswitch.json` next to
   the exe, listing every input and output device it found.
2. Edit `audioswitch.json`:
   - `"enabled": true/false` — include a device in its cycle or not
   - `"hotkeys"` — one entry per direction, e.g.
     `{"input": {"modifiers": ["ctrl","alt"], "key": "F12"},
       "output": {"modifiers": ["ctrl","alt"], "key": "F11"}}`
     (modifiers: `ctrl`, `alt`, `shift`, `win`; keys: `F1`–`F24`, any single
     letter, any single digit, or `space`)
3. Press the input hotkey to cycle the default microphone, the output hotkey
   to cycle the default speakers/headphones. The config is re-read on every
   press — **no restart needed** after edits.

Every successful switch shows a small translucent on-screen popup (volume-OSD
style, bottom-center: direction on top, new device name below) that holds for
~1.4 s and fades out. It never takes focus, is click-through, and leaves no
tray icon or notification-center entry.

The inventory lists **every** device Windows can see in each direction —
active, disabled, and currently disconnected (Bluetooth headsets, unplugged
jacks…) — matching what the Windows sound settings can list. Devices that are
not active right now simply never join the cycle; plug one in or enable it and
it starts cycling automatically (new devices are appended on launch,
registered as enabled).

Historical duplicates are pruned automatically: after a reconnect Windows keeps
a stale endpoint record for the same hardware (same name, new id). Any entry
that is not active right now while an active endpoint with the same name exists
is dropped on load — and re-added automatically if that hardware ever reappears.

Configs written by older capture-only versions (`"hotkey"` + `"devices"`) are
migrated automatically on first run: the old list becomes `"inputs"`, your old
hotkey stays on the input side, and the output side gets fresh defaults.

Only one copy runs at a time — but launching a second one **replaces** the
first: it terminates the running instance and takes over, so re-running the
exe after editing the config is all it takes to apply hotkey changes.

## Stopping it

There is no UI, so stop it via Task Manager (`audioswitch.exe`) or:

    taskkill /im audioswitch.exe

To run it at every login, put a shortcut to it in
`shell:startup` (Win+R → `shell:startup`).

## Debugging helpers

    audioswitch.exe --list           show configured devices, which are active, and the current default
    audioswitch.exe --switch-input   perform one input switch and print the result
    audioswitch.exe --switch-output  perform one output switch and print the result
    audioswitch.exe --devices        raw list of every endpoint (both directions) and its state
                                     (active / disabled / not present / unplugged)

## Building

Requires Rust (MSVC toolchain, e.g. Visual Studio Build Tools):

    cargo build --release

Output: `target\release\audioswitch.exe`.

### Tests

    cargo test

The unit tests cover hotkey parsing, config parsing/migration (including the
legacy capture-only format) and the device merge/prune logic. Device
enumeration and the COM-based switching are exercised via the `--list`,
`--switch-input` and `--switch-output` helpers on a real machine instead.

### Releases

Pushing a tag (`git tag v1.0.0 && git push --tags`) triggers a GitHub Actions
workflow that builds the release exe and attaches it to the GitHub Release.

## Technical notes

- Switching uses the private `IPolicyConfig` COM interface
  (`CLSID_CPolicyConfigClient`), the only way to set the default device
  (input or output) programmatically. On current Windows 11 builds its vtable
  has two extra methods (`GetDeviceFormat`, `ResetDeviceFormat`) compared to
  the old leaked header, putting `SetDefaultEndpoint` at slot 13.
- The two hotkeys come from one message-only window with two `RegisterHotKey`
  registrations — no visible UI.
- `panic = "abort"`, `lto`, `opt-level = "z"` keep the binary tiny.

## License

[MIT](LICENSE) — free for any use. Note the switch mechanism relies on the
private `IPolicyConfig` interface, which Microsoft could change in a future
Windows update; the app degrades gracefully (a failed switch just reports an
error) and switching back to manual selection via the Windows sound settings
always remains possible.