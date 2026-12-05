//! Small differences between macOS and Windows: opening files and links, notifications,
//! where API keys are stored, and running helper programs without a console window.

use std::path::Path;
use std::process::Command;

/// Where `keyring` keeps API keys on this system, for messages in the app.
pub const KEY_STORE: &str = if cfg!(target_os = "macos") {
    "macOS Keychain"
} else if cfg!(windows) {
    "Windows Credential Manager"
} else {
    "system keyring"
};

/// Short name for buttons ("Save to Keychain").
pub const KEY_STORE_SHORT: &str = if cfg!(target_os = "macos") {
    "Keychain"
} else if cfg!(windows) {
    "Credential Manager"
} else {
    "keyring"
};

/// `name` plus ".exe" on Windows.
pub fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Keep a helper program from flashing a console window on Windows (no-op elsewhere).
pub fn no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Same as [`no_window`] for tokio commands.
pub fn no_window_tokio(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Open a link in a browser: `browser` is an app name on macOS ("Google Chrome") or
/// "auto"/empty for the default browser.
pub fn open_url(url: &str, browser: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        if browser != "auto" && !browser.is_empty() {
            cmd.args(["-a", browser]);
        }
        let st = cmd.arg(url).status()?;
        return if st.success() { Ok(()) } else { Err(std::io::Error::other(format!("could not open {url}"))) };
    }
    #[cfg(windows)]
    {
        let _ = browser;
        // `start` treats the first quoted argument as a window title, hence the empty "".
        no_window(Command::new("cmd").args(["/C", "start", "", url])).spawn()?;
        return Ok(());
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = browser;
        Command::new("xdg-open").arg(url).spawn()?;
        Ok(())
    }
}

/// Start a program or open a file (an IB Gateway app on macOS, an .exe on Windows).
pub fn launch(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(path).spawn()?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut cmd = Command::new(path);
        if let Some(dir) = path.parent() {
            cmd.current_dir(dir);
        }
        cmd.spawn()?;
    }
    Ok(())
}

/// Desktop notification banner (best effort, never blocks).
pub fn notify(title: &str, msg: &str) {
    #[cfg(target_os = "macos")]
    {
        let clean = |s: &str| s.replace('\\', "").replace('"', "'");
        let _ = Command::new("osascript")
            .arg("-e")
            .arg(format!(r#"display notification "{}" with title "{}""#, clean(msg), clean(title)))
            .spawn();
    }
    #[cfg(windows)]
    {
        // A Windows toast through PowerShell, using PowerShell's own app id so no setup is needed.
        let clean = |s: &str| {
            s.chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('\'', "''")
        };
        let script = format!(
            "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
             [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null; \
             $x = New-Object Windows.Data.Xml.Dom.XmlDocument; \
             $x.LoadXml('<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>'); \
             $t = New-Object Windows.UI.Notifications.ToastNotification $x; \
             [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\\WindowsPowerShell\\v1.0\\powershell.exe').Show($t)",
            clean(title),
            clean(msg)
        );
        let _ = no_window(Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &script])).spawn();
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = Command::new("notify-send").arg(title).arg(msg).spawn();
    }
}
