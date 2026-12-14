// audio.rs — master volume control & per-app audio session mixer
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use windows::core::{BOOL, Interface, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, S_OK, TRUE};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, AudioSessionStateActive, AudioSessionStateExpired, IAudioSessionControl2,
    IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsWindowVisible,
};

#[derive(Clone, Debug)]
pub struct AudioApp {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub volume: f32,
    pub muted: bool,
    pub active: bool,
}

// ───────────────────── Master Endpoint & Per-App Mixer ─────────────────────

thread_local! {
    static DEVICE_ENUM: RefCell<Option<IMMDeviceEnumerator>> = const { RefCell::new(None) };
}

fn device_enumerator() -> Option<IMMDeviceEnumerator> {
    DEVICE_ENUM.with(|cell| {
        if let Some(ref en) = *cell.borrow() {
            return Some(en.clone());
        }
        let en: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()? };
        *cell.borrow_mut() = Some(en.clone());
        Some(en)
    })
}

pub fn master_endpoint() -> Option<IAudioEndpointVolume> {
    unsafe {
        let en = device_enumerator()?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        dev.Activate(CLSCTX_ALL, None).ok()
    }
}

pub fn get_master_state() -> (f32, bool) {
    if let Some(ep) = master_endpoint() {
        unsafe {
            let v = ep.GetMasterVolumeLevelScalar().unwrap_or(0.0) * 100.0;
            let m = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            return (v, m);
        }
    }
    (0.0, false)
}

pub fn set_master_volume(vol_0_to_1: f32) {
    if let Some(ep) = master_endpoint() {
        unsafe {
            let _ = ep.SetMasterVolumeLevelScalar(vol_0_to_1.clamp(0.0, 1.0), std::ptr::null());
        }
    }
}

pub fn set_master_mute(muted: bool) {
    if let Some(ep) = master_endpoint() {
        unsafe {
            let _ = ep.SetMute(muted, std::ptr::null());
        }
    }
}

pub fn adjust_master_volume(delta_0_to_1: f32) {
    if let Some(ep) = master_endpoint() {
        unsafe {
            if let Ok(cur) = ep.GetMasterVolumeLevelScalar() {
                let next = (cur + delta_0_to_1).clamp(0.0, 1.0);
                let _ = ep.SetMasterVolumeLevelScalar(next, std::ptr::null());
            }
        }
    }
}

fn collect_window_titles() -> HashMap<u32, String> {
    unsafe extern "system" fn enum_proc(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return TRUE;
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return TRUE;
            }
            let mut cls_buf = [0u16; 32];
            let cn = GetClassNameW(hwnd, &mut cls_buf) as usize;
            let cls = String::from_utf16_lossy(&cls_buf[..cn.min(cls_buf.len())]);
            if cls.starts_with("RustBar") {
                return TRUE;
            }
            let mut buf = vec![0u16; len as usize + 1];
            let n = GetWindowTextW(hwnd, &mut buf);
            if n > 0 {
                let title = String::from_utf16_lossy(&buf[..n as usize]);
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid != 0 && !title.trim().is_empty() {
                    let map = &mut *(lp.0 as *mut HashMap<u32, String>);
                    map.entry(pid).or_insert(title);
                }
            }
            TRUE
        }
    }

    let mut map = HashMap::new();
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut map as *mut _ as isize));
    }
    map
}

fn proc_pretty_name(pid: u32) -> String {
    if pid == 0 {
        return "System".to_string();
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return format!("PID {pid}");
        };
        let mut buf = [0u16; 512];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size)
            .is_ok();
        let _ = CloseHandle(h);
        if !ok || size == 0 {
            return format!("PID {pid}");
        }
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        let stem = full
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&full)
            .trim_end_matches(".exe")
            .trim_end_matches(".EXE");
        match stem.to_ascii_lowercase().as_str() {
            "brave" => "Brave".into(),
            "chrome" => "Chrome".into(),
            "msedge" => "Edge".into(),
            "firefox" => "Firefox".into(),
            "spotify" => "Spotify".into(),
            "discord" => "Discord".into(),
            "vlc" => "VLC".into(),
            "mpc-hc64" | "mpc-hc" => "MPC-HC".into(),
            "foobar2000" => "foobar2000".into(),
            "steam" | "steamwebhelper" => "Steam".into(),
            _ => {
                let mut cs = stem.chars();
                match cs.next() {
                    Some(c) => format!("{}{}", c.to_uppercase(), cs.as_str()),
                    None => "App".into(),
                }
            }
        }
    }
}

