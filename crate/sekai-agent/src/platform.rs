use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(windows)]
fn edge() -> io::Result<std::path::PathBuf> {
    ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(std::path::PathBuf::from)
        .map(|base| base.join("Microsoft/Edge/Application/msedge.exe"))
        .find(|path| path.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Microsoft Edge is required for desktop app mode",
            )
        })
}

pub(crate) fn open_window(url: &str, quick: bool, profile: &Path) -> io::Result<()> {
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new(edge()?);
        let mut profile_argument = std::ffi::OsString::from("--user-data-dir=");
        profile_argument.push(profile);
        command.arg(profile_argument).arg("--no-first-run");
        command.arg(format!("--app={url}"));
        command.arg(if quick {
            "--window-size=620,600"
        } else {
            "--window-size=1280,860"
        });
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let _ = (quick, profile);
        let mut command = Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = {
        let _ = (quick, profile);
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn register_quick_window(url: String, profile: std::path::PathBuf) {
    use std::ffi::c_void;
    #[repr(C)]
    struct Message {
        window: *mut c_void,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        point: [i32; 2],
        private: u32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterHotKey(window: *mut c_void, id: i32, modifiers: u32, key: u32) -> i32;
        fn GetMessageW(message: *mut Message, window: *mut c_void, min: u32, max: u32) -> i32;
    }
    const WM_HOTKEY: u32 = 0x0312;
    const MOD_ALT_CONTROL_NOREPEAT: u32 = 0x4003;
    let setting = std::env::var("SEKAI_DESKTOP_QUICK_KEY").unwrap_or_else(|_| "SPACE".into());
    let key = match setting.to_ascii_uppercase().as_bytes() {
        b"OFF" => return,
        b"SPACE" => 0x20,
        [letter] if letter.is_ascii_alphanumeric() => u32::from(*letter),
        _ => {
            eprintln!("SEKAI_DESKTOP_QUICK_KEY must be SPACE, OFF or an ASCII letter/digit");
            return;
        }
    };
    std::thread::spawn(move || {
        let window = std::ptr::null_mut();
        // A null HWND registers the shortcut on this thread's message queue.
        if unsafe { RegisterHotKey(window, 1, MOD_ALT_CONTROL_NOREPEAT, key) } == 0 {
            eprintln!("Sekai could not register the desktop shortcut Ctrl+Alt+{setting}");
            return;
        }
        let mut message = std::mem::MaybeUninit::<Message>::uninit();
        loop {
            // GetMessageW initializes the message when it returns a positive value.
            if unsafe { GetMessageW(message.as_mut_ptr(), window, WM_HOTKEY, WM_HOTKEY) } <= 0 {
                break;
            }
            if let Err(error) = open_window(&url, true, &profile) {
                eprintln!("Unable to open Sekai quick window: {error}");
            }
        }
    });
}

pub(crate) fn pick_folder() -> io::Result<Option<String>> {
    #[cfg(windows)]
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-STA",
            "-Command",
            r#"[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName System.Windows.Forms
$picker = New-Object Windows.Forms.FolderBrowserDialog
try {
    if ($picker.ShowDialog() -eq [Windows.Forms.DialogResult]::OK) {
        [Console]::Write($picker.SelectedPath)
    }
} finally { $picker.Dispose() }"#,
        ])
        .output()?;
    #[cfg(target_os = "macos")]
    let output = Command::new("osascript")
        .args([
            "-e",
            r#"try
return POSIX path of (choose folder)
on error number -128
return ""
end try"#,
        ])
        .output()?;
    #[cfg(not(any(windows, target_os = "macos")))]
    let output = Command::new("zenity")
        .args(["--file-selection", "--directory"])
        .output()?;
    if !output.status.success() {
        #[cfg(not(any(windows, target_os = "macos")))]
        if output.status.code() == Some(1) && output.stderr.is_empty() {
            return Ok(None);
        }
        return Err(io::Error::other("无法打开系统文件夹选择器，请手动输入路径"));
    }
    let path = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    let path = path.trim_end_matches(['\r', '\n']);
    Ok((!path.is_empty()).then(|| path.to_owned()))
}

pub(crate) fn reveal_file(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("explorer.exe");
        let mut args = std::ffi::OsString::from("/select,");
        let display = path.to_string_lossy();
        args.push(display.strip_prefix(r"\\?\").unwrap_or(&display));
        command.arg(args);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.arg("-R").arg(path);
        command
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(path.parent().unwrap());
        command
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}
