//! The native CLI needs a real controlling terminal. Forward Rex's terminal
//! unchanged, observing the first keystroke so idle cleanup can be disarmed.
use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{self, Mode, OFlags},
    pty::{self, OpenptFlags},
    termios::{self, OptionalActions, Termios},
};
use std::{
    fs::File,
    io::{self, Read, Write},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    process::Command,
    signal::unix::{SignalKind, signal},
    time::sleep,
};

type Terminal = AsyncFd<File>;

struct RawTerminal {
    tty: Terminal,
    original: Termios,
}

impl RawTerminal {
    fn open() -> Result<Self> {
        let fd = fs::open(
            "/dev/tty",
            OFlags::RDWR | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let tty = AsyncFd::new(File::from(fd))?;
        let original = termios::tcgetattr(tty.get_ref())?;
        let mut raw = original.clone();
        raw.make_raw();
        termios::tcsetattr(tty.get_ref(), OptionalActions::Flush, &raw)?;
        Ok(Self { tty, original })
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(self.tty.get_ref(), OptionalActions::Now, &self.original);
    }
}

async fn write_all(tty: &Terminal, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = tty
            .async_io(Interest::WRITABLE, |mut file| file.write(bytes))
            .await?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
    }
    Ok(())
}

async fn read(tty: &Terminal, buf: &mut [u8]) -> io::Result<usize> {
    tty.async_io(Interest::READABLE, |mut file| file.read(buf))
        .await
}

// A terminal can answer colour, cursor position and capability queries
// without a human present. Focus reports also arrive when switching tabs.
// Treat anything we don't recognize as a takeover, never discard the bytes.
fn user_input(mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        match bytes {
            [0x1b, b'[', rest @ ..] => {
                let Some(end) = rest.iter().position(|b| (0x40..=0x7e).contains(b)) else {
                    return true;
                };
                match rest[end] {
                    b'I' | b'O' | b'R' | b'c' | b'y' | b'n' | b't' => {}
                    b'u' if rest.starts_with(b"?") => {}
                    _ => return true,
                }
                bytes = &rest[end + 1..];
            }
            // OSC, DCS and Kitty graphics probe replies (APC).
            [0x1b, b']' | b'P' | b'_', rest @ ..] => {
                let Some(end) = rest.iter().position(|b| matches!(b, 7 | 0x1b)) else {
                    return true;
                };
                bytes = match &rest[end..] {
                    [7, tail @ ..] | [0x1b, b'\\', tail @ ..] => tail,
                    _ => return true,
                };
            }
            _ => return true,
        }
    }
    false
}

async fn forward_input(
    outer: &Terminal,
    inner: &Terminal,
    delay: Duration,
    claimed: &mut Option<File>,
) -> Result<()> {
    let mut buf = [0; 8192];
    let expiry = sleep(delay);
    tokio::pin!(expiry);
    loop {
        let n = tokio::select! {
            biased;
            result = read(outer, &mut buf) => result?,
            () = &mut expiry, if claimed.is_none() => return Ok(()),
        };
        if n == 0 {
            return Ok(());
        }
        if claimed.is_none() && user_input(&buf[..n]) {
            // Serialize with make_room even when it already read our old
            // status. A tab selected for eviction never accepts new input.
            let lock = File::open("/proc/self")?;
            lock.try_lock().context("Tab already retiring")?;
            *claimed = Some(lock);
            // The lock protects the tab. Retire only our review record
            // so Rex keeps the native CLI's status and icon on first input.
            write_all(outer, b"\x1b]7501;state=clear:id=maid-review\x07").await?;
        }
        write_all(inner, &buf[..n]).await?;
    }
}

async fn forward_output(inner: &Terminal, outer: &Terminal) -> io::Result<()> {
    let mut buf = [0; 16384];
    loop {
        match read(inner, &mut buf).await {
            Ok(0) => return Ok(()),
            Err(err) if err.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => {
                return Ok(());
            }
            Err(err) => return Err(err),
            Ok(n) => write_all(outer, &buf[..n]).await?,
        }
    }
}

pub(super) async fn run(mut cmd: Command, delay: Duration) -> Result<()> {
    let mut resize = signal(SignalKind::window_change())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let outer = RawTerminal::open()?;
    let flags = OpenptFlags::RDWR | OpenptFlags::CLOEXEC | OpenptFlags::NOCTTY;
    let master = pty::openpt(flags)?;
    pty::grantpt(&master)?;
    pty::unlockpt(&master)?;
    let slave = pty::ioctl_tiocgptpeer(&master, flags)?;
    fs::fcntl_setfl(&master, OFlags::NONBLOCK)?;
    let inner = AsyncFd::new(File::from(master))?;
    let resize_inner =
        || termios::tcsetwinsize(inner.get_ref(), termios::tcgetwinsize(outer.tty.get_ref())?);
    resize_inner()?;
    let mut child = cmd
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave))
        .spawn()
        .context("could not start interactive agent")?;
    drop(cmd);
    let mut claimed = None;
    let status = {
        let input = forward_input(&outer.tty, &inner, delay, &mut claimed);
        let output = async { tokio::try_join!(forward_output(&inner, &outer.tty), child.wait()) };
        tokio::pin!(input, output);
        loop {
            tokio::select! {
                result = &mut input => {
                    result?;
                    break None;
                }
                result = &mut output => break Some(result?.1),
                _ = resize.recv() => resize_inner()?,
                _ = hangup.recv() => break None,
                _ = terminate.recv() => break None,
            }
        }
    };
    if let Some(status) = status {
        // An interrupt or declining a prompt can also exit nonzero. Only
        // unattended startup failures should return to a result tab.
        ensure!(
            claimed.is_some() || status.success(),
            "interactive agent exited with {status}"
        );
    } else {
        let _ = child.kill().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_keys_and_pastes_but_not_terminal_reports() {
        for report in [
            "\x1b[1;22R",
            "\x1bP>|rex 1.0.1\x1b\\\x1b[?0u\x1b]7501;?:states=idle,working\x07\x1b[?62;22c",
            "\x1b[?2026;2$y\x1b_Gi=31;OK\x1b\\",
            "\x1b[6;16;8t\x1b[?1016;2$y\x1b[?62;22c",
            "\x1b[?1;2c\x1b[?0u",
            "\x1b[I\x1b[O",
            "\x1b]11;rgb:0000/0000/0000\x1b\\",
        ] {
            assert!(!user_input(report.as_bytes()));
            assert!(user_input(format!("{report}a").as_bytes()));
        }
        for key in [
            "a",
            "\r",
            "\x1b[A",
            "\x1b",
            "\x1b[97u",
            "\x1b[200~hello\x1b[201~",
        ] {
            assert!(user_input(key.as_bytes()));
        }
    }
}
