//! Collectors for display modes and memory speed.
//!
//! Both are classic silent causes of lower performance: a driver or Windows
//! update can drop the refresh rate back to 60 Hz, and a BIOS update usually
//! resets the memory profile (XMP/EXPO) to the slow default.

use crate::collectors::Collector;
use crate::error::Result;
use crate::model::{Category, Fact};

/// One memory module as described by the firmware (SMBIOS type 17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryModule {
    pub locator: String,
    pub size_mb: u64,
    /// Speed the module currently runs at, in MHz (0 = unknown).
    pub configured_mhz: u32,
}

fn smbios_string(strings: &[u8], index: u8) -> String {
    if index == 0 {
        return String::new();
    }
    strings
        .split(|b| *b == 0)
        .nth(usize::from(index) - 1)
        .map(|s| String::from_utf8_lossy(s).trim().to_string())
        .unwrap_or_default()
}

/// Parse the SMBIOS structure table (without the 8-byte Windows header)
/// and return the populated memory modules.
pub fn parse_smbios_memory(table: &[u8]) -> Vec<MemoryModule> {
    let mut modules = Vec::new();
    let mut pos = 0;
    while pos + 4 <= table.len() {
        let kind = table[pos];
        let len = usize::from(table[pos + 1]);
        if len < 4 || pos + len > table.len() {
            break;
        }
        let formatted = &table[pos..pos + len];
        // The string area follows and ends with a double NUL.
        let mut end = pos + len;
        while end + 1 < table.len() && !(table[end] == 0 && table[end + 1] == 0) {
            end += 1;
        }
        let strings = &table[(pos + len).min(table.len())..end.min(table.len())];
        let u16_at = |o: usize| formatted.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        let u32_at = |o: usize| formatted.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));

        if kind == 17 {
            let size = u16_at(0x0C).unwrap_or(0);
            let size_mb = match size {
                0 | 0xFFFF => 0, // empty slot / unknown
                0x7FFF => u64::from(u32_at(0x1C).unwrap_or(0) & 0x7FFF_FFFF),
                s if s & 0x8000 != 0 => u64::from(s & 0x7FFF) / 1024, // given in KB
                s => u64::from(s),
            };
            if size_mb > 0 {
                let speed = u16_at(0x15).unwrap_or(0);
                let configured = u16_at(0x20).filter(|v| *v != 0 && *v != 0xFFFF).unwrap_or(speed);
                modules.push(MemoryModule {
                    locator: smbios_string(strings, formatted.get(0x10).copied().unwrap_or(0)),
                    size_mb,
                    configured_mhz: if configured == 0xFFFF { 0 } else { u32::from(configured) },
                });
            }
        }
        if kind == 127 {
            break; // end-of-table
        }
        pos = end + 2;
    }
    modules
}

#[cfg(windows)]
fn read_smbios() -> Option<Vec<u8>> {
    use windows_sys::Win32::System::SystemInformation::GetSystemFirmwareTable;
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    // SAFETY: the first call only asks for the size; the second writes at
    // most `size` bytes into a buffer of exactly that length.
    unsafe {
        let size = GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0);
        if size < 8 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let written = GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr(), size);
        if written == 0 || written > size {
            return None;
        }
        buf.truncate(written as usize);
        Some(buf.split_off(8)) // skip the RawSMBIOSData header
    }
}

/// Speed and size of every installed memory module.
pub struct MemorySpeed;

impl Collector for MemorySpeed {
    fn name(&self) -> &'static str {
        "memory"
    }
    fn category(&self) -> Category {
        Category::Memory
    }
    fn collect(&self) -> Result<Vec<Fact>> {
        #[cfg(windows)]
        let table = read_smbios();
        #[cfg(not(windows))]
        let table: Option<Vec<u8>> = None;
        let table = table.ok_or_else(|| crate::error::Error::Collector {
            collector: "memory",
            message: "SMBIOS table unavailable".into(),
        })?;
        let mut facts: Vec<Fact> = Vec::new();
        for (i, m) in parse_smbios_memory(&table).into_iter().enumerate() {
            let locator = if m.locator.is_empty() { format!("Module {}", i + 1) } else { m.locator };
            let key = if facts.iter().any(|f| f.key == locator) { format!("{locator} #{}", i + 1) } else { locator };
            let size =
                if m.size_mb % 1024 == 0 { format!("{} GB", m.size_mb / 1024) } else { format!("{} MB", m.size_mb) };
            let value = if m.configured_mhz > 0 { format!("{size} @ {} MHz", m.configured_mhz) } else { size };
            facts.push(Fact::new(Category::Memory, key.clone(), key, value));
        }
        Ok(facts)
    }
}

