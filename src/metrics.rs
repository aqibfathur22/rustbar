// metrics.rs — pure Win32 system metrics (CPU, RAM, Disk, Network, PDH GPU, Volume)
// Zero external sysinfo/winapi/ntapi dependencies; tiered refresh intervals to keep CPU idle.
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU32, Ordering},
    mpsc, Arc, Condvar, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
};
use windows::Win32::System::SystemInformation::{
    GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows::Win32::System::Threading::GetSystemTimes;

use crate::audio;
use crate::config::BarConfig;
use crate::temp::TempWatcher;

const PDH_MORE_DATA: u32 = 0x8000_07D2;
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const IF_TYPE_TUNNEL: u32 = 131;

#[derive(Clone, Debug)]
pub struct DiskEntry {
    pub mount: String,
    pub name: String,
    pub fs: String,
    pub used_gb: f64,
    pub total_gb: f64,
    pub free_gb: f64,
    pub pct: f32,
}

struct GpuMon {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    primed: bool,
    buf: Vec<PDH_FMT_COUNTERVALUE_ITEM_W>,
    by_engine: HashMap<String, f64>,
}

impl GpuMon {
    fn new() -> Option<Self> {
        unsafe {
            let mut query = PDH_HQUERY::default();
            if PdhOpenQueryW(None, 0, &mut query) != 0 {
                return None;
            }
            let mut counter = PDH_HCOUNTER::default();
            if PdhAddEnglishCounterW(
                query,
                w!(r"\GPU Engine(*)\Utilization Percentage"),
                0,
                &mut counter,
            ) != 0
            {
                let _ = PdhCloseQuery(query);
                return None;
            }
            let _ = PdhCollectQueryData(query);
            Some(Self {
                query,
                counter,
                primed: true,
                buf: Vec::new(),
                by_engine: HashMap::with_capacity(16),
            })
        }
    }

    fn sample(&mut self) -> f32 {
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return 0.0;
            }
            if !self.primed {
                self.primed = true;
                return 0.0;
            }
            let mut buf_bytes = 0u32;
            let mut count = 0u32;
            let st = PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buf_bytes,
                &mut count,
                None,
            );
            if st != PDH_MORE_DATA || buf_bytes == 0 {
                return 0.0;
            }
            let item_sz = std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            let cap = (buf_bytes as usize + item_sz - 1) / item_sz;
            if self.buf.len() < cap {
                self.buf.resize(cap, std::mem::zeroed());
            }
            if PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buf_bytes,
                &mut count,
                Some(self.buf.as_mut_ptr()),
            ) != 0
            {
                return 0.0;
            }

            self.by_engine.clear();
            for item in self.buf.iter().take(count as usize) {
                if item.FmtValue.CStatus != 0 {
                    continue;
                }
                let val = item.FmtValue.Anonymous.doubleValue;
                if val <= 0.0 || item.szName.0.is_null() {
                    continue;
                }
                let raw = PWSTR(item.szName.0).to_string().unwrap_or_default();
                let key = engine_key(&raw);
                if let Some(slot) = self.by_engine.get_mut(key) {
                    *slot += val;
                } else {
                    self.by_engine.insert(key.to_string(), val);
                }
            }
            self.by_engine
                .values()
                .copied()
                .fold(0.0f64, f64::max)
                .clamp(0.0, 100.0) as f32
        }
    }
}

