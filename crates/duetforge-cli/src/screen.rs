use std::{env, process::Command};

const KEY: &str = "DUETFORGE_DISPLAY_BOUNDS";
const MISSING: &str = "DuetForge monitor not found. Set DUETFORGE_DISPLAY_BOUNDS=x,y,width,height";

pub(crate) fn placement() -> Result<(i32, i32, u32, u32), String> {
    if let Some(value) = env::var_os(KEY) {
        return bounds(&value.to_string_lossy()).map_err(|e| format!("{KEY}: {e}"));
    }
    detect()
}

fn bounds(value: &str) -> Result<(i32, i32, u32, u32), String> {
    let parse = || {
        let mut fields = value.split(',').map(str::trim);
        let x = fields.next()?.parse().ok()?;
        let y = fields.next()?.parse().ok()?;
        let w = fields.next()?.parse().ok()?;
        let h = fields.next()?.parse().ok()?;
        (w > 0 && h > 0 && fields.next().is_none()).then_some((x, y, w, h))
    };
    parse().ok_or_else(|| format!("invalid display bounds: {value:?}"))
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{program} {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let value = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!value.is_empty())
        .then_some(value)
        .ok_or_else(|| MISSING.into())
}

#[cfg(target_os = "macos")]
fn detect() -> Result<(i32, i32, u32, u32), String> {
    let script = r#"
ObjC.import('AppKit')
function run() {
    const screens = $.NSScreen.screens
    for (let i = 0; i < screens.count; i++) {
        const s = screens.objectAtIndex(i)
        if (ObjC.unwrap(s.localizedName).toLowerCase() !== 'duetforge') continue
        const f = s.frame, y = screens.firstObject.frame.size.height - f.origin.y - f.size.height
        return [f.origin.x, y, f.size.width, f.size.height].map(Math.round).join(',')
    }
    return ''
}"#;
    bounds(&run("osascript", &["-l", "JavaScript", "-e", script])?)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn detect() -> Result<(i32, i32, u32, u32), String> {
    monitor(&run("xrandr", &["--listmonitors"])?)
}

#[cfg(any(not(any(target_os = "windows", target_os = "macos")), test))]
fn monitor(list: &str) -> Result<(i32, i32, u32, u32), String> {
    for line in list.lines() {
        let mut fields = line.split_whitespace();
        let name = fields.nth(1).unwrap_or_default();
        if !name
            .trim_start_matches(['+', '*'])
            .eq_ignore_ascii_case("DuetForge")
        {
            continue;
        }
        let geometry = fields.next().unwrap_or_default();
        let parse = || {
            let (w, rest) = geometry.split_once('x')?;
            let (h, offsets) = rest.split_at(rest.find(['+', '-'])?);
            let offsets = offsets.replace("+-", "-");
            let (x, y) = offsets.split_at(1 + offsets.get(1..)?.find(['+', '-'])?);
            Some(format!(
                "{x},{y},{},{}",
                w.split('/').next()?,
                h.split('/').next()?
            ))
        };
        return bounds(&parse().ok_or_else(|| format!("invalid xrandr geometry: {geometry}"))?);
    }
    Err(MISSING.into())
}

#[cfg(target_os = "windows")]
fn detect() -> Result<(i32, i32, u32, u32), String> {
    let script = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type @'
using System.Runtime.InteropServices;
[StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
public class MonitorInfo {
    public int cb = Marshal.SizeOf(typeof(MonitorInfo));
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=32)] public string name;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string description;
    public int flags;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string id;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string key;
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern bool EnumDisplayDevices(string device, uint i, [In, Out] MonitorInfo m, uint flags);
}
'@
$ids = Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorID -ErrorAction SilentlyContinue |
    Where-Object { $_.Active -and (-join [char[]]$_.UserFriendlyName).TrimEnd([char]0) -eq 'DuetForge' } |
    ForEach-Object { $_.InstanceName -replace '_\d+$','' }
foreach ($s in [System.Windows.Forms.Screen]::AllScreens) {
    $m = New-Object MonitorInfo
    for ($i=0; [MonitorInfo]::EnumDisplayDevices($s.DeviceName,$i,$m,1); $i++) {
        $id = (($m.id -split '#')[0..2] -join '\') -replace '^.{4}',''
        if (($m.flags -band 1) -and ($m.description -eq 'DuetForge' -or $ids -contains $id)) {
            $b = $s.Bounds
            return ($b.X,$b.Y,$b.Width,$b.Height) -join ','
        }
    }
}"#;
    bounds(&run(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", script],
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn override_bounds() {
        assert_eq!(
            bounds(" -1920, 10,1920,1080\r\n"),
            Ok((-1920, 10, 1920, 1080))
        );
        for bad in [
            "0,0,1",
            "0,0,1,1,",
            "0,0,0,1",
            "0,0,1,-1",
            "2147483648,0,1,1",
        ] {
            assert!(bounds(bad).is_err());
        }
    }
    #[test]
    fn monitor_geometry() {
        let list =
            " 0: +*DP-1 1920/520x1080/290+0+0 DP-1\n 1: +DuetForge 800/200x600/150+-800+30 none";
        assert_eq!(monitor(list), Ok((-800, 30, 800, 600)));
        assert_eq!(
            monitor("0: DuetForge 800x600+0-600"),
            Ok((0, -600, 800, 600))
        );
        assert!(monitor("0: DuetForge2 800x600+0+0").is_err());
        assert!(monitor("0: DuetForge invalid").is_err());
    }
}
