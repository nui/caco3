use nix::pty::PtyMaster;
use std::ffi::c_int;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::PathBuf;

/// Resize a pseudo terminal using an ioctl.
pub fn resize_pty(file: BorrowedFd<'_>, height: u16, width: u16) -> io::Result<()> {
    let winsz = libc::winsize {
        ws_row: height,
        ws_col: width,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    check_return(unsafe { libc::ioctl(file.as_raw_fd(), libc::TIOCSWINSZ, &winsz) })?;
    Ok(())
}

/// Set the controlling terminal of the process group.
pub fn set_controlling_terminal_to_stdout() -> io::Result<()> {
    // 1 is stdout file descriptor
    #[allow(clippy::useless_conversion)] // not useless on all platforms
    check_return(unsafe { libc::ioctl(1, libc::TIOCSCTTY.into(), 0) })?;
    Ok(())
}

/// Check the return value of a libc function that returns a `c_int`.
fn check_return(value: c_int) -> io::Result<c_int> {
    if value >= 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Create a new process group of which the calling process will be the session leader.
pub fn create_process_group() -> io::Result<()> {
    let _sid = nix::unistd::setsid()?;
    Ok(())
}

#[cfg(target_os = "linux")]
/// Get the path of the child terminal device.
pub fn get_child_pty_path(pty_master: &PtyMaster) -> io::Result<PathBuf> {
    nix::pty::ptsname_r(pty_master)
        .map(PathBuf::from)
        .map_err(io::Error::from)
}

#[cfg(target_os = "macos")]
/// Get the path of the child terminal device.
pub fn get_child_pty_path(pty_master: &PtyMaster) -> io::Result<PathBuf> {
    let slave_name = unsafe { nix::pty::ptsname(pty_master) };
    slave_name.map(PathBuf::from).map_err(io::Error::from)
}