impl Drop for GpuMon {
    fn drop(&mut self) {
        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

/// Non-blocking background GPU utilization sampler so PDH open/collect never stalls the UI clock.
struct GpuWatcher {
    pct_bits: Arc<AtomicU32>,
    wake: Arc<(Mutex<bool>, Condvar)>,
}

impl GpuWatcher {
    fn start() -> Self {
        let pct_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let pct_bg = pct_bits.clone();
        let wake_bg = wake.clone();

        thread::spawn(move || {
            let Some(mut gpu) = GpuMon::new() else {
                return;
            };
            loop {
                let (lock, cvar) = &*wake_bg;
                if let Ok(mut stop) = lock.lock() {
                    if !*stop {
                        if let Ok((guard, _)) = cvar.wait_timeout(stop, Duration::from_secs(2)) {
                            stop = guard;
                        } else {
                            break;
                        }
                    }
                    if *stop {
                        break;
                    }
                } else {
                    break;
                }
                let pct = gpu.sample();
                pct_bg.store(pct.to_bits(), Ordering::Relaxed);
            }
        });

        Self { pct_bits, wake }
    }

    fn snapshot(&self) -> f32 {
        f32::from_bits(self.pct_bits.load(Ordering::Relaxed))
    }
}

impl Drop for GpuWatcher {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.wake;
        if let Ok(mut stop) = lock.lock() {
            *stop = true;
            cvar.notify_all();
        }
    }
}

fn engine_key(instance: &str) -> &str {
    // Format: "pid_1234_luid_0x..._phys_0_eng_0_engtype_3D" -> strip "pid_1234_"
    if let Some(rest) = instance.strip_prefix("pid_") {
        if let Some(idx) = rest.find('_') {
            return &rest[idx + 1..];
        }
    }
    instance
}

#[inline]
fn ft_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_cpu_times() -> Option<(u64, u64, u64)> {
    unsafe {
        let mut idle = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()?;
        Some((ft_to_u64(idle), ft_to_u64(kernel), ft_to_u64(user)))
    }
}

fn read_net_totals() -> Option<(u64, u64)> {
    unsafe {
        let mut table_ptr: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        if GetIfTable2(&mut table_ptr).is_err() || table_ptr.is_null() {
            return None;
        }
        let count = (*table_ptr).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table_ptr).Table.as_ptr(), count);
        let (mut rx, mut tx) = (0u64, 0u64);
        for row in rows {
            if row.OperStatus != IfOperStatusUp {
                continue;
            }
            if row.Type == IF_TYPE_SOFTWARE_LOOPBACK || row.Type == IF_TYPE_TUNNEL {
                continue;
            }
            // Hardware interfaces have bit 0 set in InterfaceAndOperStatusFlags
            if (row.InterfaceAndOperStatusFlags._bitfield & 0x01) == 0 {
                continue;
            }
            rx = rx.wrapping_add(row.InOctets);
            tx = tx.wrapping_add(row.OutOctets);
        }
        FreeMibTable(table_ptr as *const _);
        Some((rx, tx))
    }
}

fn query_single_disk(letter: char) -> Option<DiskEntry> {
    let root_w: [u16; 4] = [letter as u16, b':' as u16, b'\\' as u16, 0];
    let mut free_avail = 0u64;
    let mut total_bytes = 0u64;
    let mut total_free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(root_w.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total_bytes),
            Some(&mut total_free),
        )
        .is_ok()
    };
    if !ok || total_bytes == 0 {
        return None;
    }

    let mut vol_name = [0u16; 64];
    let mut fs_name = [0u16; 32];
    let _ = unsafe {
        GetVolumeInformationW(
            PCWSTR(root_w.as_ptr()),
            Some(&mut vol_name),
            None,
            None,
            None,
            Some(&mut fs_name),
        )
    };
    let vlen = vol_name.iter().position(|&c| c == 0).unwrap_or(0);
    let flen = fs_name.iter().position(|&c| c == 0).unwrap_or(0);
    let name = String::from_utf16_lossy(&vol_name[..vlen]);
    let fs = String::from_utf16_lossy(&fs_name[..flen]);

    let total_gb = total_bytes as f64 / 1_073_741_824.0;
    let free_gb = free_avail as f64 / 1_073_741_824.0;
    let used_gb = (total_gb - free_gb).max(0.0);
    let pct = if total_gb > 0.0 {
        (used_gb / total_gb * 100.0) as f32
    } else {
        0.0
    };
    Some(DiskEntry {
        mount: format!("{letter}:\\"),
        name,
        fs,
        used_gb,
        total_gb,
        free_gb,
        pct,
    })
}

/// Non-blocking disk poller that quarantines unresponsive/stalled drive letters (e.g. broken partitions)
/// so the UI thread never blocks at startup or during refresh.
struct DiskWatcher {
    data: Arc<Mutex<Vec<DiskEntry>>>,
    wake: Arc<(Mutex<bool>, Condvar)>,
}

