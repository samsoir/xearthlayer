//! Sockets counted from `/proc/net/tcp{,6}`, the view a router has of them.
//! Linux only. Included by path by the test binaries that count sockets.

use std::collections::{HashMap, HashSet};

const SYN_SENT: &str = "02";
const ESTABLISHED: &str = "01";

#[derive(Debug, Default, Clone, Copy)]
pub struct Sockets {
    pub syn_sent: usize,
    pub established: usize,
}

impl Sockets {
    pub fn total(self) -> usize {
        self.syn_sent + self.established
    }
}

/// Every line of the TCP tables, as (local, remote, state, inode).
fn table_rows() -> Vec<(String, String, String, String)> {
    let mut rows = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(table) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() > 9 {
                rows.push((f[1].into(), f[2].into(), f[3].into(), f[9].into()));
            }
        }
    }
    rows
}

fn count<'a>(states: impl Iterator<Item = &'a String>) -> Sockets {
    let mut sockets = Sockets::default();
    for state in states {
        match state.as_str() {
            SYN_SENT => sockets.syn_sent += 1,
            ESTABLISHED => sockets.established += 1,
            _ => {}
        }
    }
    sockets
}

/// The sockets whose remote end is `port` on this host: a client's sockets
/// to a loopback server. The kernel writes these tables a page at a time
/// and resumes each page where its hash chain left off, so a socket inserted
/// while it is read can appear twice; keyed by local address, each is
/// counted once, in the last state seen.
pub fn to_port(port: u16) -> Sockets {
    let mut states = HashMap::new();
    for (local, remote, state, _) in table_rows() {
        let remote_port = remote
            .rsplit(':')
            .next()
            .and_then(|hex| u16::from_str_radix(hex, 16).ok());
        if remote_port == Some(port) {
            states.insert(local, state);
        }
    }
    count(states.values())
}

/// This process's own sockets, by the inodes of its file descriptors.
pub fn own() -> Sockets {
    let inodes: HashSet<String> = std::fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter_map(|link| {
            link.to_str()
                .and_then(|s| s.strip_prefix("socket:["))
                .and_then(|s| s.strip_suffix(']'))
                .map(str::to_string)
        })
        .collect();
    let mut states = HashMap::new();
    for (local, _, state, inode) in table_rows() {
        if inodes.contains(&inode) {
            states.insert(local, state);
        }
    }
    count(states.values())
}

/// The tests hold a few thousand sockets, more than a default soft limit of
/// 1024 descriptors; `run` raises it the same way.
pub fn raise_fd_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit and setrlimit only read and write `limit`.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// This process's own sockets in `ESTABLISHED` or `SYN_SENT`, as (local,
/// remote) address pairs in `/proc/net` hex: which hosts and how many
/// distinct connections.
pub fn own_connections() -> Vec<(String, String)> {
    let inodes: HashSet<String> = std::fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter_map(|link| {
            link.to_str()
                .and_then(|s| s.strip_prefix("socket:["))
                .and_then(|s| s.strip_suffix(']'))
                .map(str::to_string)
        })
        .collect();
    let mut rows = HashMap::new();
    for (local, remote, state, inode) in table_rows() {
        if inodes.contains(&inode) && (state == SYN_SENT || state == ESTABLISHED) {
            rows.insert(local, remote);
        }
    }
    rows.into_iter().collect()
}
