// temp.rs — Multi-source realtime CPU temperature reader + ACPI stuck-dummy filter + audit helper
//
// Sources checked in priority order:
//   1. HWiNFO64 Shared Memory (`Global\HWiNFO_SENS_SM2`) — with poll_time staleness & °F->°C handling
//   2. Core Temp Shared Memory (`CoreTempMappingObjectEx` / `CoreTempMappingObject` + Global\ variants)
//   3. MSI Afterburner Shared Memory (`MAHMSharedMemory`) — with timestamp staleness & °F->°C handling
//   4. AIDA64 Shared Memory (`AIDA64_SensorValues`)
//   5. LibreHardwareMonitor / OpenHardwareMonitor WMI (`root\LibreHardwareMonitor`, `root\OpenHardwareMonitor`)
//   6. LibreHardwareMonitor / OpenHardwareMonitor HTTP (`127.0.0.1:<port>/data.json`)
//   7. Windows PDH `\Thermal Zone Information(*)\High Precision Temperature` (or `\Temperature`)
//      with per-zone stuck/dummy BIOS ACPI filtering (suppresses frozen 28°C/30°C stubs).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::{w, BSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, VirtualQuery, FILE_MAP_READ,
    MEMORY_BASIC_INFORMATION,
};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
};
use windows::Win32::System::Variant::{
    VariantClear, VARIANT, VT_BSTR, VT_I2, VT_I4, VT_R4, VT_R8, VT_UI2, VT_UI4,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY,
};

use crate::config::CpuConfig;

const PDH_MORE_DATA: u32 = 0x8000_07D2;
const RPC_C_AUTHN_WINNT: u32 = 10;
const RPC_C_AUTHZ_NONE: u32 = 0;
const STALE_SHARED_MEM_SECS: i64 = 30;
const ACPI_STUCK_STREAK_LIMIT: u32 = 8; // ~16s unchanged -> treat as static BIOS stub

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TempSource {
    HwInfo,
    CoreTemp,
    Afterburner,
    Aida64,
    LibreHardwareMonitorWmi,
    OpenHardwareMonitorWmi,
    LibreHardwareMonitorHttp,
    AcpiPdh,
}

impl TempSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HwInfo => "HWiNFO64 Shared Memory",
            Self::CoreTemp => "Core Temp Shared Memory",
            Self::Afterburner => "MSI Afterburner Shared Memory",
            Self::Aida64 => "AIDA64 Shared Memory",
            Self::LibreHardwareMonitorWmi => "LibreHardwareMonitor (WMI)",
            Self::OpenHardwareMonitorWmi => "OpenHardwareMonitor (WMI)",
            Self::LibreHardwareMonitorHttp => "LibreHardwareMonitor (HTTP)",
            Self::AcpiPdh => "Windows ACPI Thermal Zone (PDH)",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TempReading {
    pub temp_c: f32,
    pub source: TempSource,
}

/// Non-blocking background temperature monitor so WMI / HTTP / PDH never stall the UI thread.
pub struct TempWatcher {
    data: Arc<Mutex<Option<TempReading>>>,
}

impl TempWatcher {
    pub fn start(cfg: CpuConfig) -> Self {
        let data: Arc<Mutex<Option<TempReading>>> = Arc::new(Mutex::new(None));
        let data_bg = data.clone();

        thread::spawn(move || {
            let com_owned = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };

            let mut wmi_lhm = WmiTempClient::new(r"root\LibreHardwareMonitor");
            let mut wmi_ohm = WmiTempClient::new(r"root\OpenHardwareMonitor");
            let mut pdh = PdhThermalReader::new();
            let mut acpi_filter = AcpiZoneFilter::new();
            let mut last_http_fail: Option<Instant> = None;

            loop {
                let reading = sample_all_sources(
                    &cfg,
                    &mut wmi_lhm,
                    &mut wmi_ohm,
                    &mut pdh,
                    &mut acpi_filter,
                    &mut last_http_fail,
                );
                if let Ok(mut guard) = data_bg.lock() {
                    *guard = reading;
                }
                thread::sleep(Duration::from_secs(2));
            }

            #[allow(unreachable_code)]
            if com_owned {
                unsafe { CoUninitialize() };
            }
        });

        Self { data }
    }

    pub fn snapshot(&self) -> Option<TempReading> {
        self.data.lock().ok().and_then(|g| *g)
    }
}

fn sample_all_sources(
    cfg: &CpuConfig,
    wmi_lhm: &mut WmiTempClient,
    wmi_ohm: &mut WmiTempClient,
    pdh: &mut PdhThermalReader,
    acpi_filter: &mut AcpiZoneFilter,
    last_http_fail: &mut Option<Instant>,
) -> Option<TempReading> {
    // 1–4: Fast zero-overhead shared memory sources
    if let Some(t) = read_hwinfo_temp() {
        return Some(TempReading {
            temp_c: t,
            source: TempSource::HwInfo,
        });
    }
    if let Some(t) = read_coretemp() {
        return Some(TempReading {
            temp_c: t,
            source: TempSource::CoreTemp,
        });
    }
    if let Some(t) = read_afterburner_temp() {
        return Some(TempReading {
            temp_c: t,
            source: TempSource::Afterburner,
        });
    }
    if let Some(t) = read_aida64_temp() {
        return Some(TempReading {
            temp_c: t,
            source: TempSource::Aida64,
        });
    }

    // 5: LibreHardwareMonitor / OpenHardwareMonitor WMI (auto-backoff when absent)
    if let Some(t) = wmi_lhm.sample() {
        return Some(TempReading {
            temp_c: t,
            source: TempSource::LibreHardwareMonitorWmi,
        });
    }
    if let Some(t) = wmi_ohm.sample() {
        return Some(TempReading {
            temp_c: t,
            source: TempSource::OpenHardwareMonitorWmi,
        });
    }

    // 6: LibreHardwareMonitor / OpenHardwareMonitor HTTP JSON (optional, with 15s backoff on failure)
    if cfg.lhm_http_port != 0 {
        let should_probe = last_http_fail
            .map(|t| t.elapsed() >= Duration::from_secs(15))
            .unwrap_or(true);
        if should_probe {
            if let Some(t) = read_lhm_http_temp(cfg.lhm_http_port) {
                *last_http_fail = None;
                return Some(TempReading {
                    temp_c: t,
                    source: TempSource::LibreHardwareMonitorHttp,
                });
            } else {
                *last_http_fail = Some(Instant::now());
            }
        }
    }

    // 7: Windows PDH ACPI Thermal Zone fallback (strictly filtered against stuck/dummy BIOS zones)
    if cfg.acpi_fallback {
        let zones = pdh.sample_zones();
        if let Some(t) = acpi_filter.evaluate(&zones) {
            return Some(TempReading {
                temp_c: t,
                source: TempSource::AcpiPdh,
            });
        }
    }

    None
}