impl DiskWatcher {
    fn start() -> Self {
        let data: Arc<Mutex<Vec<DiskEntry>>> = Arc::new(Mutex::new(Vec::new()));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let data_bg = data.clone();
        let wake_bg = wake.clone();

        thread::spawn(move || {
            let mut verified_mask: u32 = 0;
            let mut stalled_mask: u32 = 0;

            loop {
                let mask = unsafe { GetLogicalDrives() };
                // Drop quarantine/verified bits if a drive letter disappears
                verified_mask &= mask;
                stalled_mask &= mask;

                let mut list = Vec::new();
                for bit in 0..26u32 {
                    let b = 1u32 << bit;
                    if (mask & b) == 0 || (stalled_mask & b) != 0 {
                        continue;
                    }
                    let letter = (b'A' + bit as u8) as char;
                    let root_w: [u16; 4] = [letter as u16, b':' as u16, b'\\' as u16, 0];
                    let dtype = unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) };
                    if dtype != DRIVE_FIXED && dtype != DRIVE_REMOVABLE {
                        continue;
                    }

                    if (verified_mask & b) != 0 {
                        if let Some(entry) = query_single_disk(letter) {
                            list.push(entry);
                        }
                    } else {
                        // First time seeing this drive: probe with a 750ms timeout
                        let (tx, rx) = mpsc::channel();
                        thread::spawn(move || {
                            let _ = tx.send(query_single_disk(letter));
                        });
                        match rx.recv_timeout(Duration::from_millis(750)) {
                            Ok(opt) => {
                                verified_mask |= b;
                                if let Some(entry) = opt {
                                    list.push(entry);
                                    // Publish progressive results immediately on initial scan
                                    if let Ok(mut guard) = data_bg.lock() {
                                        *guard = list.clone();
                                    }
                                }
                            }
                            Err(_) => {
                                stalled_mask |= b;
                            }
                        }
                    }
                }

                if let Ok(mut guard) = data_bg.lock() {
                    *guard = list;
                }

                let (lock, cvar) = &*wake_bg;
                if let Ok(mut triggered) = lock.lock() {
                    if !*triggered {
                        let res = cvar.wait_timeout(triggered, Duration::from_secs(30));
                        if let Ok((mut guard, _)) = res {
                            *guard = false;
                        }
                    } else {
                        *triggered = false;
                    }
                }
            }
        });

        Self { data, wake }
    }

    fn snapshot(&self) -> Vec<DiskEntry> {
        self.data.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn trigger_refresh(&self) {
        let (lock, cvar) = &*self.wake;
        if let Ok(mut triggered) = lock.lock() {
            *triggered = true;
            cvar.notify_one();
        }
    }
}

pub struct Metrics {
    prev_cpu: Option<(u64, u64, u64)>,
    prev_net: Option<(u64, u64, Instant)>,
    gpu: Option<GpuWatcher>,
    temp: Option<TempWatcher>,
    disks: Option<DiskWatcher>,
    vol_ep: Option<IAudioEndpointVolume>,

    pub cpu_pct: f32,
    pub cpu_temp_c: Option<f32>,
    pub gpu_pct: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_pct: f32,
    pub disks_info: Vec<DiskEntry>,
    pub net_rx_kbps: f64,
    pub net_tx_kbps: f64,
    pub volume_pct: f32,
    pub volume_muted: bool,
    pub clock: String,
    pub date: String,
}

impl Metrics {
    pub fn new(cfg: &BarConfig) -> Self {
        let prev_cpu = if cfg.has_widget("cpu") {
            read_cpu_times()
        } else {
            None
        };
        let prev_net = if cfg.has_widget("network") {
            read_net_totals().map(|(rx, tx)| (rx, tx, Instant::now()))
        } else {
            None
        };
        let gpu = if cfg.has_widget("gpu") {
            Some(GpuWatcher::start())
        } else {
            None
        };
        let temp = if cfg.has_widget("cpu") {
            Some(TempWatcher::start(cfg.cpu.clone()))
        } else {
            None
        };
        let disks = if cfg.has_widget("disk") {
            Some(DiskWatcher::start())
        } else {
            None
        };
        Self {
            prev_cpu,
            prev_net,
            gpu,
            temp,
            disks,
            vol_ep: None,
            cpu_pct: 0.0,
            cpu_temp_c: None,
            gpu_pct: 0.0,
            ram_used_gb: 0.0,
            ram_total_gb: 0.0,
            ram_pct: 0.0,
            disks_info: Vec::new(),
            net_rx_kbps: 0.0,
            net_tx_kbps: 0.0,
            volume_pct: 0.0,
            volume_muted: false,
            clock: String::new(),
            date: String::new(),
        }
    }

