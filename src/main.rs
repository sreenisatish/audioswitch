// audioswitch — a tiny, invisible Windows utility.
//
// Two global hotkeys cycle the DEFAULT AUDIO device of each direction:
//   - input  (capture / microphone) devices
//   - output (render / speakers) devices
// through the devices you enabled in audioswitch.json (next to the .exe).
//
// The JSON config is auto-created on first run with all detected devices
// (any state: active, disabled, disconnected); edit "enabled" to
// include/exclude a device, and change the two hotkeys to your liking.
// Config edits take effect on the next hotkey press — no restart needed.
// Old capture-only configs are migrated automatically.
//
// CLI (for debugging/testing):
//   audioswitch.exe --list           print configured + active devices, exit
//   audioswitch.exe --switch-input   perform one input switch, print, exit
//   audioswitch.exe --switch-output  perform one output switch, print, exit
//   audioswitch.exe --devices        raw endpoint inventory with states, exit

#![windows_subsystem = "windows"]

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use windows::core::{w, GUID, Interface};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::*;

// ---------------------------------------------------------------- config

#[derive(Serialize, Deserialize, Clone)]
struct DeviceEntry {
    id: String,
    name: String,
    enabled: bool,
}

#[derive(Serialize, Deserialize, Clone)]
struct HotkeyCfg {
    /// Any of: "ctrl", "alt", "shift", "win"
    modifiers: Vec<String>,
    /// "F1".."F24", a single letter, a single digit, or "space"
    key: String,
}

impl Default for HotkeyCfg {
    fn default() -> Self {
        HotkeyCfg {
            modifiers: vec!["ctrl".into(), "alt".into()],
            key: "F12".into(),
        }
    }
}

/// Default output hotkey: same modifiers, next function key.
fn default_output_hotkey() -> HotkeyCfg {
    HotkeyCfg {
        modifiers: vec!["ctrl".into(), "alt".into()],
        key: "F11".into(),
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct HotkeyPair {
    input: HotkeyCfg,
    output: HotkeyCfg,
}

#[derive(Serialize, Clone)]
struct Config {
    hotkeys: HotkeyPair,
    /// Show the on-screen popup after each switch and at launch (default true).
    show_osd: bool,
    inputs: Vec<DeviceEntry>,
    outputs: Vec<DeviceEntry>,
}

/// Wire format: the current layout, plus the old capture-only one
/// ("hotkey" + "devices") so existing configs migrate on first run.
#[derive(Deserialize)]
struct ConfigWire {
    #[serde(default)]
    hotkeys: Option<HotkeyPair>,
    #[serde(default)]
    show_osd: Option<bool>,
    #[serde(default)]
    inputs: Option<Vec<DeviceEntry>>,
    #[serde(default)]
    outputs: Option<Vec<DeviceEntry>>,
    #[serde(default)]
    hotkey: Option<HotkeyCfg>,
    #[serde(default)]
    devices: Option<Vec<DeviceEntry>>,
}

impl ConfigWire {
    fn into_config(self) -> Config {
        Config {
            hotkeys: self.hotkeys.unwrap_or(HotkeyPair {
                input: self.hotkey.unwrap_or_default(),
                output: default_output_hotkey(),
            }),
            show_osd: self.show_osd.unwrap_or(true),
            inputs: self.inputs.unwrap_or_else(|| self.devices.unwrap_or_default()),
            outputs: self.outputs.unwrap_or_default(),
        }
    }
}

/// Which audio direction a switch/hotkey targets.
#[derive(Clone, Copy, PartialEq)]
enum Flow {
    Input,
    Output,
}

impl Flow {
    fn label(self) -> &'static str {
        match self {
            Flow::Input => "input",
            Flow::Output => "output",
        }
    }
    fn data_flow(self) -> EDataFlow {
        match self {
            Flow::Input => eCapture,
            Flow::Output => eRender,
        }
    }
}

/// Last successfully-loaded config, so a bad edit can't kill the app.
static CONFIG_CACHE: Mutex<Option<Config>> = Mutex::new(None);

fn config_path() -> PathBuf {
    std::env::current_exe()
        .map(|p| p.parent().unwrap_or(std::path::Path::new(".")).join("audioswitch.json"))
        .unwrap_or_else(|_| PathBuf::from("audioswitch.json"))
}

fn write_config(cfg: &Config) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(cfg).map_err(|e| std::io::Error::other(e))?;
    let path = config_path();
    // Write to a uniquely-named temp file, then atomically rename over the
    // real config. Replace mode TerminateProcess-es other instances, and a
    // kill mid-`fs::write` would otherwise leave a truncated, unparseable
    // config behind. On Windows fs::rename is MoveFileExW with
    // MOVEFILE_REPLACE_EXISTING, so the swap is atomic and same-volume.
    let tmp = {
        let mut s = path.as_os_str().to_os_string();
        s.push(format!(".{}.tmp", std::process::id()));
        PathBuf::from(s)
    };
    match std::fs::write(&tmp, &json).and_then(|_| std::fs::rename(&tmp, &path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Terminate every other audioswitch.exe process so a fresh launch can
/// take over cleanly (replaces the old "already running" refusal).
unsafe fn kill_other_instances() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    use windows::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, TerminateProcess, PROCESS_TERMINATE,
    };

    let me = GetCurrentProcessId();
    let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
        return;
    };
    let mut entry: PROCESSENTRY32W = std::mem::zeroed();
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    if Process32FirstW(snap, &mut entry).is_ok() {
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.eq_ignore_ascii_case("audioswitch.exe") && entry.th32ProcessID != me {
                if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, entry.th32ProcessID) {
                    let _ = TerminateProcess(h, 0);
                    let _ = CloseHandle(h);
                }
            }
            if Process32NextW(snap, &mut entry).is_err() {
                break;
            }
        }
    }
    let _ = CloseHandle(snap);
}