/// Produce a human-readable diagnostic audit of every CPU temperature source on this machine.
pub fn run_audit_report(cfg: &CpuConfig) -> String {
    let com_owned = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };

    let mut out = String::new();
    out.push_str("=== RustBar CPU Temperature Sensor Audit ===\n\n");

    let hw = read_hwinfo_temp();
    out.push_str(&format!("1. HWiNFO64 (Global\\HWiNFO_SENS_SM2): {}\n", fmt_opt(hw)));

    let ct = read_coretemp();
    out.push_str(&format!("2. Core Temp (CoreTempMappingObject*): {}\n", fmt_opt(ct)));

    let ab = read_afterburner_temp();
    out.push_str(&format!("3. MSI Afterburner (MAHMSharedMemory): {}\n", fmt_opt(ab)));

    let aida = read_aida64_temp();
    out.push_str(&format!("4. AIDA64 (AIDA64_SensorValues): {}\n", fmt_opt(aida)));

    let mut wmi_lhm = WmiTempClient::new(r"root\LibreHardwareMonitor");
    let lhm_wmi = wmi_lhm.sample();
    out.push_str(&format!("5. LibreHardwareMonitor WMI: {}\n", fmt_opt(lhm_wmi)));

    let mut wmi_ohm = WmiTempClient::new(r"root\OpenHardwareMonitor");
    let ohm_wmi = wmi_ohm.sample();
    out.push_str(&format!("6. OpenHardwareMonitor WMI: {}\n", fmt_opt(ohm_wmi)));

    let lhm_http = if cfg.lhm_http_port != 0 {
        read_lhm_http_temp(cfg.lhm_http_port)
    } else {
        None
    };
    out.push_str(&format!(
        "7. LibreHardwareMonitor HTTP (127.0.0.1:{}): {}\n",
        cfg.lhm_http_port,
        fmt_opt(lhm_http)
    ));

    let mut pdh = PdhThermalReader::new();
    let zones = pdh.sample_zones();
    out.push_str("\n8. Windows ACPI PDH Thermal Zones:\n");
    if zones.is_empty() {
        out.push_str("   (no valid thermal zones returned)\n");
    } else {
        for (name, c) in &zones {
            let tag = if is_known_acpi_dummy(*c) {
                " [SUSPECTED STATIC BIOS ACPI DUMMY — auto-suppressed until value changes]"
            } else {
                ""
            };
            out.push_str(&format!("   - {name}: {c:.2}°C{tag}\n"));
        }
    }

    let mut acpi_filter = AcpiZoneFilter::new();
    let mut last_http_fail = None;
    let active = sample_all_sources(
        cfg,
        &mut wmi_lhm,
        &mut wmi_ohm,
        &mut pdh,
        &mut acpi_filter,
        &mut last_http_fail,
    );
    out.push_str("\nSelected Active Reading:\n");
    match active {
        Some(r) => out.push_str(&format!("   {:.1}°C via {}\n", r.temp_c, r.source.as_str())),
        None => out.push_str(
            "   None (no live CPU DTS provider active; static ACPI dummy suppressed)\n\
             Tip: Run LibreHardwareMonitor, Core Temp, MSI Afterburner, or HWiNFO64 (Shared Memory ON) for live CPU DTS temps.\n",
        ),
    }

    if com_owned {
        unsafe { CoUninitialize() };
    }
    out
}