    pub fn refresh_disks(&mut self) {
        if let Some(ref dw) = self.disks {
            dw.trigger_refresh();
            self.disks_info = dw.snapshot();
        }
    }

    pub fn refresh(&mut self, cfg: &BarConfig) {
        // CPU (every 1s via GetSystemTimes)
        if cfg.has_widget("cpu") {
            if let Some(cur) = read_cpu_times() {
                if let Some(prev) = self.prev_cpu {
                    let idle = cur.0.saturating_sub(prev.0);
                    let kernel = cur.1.saturating_sub(prev.1);
                    let user = cur.2.saturating_sub(prev.2);
                    let total = kernel.saturating_add(user);
                    if total > 0 {
                        let busy = total.saturating_sub(idle);
                        self.cpu_pct = ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32;
                    }
                }
                self.prev_cpu = Some(cur);
            }
        }

        // CPU temperature (non-blocking snapshot from background TempWatcher)
        if let Some(ref tm) = self.temp {
            self.cpu_temp_c = tm.snapshot().map(|r| r.temp_c);
        }

        // GPU PDH (non-blocking snapshot from background GpuWatcher)
        if let Some(ref g) = self.gpu {
            self.gpu_pct = g.snapshot();
        }

        // RAM (every 1s via GlobalMemoryStatusEx)
        if cfg.has_widget("ram") {
            let mut ms = MEMORYSTATUSEX {
                dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                ..Default::default()
            };
            if unsafe { GlobalMemoryStatusEx(&mut ms).is_ok() } {
                let total = ms.ullTotalPhys as f64;
                let used = ms.ullTotalPhys.saturating_sub(ms.ullAvailPhys) as f64;
                self.ram_total_gb = (total / 1_073_741_824.0) as f32;
                self.ram_used_gb = (used / 1_073_741_824.0) as f32;
                self.ram_pct = if total > 0.0 {
                    (used / total * 100.0) as f32
                } else {
                    0.0
                };
            }
        }

        // Disks (non-blocking snapshot from background DiskWatcher)
        if let Some(ref dw) = self.disks {
            self.disks_info = dw.snapshot();
        }

        // Network (every 1s via GetIfTable2)
        if cfg.has_widget("network") {
            if let Some((rx, tx)) = read_net_totals() {
                let now = Instant::now();
                if let Some((prx, ptx, pt)) = self.prev_net {
                    let dt = now.duration_since(pt).as_secs_f64();
                    if dt > 0.05 {
                        let drx = rx.saturating_sub(prx) as f64;
                        let dtx = tx.saturating_sub(ptx) as f64;
                        self.net_rx_kbps = (drx / 1024.0) / dt;
                        self.net_tx_kbps = (dtx / 1024.0) / dt;
                    }
                }
                self.prev_net = Some((rx, tx, now));
            }
        }

        // Volume scalar (every 1s, cached COM endpoint)
        if cfg.has_widget("volume") {
            self.refresh_volume();
        }

        // Clock & Date (every 1s)
        if cfg.has_widget("clock") {
            self.update_local_datetime();
        }
    }

    pub fn refresh_volume(&mut self) {
        if self.vol_ep.is_none() {
            self.vol_ep = audio::master_endpoint();
        }
        let read_ep = |ep: &IAudioEndpointVolume| -> Option<(f32, bool)> {
            unsafe {
                let v = ep.GetMasterVolumeLevelScalar().ok()? * 100.0;
                let m = ep.GetMute().ok()?.as_bool();
                Some((v, m))
            }
        };
        if let Some(ref ep) = self.vol_ep {
            if let Some((v, m)) = read_ep(ep) {
                self.volume_pct = v;
                self.volume_muted = m;
                return;
            }
        }
        // Device may have changed; re-acquire once
        self.vol_ep = audio::master_endpoint();
        if let Some(ref ep) = self.vol_ep {
            if let Some((v, m)) = read_ep(ep) {
                self.volume_pct = v;
                self.volume_muted = m;
            }
        }
    }