/// Load config; if the file is missing, enumerate devices and create it.
fn load_or_create_config() -> Result<Config, String> {
    let path = config_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        // Tolerate a UTF-8 BOM (Notepad and PowerShell love to add one).
        let text = text.trim_start_matches('\u{FEFF}');
        if let Ok(wire) = serde_json::from_str::<ConfigWire>(text) {
            let mut cfg = wire.into_config();
            // Merge in any devices that appeared since last run, and prune
            // stale historical endpoint copies.
            let mut changed = false;
            for (flow, list) in [(Flow::Input, &mut cfg.inputs), (Flow::Output, &mut cfg.outputs)]
            {
                // Inventory every device (active, disabled, disconnected),
                // not just the ones usable right now.
                let devs = unsafe { enumerate_devices(flow.data_flow(), all_device_states(), true) };
                if sync_device_list(list, &devs) {
                    changed = true;
                }
            }
            if changed {
                let _ = write_config(&cfg);
            }
            return Ok(cfg);
        }
        return Err(format!(
            "could not parse {}: not valid config JSON",
            path.display()
        ));
    }
    // First run: create config from all devices in any state, both flows.
    let cfg = Config {
        hotkeys: HotkeyPair {
            input: HotkeyCfg::default(),
            output: default_output_hotkey(),
        },
        show_osd: true,
        inputs: unsafe { enumerate_devices(eCapture, all_device_states(), true) }
            .into_iter()
            .map(|d| DeviceEntry {
                id: d.id,
                name: d.name,
                enabled: true,
            })
            .collect(),
        outputs: unsafe { enumerate_devices(eRender, all_device_states(), true) }
            .into_iter()
            .map(|d| DeviceEntry {
                id: d.id,
                name: d.name,
                enabled: true,
            })
            .collect(),
    };
    write_config(&cfg).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    Ok(cfg)
}

/// Read config fresh from disk; fall back to the cached copy on any error.
fn load_config_fresh() -> Result<Config, String> {
    match std::fs::read_to_string(config_path()) {
        Ok(text) => {
            let parsed = serde_json::from_str::<ConfigWire>(text.trim_start_matches('\u{FEFF}'))
                .map(ConfigWire::into_config);
            match parsed {
                Ok(cfg) => {
                    if let Ok(mut cache) = CONFIG_CACHE.lock() {
                        *cache = Some(cfg.clone());
                    }
                    Ok(cfg)
                }
                Err(e) => {
                    if let Ok(cache) = CONFIG_CACHE.lock() {
                        if let Some(c) = cache.clone() {
                            return Ok(c);
                        }
                    }
                    Err(format!("bad config JSON: {e}"))
                }
            }
        }
        Err(_) => {
            if let Ok(cache) = CONFIG_CACHE.lock() {
                if let Some(c) = cache.clone() {
                    return Ok(c);
                }
            }
            load_or_create_config()
        }
    }
}

// ------------------------------------------------------- device (un)safe helpers

struct ActiveDev {
    id: String,
    name: String,
    /// 1 = active, 2 = disabled, 4 = not present, 8 = unplugged
    state: u32,
}

fn state_name(state: u32) -> &'static str {
    match state {
        1 => "active",
        2 => "disabled",
        4 => "not present",
        8 => "unplugged",
        _ => "other",
    }
}

/// Reconcile a configured device list against a fresh endpoint inventory:
///  - append devices that appeared since last run (enabled by default)
///  - prune historical copies: after a reconnect Windows keeps a stale
///    endpoint record for the same physical device (same friendly name,
///    new id). Those never join the cycle and only add noise, so drop any
///    entry that is not active right now while an active endpoint with the
///    same name exists. If the hardware reappears the merge above puts it
///    back automatically.
/// Returns whether `list` changed.
fn sync_device_list(list: &mut Vec<DeviceEntry>, devs: &[ActiveDev]) -> bool {
    let active_names: HashSet<String> = devs
        .iter()
        .filter(|d| d.state == DEVICE_STATE_ACTIVE.0)
        .map(|d| d.name.clone())
        .collect();
    let state_by_id: HashMap<String, u32> = devs
        .iter()
        .map(|d| (d.id.clone(), d.state))
        .collect();
    let mut changed = false;
    let known: HashSet<String> = list.iter().map(|d| d.id.clone()).collect();
    for dev in devs {
        if !known.contains(&dev.id) {
            list.push(DeviceEntry {
                id: dev.id.clone(),
                name: dev.name.clone(),
                enabled: true,
            });
            changed = true;
        }
    }
    let before = list.len();
    list.retain(|d| {
        let stale = state_by_id
            .get(&d.id)
            .map(|s| *s != DEVICE_STATE_ACTIVE.0)
            .unwrap_or(false);
        !(stale && active_names.contains(&d.name))
    });
    if list.len() != before {
        changed = true;
    }
    changed
}

/// Every capture device in any state (matches what Windows' sound UI can list).
fn all_device_states() -> DEVICE_STATE {
    DEVICE_STATE(
        DEVICE_STATE_ACTIVE.0
            | DEVICE_STATE_DISABLED.0
            | DEVICE_STATE_NOTPRESENT.0
            | DEVICE_STATE_UNPLUGGED.0,
    )
}

unsafe fn new_device_enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    CoCreateInstance::<Option<&windows::core::IUnknown>, IMMDeviceEnumerator>(
        &MMDeviceEnumerator,
        None,
        CLSCTX_ALL,
    )
}