fn fmt_opt(v: Option<f32>) -> String {
    match v {
        Some(c) => format!("{c:.1}°C"),
        None => "not available".into(),
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn valid_cpu_temp(c: f32) -> bool {
    c.is_finite() && (5.0..=125.0).contains(&c)
}

fn cstr_slice(bytes: &[u8]) -> &str {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).unwrap_or("")
}

/// Shared CPU temperature label priority scorer (0 = ignore / non-CPU, 4 = highest priority CPU package/die).
fn score_cpu_temp_label(raw_label: &str) -> u8 {
    let lbl = raw_label.trim().to_ascii_lowercase();
    if lbl.is_empty() {
        return 0;
    }
    // Reject obvious non-CPU sensors (GPU, VRM, chipset, RAM, storage, ambient, motherboard, coolant)
    for bad in [
        "gpu",
        "vrm",
        "pch",
        "chipset",
        "dimm",
        "memory",
        "ram",
        "nvme",
        "ssd",
        "hdd",
        "drive",
        "disk",
        "battery",
        "ambient",
        "motherboard",
        "mainboard",
        "mos",
        "vr ",
        "water",
        "liquid",
        "coolant",
        "psu",
        "pci",
        "aux",
        "hotspot",
        "hot spot",
        "distance to tjmax",
        "tjmax",
        "limit",
        "offset",
    ] {
        if lbl.contains(bad) {
            return 0;
        }
    }

    if lbl.contains("cpu package")
        || lbl.contains("tctl/tdie")
        || lbl.contains("core max")
        || lbl.contains("cpu die (average)")
        || lbl.contains("cpu (tdie)")
        || lbl.contains("package/ring")
        || lbl.contains("cpu ccd1 (tdie)")
    {
        4
    } else if lbl.contains("core average")
        || lbl.contains("core temperatures")
        || lbl.contains("cpu temperature")
        || lbl.contains("cpu ccd")
        || lbl.contains("cpu core")
        || lbl.contains("cpu (")
        || lbl == "package"
    {
        3
    } else if lbl.contains("core #0")
        || lbl.contains("p-core 0")
        || lbl.contains("core temp")
        || lbl == "cpu"
        || lbl.starts_with("cpu1 ")
    {
        2
    } else if lbl.contains("core #")
        || lbl.contains("p-core ")
        || lbl.contains("e-core ")
        || (lbl.starts_with("cpu") && lbl.contains("temp"))
    {
        1
    } else {
        0
    }
}

// ───────────────────── Shared Memory Helpers ─────────────────────

fn read_mapped_bytes<F, R>(name: PCWSTR, min_len: usize, f: F) -> Option<R>
where
    F: FnOnce(&[u8]) -> Option<R>,
{
    unsafe {
        let h = OpenFileMappingW(FILE_MAP_READ.0, false, name).ok()?;
        let view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, min_len);
        if view.Value.is_null() {
            let _ = CloseHandle(h);
            return None;
        }
        let slice = std::slice::from_raw_parts(view.Value as *const u8, min_len);
        let res = f(slice);
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(h);
        res
    }
}

fn read_mapped_whole<F, R>(name: PCWSTR, max_len: usize, f: F) -> Option<R>
where
    F: FnOnce(&[u8]) -> Option<R>,
{
    unsafe {
        let h = OpenFileMappingW(FILE_MAP_READ.0, false, name).ok()?;
        let view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, 0);
        if view.Value.is_null() {
            let _ = CloseHandle(h);
            return None;
        }
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        let queried = VirtualQuery(
            Some(view.Value as *const core::ffi::c_void),
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        );
        let len = if queried != 0 {
            mbi.RegionSize.min(max_len)
        } else {
            0
        };
        let res = if len > 0 {
            let slice = std::slice::from_raw_parts(view.Value as *const u8, len);
            f(slice)
        } else {
            None
        };
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(h);
        res
    }
}

// ───────────────────── 1. HWiNFO64 Shared Memory ─────────────────────

fn read_hwinfo_temp() -> Option<f32> {
    unsafe {
        let h = OpenFileMappingW(FILE_MAP_READ.0, false, w!(r"Global\HWiNFO_SENS_SM2")).ok()?;
        let hdr_view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, 44);
        if hdr_view.Value.is_null() {
            let _ = CloseHandle(h);
            return None;
        }
        let hdr = std::slice::from_raw_parts(hdr_view.Value as *const u8, 44);
        let sig = u32::from_le_bytes(hdr[0..4].try_into().unwrap_or([0; 4]));
        let poll_time = i64::from_le_bytes(hdr[12..20].try_into().unwrap_or([0; 8]));
        let off = u32::from_le_bytes(hdr[32..36].try_into().unwrap_or([0; 4])) as usize;
        let elem_sz = u32::from_le_bytes(hdr[36..40].try_into().unwrap_or([0; 4])) as usize;
        let num = u32::from_le_bytes(hdr[40..44].try_into().unwrap_or([0; 4])) as usize;
        let _ = UnmapViewOfFile(hdr_view);

        // "HWiS" = 0x53695748
        if sig != 0x5369_5748 || elem_sz < 292 || num == 0 || num > 4096 {
            let _ = CloseHandle(h);
            return None;
        }
        // Reject stale HWiNFO shared memory (e.g. HWiNFO Free 12-hour shared-memory timeout)
        if poll_time > 0 {
            let now = unix_now_secs();
            if now > 0 && (now - poll_time).abs() > STALE_SHARED_MEM_SECS {
                let _ = CloseHandle(h);
                return None;
            }
        }

        let total = off.saturating_add(elem_sz.saturating_mul(num));
        if total > 4 * 1024 * 1024 {
            let _ = CloseHandle(h);
            return None;
        }
        let full_view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, total);
        if full_view.Value.is_null() {
            let _ = CloseHandle(h);
            return None;
        }
        let buf = std::slice::from_raw_parts(full_view.Value as *const u8, total);
        let res = parse_hwinfo_readings(buf, off, elem_sz, num);
        let _ = UnmapViewOfFile(full_view);
        let _ = CloseHandle(h);
        res
    }
}

fn parse_hwinfo_readings(buf: &[u8], off: usize, elem_sz: usize, num: usize) -> Option<f32> {
    let mut best_priority = 0u8;
    let mut best_temp: Option<f32> = None;

    for i in 0..num {
        let base = off + i * elem_sz;
        if base + 292 > buf.len() {
            break;
        }
        let kind = u32::from_le_bytes(buf[base..base + 4].try_into().unwrap_or([0; 4]));
        if kind != 1 {
            // 1 = SENSOR_TYPE_TEMP
            continue;
        }
        let mut val =
            f64::from_le_bytes(buf[base + 284..base + 292].try_into().unwrap_or([0; 8])) as f32;
        if !val.is_finite() {
            continue;
        }
        // Convert °F -> °C if user configured HWiNFO64 to Fahrenheit
        let unit = cstr_slice(&buf[base + 268..base + 284]);
        if unit.contains('F') || unit.contains('f') {
            val = (val - 32.0) * (5.0 / 9.0);
        }
        if !valid_cpu_temp(val) {
            continue;
        }
        let lbl_orig = cstr_slice(&buf[base + 12..base + 140]);
        let lbl_user = cstr_slice(&buf[base + 140..base + 268]);
        let prio = score_cpu_temp_label(lbl_orig).max(score_cpu_temp_label(lbl_user));
        if prio > best_priority {
            best_priority = prio;
            best_temp = Some(val);
        } else if prio == best_priority && prio > 0 {
            best_temp = Some(best_temp.map_or(val, |p| p.max(val)));
        }
    }
    best_temp
}

