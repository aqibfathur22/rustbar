# RustBar

Lightweight Windows desktop status bar built with **Rust + Win32 + Direct2D/DirectWrite + WASAPI** featuring a **Clear Monochrome 3-Container** design.

## Key Features

- **Clear Layered Background + Monochrome Theme (`38px`)**: Fully transparent bar background with 3 floating dark-charcoal pill containers (`#f2141416`, `1px` border `#2e2e33`) and crisp white/silver monochrome indicators.
- **3 Main Containers**:
  - **Left (`clock`, `weather`)**:
    - `clock` — 12-hour `HH:MM AM/PM` local time & muted `MM/DD/YYYY` date; **click** to open the interactive Calendar & Holidays popup.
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
```

## Build

```powershell
# With Visual Studio Build Tools (MSVC):
cargo test --release
cargo build --release
copy target\release\rustbar.exe .

# Without Visual Studio Build Tools (using GNU toolchain + rustup bundled rust-lld):
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER = "$env:USERPROFILE\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\rust-lld.exe"
$env:RUSTFLAGS = "-C linker-flavor=ld.lld -C link-self-contained=yes"
cargo +stable-x86_64-pc-windows-gnu test --release --target x86_64-pc-windows-gnullvm
cargo +stable-x86_64-pc-windows-gnu build --release --target x86_64-pc-windows-gnullvm
copy target\x86_64-pc-windows-gnullvm\release\rustbar.exe .
.\rustbar.exe
```
