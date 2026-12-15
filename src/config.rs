// config.rs — TOML config loader
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct BarConfig {
    pub bar: BarSettings,
    pub theme: Theme,
    pub widgets: WidgetList,
    pub weather: WeatherConfig,
    pub downloads: DownloadsConfig,
    pub cpu: CpuConfig,
    pub calendar: CalendarConfig,
    pub taskbar: TaskbarConfig,
}

impl BarConfig {
    pub fn has_widget(&self, name: &str) -> bool {
        self.widgets.left.iter().any(|w| w == name)
            || self.widgets.center.iter().any(|w| w == name)
            || self.widgets.right.iter().any(|w| w == name)
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct DownloadsConfig {
    pub port: u16,
    pub app_path: String,
}

/// TranslucentTB-style Windows 11 taskbar (see taskbar.rs, backdrop.rs and the tap/ crate):
/// rustbar loads rustbar_tap.dll into explorer.exe and gives the taskbar the look of the state its
/// monitor is in (desktop / visible window / maximized window / start menu open).
#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct TaskbarConfig {
    /// Restyle the Windows taskbar (needs rustbar_tap.dll next to rustbar.exe).
    pub enabled: bool,
    /// Also give rustbar's own bars the look of their monitor's state (DWM accent).
    pub apply_to_bar: bool,
    pub desktop: TaskbarState,
    pub visible_window: TaskbarState,
    pub maximized_window: TaskbarState,
    pub start_opened: TaskbarState,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct TaskbarState {
    /// false = skip this state (falls through to the next one; `desktop` is always used).
    pub enabled: bool,
    /// "normal" | "clear" | "opaque" | "blur" | "acrylic" (same names as TranslucentTB)
    pub accent: String,
    /// Tint "#AARRGGBB" (rustbar format; TranslucentTB's own file uses "#RRGGBBAA")
    pub color: String,
    /// Blur strength for accent = "blur" (TranslucentTB's blur_radius)
    pub blur_radius: f32,
    /// Keep the thin line along the taskbar's edge
    pub show_line: bool,
}

impl Default for TaskbarState {
    fn default() -> Self {
        Self {
            enabled: true,
            accent: "normal".into(),
            color: "#00000000".into(),
            blur_radius: 9.0,
            show_line: true,
        }
    }
}

impl TaskbarState {
    fn with(accent: &str, enabled: bool) -> Self {
        Self {
            enabled,
            accent: accent.into(),
            ..Self::default()
        }
    }
}

impl Default for TaskbarConfig {
    fn default() -> Self {
        // Opt-in (it loads code into explorer.exe). Once enabled without states: clear on the
        // desktop, blur while windows are open — TranslucentTB's best-known look.
        Self {
            enabled: false,
            apply_to_bar: false,
            desktop: TaskbarState::with("clear", true),
            visible_window: TaskbarState::with("blur", true),
            maximized_window: TaskbarState::with("normal", false),
            start_opened: TaskbarState::with("normal", false),
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct CalendarConfig {
    /// Public iCalendar (.ics) holiday feed for the calendar popup ("" = built-in table only).
    /// Default: Google Calendar "Holidays in Indonesia" (includes cuti bersama / joint leave days).
    pub holidays_url: String,
    /// How often to re-download the feed; the last copy is cached in %APPDATA%\rustbar for offline use.
    pub holidays_refresh_hours: u64,
}

pub const DEFAULT_HOLIDAYS_URL: &str = "https://calendar.google.com/calendar/ical/en.indonesian%23holiday%40group.v.calendar.google.com/public/basic.ics";

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct CpuConfig {
    /// Allow Windows ACPI PDH thermal zone fallback when no DTS sensor provider
    /// (HWiNFO64, Core Temp, MSI Afterburner, AIDA64, Libre/OpenHardwareMonitor) is active.
    /// Static/stuck BIOS dummy zones (e.g. 28°C / 30°C) are still automatically filtered out.
    pub acpi_fallback: bool,
    /// LibreHardwareMonitor / OpenHardwareMonitor remote web server port (0 = disabled).
    pub lhm_http_port: u16,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct BarSettings {
    pub height: u32,
    pub position: String, // "top" | "bottom"
    pub font_size: f32,
    pub font_family: String,
    pub padding: f32, // widget horizontal padding
    pub hide_on_fullscreen: bool,
    pub render_mode: String, // "software" | "hardware" | "auto"
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Theme {
    pub background: String, // "#RRGGBB" or "#AARRGGBB"
    pub foreground: String,
    pub accent: String,
    pub separator: String,
    pub widget_bg: String,
    pub widget_radius: f32,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct WidgetList {
    pub left: Vec<String>,
    pub center: Vec<String>,
    pub right: Vec<String>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct WeatherConfig {
    pub city: String, // "auto" or explicit city name
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub refresh_mins: u64,
}

impl Default for BarSettings {
    fn default() -> Self {
        Self {
            height: 38,
            position: "top".into(),
            font_size: 12.0,
            font_family: "Segoe UI".into(),
            padding: 8.0,
            hide_on_fullscreen: true,
            render_mode: "software".into(),
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            background: "#00000000".into(),
            foreground: "#bfbfbf".into(),
            accent: "#bfbfbf".into(),
            separator: "#2e2e33".into(),
            widget_bg: "#f2141416".into(),
            widget_radius: 10.0,
        }
    }
}

impl Default for WidgetList {
    fn default() -> Self {
        Self {
            left: vec!["clock".into(), "weather".into()],
            center: vec!["cpu".into(), "gpu".into(), "ram".into()],
            right: vec!["disk".into(), "network".into(), "volume".into()],
        }
    }
}

impl Default for DownloadsConfig {
    fn default() -> Self {
        Self {
            port: 6801,
            app_path: String::new(),
        }
    }
}

impl Default for CalendarConfig {
    fn default() -> Self {
        Self {
            holidays_url: DEFAULT_HOLIDAYS_URL.into(),
            holidays_refresh_hours: 24,
        }
    }
}

impl Default for CpuConfig {
    fn default() -> Self {
        Self {
            acpi_fallback: true,
            lhm_http_port: 8085,
        }
    }
}

impl Default for WeatherConfig {
    fn default() -> Self {
        Self {
            city: "auto".into(),
            lat: None,
            lon: None,
            refresh_mins: 15,
        }
    }
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            bar: BarSettings::default(),
            theme: Theme::default(),
            widgets: WidgetList::default(),
            weather: WeatherConfig::default(),
            downloads: DownloadsConfig::default(),
            cpu: CpuConfig::default(),
            calendar: CalendarConfig::default(),
            taskbar: TaskbarConfig::default(),
        }
    }
}

pub fn load() -> BarConfig {
    let mut paths: Vec<PathBuf> = Vec::with_capacity(3);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("rustbar.toml"));
        }
    }
    paths.push(PathBuf::from("rustbar.toml"));
    paths.push(dirs_config().join("rustbar").join("rustbar.toml"));

    for p in paths {
        if p.exists() {
            if let Ok(s) = std::fs::read_to_string(&p) {
                if let Ok(cfg) = toml::from_str::<BarConfig>(&s) {
                    return cfg;
                }
            }
        }
    }
    BarConfig::default()
}

fn dirs_config() -> PathBuf {
    std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

// Parse "#RRGGBB" or "#AARRGGBB" -> (a,r,g,b) f32
pub fn parse_color(s: &str) -> (f32, f32, f32, f32) {
    let s = s.trim_start_matches('#');
    match s.len() {
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).unwrap_or(0);
            let g = u8::from_str_radix(&s[2..4], 16).unwrap_or(0);
            let b = u8::from_str_radix(&s[4..6], 16).unwrap_or(0);
            (1.0, r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
        }
        8 => {
            let a = u8::from_str_radix(&s[0..2], 16).unwrap_or(255);
            let r = u8::from_str_radix(&s[2..4], 16).unwrap_or(0);
            let g = u8::from_str_radix(&s[4..6], 16).unwrap_or(0);
            let b = u8::from_str_radix(&s[6..8], 16).unwrap_or(0);
            (a as f32 / 255.0, r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
        }
        _ => (1.0, 0.0, 0.0, 0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_toml_uses_defaults() {
        let cfg: BarConfig = toml::from_str("[bar]\nheight = 40\n").unwrap();
        assert_eq!(cfg.bar.height, 40);
        assert_eq!(cfg.bar.render_mode, "software");
        assert_eq!(cfg.theme.background, "#00000000");
        assert_eq!(cfg.theme.foreground, "#bfbfbf");
        assert_eq!(cfg.theme.accent, "#bfbfbf");
        assert_eq!(cfg.weather.city, "auto");
        assert!(cfg.has_widget("gpu"));
        assert!(!cfg.has_widget("notepad"));
        assert!(!cfg.has_widget("downloads"));
        assert_eq!(cfg.calendar.holidays_url, DEFAULT_HOLIDAYS_URL);
        assert_eq!(cfg.calendar.holidays_refresh_hours, 24);
        assert!(!cfg.taskbar.enabled, "taskbar styling is opt-in");
        assert!(!cfg.taskbar.apply_to_bar);
        assert_eq!(cfg.taskbar.desktop.accent, "clear");
        assert_eq!(cfg.taskbar.visible_window.accent, "blur");
        assert!(!cfg.taskbar.maximized_window.enabled && !cfg.taskbar.start_opened.enabled);

        let custom: BarConfig = toml::from_str(
            "[taskbar]\nenabled = true\nmaximized_window = { accent = \"acrylic\", color = \"#40101010\", blur_radius = 12 }\n",
        )
        .unwrap();
        assert!(custom.taskbar.enabled);
        assert_eq!(custom.taskbar.maximized_window.accent, "acrylic");
        assert!(custom.taskbar.maximized_window.enabled, "a configured state is on by default");
        assert_eq!(custom.taskbar.maximized_window.blur_radius, 12.0, "integers work as floats");
        assert!(custom.taskbar.maximized_window.show_line);
        assert_eq!(custom.taskbar.desktop.accent, "clear", "omitted states keep defaults");
    }
}