// ───────────────────── 2. Core Temp Shared Memory ─────────────────────

fn read_coretemp() -> Option<f32> {
    const MIN_LEN: usize = 2686;
    read_mapped_bytes(w!("CoreTempMappingObjectEx"), MIN_LEN, parse_coretemp_bytes)
        .or_else(|| read_mapped_bytes(w!("CoreTempMappingObject"), MIN_LEN, parse_coretemp_bytes))
        .or_else(|| {
            read_mapped_bytes(
                w!(r"Global\CoreTempMappingObjectEx"),
                MIN_LEN,
                parse_coretemp_bytes,
            )
        })
        .or_else(|| {
            read_mapped_bytes(
                w!(r"Global\CoreTempMappingObject"),
                MIN_LEN,
                parse_coretemp_bytes,
            )
        })
}

fn parse_coretemp_bytes(buf: &[u8]) -> Option<f32> {
    if buf.len() < 2686 {
        return None;
    }
    let rd_u32 = |off: usize| -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap_or([0; 4]))
    };
    let rd_f32 = |off: usize| -> f32 {
        f32::from_le_bytes(buf[off..off + 4].try_into().unwrap_or([0; 4]))
    };
    let core_cnt = (rd_u32(1536) as usize).min(256);
    if core_cnt == 0 {
        return None;
    }
    let tj_max = rd_u32(1024) as f32;
    let is_f = buf[2684] != 0;
    let is_delta = buf[2685] != 0;

    let mut max_c: Option<f32> = None;
    for i in 0..core_cnt {
        let mut t = rd_f32(1544 + i * 4);
        if !t.is_finite() {
            continue;
        }
        if is_delta {
            if tj_max > 50.0 {
                t = tj_max - t;
            } else {
                continue;
            }
        }
        if is_f {
            t = (t - 32.0) * (5.0 / 9.0);
        }
        if valid_cpu_temp(t) {
            max_c = Some(max_c.map_or(t, |prev| prev.max(t)));
        }
    }
    max_c
}

// ───────────────────── 3. MSI Afterburner Shared Memory ─────────────────────

fn read_afterburner_temp() -> Option<f32> {
    unsafe {
        let h = OpenFileMappingW(FILE_MAP_READ.0, false, w!("MAHMSharedMemory")).ok()?;
        let hdr_view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, 24);
        if hdr_view.Value.is_null() {
            let _ = CloseHandle(h);
            return None;
        }
        let hdr = std::slice::from_raw_parts(hdr_view.Value as *const u8, 24);
        let sig = u32::from_le_bytes(hdr[0..4].try_into().unwrap_or([0; 4]));
        let hdr_sz = u32::from_le_bytes(hdr[8..12].try_into().unwrap_or([0; 4])) as usize;
        let num = u32::from_le_bytes(hdr[12..16].try_into().unwrap_or([0; 4])) as usize;
        let entry_sz = u32::from_le_bytes(hdr[16..20].try_into().unwrap_or([0; 4])) as usize;
        let ts = u32::from_le_bytes(hdr[20..24].try_into().unwrap_or([0; 4])) as i64;
        let _ = UnmapViewOfFile(hdr_view);

        // 'MAHM' = 0x4D41484D
        if sig != 0x4D41_484D || hdr_sz < 24 || entry_sz < 1304 || num == 0 || num > 2048 {
            let _ = CloseHandle(h);
            return None;
        }
        if ts > 0 {
            let now = unix_now_secs();
            if now > 0 && (now - ts).abs() > STALE_SHARED_MEM_SECS {
                let _ = CloseHandle(h);
                return None;
            }
        }

        let total = hdr_sz.saturating_add(entry_sz.saturating_mul(num));
        if total > 4 * 1024 * 1024 {
            let _ = CloseHandle(h);
            return None;
        }
        let full_view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, total);
        if full_view.Value.is_null() {
            let _ = CloseHandle(h);
            return None;
        }
        let buf = std::slice::from_raw_parts(full_view.Value as *const u8, total);
        let res = parse_afterburner_entries(buf, hdr_sz, entry_sz, num);
        let _ = UnmapViewOfFile(full_view);
        let _ = CloseHandle(h);
        res
    }
}

fn parse_afterburner_entries(
    buf: &[u8],
    hdr_sz: usize,
    entry_sz: usize,
    num: usize,
) -> Option<f32> {
    let mut best_prio = 0u8;
    let mut best_temp: Option<f32> = None;

    for i in 0..num {
        let base = hdr_sz + i * entry_sz;
        if base + 1304 > buf.len() {
            break;
        }
        let mut val =
            f32::from_le_bytes(buf[base + 1300..base + 1304].try_into().unwrap_or([0; 4]));
        if !val.is_finite() {
            continue;
        }
        let units = cstr_slice(&buf[base + 260..base + 520]);
        if units.contains('F') || units.contains('f') {
            val = (val - 32.0) * (5.0 / 9.0);
        }
        if !valid_cpu_temp(val) {
            continue;
        }

        let name = cstr_slice(&buf[base..base + 260]);
        let src_id = if entry_sz >= 1324 && base + 1324 <= buf.len() {
            u32::from_le_bytes(buf[base + 1320..base + 1324].try_into().unwrap_or([0; 4]))
        } else {
            0
        };

        let prio = if src_id == 0x80 && name.eq_ignore_ascii_case("cpu temperature") {
            4
        } else if src_id == 0x80 {
            3
        } else {
            score_cpu_temp_label(name)
        };

        if prio > best_prio {
            best_prio = prio;
            best_temp = Some(val);
        } else if prio == best_prio && prio > 0 {
            best_temp = Some(best_temp.map_or(val, |p| p.max(val)));
        }
    }
    best_temp
}

