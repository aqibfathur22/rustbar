# RustBar

Lightweight Windows desktop status bar built with **Rust + Win32 + Direct2D/DirectWrite + WASAPI** featuring a **Clear Monochrome 3-Container** design.

## Key Features

- **Clear Layered Background + Monochrome Theme (`38px`)**: Fully transparent bar background with 3 floating dark-charcoal pill containers (`#f2141416`, `1px` border `#2e2e33`) and crisp white/silver monochrome indicators.
- **3 Main Containers**:
  - **Left (`clock`, `weather`)**:
    - `clock` — 12-hour `HH:MM AM/PM` local time & muted `MM/DD/YYYY` date; **click** to open the interactive Calendar & Holidays popup. Holidays are pulled live from Google Calendar's public *Holidays in Indonesia* feed (national holidays, lunar/Islamic dates and cuti bersama), cached in `%APPDATA%\rustbar` for offline use, with a built-in table as last-resort fallback.
    - `weather` — local temperature & monochrome weather icon via Open-Meteo + IP geolocation; **click** to open the 7-day forecast & 3-hourly chart popup.
  - **Center (`cpu`, `gpu`, `ram`)** — unified single container:
    - `cpu` — monochrome ring gauge, CPU load percentage, & realtime CPU temperature (`°C` via HWiNFO64, Core Temp, MSI Afterburner, AIDA64, LibreHardwareMonitor / OpenHardwareMonitor WMI & HTTP, or filtered Windows ACPI PDH that suppresses stuck static BIOS dummy zones; run `rustbar.exe --audit-temp` to inspect active sensors).
    - `gpu` — monochrome ring gauge & GPU utilization via Windows PDH (`\GPU Engine(*)\Utilization Percentage`).
    - `ram` — monochrome ring gauge & memory usage (`used/total G`).
  - **Right (`disk`, `network`, `volume`)** — unified single container:
    - `disk` — monochrome ring gauge & drive summary (`C: 27% · D: 47%`); **click** to open the **Storage** popup with vertical tank capsules and detailed drive usage.
    - `network` — horizontal single-line download (`↓`) on the left & upload (`↑`) on the right with automatic `KB/s` / `MB/s` units.
    - `volume` — monochrome speaker icon + master volume percentage / `MUTE`; **click** to open the **MIXER | EQ** popup (master & per-app mixer + 10-band Equalizer APO controller), **scroll** to adjust master volume.