unsafe fn wstr_to_string(p: *mut u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

/// Enumerate devices of the given data flow in the given states.
unsafe fn enumerate_devices(
    data_flow: EDataFlow,
    states: DEVICE_STATE,
    with_names: bool,
) -> Vec<ActiveDev> {
    let mut out = Vec::new();
    let Ok(enumr) = new_device_enumerator() else {
        return out;
    };
    let Ok(collection) = enumr.EnumAudioEndpoints(data_flow, states) else {
        return out;
    };
    let Ok(count) = collection.GetCount() else {
        return out;
    };
    for i in 0..count {
        let Ok(dev) = collection.Item(i) else { continue };
        let Ok(id) = dev.GetId() else { continue };
        let id = wstr_to_string(id.0);
        let name = if with_names {
            friendly_name(&dev).unwrap_or_else(|| id.clone())
        } else {
            id.clone()
        };
        let state = dev.GetState().map(|s| s.0).unwrap_or(0);
        out.push(ActiveDev { id, name, state });
    }
    out
}

/// Human-friendly device name from the device property store.
unsafe fn friendly_name(dev: &IMMDevice) -> Option<String> {
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
    use windows::Win32::System::Variant::VT_LPWSTR;

    let ps = dev.OpenPropertyStore(windows::Win32::System::Com::STGM_READ).ok()?;
    // PKEY_Device_FriendlyName
    let key = windows::Win32::Foundation::PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    let mut pv: PROPVARIANT = ps.GetValue(&key).ok()?;
    let name = if pv.Anonymous.Anonymous.vt == VT_LPWSTR {
        let p = pv.Anonymous.Anonymous.Anonymous.pwszVal;
        if p.0.is_null() {
            None
        } else {
            Some(wstr_to_string(p.0))
        }
    } else {
        None
    };
    // GetValue allocates the variant's contents; release them before
    // returning or every enumerated device leaks its name string.
    let _ = PropVariantClear(&mut pv);
    name
}

/// Id of the current default device for the given flow, if any.
unsafe fn current_default_id(flow: Flow) -> Option<String> {
    let enumr = new_device_enumerator().ok()?;
    let dev = enumr
        .GetDefaultAudioEndpoint(flow.data_flow(), eMultimedia)
        .ok()?;
    let id = dev.GetId().ok()?;
    Some(wstr_to_string(id.0))
}

// ------------------------------------------------------------- policy config
// Windows has no public "set default device" API, so we use the
// well-known private IPolicyConfig COM interface (stable since Vista,
// still present on Windows 11) via its raw vtable.

// NOTE: on current Windows 11 builds the IPolicyConfig vtable contains two
// extra methods (GetDeviceFormat, ResetDeviceFormat) compared to the old
// leaked header, which shifts SetDefaultEndpoint to slot 13 (verified against
// current reverse-engineered vtable maps).
#[repr(C)]
#[allow(non_snake_case, dead_code)]
struct PolicyConfigVtbl {
    QueryInterface: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut *mut core::ffi::c_void,
    ) -> i32,
    AddRef: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    Release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    GetMixFormat: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const u16,
        *mut *mut core::ffi::c_void,
    ) -> i32,
    GetDeviceFormat: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const u16,
        u32,
        *mut *mut core::ffi::c_void,
    ) -> i32,
    ResetDeviceFormat: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32,
    SetDeviceFormat: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const u16,
        *const core::ffi::c_void,
        *const core::ffi::c_void,
    ) -> i32,
    GetProcessingPeriod: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const u16,
        u32,
        *mut i64,
        *mut i64,
    ) -> i32,
    SetProcessingPeriod: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const u16,
        i64,
    ) -> i32,
    GetShareMode: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16, *mut u32) -> i32,
    SetShareMode: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16, u32) -> i32,
    GetPropertyValue: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const u16,
        *const core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> i32,
    SetPropertyValue: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const u16,
        *const core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> i32,
    SetDefaultEndpoint: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16, u32) -> i32,
    SetEndpointVisibility: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32,
}

const IID_IPOLICYCONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
/// CLSID of the CPolicyConfigClient COM object (private but stable API).
const CLSID_CPOLICYCONFIGCLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

unsafe fn set_default_endpoint(device_id: &str) -> Result<(), String> {
    // Create the policy-config client object directly and QI to IPolicyConfig.
    let client: windows::core::IUnknown = CoCreateInstance::<
        Option<&windows::core::IUnknown>,
        windows::core::IUnknown,
    >(&CLSID_CPOLICYCONFIGCLIENT, None, CLSCTX_ALL)
    .map_err(|e| format!("policy config client: {e}"))?;
    let raw = Interface::as_raw(&client);
    let mut policy: *mut core::ffi::c_void = std::ptr::null_mut();
    let vt = *(raw as *mut *mut core::ffi::c_void) as *const PolicyConfigVtbl;
    let hr = ((*vt).QueryInterface)(raw, &IID_IPOLICYCONFIG, &mut policy);
    if hr != 0 || policy.is_null() {
        return Err(format!("IPolicyConfig unavailable (hr={hr:#x})"));
    }
    // `policy` is a COM object pointer; its vtable pointer lives at offset 0.
    let vt = *(policy as *mut *mut core::ffi::c_void) as *const PolicyConfigVtbl;
    let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
    // Set the default for all three roles (console/multimedia/communications);
    // the device id determines whether this affects capture or render.
    let mut last_hr = 0;
    for role in [0u32, 1, 2] {
        last_hr = ((*vt).SetDefaultEndpoint)(policy, wide.as_ptr(), role);
        if last_hr != 0 {
            break;
        }
    }
    ((*vt).Release)(policy);
    // `client` (the outer IUnknown) releases itself when it goes out of scope.
    if last_hr != 0 {
        Err(format!("SetDefaultEndpoint failed (hr={last_hr:#x})"))
    } else {
        Ok(())
    }
}