/// Resolution and refresh rate of every active display.
pub struct DisplayModes;

impl Collector for DisplayModes {
    fn name(&self) -> &'static str {
        "display"
    }
    fn category(&self) -> Category {
        Category::Display
    }
    fn collect(&self) -> Result<Vec<Fact>> {
        #[cfg(windows)]
        {
            Ok(display_modes()
                .into_iter()
                .map(|d| {
                    let display = d.device.trim_start_matches(r"\\.\").to_string();
                    // The display number changes after reboots and driver
                    // updates; the monitor's hardware id and instance do not.
                    match d.monitor.as_deref().and_then(monitor_key) {
                        Some((key, model)) => Fact::new(Category::Display, key, format!("{model} ({display})"), d.mode),
                        None => Fact::new(Category::Display, d.device, display, d.mode),
                    }
                })
                .collect())
        }
        #[cfg(not(windows))]
        Ok(Vec::new())
    }
}

/// Current refresh rate of the primary display, in Hz.
pub fn primary_refresh_hz() -> Option<u32> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
        // SAFETY: zero-initialised plain struct with its size field set; a
        // null device name means the display the calling thread is on,
        // which is the primary one for a background process.
        unsafe {
            let mut mode: DEVMODEW = std::mem::zeroed();
            mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) == 0 {
                return None;
            }
            // 0 and 1 mean "hardware default".
            (mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency)
        }
    }
    #[cfg(not(windows))]
    None
}

/// Stable key and model code of a monitor, from its device interface name
/// (`\\?\DISPLAY#<model>#<instance>#{class}`). The model code comes from the
/// monitor's EDID (manufacturer and product), the instance from the port.
fn monitor_key(interface: &str) -> Option<(String, String)> {
    let mut parts = interface.split('#');
    let _prefix = parts.next()?;
    let model = parts.next().filter(|m| !m.is_empty())?;
    let instance = parts.next().filter(|i| !i.is_empty())?;
    parts.next()?; // the device class must follow
    Some((format!("monitor:{model}#{instance}").to_ascii_lowercase(), model.to_string()))
}

#[cfg(windows)]
struct DisplayMode {
    /// `\\.\DISPLAYn`
    device: String,
    /// Device interface name of the attached monitor, if Windows reports one.
    monitor: Option<String>,
    mode: String,
}

#[cfg(windows)]
fn wide_str(buf: &[u16]) -> String {
    let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(windows)]
