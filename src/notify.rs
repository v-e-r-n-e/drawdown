//! Desktop notifications with no new dependency: `osascript` on macOS, `notify-send` on Linux when
//! it is installed, and otherwise nothing (the alert is still logged). Titles and bodies carry
//! account labels the user chose, so they travel as separate arguments to the notifier, never
//! through a shell and never pasted into a script.

use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq)]
pub struct NotifyCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// The AppleScript reads the title and body from its arguments, so their text is never code.
const MAC_SCRIPT: [&str; 3] = [
    "on run argv",
    "display notification (item 2 of argv) with title (item 1 of argv)",
    "end run",
];

/// osascript stops reading options at its first plain argument, so an argument that starts with a
/// dash would be taken for one. A zero-width space in front keeps it text and shows nothing.
fn plain(s: &str) -> String {
    let s = s.trim();
    if s.starts_with('-') {
        format!("\u{200B}{s}")
    } else {
        s.to_string()
    }
}

/// The command that shows a notification on `os` (as `std::env::consts::OS` names it), or None
/// when there is no notifier.
pub fn command_for(os: &str, notify_send: Option<&Path>, title: &str, body: &str) -> Option<NotifyCommand> {
    match os {
        "macos" => {
            let mut args = Vec::new();
            for line in MAC_SCRIPT {
                args.push("-e".to_string());
                args.push(line.to_string());
            }
            args.push(plain(title));
            args.push(plain(body));
            Some(NotifyCommand { program: "osascript".into(), args })
        }
        "linux" => notify_send.map(|bin| NotifyCommand {
            program: bin.display().to_string(),
            // `--` ends the options, so the text after it is never read as one.
            args: vec!["--app-name=drawdown".into(), "--".into(), title.trim().into(), body.trim().into()],
        }),
        _ => None,
    }
}

fn command_here(title: &str, body: &str) -> Option<NotifyCommand> {
    let os = std::env::consts::OS;
    let notify_send = if os == "linux" { crate::providers::resolve_binary("notify-send", None) } else { None };
    command_for(os, notify_send.as_deref(), title, body)
}

/// How long `send` waits to learn whether the notifier worked.
const SEND_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Show a notification. Waits up to two seconds for the notifier to finish, so a notifier that
/// fails is recorded as such instead of as shown; one still running after that is left to finish
/// on its own and counted as shown. Err names why nothing was shown.
pub fn send(title: &str, body: &str) -> Result<(), String> {
    // For trying drawdown against a copy of the data without notifications reaching the desktop.
    if std::env::var_os("DRAWDOWN_NO_NOTIFY").is_some() {
        return Err("desktop_off".into());
    }
    let cmd = command_here(title, body).ok_or_else(|| "no_notifier".to_string())?;
    let mut child = Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", cmd.program))?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{} failed ({status})", cmd.program)),
            Ok(None) if started.elapsed() < SEND_WAIT => std::thread::sleep(std::time::Duration::from_millis(25)),
            _ => break,
        }
    }
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Show a notification and wait for the notifier's answer: for `drawdown alerts test`. Ok names
/// the notifier used.
pub fn send_and_wait(title: &str, body: &str) -> Result<String, String> {
    let cmd = command_here(title, body).ok_or_else(|| {
        if std::env::consts::OS == "linux" {
            "notify-send is not installed".to_string()
        } else {
            format!("drawdown has no notifier for {}", std::env::consts::OS)
        }
    })?;
    let out = Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not start {}: {e}", cmd.program))?;
    if out.status.success() {
        Ok(cmd.program)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(format!("{} failed ({}){}", cmd.program, out.status, if err.is_empty() { String::new() } else { format!(": {err}") }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_text_travels_as_arguments_not_as_script() {
        let title = r#"Work "Max" $(touch /tmp/x) `id` \ weekly is spent"#;
        let body = "It resets on Sat at 12:00.\nSecond line; 'quoted'";
        let cmd = command_for("macos", None, title, body).unwrap();
        assert_eq!(cmd.program, "osascript");
        // The script is fixed: three -e statements that never contain the text.
        assert_eq!(&cmd.args[..6], &[
            "-e", "on run argv",
            "-e", "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e", "end run",
        ]);
        assert!(cmd.args[..6].iter().all(|a| !a.contains("Work")));
        // The text arrives untouched, one argument each.
        assert_eq!(cmd.args[6], title);
        assert_eq!(cmd.args[7], body);
        assert_eq!(cmd.args.len(), 8);
    }

    #[test]
    fn a_label_that_starts_with_a_dash_is_not_read_as_an_option() {
        let cmd = command_for("macos", None, "-e do shell script", "-x").unwrap();
        assert_eq!(cmd.args[6], "\u{200B}-e do shell script");
        assert_eq!(cmd.args[7], "\u{200B}-x");
    }

    #[test]
    fn linux_uses_notify_send_after_a_double_dash_and_nothing_without_it() {
        let bin = std::path::PathBuf::from("/usr/bin/notify-send");
        let cmd = command_for("linux", Some(&bin), "-Low", "body").unwrap();
        assert_eq!(cmd.program, "/usr/bin/notify-send");
        assert_eq!(cmd.args, vec!["--app-name=drawdown", "--", "-Low", "body"]);
        assert_eq!(command_for("linux", None, "t", "b"), None);
        assert_eq!(command_for("windows", None, "t", "b"), None);
    }
}