// ------------------------------------------------------------------ switching

// ---------------------------------------------------------------- osd

/// Translucent, topmost, click-through popup shown on every successful
/// switch (volume-OSD style), so the change is always visible.
use std::sync::atomic::{AtomicBool, Ordering};

static OSD_DONE: AtomicBool = AtomicBool::new(true);
static OSD_WIN: std::sync::Mutex<Option<usize>> = std::sync::Mutex::new(None);

struct OsdState {
    line1: Vec<u16>,
    line2: Vec<u16>,
    width: i32,
    height: i32,
    alpha: u8,
}

const OSD_HOLD_MS: u32 = 1400;
const OSD_FADE_MS: u32 = 30;
const OSD_FADE_STEP: u8 = 24;
const OSD_START_ALPHA: u8 = 225;

unsafe extern "system" fn osd_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let Some(state) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OsdState).as_mut()
            else {
                EndPaint(hwnd, &ps);
                return LRESULT(0);
            };
            let bg = CreateSolidBrush(COLORREF(0x0018_1818));
            FillRect(
                hdc,
                &RECT {
                    left: 0,
                    top: 0,
                    right: state.width,
                    bottom: state.height,
                },
                bg,
            );
            let f1 = CreateFontW(
                -22, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_TT_PRECIS, CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY, 0, w!("Segoe UI"),
            );
            let f2 = CreateFontW(
                -28, 0, 0, 0, 600, 0, 0, 0, DEFAULT_CHARSET, OUT_TT_PRECIS, CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY, 0, w!("Segoe UI"),
            );
            SetBkMode(hdc, TRANSPARENT);
            let mut t1 = state.line1.clone();
            let mut r1 = RECT {
                left: 8,
                top: 6,
                right: state.width - 8,
                bottom: 40,
            };
            let mut t2 = state.line2.clone();
            let mut r2 = RECT {
                left: 8,
                top: 40,
                right: state.width - 8,
                bottom: state.height - 8,
            };
            let old = SelectObject(hdc, HGDIOBJ(f1.0));
            SetTextColor(hdc, COLORREF(0x00A8_A8A8));
            DrawTextW(
                hdc,
                &mut t1,
                &mut r1,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER,
            );
            SelectObject(hdc, old);
            DeleteObject(HGDIOBJ(f1.0));
            let old = SelectObject(hdc, HGDIOBJ(f2.0));
            SetTextColor(hdc, COLORREF(0x00FF_FFFF));
            DrawTextW(
                hdc,
                &mut t2,
                &mut r2,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
            SelectObject(hdc, old);
            DeleteObject(HGDIOBJ(f2.0));
            DeleteObject(HGDIOBJ(bg.0));
            EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_TIMER => {
            let Some(state) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OsdState).as_mut()
            else {
                return LRESULT(0);
            };
            if wp.0 == 1 {
                // Hold expired: start fading out.
                let _ = KillTimer(Some(hwnd), 1);
                SetTimer(Some(hwnd), 2, OSD_FADE_MS, None);
            } else {
                state.alpha = state.alpha.saturating_sub(OSD_FADE_STEP);
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), state.alpha, LWA_ALPHA);
                if state.alpha == 0 {
                    let _ = KillTimer(Some(hwnd), 2);
                    let _ = DestroyWindow(hwnd);
                } else {
                    InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Ok(mut cur) = OSD_WIN.lock() {
                if *cur == Some(hwnd.0 as usize) {
                    *cur = None;
                }
            }
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if ptr != 0 {
                drop(Box::from_raw(ptr as *mut OsdState));
            }
            // Lets a CLI run finish once the popup is gone.
            OSD_DONE.store(true, Ordering::Relaxed);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Show (or re-show) the OSD popup with the given caption and device name.
/// Best-effort: on any failure the switch still happened silently.
unsafe fn show_osd(line1: &str, line2: &str) {
    // One popup at a time: destroy any previous one first. NOTE: the lock
    // must be released before DestroyWindow — that call synchronously
    // delivers WM_DESTROY to the old window, whose proc locks OSD_WIN
    // again; holding the guard here would deadlock the thread on itself
    // (std mutexes are not reentrant).
    let old = OSD_WIN.lock().ok().and_then(|mut cur| cur.take());
    if let Some(old) = old {
        let _ = DestroyWindow(HWND(old as *mut core::ffi::c_void));
    }
    static CLASS: std::sync::Once = std::sync::Once::new();
    CLASS.call_once(|| {
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(osd_wnd_proc);
        wc.lpszClassName = w!("AudSwitchOsdWindow");
        RegisterClassW(&wc);
    });

    let mut l1: Vec<u16> = line1.encode_utf16().collect();
    l1.push(0);
    let mut l2: Vec<u16> = line2.encode_utf16().collect();
    l2.push(0);
    // Measure the longer line so the popup hugs its text.
    let hdc = CreateCompatibleDC(None);
    let probe = CreateFontW(
        -28, 0, 0, 0, 600, 0, 0, 0, DEFAULT_CHARSET, OUT_TT_PRECIS, CLIP_DEFAULT_PRECIS,
        ANTIALIASED_QUALITY, 0, w!("Segoe UI"),
    );
    let old = SelectObject(hdc, HGDIOBJ(probe.0));
    let mut sz1 = SIZE { cx: 0, cy: 0 };
    let mut sz2 = SIZE { cx: 0, cy: 0 };
    let _ = GetTextExtentPoint32W(hdc, &l1, &mut sz1);
    let _ = GetTextExtentPoint32W(hdc, &l2, &mut sz2);
    SelectObject(hdc, old);
    DeleteObject(HGDIOBJ(probe.0));
    let _ = DeleteDC(hdc);
    let width = sz1.cx.max(sz2.cx) + 56;
    let height = 80;

    // Bottom-center of the work area, like the volume OSD.
    let mut wa = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let _ = SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some(&mut wa as *mut RECT as *mut core::ffi::c_void),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    let x = wa.left + ((wa.right - wa.left).saturating_sub(width)) / 2;
    let y = wa.bottom.saturating_sub(height + 48);

    let Ok(hwnd) = CreateWindowExW(
        WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_TRANSPARENT
            | WS_EX_NOACTIVATE
            | WS_EX_LAYERED,
        w!("AudSwitchOsdWindow"),
        w!("AudSwitch OSD"),
        WS_POPUP,
        x,
        y,
        width,
        height,
        None,
        None,
        None,
        None,
    ) else {
        return;
    };
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(Box::new(OsdState {
        line1: l1,
        line2: l2,
        width,
        height,
        alpha: OSD_START_ALPHA,
    })) as isize);
    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), OSD_START_ALPHA, LWA_ALPHA);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    InvalidateRect(Some(hwnd), None, false);
    SetTimer(Some(hwnd), 1, OSD_HOLD_MS, None);
    if let Ok(mut cur) = OSD_WIN.lock() {
        *cur = Some(hwnd.0 as usize);
    }
    OSD_DONE.store(false, Ordering::Relaxed);
}

