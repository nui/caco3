use nix::fcntl::OFlag;
use nix::pty::PtyMaster;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Stdio;
use std::task::{Poll, ready};
use tokio::io::unix::AsyncFd;
use tokio::process::Child;

use super::sys::get_child_pty_path;
use super::{AllocateError, ResizeError, SpawnError, sys};

pub struct PtyPair {
    pty_master: PtyMaster,
    child_pty: File,
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PtySize {
    pub height: u16,
    pub width: u16,
}

impl PtySize {
    pub fn clamp_max_square(self, size: u16) -> Self {
        let height = self.height.min(size);
        let width = self.width.min(size);
        Self { height, width }
    }

    pub fn rows(self) -> u16 {
        self.height
    }

    pub fn cols(self) -> u16 {
        self.width
    }
}

impl PtyPair {
    /// Allocate a new pseudo terminal with file descriptors for the parent and child end of the terminal.
    fn new() -> Result<Self, AllocateError> {
        let pty_master = nix::pty::posix_openpt(
            OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        )
        .map_err(io::Error::from)
        .map_err(AllocateError::Open)?;
        nix::pty::grantpt(&pty_master)
            .map_err(io::Error::from)
            .map_err(AllocateError::Grant)?;
        nix::pty::unlockpt(&pty_master)
            .map_err(io::Error::from)
            .map_err(AllocateError::Unlock)?;
        let child_pty_path =
            get_child_pty_path(&pty_master).map_err(AllocateError::GetChildName)?;
        // O_NOCTTY is required to prevent agent process attach to pty
        // I don't think O_NONBLOCK is needed, we never read this file from master side
        // It is converted into std::process::Stdio and used by slave side
        let child_flags = OFlag::O_NOCTTY;
        let child_pty = std::fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(child_flags.bits())
            .open(&child_pty_path)
            .map_err(AllocateError::OpenChild)?;
        Ok(Self {
            pty_master,
            child_pty,
        })
    }

    /// Spawn a child process as the session leader of a new process group with the pseudo terminal as controlling terminal.
    ///
    /// Also returns the parent side of the pseudo terminal as [`PseudoTerminal`] object.
    pub async fn spawn(
        self,
        mut command: tokio::process::Command,
        stdin: bool,
        pty_size: Option<PtySize>,
    ) -> Result<(PseudoTerminal, Child), SpawnError> {
        let Self {
            pty_master,
            child_pty,
        } = self;
        command.stdout(child_pty.try_clone().map_err(SpawnError::DuplicateStdio)?);
        command.stderr(child_pty.try_clone().map_err(SpawnError::DuplicateStdio)?);
        if stdin {
            command.stdin(child_pty);
        } else {
            command.stdin(Stdio::null());
        }
        unsafe {
            command.pre_exec(move || {
                sys::create_process_group()
                    .map_err(SpawnError::CreateSession)
                    .map_err(io::Error::other)?;
                sys::set_controlling_terminal_to_stdout()
                    .map_err(SpawnError::SetControllingTerminal)
                    .map_err(io::Error::other)?;
                Ok(())
            });
        };
        let pty = PseudoTerminal::new(pty_master)?;
        if let Some(pty_size) = pty_size {
            // resize before spawn so command get correct tty size from start
            pty.resize(pty_size)
                .map_err(|err| SpawnError::Resize(err.0))?;
        }
        let child = command.spawn().map_err(SpawnError::Spawn)?;
        Ok((pty, child))
    }
}

pub struct PseudoTerminal {
    inner: AsyncFd<PtyMaster>,
}

impl PseudoTerminal {
    /// Allocate a new pseudo terminal.
    pub fn allocate() -> Result<PtyPair, AllocateError> {
        PtyPair::new()
    }

    fn new(pty_master: PtyMaster) -> Result<Self, SpawnError> {
        // SAFETY: `PtyMaster`` keeps the underlying file descriptor open and unchanged while owned by `AsyncFd`.
        match unsafe { AsyncFd::register(pty_master) } {
            Ok(inner) => Ok(Self { inner }),
            Err(err) => Err(SpawnError::WrapAsyncFd(err.into_parts().1)),
        }
    }

    /// Resize the pseudo-terminal.
    ///
    /// Should be called when the terminal emulator changes size.
    pub fn resize(&self, pty_size: PtySize) -> Result<(), ResizeError> {
        sys::resize_pty(self.inner.as_fd(), pty_size.height, pty_size.width).map_err(ResizeError)
    }
}

impl tokio::io::AsyncRead for PseudoTerminal {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        poll_read_impl(&self.inner, cx, buf)
    }
}

impl tokio::io::AsyncRead for &PseudoTerminal {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        poll_read_impl(&self.inner, cx, buf)
    }
}

fn poll_read_impl(
    fd: &AsyncFd<PtyMaster>,
    cx: &mut std::task::Context<'_>,
    buf: &mut tokio::io::ReadBuf<'_>,
) -> Poll<io::Result<()>> {
    loop {
        let mut guard = ready!(fd.poll_read_ready(cx))?;

        let unfilled = buf.initialize_unfilled();
        match guard.try_io(|inner| inner.get_ref().read(unfilled)) {
            Ok(Ok(len)) => {
                buf.advance(len);
                return Poll::Ready(Ok(()));
            }
            Ok(Err(err)) => return Poll::Ready(Err(err)),
            // Readiness was stale, we polls `AsyncFd` again.
            Err(_would_block) => continue,
        }
    }
}

impl tokio::io::AsyncWrite for PseudoTerminal {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        poll_write_impl(&self.inner, cx, buf)
    }

    // Flushing on a tty master is no-op because it has no buffering to flush.
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    // There is no half-close on a tty master.
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

impl tokio::io::AsyncWrite for &PseudoTerminal {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        poll_write_impl(&self.inner, cx, buf)
    }

    // Flushing on a tty master is no-op because it has no buffering to flush.
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    // There is no half-close on a tty master.
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

fn poll_write_impl(
    fd: &AsyncFd<PtyMaster>,
    cx: &mut std::task::Context<'_>,
    buf: &[u8],
) -> Poll<Result<usize, io::Error>> {
    loop {
        let mut guard = ready!(fd.poll_write_ready(cx))?;
        match guard.try_io(|inner| inner.get_ref().write(buf)) {
            Ok(result) => return Poll::Ready(result),
            // Readiness was stale, we polls `AsyncFd` again.
            Err(_would_block) => continue,
        }
    }
}