    pub fn refresh_clock(&mut self) {
        self.update_local_datetime();
    }

    fn update_local_datetime(&mut self) {
        unsafe {
            let st = GetLocalTime();
            self.clock = format_time_12h(st.wHour, st.wMinute);
            self.date = format_date_mdy(st.wMonth, st.wDay, st.wYear);
        }
    }
}

pub fn ms_until_next_minute(second: u16, millisecond: u16) -> u64 {
    let elapsed_ms = (second.min(59) as u64) * 1000 + (millisecond.min(999) as u64);
    (60_000u64.saturating_sub(elapsed_ms) + 15).max(20)
}

#[derive(Default)]
struct ClockWakeState {
    stop: bool,
    nudged: bool,
}

/// Wakes immediately at each minute rollover (:00.015) or when nudged by WM_TIMECHANGE/resume
/// so the bar clock switches minutes in lockstep with the Windows system clock without timer drift.
pub struct ClockWatcher {
    state: Arc<(Mutex<ClockWakeState>, Condvar)>,
}

impl ClockWatcher {
    pub fn start(on_tick: impl Fn() + Send + 'static) -> Self {
        let state = Arc::new((Mutex::new(ClockWakeState::default()), Condvar::new()));
        let bg = state.clone();

        thread::spawn(move || {
            let init = unsafe { GetLocalTime() };
            let mut last_key = (init.wYear, init.wMonth, init.wDay, init.wHour, init.wMinute);

            loop {
                let st = unsafe { GetLocalTime() };
                let cur_key = (st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute);
                if cur_key != last_key {
                    last_key = cur_key;
                    on_tick();
                }

                // Cap wait at 5s so minor NTP/system clock slews or missed power events self-heal fast
                let wait_ms = ms_until_next_minute(st.wSecond, st.wMilliseconds).min(5_000);
                let (lock, cvar) = &*bg;
                let Ok(mut guard) = lock.lock() else {
                    break;
                };
                if guard.stop {
                    break;
                }
                if !guard.nudged {
                    let res = cvar.wait_timeout(guard, Duration::from_millis(wait_ms));
                    let Ok((g, _)) = res else {
                        break;
                    };
                    guard = g;
                }
                if guard.stop {
                    break;
                }
                if guard.nudged {
                    guard.nudged = false;
                    // Force an immediate notification after timechange/resume
                    let now = unsafe { GetLocalTime() };
                    last_key = (now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute);
                    drop(guard);
                    on_tick();
                }
            }
        });

        Self { state }
    }

    pub fn nudge(&self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.nudged = true;
            cvar.notify_all();
        }
    }
}

impl Drop for ClockWatcher {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.stop = true;
            cvar.notify_all();
        }
    }
}

pub fn format_time_12h(hour: u16, minute: u16) -> String {
    let (h12, ampm) = match hour % 24 {
        0 => (12, "AM"),
        1..=11 => (hour % 24, "AM"),
        12 => (12, "PM"),
        h => (h - 12, "PM"),
    };
    format!("{:02}:{:02} {}", h12, minute, ampm)
}

pub fn format_date_mdy(month: u16, day: u16, year: u16) -> String {
    format!("{:02}/{:02}/{:04}", month, day, year)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_12_hour_ampm_clock() {
        assert_eq!(format_time_12h(0, 5), "12:05 AM");
        assert_eq!(format_time_12h(9, 30), "09:30 AM");
        assert_eq!(format_time_12h(12, 0), "12:00 PM");
        assert_eq!(format_time_12h(14, 4), "02:04 PM");
        assert_eq!(format_time_12h(23, 59), "11:59 PM");
        assert_eq!(format_date_mdy(12, 6, 2026), "12/06/2026");
        assert_eq!(format_date_mdy(1, 9, 2026), "01/09/2026");
        assert_eq!(ms_until_next_minute(0, 0), 60_015);
        assert_eq!(ms_until_next_minute(59, 990), 25);
        assert_eq!(ms_until_next_minute(30, 500), 29_515);
    }
}