/// Cycle the default device of `flow` to the next enabled+active one.
/// Returns a description of what happened.
fn do_switch(flow: Flow) -> Result<String, String> {
    let mut cfg = load_config_fresh()?;
    // One fresh inventory (every state, with names) serves both jobs:
    // reconcile the configured list against it — so a device that
    // reconnected under a new endpoint id (Bluetooth headphones are the
    // common case) rejoins the cycle without a restart — and pick the
    // active candidates below.
    let devs = unsafe { enumerate_devices(flow.data_flow(), all_device_states(), true) };
    let changed = match flow {
        Flow::Input => sync_device_list(&mut cfg.inputs, &devs),
        Flow::Output => sync_device_list(&mut cfg.outputs, &devs),
    };
    if changed {
        // Persist the reconciliation best-effort: a read-only config
        // directory must not break switching, and the in-memory list is
        // already correct for this press. Keep the fallback cache in step.
        let _ = write_config(&cfg);
        if let Ok(mut cache) = CONFIG_CACHE.lock() {
            *cache = Some(cfg.clone());
        }
    }
    let active: HashSet<String> = devs
        .iter()
        .filter(|d| d.state == DEVICE_STATE_ACTIVE.0)
        .map(|d| d.id.clone())
        .collect();
    let list = match flow {
        Flow::Input => &cfg.inputs,
        Flow::Output => &cfg.outputs,
    };
    let candidates: Vec<&DeviceEntry> = list
        .iter()
        .filter(|d| d.enabled && active.contains(&d.id))
        .collect();
    if candidates.is_empty() {
        let msg = format!(
            "No enabled {} devices are active",
            flow.label()
        );
        if cfg.show_osd {
            unsafe { show_osd("Audioswitch", &msg) };
        }
        return Err(msg.to_lowercase());
    }
    let current = unsafe { current_default_id(flow) };
    let next = match &current {
        Some(cur) => match candidates.iter().position(|d| d.id == *cur) {
            Some(pos) => candidates[(pos + 1) % candidates.len()],
            None => candidates[0],
        },
        None => candidates[0],
    };
    if let Err(e) = unsafe { set_default_endpoint(&next.id) } {
        if cfg.show_osd {
            unsafe { show_osd("Audioswitch failed", &e) };
        }
        return Err(e);
    }
    if cfg.show_osd {
        unsafe {
            show_osd(
                match flow {
                    Flow::Input => "Input device",
                    Flow::Output => "Output device",
                },
                &next.name,
            );
        }
    }
    Ok(format!(
        "{}: {} -> {}",
        flow.label(),
        current.as_deref().unwrap_or("(none)"),
        next.name
    ))
}

// -------------------------------------------------------------------- hotkey

fn parse_hotkey(hk: &HotkeyCfg) -> Result<(HOT_KEY_MODIFIERS, u32), String> {
    let mut mods = HOT_KEY_MODIFIERS(0);
    for m in &hk.modifiers {
        mods = match m.to_lowercase().as_str() {
            "ctrl" | "control" => mods | MOD_CONTROL,
            "alt" => mods | MOD_ALT,
            "shift" => mods | MOD_SHIFT,
            "win" | "windows" | "super" => mods | MOD_WIN,
            other => return Err(format!("unknown modifier '{other}'")),
        };
    }
    let key = hk.key.to_lowercase();
    let vk = if key.chars().count() == 1 {
        let c = key.chars().next().unwrap();
        match c {
            'a'..='z' => c as u32 - 'a' as u32 + 0x41,
            '0'..='9' => c as u32 - '0' as u32 + 0x30,
            _ => return Err(format!("unsupported key '{}'", hk.key)),
        }
    } else if key == "space" {
        0x20
    } else if let Some(n) = key.strip_prefix('f').and_then(|r| r.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            0x70 + n - 1
        } else {
            return Err(format!("unsupported function key F{n}"));
        }
    } else {
        return Err(format!("unsupported key '{}'", hk.key));
    };
    Ok((mods, vk))
}

