// proto.rs — wire format between rustbar.exe and rustbar_tap.dll.
//
// This one file is compiled into both crates (rustbar includes it with `#[path]`), so it must stay
// free of dependencies. rustbar sends a `Command` to the TAP's message-only window inside
// explorer.exe as WM_COPYDATA (dwData = COPYDATA_TAG); the window procedure returns 1 on success.
#![allow(dead_code)]

/// CLSID the TAP object is created with. Only InitializeXamlDiagnosticsEx uses it (never registered).
pub const CLSID_TAP: u128 = 0x5d1a7c3e_4b2f_4e8a_9c61_2f8e0b7d4a95;
/// Class of the TAP's message-only window in explorer.exe. Its title is the DLL's file name, which
/// rustbar derives from the DLL's content hash, so a stale TAP from another build is recognisable.
pub const WINDOW_CLASS: &str = "RustBarTaskbarTap";
/// COPYDATASTRUCT.dwData of every command ("RBTP").
pub const COPYDATA_TAG: usize = 0x5242_5450;
pub const VERSION: u32 = 1;

/// `owner_pid`: restore every taskbar when that process exits (rustbar crashed or was killed).
pub const OP_HELLO: u32 = 1;
/// `taskbar` + `look`: style one taskbar.
pub const OP_SET: u32 = 2;
/// Put every taskbar back to the Windows default (ignored unless `owner_pid` is the last HELLO).
pub const OP_RESTORE_ALL: u32 = 3;
/// Restore everything and go inert for good (a newer TAP build is about to take over).
pub const OP_DETACH: u32 = 4;

/// Same accent names as TranslucentTB.
pub const ACCENT_NORMAL: u32 = 0;
pub const ACCENT_OPAQUE: u32 = 1;
pub const ACCENT_CLEAR: u32 = 2;
pub const ACCENT_BLUR: u32 = 3;
pub const ACCENT_ACRYLIC: u32 = 4;

/// How one taskbar should look.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub accent: u32,
    /// Tint, straight-alpha 0xAARRGGBB.
    pub argb: u32,
    /// Gaussian blur standard deviation in DIPs (TranslucentTB uses blur_radius / 3).
    pub blur_amount: f32,
    /// Keep the 1px line along the taskbar edge (`BackgroundStroke`).
    pub show_line: u32,
}

impl Look {
    /// The untouched Windows taskbar.
    pub const DEFAULT: Look = Look {
        accent: ACCENT_NORMAL,
        argb: 0,
        blur_amount: 0.0,
        show_line: 1,
    };
}

impl Default for Look {
    fn default() -> Self {
        Look::DEFAULT
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Command {
    pub version: u32,
    pub op: u32,
    /// Top-level taskbar window (Shell_TrayWnd / Shell_SecondaryTrayWnd).
    pub taskbar: u64,
    pub look: Look,
    /// Process id of the sending rustbar.
    pub owner_pid: u32,
    pub reserved: u32,
}

pub const COMMAND_SIZE: usize = std::mem::size_of::<Command>();

impl Command {
    pub fn new(op: u32) -> Command {
        Command {
            version: VERSION,
            op,
            ..Default::default()
        }
    }

    pub fn to_bytes(&self) -> [u8; COMMAND_SIZE] {
        // SAFETY: Command is repr(C), Copy and made only of plain integers/floats without padding.
        unsafe { std::mem::transmute::<Command, [u8; COMMAND_SIZE]>(*self) }
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Command> {
        if bytes.len() != COMMAND_SIZE {
            return None;
        }
        // SAFETY: length checked; every bit pattern is a valid Command.
        let cmd = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const Command) };
        (cmd.version == VERSION).then_some(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_round_trips_and_rejects_other_versions() {
        assert_eq!(COMMAND_SIZE, 40, "wire size is part of the protocol");
        let mut cmd = Command::new(OP_SET);
        cmd.taskbar = 0x1234_5678;
        cmd.look = Look {
            accent: ACCENT_BLUR,
            argb: 0x4010_2030,
            blur_amount: 3.0,
            show_line: 0,
        };
        cmd.owner_pid = 42;
        let bytes = cmd.to_bytes();
        assert_eq!(Command::from_bytes(&bytes), Some(cmd));
        assert_eq!(Command::from_bytes(&bytes[1..]), None);
        let mut old = cmd;
        old.version = VERSION + 1;
        assert_eq!(Command::from_bytes(&old.to_bytes()), None);
        assert_eq!(Look::default(), Look::DEFAULT);
    }
}
