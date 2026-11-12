//! Credentials of the other end of a local socket or pipe.

/// Something that has a peer: a Unix socket or a named pipe.
pub trait PeerSource {}

/// The user and process id of the other end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub uid: u32,
    pub pid: u32,
}

/// Reads the credentials of the other end of a local connection.
#[allow(unused)]
pub fn peer_of(conn: &dyn PeerSource) -> std::io::Result<PeerCred> {
    todo!()
}