// ------------------------------------------------------------------- window

unsafe extern "system" fn msg_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// A message-only window to receive WM_HOTKEY (no UI at all).
unsafe fn create_msg_window() -> Result<HWND, String> {
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(msg_wnd_proc);
    wc.lpszClassName = w!("AudSwitchMessageWindow");
    if RegisterClassW(&wc) == 0 {
        return Err("RegisterClassW failed".into());
    }
    CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("AudSwitchMessageWindow"),
        w!("AudSwitch"),
        WINDOW_STYLE(0),
        0,
        0,
        0,
        0,
        Some(HWND_MESSAGE),
        None,
        None,
        None,
    )
    .map_err(|e| format!("CreateWindowExW failed: {e}"))
}

fn error_box(text: &str) {
    let msg: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let title: Vec<u16> = "AudioSwitch".encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::MessageBoxW(
            None,
            windows::core::PCWSTR(msg.as_ptr()),
            windows::core::PCWSTR(title.as_ptr()),
            MB_OK,
        );
    }
}

// ---------------------------------------------------------------------- main

fn main() {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();

    // Debug modes: run once and exit.
    if args.iter().any(|a| a == "--list") {
        match load_or_create_config() {
            Ok(cfg) => {
                for (flow, list) in [(Flow::Input, &cfg.inputs), (Flow::Output, &cfg.outputs)] {
                    let active: HashSet<String> =
                        unsafe { enumerate_devices(flow.data_flow(), DEVICE_STATE_ACTIVE, false) }
                            .into_iter()
                            .map(|d| d.id)
                            .collect();
                    let current = unsafe { current_default_id(flow) };
                    println!("{} devices:", flow.label());
                    for d in list {
                        let state = if Some(&d.id) == current.as_ref() {
                            " [DEFAULT]"
                        } else {
                            ""
                        };
                        let plugged = if active.contains(&d.id) { "" } else { " (not active)" };
                        println!(
                            "[{}]{}{}  {}  |  {}",
                            if d.enabled { "on" } else { "off" },
                            state,
                            plugged,
                            d.name,
                            d.id
                        );
                    }
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    let switch_flow = if args.iter().any(|a| a == "--switch-output") {
        Some(Flow::Output)
    } else if args.iter().any(|a| a == "--switch-input" || a == "--switch") {
        Some(Flow::Input)
    } else {
        None
    };
    if let Some(flow) = switch_flow {
        match do_switch(flow) {
            Ok(desc) => {
                println!("switched: {desc}");
                // Keep the process alive until the OSD has faded, so the
                // popup is actually visible before we exit.
                while !OSD_DONE.load(Ordering::Relaxed) {
                    let mut m = MSG::default();
                    if !unsafe { GetMessageW(&mut m, None, 0, 0) }.as_bool() {
                        break;
                    }
                    unsafe { DispatchMessageW(&m) };
                }
            }
            Err(e) => {
                eprintln!("switch failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--devices") {
        // Raw inventory of every endpoint, in any state, both directions.
        for flow in [Flow::Input, Flow::Output] {
            println!("{} devices:", flow.label());
            let devs = unsafe { enumerate_devices(flow.data_flow(), all_device_states(), true) };
            if devs.is_empty() {
                println!("  (none found)");
            }
            for d in devs {
                println!("[{}]  {}  |  {}", state_name(d.state), d.name, d.id);
            }
        }
        return;
    }

    // Replace mode: relaunching kills the running instance and takes over,
    // so config/hotkey edits apply with a double-click, not a taskkill.
    unsafe { kill_other_instances() };
    unsafe {
        let name = w!("Local\\AudioswitchSingleInstance");
        let mut existed = false;
        for _ in 0..25 {
            let mutex = windows::Win32::System::Threading::CreateMutexW(None, true.into(), name);
            existed = windows::Win32::Foundation::GetLastError().0
                == windows::Win32::Foundation::ERROR_ALREADY_EXISTS.0;
            if !existed {
                std::mem::forget(mutex); // keep the mutex alive for this process
                break;
            }
            // Close our handle to the existing mutex immediately. If we
            // leaked it, the kernel object would outlive the old (killed)
            // process and the guard could never be acquired again.
            if let Ok(h) = mutex {
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
            // The old copy hasn't released the mutex yet: nudge and wait.
            kill_other_instances();
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if existed {
            error_box(
                "Could not replace the running audioswitch instance.\n\n\
                 Close it manually (Task Manager) and try again.",
            );
            return;
        }
    }

    // Normal mode: load config, register hotkey, wait forever.
    let cfg = match load_or_create_config() {
        Ok(cfg) => cfg,
        Err(e) => {
            error_box(&e);
            return;
        }
    };
    let hk_input = match parse_hotkey(&cfg.hotkeys.input) {
        Ok(hk) => hk,
        Err(e) => {
            error_box(&format!("Invalid INPUT hotkey in config: {e}"));
            return;
        }
    };
    let hk_output = match parse_hotkey(&cfg.hotkeys.output) {
        Ok(hk) => hk,
        Err(e) => {
            error_box(&format!("Invalid OUTPUT hotkey in config: {e}"));
            return;
        }
    };
    if let Ok(mut cache) = CONFIG_CACHE.lock() {
        *cache = Some(cfg.clone());
    }

    let hwnd = unsafe {
        match create_msg_window() {
            Ok(h) => h,
            Err(e) => {
                error_box(&e);
                return;
            }
        }
    };
    // MOD_NOREPEAT: holding a hotkey down must not auto-repeat into a
    // stream of switches; every distinct press still registers.
    if unsafe { RegisterHotKey(Some(hwnd), 1, hk_input.0 | MOD_NOREPEAT, hk_input.1) }.is_err() {
        error_box(&format!(
            "Could not register the INPUT hotkey ({} + {}).\n\
             Another app is probably already using it —\n\
             change \"hotkeys.input\" in audioswitch.json and restart.",
            cfg.hotkeys.input.modifiers.join(" + "),
            cfg.hotkeys.input.key
        ));
        return;
    }
    if unsafe { RegisterHotKey(Some(hwnd), 2, hk_output.0 | MOD_NOREPEAT, hk_output.1) }.is_err() {
        error_box(&format!(
            "Could not register the OUTPUT hotkey ({} + {}).\n\
             Another app is probably already using it —\n\
             change \"hotkeys.output\" in audioswitch.json and restart.",
            cfg.hotkeys.output.modifiers.join(" + "),
            cfg.hotkeys.output.key
        ));
        return;
    }

    // Confirm to the user that the switcher is up and which hotkeys work.
    // (Covers both a clean launch and a kill-and-replace: both end up here.)
    if cfg.show_osd {
        unsafe {
            show_osd(
                "Audioswitch is running",
                &format!(
                    "Input  {}      Output  {}",
                    format!("{}+{}", cfg.hotkeys.input.modifiers.join("+"), cfg.hotkeys.input.key),
                    format!("{}+{}", cfg.hotkeys.output.modifiers.join("+"), cfg.hotkeys.output.key),
                ),
            );
        }
    }

    // The app is idle ~always: once the startup popup has faded, hand the
    // working set back to the OS so Task Manager shows the real footprint.
    // First hotkey press pages the code back in (sub-millisecond).
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(6));
        unsafe {
            use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
            let _ = EmptyWorkingSet(windows::Win32::System::Threading::GetCurrentProcess());
        }
    });

    // Message loop — invisible, ~0% CPU.
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if msg.message == WM_HOTKEY {
            // Coalesce: a switch costs a full device enumeration, so mashing
            // the key would flood the queue and stall the loop (and the OSD
            // timers) for seconds. Drop all *pending* repeats and honour only
            // the last direction requested in the burst.
            let mut flow = if msg.wParam.0 == 2 { Flow::Output } else { Flow::Input };
            let mut peeked = MSG::default();
            while unsafe {
                PeekMessageW(
                    &mut peeked,
                    None,
                    WM_HOTKEY,
                    WM_HOTKEY,
                    PM_REMOVE,
                )
            }
            .as_bool()
            {
                flow = if peeked.wParam.0 == 2 { Flow::Output } else { Flow::Input };
            }
            // Best-effort: never crash on a failed switch.
            let _ = do_switch(flow);
        }
        // Let the OSD window paint and run its timers.
        unsafe { DispatchMessageW(&msg) };
    }
}

// ------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, name: &str, state: u32) -> ActiveDev {
        ActiveDev {
            id: id.into(),
            name: name.into(),
            state,
        }
    }

    fn entry(id: &str, name: &str, enabled: bool) -> DeviceEntry {
        DeviceEntry {
            id: id.into(),
            name: name.into(),
            enabled,
        }
    }

    // ---------------------------------------------------------- hotkeys

    #[test]
    fn hotkey_ctrl_alt_f12() {
        let hk = HotkeyCfg {
            modifiers: vec!["ctrl".into(), "alt".into()],
            key: "F12".into(),
        };
        let (mods, vk) = parse_hotkey(&hk).unwrap();
        assert!(mods.contains(MOD_CONTROL));
        assert!(mods.contains(MOD_ALT));
        assert_eq!(vk, 0x7B); // VK_F12
    }

    #[test]
    fn hotkey_is_case_insensitive_and_accepts_synonyms() {
        let cases: [(&[&str], &str); 4] = [
            (&["CTRL"], "f12"),
            (&["Control", "Alt"], "F1"),
            (&["Windows"], "space"),
            (&["Super"], "f24"),
        ];
        for (m, k) in cases {
            let hk = HotkeyCfg {
                modifiers: m.iter().map(|s| s.to_string()).collect(),
                key: k.into(),
            };
            assert!(parse_hotkey(&hk).is_ok(), "rejected {m:?} + {k:?}");
        }
    }

    #[test]
    fn hotkey_single_letter_digit_space_vks() {
        let cases = [("a", 0x41u32), ("Z", 0x5A), ("7", 0x37), ("space", 0x20)];
        for (key, vk) in cases {
            let hk = HotkeyCfg {
                modifiers: vec![],
                key: key.into(),
            };
            let (_, got) = parse_hotkey(&hk).unwrap();
            assert_eq!(got, vk, "key {key}");
        }
    }

    #[test]
    fn hotkey_function_key_range() {
        let hk = HotkeyCfg {
            modifiers: vec!["shift".into()],
            key: "F3".into(),
        };
        let (_, vk) = parse_hotkey(&hk).unwrap();
        assert_eq!(vk, 0x72); // 0x70 + 3 - 1
    }

    #[test]
    fn hotkey_rejects_bad_input() {
        let bad = [
            (vec!["cmd"], "F12"),   // unknown modifier
            (vec!["ctrl"], "enter"), // multi-char, non-F key
            (vec!["ctrl"], "ab"),    // two letters
            (vec!["ctrl"], "F0"),    // out of range
            (vec!["ctrl"], "F25"),   // out of range
            (vec!["ctrl"], ""),      // empty key
        ];
        for (m, k) in bad {
            let hk = HotkeyCfg {
                modifiers: m.iter().map(|s| s.to_string()).collect(),
                key: k.into(),
            };
            assert!(parse_hotkey(&hk).is_err(), "accepted {m:?} + {k}");
        }
    }

    // ------------------------------------------------- config migration

    #[test]
    fn config_current_format_roundtrips() {
        let json = r#"{
            "hotkeys": {
                "input":  {"modifiers": ["ctrl","alt"], "key": "F12"},
                "output": {"modifiers": ["ctrl","shift"], "key": "A"}
            },
            "inputs":  [{"id":"i1","name":"Mic","enabled":true}],
            "outputs": [{"id":"o1","name":"Speakers","enabled":false}]
        }"#;
        let wire: ConfigWire = serde_json::from_str(json).unwrap();
        let cfg = wire.into_config();
        assert_eq!(cfg.hotkeys.input.key, "F12");
        assert_eq!(cfg.hotkeys.output.modifiers, vec!["ctrl", "shift"]);
        assert_eq!(cfg.inputs[0].name, "Mic");
        assert!(!cfg.outputs[0].enabled);
        // Serializing the result must parse back identically.
        let back: ConfigWire = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.into_config().hotkeys.output.key, "A");
    }

    #[test]
    fn config_old_capture_only_format_migrates() {
        let json = r#"{
            "hotkey": {"modifiers": ["ctrl","alt"], "key": "F9"},
            "devices": [{"id":"i1","name":"Old Mic","enabled":true}]
        }"#;
        let wire: ConfigWire = serde_json::from_str(json).unwrap();
        let cfg = wire.into_config();
        assert_eq!(cfg.hotkeys.input.key, "F9"); // old hotkey stays on input
        assert_eq!(cfg.hotkeys.output.key, "F11"); // fresh output default
        assert_eq!(cfg.inputs.len(), 1);
        assert_eq!(cfg.inputs[0].name, "Old Mic");
        assert!(cfg.outputs.is_empty());
    }

    #[test]
    fn config_empty_object_gets_defaults() {
        let wire: ConfigWire = serde_json::from_str("{}").unwrap();
        let cfg = wire.into_config();
        assert_eq!(cfg.hotkeys.input.key, "F12");
        assert_eq!(cfg.hotkeys.output.key, "F11");
        assert!(cfg.inputs.is_empty() && cfg.outputs.is_empty());
        assert!(cfg.show_osd); // popup on unless explicitly disabled
    }

    #[test]
    fn config_show_osd_can_be_disabled() {
        let wire: ConfigWire = serde_json::from_str(r#"{"show_osd": false}"#).unwrap();
        assert!(!wire.into_config().show_osd);
        // Old configs without the key default to on.
        let wire: ConfigWire = serde_json::from_str(r#"{"hotkey":{"modifiers":[],"key":"F1"}}"#)
            .unwrap();
        assert!(wire.into_config().show_osd);
    }

    // -------------------------------------------------- device sync/prune

    #[test]
    fn sync_appends_new_devices_enabled() {
        let mut list = vec![entry("a", "Mic A", false)];
        let devs = [dev("a", "Mic A", 1), dev("b", "New Mic", 1)];
        assert!(sync_device_list(&mut list, &devs));
        assert_eq!(list.len(), 2);
        assert!(list[1].enabled); // new devices start enabled
        assert!(!list[0].enabled); // existing preferences untouched
    }

    #[test]
    fn sync_prunes_stale_same_name_duplicates() {
        // "LG TV" reconnected with a new id; Windows keeps the old endpoint
        // around as a not-present record until it is culled.
        let mut list = vec![
            entry("old", "LG TV", true),
            entry("new", "LG TV", true),
            entry("other", "Headphones", true),
        ];
        let devs = [
            dev("old", "LG TV", 4), // not present
            dev("new", "LG TV", 1), // active
            dev("hp", "Headphones", 2),
        ];
        assert!(sync_device_list(&mut list, &devs));
        let ids: Vec<&str> = list.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["new", "other", "hp"]); // stale "old" pruned
    }

    #[test]
    fn sync_keeps_disconnected_entries_without_active_twin() {
        // A Bluetooth headset that is unplugged: keep it so it can rejoin.
        let mut list = vec![entry("bt", "Buds", true)];
        let devs = [dev("bt", "Buds", 8)];
        assert!(!sync_device_list(&mut list, &devs));
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn sync_reconnected_device_rejoins_under_new_id() {
        // AirPods reconnect with a fresh endpoint id: the stale entry is
        // pruned and the new one appended enabled, so the cycle picks the
        // device up on the next press without a restart.
        let mut list = vec![entry("old", "AirPods", true)];
        let devs = [dev("old", "AirPods", 8), dev("new", "AirPods", 1)];
        assert!(sync_device_list(&mut list, &devs));
        let ids: Vec<&str> = list.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["new"]);
        assert!(list[0].enabled);
    }

    #[test]
    fn sync_no_change_when_already_in_sync() {
        let mut list = vec![entry("a", "Mic", true), entry("b", "Spk", false)];
        let devs = [dev("a", "Mic", 1), dev("b", "Spk", 2)];
        assert!(!sync_device_list(&mut list, &devs));
    }

    // ------------------------------------------------------------ misc

    #[test]
    fn state_names() {
        assert_eq!(state_name(1), "active");
        assert_eq!(state_name(2), "disabled");
        assert_eq!(state_name(4), "not present");
        assert_eq!(state_name(8), "unplugged");
        assert_eq!(state_name(99), "other");
    }
}