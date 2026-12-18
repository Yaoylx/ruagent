//! Terminal mode ownership: enter/restore ordering, synchronized frames,
//! keyboard enhancement and mouse mode bookkeeping. No query sequences are
//! ever written — stdin carries keyboard/mouse/paste only (plan §4.1).

use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        disable_raw_mode, enable_raw_mode,
    },
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::{
    io::{self, Stdout, Write},
    panic,
    sync::atomic::{AtomicBool, Ordering},
};

/// crossterm's `EnableMouseCapture` also enables `?1003`/`?1015`; the plan
/// fixes the exact byte set, so the modes are written literally.
pub(super) const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
pub(super) const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";

static MOUSE_ENABLED: AtomicBool = AtomicBool::new(false);
static KBD_PUSHED: AtomicBool = AtomicBool::new(false);

pub(super) fn mouse_is_enabled() -> bool {
    MOUSE_ENABLED.load(Ordering::Acquire)
}

pub(super) fn write_mouse(out: &mut impl Write, on: bool) -> io::Result<()> {
    out.write_all(if on {
        MOUSE_ON.as_bytes()
    } else {
        MOUSE_OFF.as_bytes()
    })?;
    MOUSE_ENABLED.store(on, Ordering::Release);
    Ok(())
}

fn push_keyboard(out: &mut impl Write) -> io::Result<()> {
    execute!(
        out,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )?;
    KBD_PUSHED.store(true, Ordering::Release);
    Ok(())
}

fn pop_keyboard(out: &mut impl Write) -> io::Result<()> {
    execute!(out, PopKeyboardEnhancementFlags)?;
    KBD_PUSHED.store(false, Ordering::Release);
    Ok(())
}

pub(super) struct Guard {
    pub terminal: Terminal<CrosstermBackend<Stdout>>,
    active: bool,
    keyboard: bool,
    mouse: bool,
}

impl Guard {
    /// Enter order: raw mode → alternate screen → bracketed paste →
    /// keyboard enhancement (skipped for dumb terminals) → mouse →
    /// Terminal::new. Any failure rolls back completed steps in reverse.
    pub fn enter(mouse: bool) -> io::Result<Self> {
        enable_raw_mode()?;
        let result = (|| -> io::Result<Self> {
            let mut stdout = io::stdout();
            execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
            let mut keyboard = false;
            if std::env::var("TERM").ok().as_deref() != Some("dumb") {
                push_keyboard(&mut stdout)?;
                keyboard = true;
            }
            if mouse {
                write_mouse(&mut stdout, true)?;
            }
            let terminal =
                Terminal::new(CrosstermBackend::new(stdout)).map_err(io::Error::other)?;
            Ok(Self {
                terminal,
                active: true,
                keyboard,
                mouse,
            })
        })();
        match result {
            Ok(guard) => Ok(guard),
            Err(error) => {
                let mut stdout = io::stdout();
                if mouse_is_enabled() {
                    let _ = write_mouse(&mut stdout, false);
                }
                if KBD_PUSHED.load(Ordering::Acquire) {
                    let _ = pop_keyboard(&mut stdout);
                }
                let _ = execute!(stdout, DisableBracketedPaste, LeaveAlternateScreen);
                let _ = disable_raw_mode();
                Err(error)
            }
        }
    }

    /// Restore order (exit, suspend and panic all share it): end sync,
    /// mouse off (only when on), keyboard pop (only when pushed),
    /// bracketed paste off, leave alternate screen, show cursor, raw off.
    pub fn restore(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        let out = self.terminal.backend_mut();
        let mut first: io::Result<()> = Ok(());
        let mut record = |result: io::Result<()>| {
            if first.is_ok() {
                first = result;
            }
        };
        record(execute_modes(out, self.mouse, self.keyboard));
        record(disable_raw_mode());
        self.mouse = false;
        self.keyboard = false;
        first
    }

    /// Suspend for the external editor (plan §5.5.3): the same ordered
    /// teardown as restore — sync end, mouse off, keyboard pop (only
    /// when pushed), bracketed paste off, leave alternate screen, show
    /// cursor, raw off — but the guard stays ACTIVE so resume can bring
    /// everything back. Failure is terminal failure, not a silent
    /// half-suspended state: reported, never downgraded.
    pub fn suspend(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        let out = self.terminal.backend_mut();
        let mut first: io::Result<()> = Ok(());
        let mut record = |result: io::Result<()>| {
            if first.is_ok() {
                first = result;
            }
        };
        record(execute_modes(out, self.mouse, self.keyboard));
        record(disable_raw_mode());
        first
    }