fn clean_window_title(raw: &str) -> String {
    let mut s = raw.trim();
    for suffix in [
        " - Brave",
        " - Google Chrome",
        " - Microsoft Edge",
        " - Mozilla Firefox",
        " - Opera",
    ] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim();
            break;
        }
    }
    // Strip leading notification badge like "(185) "
    if let Some(rest) = s.strip_prefix('(') {
        if let Some(idx) = rest.find(") ") {
            if rest[..idx].chars().all(|c| c.is_ascii_digit()) {
                s = rest[idx + 2..].trim();
            }
        }
    }
    s.to_string()
}

unsafe fn take_pwstr(p: PWSTR) -> String {
    unsafe {
        if p.0.is_null() {
            return String::new();
        }
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

pub fn list_sessions() -> Vec<AudioApp> {
    let titles = collect_window_titles();
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();

    unsafe {
        let Some(en) = device_enumerator() else {
            return out;
        };
        let Ok(dev) = en.GetDefaultAudioEndpoint(eRender, eConsole) else {
            return out;
        };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return out;
        };
        let Ok(enumerator) = mgr.GetSessionEnumerator() else {
            return out;
        };
        let Ok(count) = enumerator.GetCount() else {
            return out;
        };

        for idx in 0..count {
            let Ok(ctrl) = enumerator.GetSession(idx) else {
                continue;
            };
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            if ctrl2.IsSystemSoundsSession() == S_OK {
                continue;
            }
            let Ok(state) = ctrl.GetState() else {
                continue;
            };
            if state == AudioSessionStateExpired {
                continue;
            }
            let pid = ctrl2.GetProcessId().unwrap_or(0);
            if pid == 0 {
                continue;
            }
            let id = ctrl2
                .GetSessionInstanceIdentifier()
                .map(|p| take_pwstr(p))
                .unwrap_or_else(|_| format!("pid:{pid}:{idx}"));
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let Ok(vol_iface) = ctrl.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            let volume = vol_iface.GetMasterVolume().unwrap_or(1.0);
            let muted = vol_iface.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            let active = state == AudioSessionStateActive;

            let app_name = proc_pretty_name(pid);
            let win_title = titles.get(&pid).map(|t| clean_window_title(t)).unwrap_or_default();
            let disp_raw = ctrl
                .GetDisplayName()
                .map(|p| take_pwstr(p))
                .unwrap_or_default();

            let (name, subtitle) = if !win_title.is_empty()
                && !win_title.eq_ignore_ascii_case(&app_name)
            {
                if app_name == "Spotify" {
                    ("Spotify".to_string(), win_title)
                } else {
                    (win_title, app_name)
                }
            } else if !disp_raw.is_empty() && !disp_raw.starts_with('@') {
                (disp_raw, String::new())
            } else {
                (app_name, String::new())
            };

            out.push(AudioApp {
                id,
                name,
                subtitle,
                volume,
                muted,
                active,
            });
        }
    }

    out.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| a.name.cmp(&b.name)));
    out
}

fn with_session_volume(id: &str, f: impl FnOnce(&ISimpleAudioVolume)) {
    unsafe {
        let Some(en) = device_enumerator() else {
            return;
        };
        let Ok(dev) = en.GetDefaultAudioEndpoint(eRender, eConsole) else {
            return;
        };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return;
        };
        let Ok(enumerator) = mgr.GetSessionEnumerator() else {
            return;
        };
        let Ok(count) = enumerator.GetCount() else {
            return;
        };
        for idx in 0..count {
            let Ok(ctrl) = enumerator.GetSession(idx) else {
                continue;
            };
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let sid = ctrl2
                .GetSessionInstanceIdentifier()
                .map(|p| take_pwstr(p))
                .unwrap_or_default();
            if sid == id {
                if let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>() {
                    f(&vol);
                }
                break;
            }
        }
    }
}

pub fn set_session_volume(id: &str, vol_0_to_1: f32) {
    with_session_volume(id, |v| unsafe {
        let _ = v.SetMasterVolume(vol_0_to_1.clamp(0.0, 1.0), std::ptr::null());
    });
}

pub fn set_session_mute(id: &str, muted: bool) {
    with_session_volume(id, |v| unsafe {
        let _ = v.SetMute(muted, std::ptr::null());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_browser_titles() {
        assert_eq!(clean_window_title("(185) YouTube - Brave"), "YouTube");
        assert_eq!(clean_window_title("Lofi Beats - Google Chrome"), "Lofi Beats");
    }
}