// ───────────────────── 4. AIDA64 Shared Memory ─────────────────────

fn read_aida64_temp() -> Option<f32> {
    read_mapped_whole(w!("AIDA64_SensorValues"), 256 * 1024, |buf| {
        parse_aida64_xml(cstr_slice(buf))
    })
}

fn parse_aida64_xml(xml: &str) -> Option<f32> {
    let mut best_prio = 0u8;
    let mut best_temp: Option<f32> = None;
    let mut rest = xml;

    while let Some(start) = rest.find("<temp>") {
        let after = &rest[start + 6..];
        let Some(end) = after.find("</temp>") else {
            break;
        };
        let block = &after[..end];
        rest = &after[end + 7..];

        let id = xml_tag(block, "id").unwrap_or("");
        let label = xml_tag(block, "label").unwrap_or("");
        let Some(val_str) = xml_tag(block, "value") else {
            continue;
        };
        let Ok(val) = val_str.trim().replace(',', ".").parse::<f32>() else {
            continue;
        };
        if !valid_cpu_temp(val) {
            continue;
        }

        let id_up = id.to_ascii_uppercase();
        let prio = if id_up == "TCPUPKG" || id_up == "TCPUCCD1" {
            4
        } else if id_up == "TCPU" || id_up == "TCPUDIODE" {
            3
        } else if id_up.starts_with("TCC-") {
            2
        } else {
            score_cpu_temp_label(label)
        };

        if prio > best_prio {
            best_prio = prio;
            best_temp = Some(val);
        } else if prio == best_prio && prio > 0 {
            best_temp = Some(best_temp.map_or(val, |p| p.max(val)));
        }
    }
    best_temp
}

fn xml_tag<'a>(src: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = src.find(&open)? + open.len();
    let e = src[s..].find(&close)?;
    Some(&src[s..s + e])
}

// ───────────────────── 5. LibreHardwareMonitor / OpenHardwareMonitor WMI ─────────────────────

struct WmiTempClient {
    namespace: &'static str,
    svc: Option<IWbemServices>,
    last_connect_fail: Option<Instant>,
}

impl WmiTempClient {
    fn new(namespace: &'static str) -> Self {
        Self {
            namespace,
            svc: None,
            last_connect_fail: None,
        }
    }

    fn connect(&mut self) -> Option<&IWbemServices> {
        if self.svc.is_some() {
            return self.svc.as_ref();
        }
        if let Some(t) = self.last_connect_fail {
            if t.elapsed() < Duration::from_secs(15) {
                return None;
            }
        }
        unsafe {
            let loc: IWbemLocator =
                match CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) {
                    Ok(l) => l,
                    Err(_) => {
                        self.last_connect_fail = Some(Instant::now());
                        return None;
                    }
                };
            let ns = BSTR::from(self.namespace);
            let empty = BSTR::new();
            let svc = match loc.ConnectServer(&ns, &empty, &empty, &empty, 0, &empty, None) {
                Ok(s) => s,
                Err(_) => {
                    self.last_connect_fail = Some(Instant::now());
                    return None;
                }
            };
            let _ = CoSetProxyBlanket(
                &svc,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            );
            self.last_connect_fail = None;
            self.svc = Some(svc);
            self.svc.as_ref()
        }
    }

    fn sample(&mut self) -> Option<f32> {
        let svc = self.connect()?.clone();
        match query_lhm_wmi_cpu_temp(&svc) {
            Ok(opt) => opt,
            Err(_) => {
                // Provider disconnected or restarted; drop handle and backoff briefly
                self.svc = None;
                self.last_connect_fail = Some(Instant::now());
                None
            }
        }
    }
}

fn query_lhm_wmi_cpu_temp(svc: &IWbemServices) -> windows::core::Result<Option<f32>> {
    unsafe {
        let wql = BSTR::from("WQL");
        let query =
            BSTR::from("SELECT Name, Identifier, Value FROM Sensor WHERE SensorType='Temperature'");
        let enumerator = svc.ExecQuery(
            &wql,
            &query,
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        )?;

        let mut best_prio = 0u8;
        let mut best_temp: Option<f32> = None;

        loop {
            let mut objs: [Option<IWbemClassObject>; 1] = [None];
            let mut returned = 0u32;
            let hr = enumerator.Next(2000, &mut objs, &mut returned);
            if hr.is_err() || returned == 0 {
                break;
            }
            let Some(obj) = objs[0].take() else {
                break;
            };

            let ident = wmi_get_string(&obj, w!("Identifier")).unwrap_or_default();
            let ident_low = ident.to_ascii_lowercase();
            if !(ident_low.contains("/intelcpu/")
                || ident_low.contains("/amdcpu/")
                || ident_low.contains("/cpu/"))
            {
                continue;
            }

            let Some(val) = wmi_get_f32(&obj, w!("Value")) else {
                continue;
            };
            if !valid_cpu_temp(val) {
                continue;
            }

            let name = wmi_get_string(&obj, w!("Name")).unwrap_or_default();
            // Identifier already confirms CPU hardware, so fall back to prio 1 if label is generic
            let prio = score_cpu_temp_label(&name).max(1);
            if prio > best_prio {
                best_prio = prio;
                best_temp = Some(val);
            } else if prio == best_prio {
                best_temp = Some(best_temp.map_or(val, |p| p.max(val)));
            }
        }

        Ok(best_temp)
    }
}