- **Multi-monitor & AppBar**: 1 bar per monitor, work area reservation via `SHAppBarMessage`, per-monitor fullscreen auto-hide, and `render_mode = "software"` (SIMD WARP default for low iGPU overhead).
- **TranslucentTB-style taskbar, no TranslucentTB needed (Windows 11)**: rustbar restyles the real Windows taskbar — `clear`, `blur`, `acrylic`, `opaque` or `normal` (Windows default), with or without the thin line along its edge. The look follows what is on each monitor: *Start menu open › maximized window › visible window › desktop*. See [Taskbar styling](#taskbar-styling).

## Configuration (`rustbar.toml`)

Searched in order: alongside `rustbar.exe`, current working directory, then `%APPDATA%\rustbar\rustbar.toml`.

```toml
[bar]
height = 38
position = "top"         # "top" or "bottom"
font_size = 12
font_family = "Segoe UI"
padding = 8
hide_on_fullscreen = true
render_mode = "software" # "software" (low iGPU/RAM), "hardware", or "auto"

[theme]
background = "#00000000"
foreground = "#bfbfbf"
accent = "#bfbfbf"
separator = "#2e2e33"
widget_bg = "#f2141416"
widget_radius = 10

[widgets]
left = ["clock", "weather"]
center = ["cpu", "gpu", "ram"]
right = ["disk", "network", "volume"]

[weather]
city = "auto"            # "auto" or city name
refresh_mins = 15

[calendar]
# Any public iCalendar (.ics) holiday feed; "" = built-in table only. Default: Google "Holidays in Indonesia".
holidays_url = "https://calendar.google.com/calendar/ical/en.indonesian%23holiday%40group.v.calendar.google.com/public/basic.ics"
holidays_refresh_hours = 24

[taskbar]
enabled = true           # default: false. Needs rustbar_tap.dll next to rustbar.exe
apply_to_bar = false     # true = rustbar's own bar gets the same look
# One look per state. accent: "normal" | "clear" | "opaque" | "blur" | "acrylic"
#   color        tint as "#AARRGGBB" (TranslucentTB's settings.json uses "#RRGGBBAA")
#   blur_radius  strength of "blur", same scale as TranslucentTB (default 9)
#   show_line    keep the thin line along the taskbar's edge (default true)
#   enabled      false = skip this state and use the next one down the list (desktop is always used)
start_opened     = { accent = "clear", color = "#00000000", show_line = false }
maximized_window = { accent = "clear", color = "#00000000", show_line = false }
visible_window   = { accent = "blur",  color = "#00000000", blur_radius = 9, show_line = false }
desktop          = { accent = "clear", color = "#00000000", show_line = false }
```

### Taskbar styling

- **How it works**: the Windows 11 taskbar is XAML inside `explorer.exe`, so its background can only be changed from in there. rustbar loads `rustbar_tap.dll` into explorer through XAML Diagnostics (the same entry point TranslucentTB uses) and tells it which look to show.
- **Undo**: the taskbar goes back to the Windows default when rustbar exits, crashes or is killed. The DLL itself stays loaded, idle, until explorer restarts.
- **Safety net**: if explorer dies within a minute of loading the DLL three times in a row (for example after a Windows update changed the taskbar), rustbar stops loading it until rustbar is restarted.
- **Together with TranslucentTB**: while `TranslucentTB.exe` runs, rustbar leaves the taskbar to it, and takes over a few seconds after it exits. To let rustbar do the job from login on, turn off *Open at boot* in TranslucentTB's tray menu.
- **Updating**: `rustbar_tap.dll` is copied to `%LOCALAPPDATA%\rustbar\rustbar_tap-<hash>.dll` before loading, so the one next to `rustbar.exe` is never locked. A new build replaces the old one without restarting explorer; going *back* to a build already used in the same explorer session needs an explorer restart.
- **Troubleshooting**: `rustbar.exe --audit-taskbar` writes `rustbar-taskbar-audit.txt` next to the exe (configured looks, counted windows, current state, what is loaded in explorer). Both sides log to `%LOCALAPPDATA%\rustbar\tap.log`.
- **Not covered** (TranslucentTB has these): looks for Task View, search and battery saver, per-window `rules`, `ignored_windows`, and hiding the *Show desktop* button.
- **`apply_to_bar`** uses the DWM blur, whose strength is fixed, so `blur` looks stronger on the bar than on the taskbar.

## Build

One build produces both files, and both belong in the same folder: `rustbar.exe` and `rustbar_tap.dll` (crate `tap/`, only used when `[taskbar] enabled = true`).

```powershell
# With Visual Studio Build Tools (MSVC):
cargo test --release
cargo build --release
copy target\release\rustbar.exe .
copy target\release\rustbar_tap.dll .

# Without Visual Studio Build Tools (using GNU toolchain + rustup bundled rust-lld):
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER = "$env:USERPROFILE\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\rust-lld.exe"
$env:RUSTFLAGS = "-C linker-flavor=ld.lld -C link-self-contained=yes"
cargo +stable-x86_64-pc-windows-gnu test --release --target x86_64-pc-windows-gnullvm
cargo +stable-x86_64-pc-windows-gnu build --release --target x86_64-pc-windows-gnullvm
copy target\x86_64-pc-windows-gnullvm\release\rustbar.exe .
copy target\x86_64-pc-windows-gnullvm\release\rustbar_tap.dll .
.\rustbar.exe
```
