//! Thin wrappers around `std::process::Command` and `tokio::process::Command`
//! that hide the console window on Windows (CREATE_NO_WINDOW).
//!
//! Without this flag every subprocess call (netsh, ipconfig, ping, …) flashes
//! a cmd.exe window and steals focus from the WebView2 host, which makes the
//! UI flicker and feel laggy.

use std::ffi::OsStr;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn sync_cmd<S: AsRef<OsStr>>(program: S) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn async_cmd<S: AsRef<OsStr>>(program: S) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// `Command::output`, abandonné au-delà de `timeout`.
///
/// ⚠️ `networksetup` peut rester pendu sur un service dont l'adaptateur vient
/// d'être débranché. Appelé depuis une tâche async — le battement de cœur —
/// il la gelait avec lui, sans délai ni message : le statut du hub restait
/// figé sur la dernière erreur.
pub fn output_within(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;

    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    // Lus à part : un tube plein bloquerait l'enfant, qui ne finirait jamais.
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() { let _ = s.read_to_end(&mut buf); }
        buf
    });
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stderr.as_mut() { let _ = s.read_to_end(&mut buf); }
        buf
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("commande abandonnée après {timeout:?}"),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    Ok(std::process::Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_stuck_command_is_abandoned_after_the_timeout() {
        // `networksetup` peut rester pendu sur un service dont l'adaptateur
        // vient d'être débranché ; la boucle de battement l'attendait avec lui.
        let start = Instant::now();
        let out = output_within(sync_cmd("sleep").arg("5"), Duration::from_millis(200));
        assert!(out.is_err());
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    }

    #[test]
    fn a_prompt_command_returns_its_output() {
        let out = output_within(sync_cmd("echo").arg("Wi-Fi"), Duration::from_secs(5)).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Wi-Fi");
    }
}
