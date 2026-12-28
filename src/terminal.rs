//! Unix event source. A self-pipe wakes poll even when a signal arrives
//! between checking the stop flag and entering the kernel.
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Instant;

static WAKE: AtomicI32 = AtomicI32::new(-1);

pub fn wake() {
    let fd = WAKE.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write is async-signal-safe. A full socket is already readable.
        unsafe {
            libc::write(fd, b"x".as_ptr().cast(), 1);
        }
    }
}

extern "C" fn resized(_: libc::c_int) {
    wake();
}

pub struct Events {
    reader: UnixStream,
    _writer: UnixStream,
}

impl Events {
    pub fn new() -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        writer.set_nonblocking(true)?;
        WAKE.store(writer.as_raw_fd(), Ordering::Relaxed);
        Ok(Self { reader, _writer: writer })
    }

    /// Return true for keyboard input, false for a timer, resize or stop.
    pub fn wait(&mut self, keyboard: bool, until: Option<Instant>) -> io::Result<bool> {
        let timeout = until.map_or(-1, |at| {
            let left = at.saturating_duration_since(Instant::now());
            left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
        let mut fds = [
            libc::pollfd { fd: self.reader.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: if keyboard { 0 } else { -1 }, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: both entries are initialized and live for the call.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error);
        }
        if fds[0].revents != 0 {
            let _ = self.reader.read(&mut [0; 256])?;
        }
        Ok(fds[1].revents != 0)
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        WAKE.store(-1, Ordering::Relaxed);
    }
}

/// Keep normal output processing and signal keys. Only line buffering
/// and echo need to change for single-key navigation.
pub struct Screen {
    original: libc::termios,
    previous: Vec<String>,
}

impl Screen {
    pub fn enter() -> io::Result<Self> {
        // SAFETY: tcgetattr initializes the struct before we read it.
        let original = unsafe {
            let mut attr = std::mem::MaybeUninit::uninit();
            if libc::tcgetattr(0, attr.as_mut_ptr()) < 0 {
                return Err(io::Error::last_os_error());
            }
            attr.assume_init()
        };
        let mut attr = original;
        attr.c_lflag &= !(libc::ICANON | libc::ECHO);
        attr.c_iflag &= !libc::IXON;
        attr.c_cc[libc::VMIN] = 1;
        attr.c_cc[libc::VTIME] = 0;
        attr.c_cc[libc::VSUSP] = 0;
        attr.c_cc[libc::VQUIT] = 0;
        // SAFETY: attr is a valid termios for stdin; resized only wakes poll.
        unsafe {
            libc::signal(libc::SIGWINCH, resized as *const () as libc::sighandler_t);
            if libc::tcsetattr(0, libc::TCSANOW, &attr) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let screen = Self { original, previous: vec![] };
        io::stdout().lock().write_all(b"\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[2J")?;
        io::stdout().flush()?;
        Ok(screen)
    }

    pub fn size(&self) -> (usize, usize) {
        // SAFETY: ioctl fills a writable winsize on success.
        unsafe {
            let mut win: libc::winsize = std::mem::zeroed();
            if libc::ioctl(1, libc::TIOCGWINSZ, &mut win) == 0 && win.ws_col > 0 && win.ws_row > 0 {
                return (usize::from(win.ws_col).min(240), usize::from(win.ws_row));
            }
        }
        (80, 24)
    }

    pub fn invalidate(&mut self) {
        self.previous.clear();
    }

    /// Use the unbuffered descriptor polled by Events. A buffered reader
    /// could hold keystrokes while poll sleeps on an empty descriptor.
    pub fn read_keys(&self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: the writable buffer spans exactly buf.len() bytes.
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    pub fn draw(&mut self, lines: Vec<String>) -> io::Result<()> {
        let mut buf = Vec::new();
        if self.previous.is_empty() {
            buf.extend_from_slice(b"\x1b[2J");
        }
        for i in 0..self.previous.len().max(lines.len()) {
            if self.previous.get(i) != lines.get(i) {
                use crate::display::bars::tui::{paint, Tone};
                let line = lines.get(i).map_or("", String::as_str);
                write!(buf, "\x1b[{};1H{}", i + 1, paint(Tone::Body, &format!("\x1b[2K{line}")))?;
            }
        }
        self.previous = lines;
        if !buf.is_empty() {
            let mut out = io::stdout().lock();
            out.write_all(&buf)?;
            out.flush()?;
        }
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        // SAFETY: restore exactly what tcgetattr returned.
        unsafe {
            libc::tcsetattr(0, libc::TCSAFLUSH, &self.original);
        }
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[0m\x1b[?2004l\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
    }
}
