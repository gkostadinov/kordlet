//! Credentials of the other end of a local socket or pipe.
//!
//! POSIX: `SO_PEERCRED` on Linux; `getpeereid` with `LOCAL_PEERPID` on macOS. Windows: `GetNamedPipeClientProcessId`;
//! a named pipe has no uid, so `uid` is 0 there and the pipe's DACL decides which user may connect.

/// Something that has a peer: a connected Unix socket or a named-pipe instance.
pub trait PeerSource {
    /// The descriptor of the connection.
    #[cfg(unix)]
    fn peer_fd(&self) -> std::os::fd::BorrowedFd<'_>;
    /// The handle of the pipe instance.
    #[cfg(windows)]
    fn peer_handle(&self) -> std::os::windows::io::BorrowedHandle<'_>;
}

#[cfg(unix)]
impl<T: std::os::fd::AsFd> PeerSource for T {
    fn peer_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.as_fd()
    }
}

#[cfg(windows)]
impl<T: std::os::windows::io::AsHandle> PeerSource for T {
    fn peer_handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
        self.as_handle()
    }
}

/// The user and process id of the other end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub uid: u32,
    pub pid: u32,
}

/// Reads the credentials of the other end of a local connection.
pub fn peer_of(conn: &dyn PeerSource) -> std::io::Result<PeerCred> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let (uid, pid) = crate::posix::peer_cred(conn.peer_fd().as_raw_fd())?;
        Ok(PeerCred { uid, pid })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let pid = crate::windows::pipe_client_pid(conn.peer_handle().as_raw_handle())?;
        Ok(PeerCred { uid: 0, pid })
    }
}

/// The user id this process runs as (0 on Windows, where the DACL decides).
pub fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        crate::posix::euid()
    }
    #[cfg(windows)]
    {
        0
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_file_is_not_a_socket() {
        let file = tempfile::tempfile().unwrap();
        assert!(super::peer_of(&file).is_err());
    }
}