unsafe fn wmi_get_string(obj: &IWbemClassObject, prop: PCWSTR) -> Option<String> {
    unsafe {
        let mut v = VARIANT::default();
        if obj.Get(prop, 0, &mut v, None, None).is_err() {
            return None;
        }
        let out = if v.Anonymous.Anonymous.vt == VT_BSTR {
            let b: &BSTR = &*v.Anonymous.Anonymous.Anonymous.bstrVal;
            Some(b.to_string())
        } else {
            None
        };
        let _ = VariantClear(&mut v);
        out
    }
}

unsafe fn wmi_get_f32(obj: &IWbemClassObject, prop: PCWSTR) -> Option<f32> {
    unsafe {
        let mut v = VARIANT::default();
        if obj.Get(prop, 0, &mut v, None, None).is_err() {
            return None;
        }
        let vt = v.Anonymous.Anonymous.vt;
        let out = if vt == VT_R4 {
            Some(v.Anonymous.Anonymous.Anonymous.fltVal)
        } else if vt == VT_R8 {
            Some(v.Anonymous.Anonymous.Anonymous.dblVal as f32)
        } else if vt == VT_I4 {
            Some(v.Anonymous.Anonymous.Anonymous.lVal as f32)
        } else if vt == VT_UI4 {
            Some(v.Anonymous.Anonymous.Anonymous.ulVal as f32)
        } else if vt == VT_I2 {
            Some(v.Anonymous.Anonymous.Anonymous.iVal as f32)
        } else if vt == VT_UI2 {
            Some(v.Anonymous.Anonymous.Anonymous.uiVal as f32)
        } else {
            None
        };
        let _ = VariantClear(&mut v);
        out
    }
}

// ───────────────────── 6. LibreHardwareMonitor / OHM HTTP JSON ─────────────────────

fn read_lhm_http_temp(port: u16) -> Option<f32> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(120)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(350)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let req = format!(
        "GET /data.json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;

    let mut raw = Vec::with_capacity(64 * 1024);
    let mut chunk = [0u8; 8192];
    const MAX_BYTES: usize = 512 * 1024;
    while raw.len() < MAX_BYTES {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    let body_start = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)?;
    let body = std::str::from_utf8(&raw[body_start..]).ok()?;
    parse_lhm_http_json(body)
}