    /// Resume after the editor: the enter order exactly — raw mode,
    /// alternate screen, bracketed paste, keyboard push (when it had
    /// been pushed), mouse (when it had been on) — then a full repaint
    /// forced by resetting the terminal buffers with a pure-output
    /// clear. `terminal.clear()` is forbidden: ratatui 0.30 implements
    /// it through `get_cursor_position`, which emits `ESC [ 6n` and
    /// blocks for a reply — a query sequence on stdin, exactly what
    /// §4.1.1/§5.2.6 rule out.
    pub fn resume(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        let mut stdout = io::stdout();
        enable_raw_mode()?;
        execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
        if self.keyboard {
            push_keyboard(&mut stdout)?;
        }
        if self.mouse {
            write_mouse(&mut stdout, true)?;
        }
        // Pure output, no reply expected: CSI 2J + home, then the whole
        // backing buffer is invalidated so the next frame redraws
        // everything (plan §5.2.6 恢复).
        use crossterm::{
            cursor::MoveTo,
            terminal::{Clear, ClearType},
        };
        queue!(stdout, MoveTo(0, 0), Clear(ClearType::All))?;
        stdout.flush()?;
        // Rebuilding the Terminal resets both buffers — the diff of
        // the next frame is a full repaint. The backend is recreated
        // against the same stdout (CrosstermBackend is a thin writer).
        let size = self.terminal.size().unwrap_or_default();
        let mut rebuilt =
            Terminal::new(CrosstermBackend::new(io::stdout())).map_err(io::Error::other)?;
        if size.width > 0 && size.height > 0 {
            rebuilt
                .resize(ratatui::layout::Rect::new(0, 0, size.width, size.height))
                .map_err(io::Error::other)?;
        }
        self.terminal = rebuilt;
        Ok(())
    }
}

fn execute_modes(out: &mut impl Write, mouse: bool, keyboard: bool) -> io::Result<()> {
    // The sync-end is unconditional: a terminal not in sync mode ignores it.
    queue!(out, EndSynchronizedUpdate)?;
    if mouse {
        write_mouse(out, false)?;
    }
    if keyboard {
        pop_keyboard(out)?;
    }
    execute!(out, DisableBracketedPaste, LeaveAlternateScreen, Show)?;
    out.flush()
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

pub(crate) fn install_panic_hook() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let mut stdout = io::stdout();
        let _ = execute_modes(
            &mut stdout,
            mouse_is_enabled(),
            KBD_PUSHED.load(Ordering::Acquire),
        );
        let _ = disable_raw_mode();
        previous(info);
    }));
}

pub(crate) fn available() -> bool {
    use std::io::IsTerminal;
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

#[cfg(unix)]
fn check_terminal_fds(descriptors: &[std::os::fd::RawFd]) -> io::Result<()> {
    let mut fds: Vec<_> = descriptors
        .iter()
        .map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // Polling never consumes keyboard input. macOS requires a readiness
    // interest here to report a PTY hangup; crossterm still owns the
    // actual input stream.
    let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    if fds
        .iter()
        .any(|fd| fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
    {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "Terminal connection closed",
        ));
    }
    Ok(())
}

/// Hangup detection independent of drawing: it runs every loop pass even
/// when the idle UI renders nothing (plan §5.5.2).
pub(crate) fn check_terminal_connection() -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        check_terminal_fds(&[io::stdin().as_raw_fd(), io::stdout().as_raw_fd()])?;
    }
    Ok(())
}

/// One synchronized frame: `?2026h` … draw … `?2026l` … flush. When the
/// draw or flush fails, the end sequence is still emitted on a
/// best-effort basis before the original error propagates (plan §5.5.2).
pub(crate) fn draw_frame(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    render: impl FnOnce(&mut ratatui::Frame),
) -> io::Result<()> {
    let out = terminal.backend_mut();
    queue!(out, BeginSynchronizedUpdate)?;
    out.flush()?;
    let result = terminal.draw(render).map(|_| ()).map_err(io::Error::other);
    let end = queue!(terminal.backend_mut(), EndSynchronizedUpdate)
        .and_then(|()| terminal.backend_mut().flush());
    match (result, end) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_mode_bytes() {
        let mut on = Vec::new();
        write_mouse(&mut on, true).unwrap();
        assert_eq!(on, b"\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        let mut off = Vec::new();
        write_mouse(&mut off, false).unwrap();
        assert_eq!(off, b"\x1b[?1006l\x1b[?1002l\x1b[?1000l");
        write_mouse(&mut Vec::new(), true).unwrap();
    }

    #[test]
    fn restore_sequence_respects_state() {
        let mut out = Vec::new();
        execute_modes(&mut out, true, true).unwrap();
        let text = String::from_utf8_lossy(&out);
        let sync_end = text.find("\x1b[?2026l").unwrap();
        let mouse = text.find("\x1b[?1006l").unwrap();
        let kbd = text.find("\x1b[<1u").unwrap();
        let paste = text.find("\x1b[?2004l").unwrap();
        let screen = text.find("\x1b[?1049l").unwrap();
        assert!(sync_end < mouse && mouse < kbd && kbd < paste && paste < screen);
        // Keyboard flags are only popped when they were pushed.
        let mut out = Vec::new();
        execute_modes(&mut out, true, false).unwrap();
        assert!(!String::from_utf8_lossy(&out).contains("\x1b[<1u"));
        let mut out = Vec::new();
        execute_modes(&mut out, false, true).unwrap();
        assert!(!String::from_utf8_lossy(&out).contains("\x1b[?1000l"));
        write_mouse(&mut Vec::new(), true).unwrap();
    }
}