fn display_modes() -> Vec<DisplayMode> {
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayDevicesW, EnumDisplaySettingsW, DEVMODEW, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS,
    };
    const ATTACHED_TO_DESKTOP: u32 = 0x1;
    const MONITOR_ACTIVE: u32 = 0x1;
    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 0x1;
    let mut out = Vec::new();
    for index in 0..16 {
        // SAFETY: both structs are plain data, zero-initialised with their
        // size field set as the API requires; the device name passed to
        // EnumDisplaySettingsW is the NUL-terminated buffer the first call filled.
        unsafe {
            let mut device: DISPLAY_DEVICEW = std::mem::zeroed();
            device.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            if EnumDisplayDevicesW(std::ptr::null(), index, &mut device, 0) == 0 {
                break;
            }
            if device.StateFlags & ATTACHED_TO_DESKTOP == 0 {
                continue;
            }
            let mut mode: DEVMODEW = std::mem::zeroed();
            mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsW(device.DeviceName.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode) == 0 {
                continue;
            }
            let mut monitor: DISPLAY_DEVICEW = std::mem::zeroed();
            monitor.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            let found = EnumDisplayDevicesW(device.DeviceName.as_ptr(), 0, &mut monitor, EDD_GET_DEVICE_INTERFACE_NAME);
            let monitor = (found != 0 && monitor.StateFlags & MONITOR_ACTIVE != 0).then(|| wide_str(&monitor.DeviceID));
            out.push(DisplayMode {
                device: wide_str(&device.DeviceName),
                monitor,
                mode: format!("{}x{} @ {} Hz", mode.dmPelsWidth, mode.dmPelsHeight, mode.dmDisplayFrequency),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A type 17 structure with the given fields and strings.
    fn memory_device(size: u16, extended_mb: u32, speed: u16, configured: Option<u16>, locator: &str) -> Vec<u8> {
        let len: usize = if configured.is_some() { 0x22 } else { 0x1C + 4 };
        let mut s = vec![0u8; len];
        s[0] = 17;
        s[1] = len as u8;
        s[0x0C..0x0E].copy_from_slice(&size.to_le_bytes());
        s[0x10] = 1; // device locator = first string
        s[0x15..0x17].copy_from_slice(&speed.to_le_bytes());
        s[0x1C..0x20].copy_from_slice(&extended_mb.to_le_bytes());
        if let Some(c) = configured {
            s[0x20..0x22].copy_from_slice(&c.to_le_bytes());
        }
        s.extend_from_slice(locator.as_bytes());
        s.extend_from_slice(&[0, 0]);
        s
    }

    #[test]
    fn parses_memory_modules_from_smbios() {
        let mut table = vec![0u8, 5, 0, 0, 0xAA, b'B', b'I', b'O', b'S', 0, 0]; // an unrelated structure
        table.extend(memory_device(16384, 0, 6000, Some(4800), "DIMM_A2")); // XMP not active
        table.extend(memory_device(0, 0, 0, None, "DIMM_A1")); // empty slot
        table.extend(memory_device(0x7FFF, 32768, 6000, Some(6000), "DIMM_B2")); // 32 GB via extended size
        table.extend(memory_device(8192, 0, 3200, None, "DIMM_B1")); // old firmware: no configured speed
        table.extend([127, 4, 0, 0, 0, 0]);
        let m = parse_smbios_memory(&table);
        assert_eq!(
            m,
            vec![
                MemoryModule { locator: "DIMM_A2".into(), size_mb: 16384, configured_mhz: 4800 },
                MemoryModule { locator: "DIMM_B2".into(), size_mb: 32768, configured_mhz: 6000 },
                MemoryModule { locator: "DIMM_B1".into(), size_mb: 8192, configured_mhz: 3200 },
            ]
        );
    }

    #[test]
    fn monitors_are_identified_by_hardware_id_and_port() {
        let id = r"\\?\DISPLAY#AUS27AB#5&2b0d2e5b&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        assert_eq!(monitor_key(id), Some(("monitor:aus27ab#5&2b0d2e5b&0&uid4352".to_string(), "AUS27AB".to_string())));
        assert_eq!(monitor_key(""), None);
        assert_eq!(monitor_key(r"\\.\DISPLAY1"), None);
        assert_eq!(monitor_key(r"\\?\DISPLAY#AUS27AB"), None);
    }

    #[test]
    fn broken_tables_do_not_panic() {
        assert!(parse_smbios_memory(&[]).is_empty());
        assert!(parse_smbios_memory(&[17, 200, 0, 0]).is_empty());
        assert!(parse_smbios_memory(&[17, 2, 0, 0, 0, 0]).is_empty());
        let mut cut = memory_device(16384, 0, 6000, Some(6000), "DIMM");
        cut.truncate(20);
        assert!(parse_smbios_memory(&cut).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn collectors_run_on_this_machine() {
        let memory = MemorySpeed.collect().unwrap();
        assert!(!memory.is_empty(), "every PC has at least one memory module");
        assert!(memory.iter().all(|f| f.value.contains("GB") || f.value.contains("MB")));
        // A display may be missing on a headless build machine; it must not fail.
        for f in DisplayModes.collect().unwrap() {
            assert!(f.value.contains(" Hz"), "{}", f.value);
        }
    }
}