fn parse_lhm_http_json(json: &str) -> Option<f32> {
    let mut best_prio = 0u8;
    let mut best_temp: Option<f32> = None;
    let bytes = json.as_bytes();
    let mut pos = 0usize;

    while let Some(rel) = json[pos..].find("\"SensorId\"") {
        let key_pos = pos + rel;
        pos = key_pos + 10;

        // Locate enclosing leaf JSON object `{ ... }`
        let Some(obj_start) = json[..key_pos].rfind('{') else {
            continue;
        };
        let mut depth = 0i32;
        let mut in_str = false;
        let mut esc = false;
        let mut obj_end = None;
        for (idx, &b) in bytes[obj_start..].iter().enumerate() {
            if in_str {
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == b'"' {
                    in_str = false;
                }
                continue;
            }
            match b {
                b'"' => in_str = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        obj_end = Some(obj_start + idx + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(obj_end) = obj_end else {
            continue;
        };
        let obj = &json[obj_start..obj_end];
        let Some(sensor_id) = json_str_field(obj, "SensorId") else {
            continue;
        };
        let sid_low = sensor_id.to_ascii_lowercase();
        if !(sid_low.contains("/intelcpu/") || sid_low.contains("/amdcpu/") || sid_low.contains("/cpu/"))
            || !sid_low.contains("/temperature/")
        {
            continue;
        }

        let Some(val_str) = json_str_field(obj, "Value") else {
            continue;
        };
        let Some(val) = parse_temp_value_str(&val_str) else {
            continue;
        };
        if !valid_cpu_temp(val) {
            continue;
        }
        let text = json_str_field(obj, "Text").unwrap_or_default();
        let prio = score_cpu_temp_label(&text).max(1);
        if prio > best_prio {
            best_prio = prio;
            best_temp = Some(val);
        } else if prio == best_prio {
            best_temp = Some(best_temp.map_or(val, |p| p.max(val)));
        }
    }
    best_temp
}

fn json_str_field(obj: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = obj.find(&needle)? + needle.len();
    let rest = obj[start..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else if c == '"' {
            return Some(out);
        } else {
            out.push(c);
        }
    }
    None
}

fn parse_temp_value_str(s: &str) -> Option<f32> {
    let mut num = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' || ch == ',' || (ch == '-' && num.is_empty()) {
            num.push(if ch == ',' { '.' } else { ch });
        } else if !num.is_empty() {
            break;
        }
    }
    let mut v: f32 = num.parse().ok()?;
    if s.contains('F') || s.contains('f') {
        v = (v - 32.0) * (5.0 / 9.0);
    }
    Some(v)
}

// ───────────────────── 7. Windows PDH ACPI Thermal Zone + Stuck Filter ─────────────────────

struct PdhThermalReader {
    query: Option<PDH_HQUERY>,
    counter: PDH_HCOUNTER,
    buf: Vec<PDH_FMT_COUNTERVALUE_ITEM_W>,
}

impl PdhThermalReader {
    fn new() -> Self {
        let mut query = None;
        let mut counter = PDH_HCOUNTER::default();
        unsafe {
            let mut q = PDH_HQUERY::default();
            if PdhOpenQueryW(None, 0, &mut q) == 0 {
                let added = PdhAddEnglishCounterW(
                    q,
                    w!(r"\Thermal Zone Information(*)\High Precision Temperature"),
                    0,
                    &mut counter,
                ) == 0
                    || PdhAddEnglishCounterW(
                        q,
                        w!(r"\Thermal Zone Information(*)\Temperature"),
                        0,
                        &mut counter,
                    ) == 0;
                if added {
                    let _ = PdhCollectQueryData(q);
                    query = Some(q);
                } else {
                    let _ = PdhCloseQuery(q);
                }
            }
        }
        Self {
            query,
            counter,
            buf: Vec::new(),
        }
    }

    fn sample_zones(&mut self) -> Vec<(String, f32)> {
        let Some(q) = self.query else {
            return Vec::new();
        };
        unsafe {
            if PdhCollectQueryData(q) != 0 {
                return Vec::new();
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
                return Vec::new();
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
                return Vec::new();
            }

            let mut out = Vec::with_capacity(count as usize);
            for (idx, item) in self.buf.iter().take(count as usize).enumerate() {
                if item.FmtValue.CStatus != 0 {
                    continue;
                }
                let raw = item.FmtValue.Anonymous.doubleValue;
                let c = if raw > 1000.0 {
                    (raw / 10.0 - 273.15) as f32
                } else if raw > 150.0 {
                    (raw - 273.15) as f32
                } else {
                    raw as f32
                };
                if valid_cpu_temp(c) {
                    let name = if !item.szName.0.is_null() {
                        PWSTR(item.szName.0)
                            .to_string()
                            .unwrap_or_else(|_| format!("zone_{idx}"))
                    } else {
                        format!("zone_{idx}")
                    };
                    out.push((name, c));
                }
            }
            out
        }
    }
}

impl Drop for PdhThermalReader {
    fn drop(&mut self) {
        if let Some(q) = self.query.take() {
            unsafe {
                let _ = PdhCloseQuery(q);
            }
        }
    }
}

/// Well-known hardcoded ACPI BIOS stub temperatures in tenths of Kelvin:
/// - 2900 dK = 16.85°C
/// - 3010 dK = 27.85°C (common Intel desktop stub -> 28°C)
/// - 3030 dK = 29.85°C / 3031 dK = 29.95°C / 3032 dK = 30.05°C (classic stuck 30°C stub)
fn is_known_acpi_dummy(c: f32) -> bool {
    const STUBS: [f32; 5] = [16.85, 27.85, 29.85, 29.95, 30.05];
    STUBS.iter().any(|&s| (c - s).abs() < 0.06)
}

#[derive(Clone, Debug)]
struct ZoneTrack {
    first_c: f32,
    last_c: f32,
    ever_changed: bool,
    same_streak: u32,
}

struct AcpiZoneFilter {
    zones: HashMap<String, ZoneTrack>,
}

impl AcpiZoneFilter {
    fn new() -> Self {
        Self {
            zones: HashMap::new(),
        }
    }

    fn evaluate(&mut self, samples: &[(String, f32)]) -> Option<f32> {
        let mut live_max: Option<f32> = None;
        let mut candidate_max: Option<f32> = None;

        for (name, temp_c) in samples {
            let c = *temp_c;
            let track = self.zones.entry(name.clone()).or_insert(ZoneTrack {
                first_c: c,
                last_c: c,
                ever_changed: false,
                same_streak: 0,
            });

            if (c - track.last_c).abs() >= 0.08 || (c - track.first_c).abs() >= 0.08 {
                track.ever_changed = true;
                track.same_streak = 0;
            } else {
                track.same_streak = track.same_streak.saturating_add(1);
            }
            track.last_c = c;

            if track.ever_changed {
                live_max = Some(live_max.map_or(c, |p| p.max(c)));
            } else if !is_known_acpi_dummy(c) && track.same_streak < ACPI_STUCK_STREAK_LIMIT {
                candidate_max = Some(candidate_max.map_or(c, |p| p.max(c)));
            }
        }

        // Strongly prefer zones proven to move in realtime; suppress static/dummy BIOS zones
        live_max.or(candidate_max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_coretemp_celsius_fahrenheit_and_delta_guard() {
        let mut buf = vec![0u8; 2686];
        buf[1536..1540].copy_from_slice(&4u32.to_le_bytes());
        buf[1544..1548].copy_from_slice(&48.0f32.to_le_bytes());
        buf[1548..1552].copy_from_slice(&53.5f32.to_le_bytes());
        buf[1552..1556].copy_from_slice(&51.0f32.to_le_bytes());
        buf[1556..1560].copy_from_slice(&49.0f32.to_le_bytes());
        assert_eq!(parse_coretemp_bytes(&buf), Some(53.5));

        buf[2684] = 1; // Fahrenheit
        buf[1548..1552].copy_from_slice(&140.0f32.to_le_bytes()); // 60.0 C
        assert!((parse_coretemp_bytes(&buf).unwrap() - 60.0).abs() < 0.01);

        // Delta mode with missing TjMax (0) must be ignored instead of returning bogus delta
        buf[2684] = 0;
        buf[2685] = 1;
        buf[1024..1028].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse_coretemp_bytes(&buf), None);

        // Delta mode with valid TjMax = 100 and delta = 42 -> 58°C
        buf[1024..1028].copy_from_slice(&100u32.to_le_bytes());
        buf[1544..1548].copy_from_slice(&42.0f32.to_le_bytes());
        buf[1548..1552].copy_from_slice(&45.0f32.to_le_bytes());
        buf[1552..1556].copy_from_slice(&47.0f32.to_le_bytes());
        buf[1556..1560].copy_from_slice(&50.0f32.to_le_bytes());
        assert_eq!(parse_coretemp_bytes(&buf), Some(58.0));
    }

    #[test]
    fn parses_hwinfo_prefers_cpu_package_and_converts_fahrenheit() {
        let elem_sz = 316usize;
        let off = 44usize;
        let mut buf = vec![0u8; off + elem_sz * 3];
        // Element 0: GPU Core = 72.0 C (must be excluded)
        let e0 = off;
        buf[e0..e0 + 4].copy_from_slice(&1u32.to_le_bytes());
        buf[e0 + 12..e0 + 20].copy_from_slice(b"GPU Core");
        buf[e0 + 268..e0 + 269].copy_from_slice(b"C");
        buf[e0 + 284..e0 + 292].copy_from_slice(&72.0f64.to_le_bytes());
        // Element 1: Core #0 = 51.0 C
        let e1 = off + elem_sz;
        buf[e1..e1 + 4].copy_from_slice(&1u32.to_le_bytes());
        buf[e1 + 12..e1 + 19].copy_from_slice(b"Core #0");
        buf[e1 + 268..e1 + 269].copy_from_slice(b"C");
        buf[e1 + 284..e1 + 292].copy_from_slice(&51.0f64.to_le_bytes());
        // Element 2: CPU Package = 132.8 F (56.0 C)
        let e2 = off + elem_sz * 2;
        buf[e2..e2 + 4].copy_from_slice(&1u32.to_le_bytes());
        buf[e2 + 12..e2 + 23].copy_from_slice(b"CPU Package");
        buf[e2 + 268..e2 + 269].copy_from_slice(b"F");
        buf[e2 + 284..e2 + 292].copy_from_slice(&132.8f64.to_le_bytes());

        let t = parse_hwinfo_readings(&buf, off, elem_sz, 3).unwrap();
        assert!((t - 56.0).abs() < 0.05);
    }

    #[test]
    fn parses_afterburner_cpu_temperature() {
        let hdr_sz = 32usize;
        let entry_sz = 1324usize;
        let mut buf = vec![0u8; hdr_sz + entry_sz * 2];
        // Entry 0: GPU temperature = 68.0 C
        let e0 = hdr_sz;
        buf[e0..e0 + 15].copy_from_slice(b"GPU temperature");
        buf[e0 + 260..e0 + 261].copy_from_slice(b"C");
        buf[e0 + 1300..e0 + 1304].copy_from_slice(&68.0f32.to_le_bytes());
        buf[e0 + 1320..e0 + 1324].copy_from_slice(&0x00u32.to_le_bytes());
        // Entry 1: CPU temperature = 54.5 C (dwSrcId = 0x80)
        let e1 = hdr_sz + entry_sz;
        buf[e1..e1 + 15].copy_from_slice(b"CPU temperature");
        buf[e1 + 260..e1 + 261].copy_from_slice(b"C");
        buf[e1 + 1300..e1 + 1304].copy_from_slice(&54.5f32.to_le_bytes());
        buf[e1 + 1320..e1 + 1324].copy_from_slice(&0x80u32.to_le_bytes());

        assert_eq!(parse_afterburner_entries(&buf, hdr_sz, entry_sz, 2), Some(54.5));
    }

    #[test]
    fn parses_aida64_xml_prefers_cpu_package() {
        let xml = "<temp><id>TMOBO</id><label>Motherboard</label><value>32</value></temp>\
                   <temp><id>TCPU</id><label>CPU</label><value>49</value></temp>\
                   <temp><id>TCPUPKG</id><label>CPU Package</label><value>57.5</value></temp>";
        assert_eq!(parse_aida64_xml(xml), Some(57.5));
    }

    #[test]
    fn parses_lhm_http_json_cpu_only() {
        let json = r#"{
            "Children": [
                {"Text": "GPU Core", "Value": "65.0 °C", "SensorId": "/gpu-nvidia/0/temperature/0"},
                {"Text": "Core #1", "Value": "51,5 °C", "SensorId": "/intelcpu/0/temperature/0"},
                {"Text": "CPU Package", "Value": "58.0 °C", "SensorId": "/intelcpu/0/temperature/4"}
            ]
        }"#;
        assert_eq!(parse_lhm_http_json(json), Some(58.0));
    }

    #[test]
    fn acpi_filter_suppresses_static_30c_stub_and_keeps_live_zones() {
        let mut f = AcpiZoneFilter::new();
        // Classic 29.85°C (3030 dK -> 30°C) static BIOS stub is suppressed immediately
        let stub = vec![(r"\_TZ.TZ00".to_string(), 29.85)];
        assert_eq!(f.evaluate(&stub), None);
        assert_eq!(f.evaluate(&stub), None);

        // If it ever genuinely changes, it unlocks as a real live zone
        let moved = vec![(r"\_TZ.TZ00".to_string(), 34.2)];
        assert_eq!(f.evaluate(&moved), Some(34.2));

        // Non-stub constant zone gets suppressed after ACPI_STUCK_STREAK_LIMIT unchanged samples
        let mut f2 = AcpiZoneFilter::new();
        let stuck = vec![(r"\_TZ.THRM".to_string(), 40.0)];
        for _ in 0..7 {
            assert_eq!(f2.evaluate(&stuck), Some(40.0));
        }
        assert_eq!(f2.evaluate(&stuck), None);

        // When one zone is stuck at 40°C and another is live at 36°C, prefer the live zone
        let mixed1 = vec![
            (r"\_TZ.TZ00".to_string(), 40.0),
            (r"\_TZ.TZ01".to_string(), 35.5),
        ];
        let mixed2 = vec![
            (r"\_TZ.TZ00".to_string(), 40.0),
            (r"\_TZ.TZ01".to_string(), 36.2),
        ];
        let mut f3 = AcpiZoneFilter::new();
        let _ = f3.evaluate(&mixed1);
        assert_eq!(f3.evaluate(&mixed2), Some(36.2));
    }
}
