//! Sockets counted from `/proc/net/tcp{,6}`, the view a router has of them.
//! Linux only. Included by path by the test binaries that count sockets.
//!
//! One read of those tables is not one snapshot. The kernel writes them a
//! page at a time, so sockets come and go while a read goes through a
//! thousand lines: a socket that closes early in the read and its
//! replacement, opening late in it, are both counted, though they were never
//! open together. On the Linux CI runner one read counted 270, and on
//! another day 283, SYN-SENT sockets where the client held at most 256
//! (#514). So a peak is taken with [`Agreement`]: a socket counts only when
//! two consecutive reads both see it in the same state ([`agreed`]), which
//! is never more than the lower of the two reads. A real excess persists
//! across reads: the sockets #353 piled up waited a second or more in
//! SYN-SENT for a retransmit, against reads a few milliseconds apart.

use std::collections::{HashMap, HashSet};

const SYN_SENT: &str = "02";
const ESTABLISHED: &str = "01";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Sockets {
    pub syn_sent: usize,
    pub established: usize,
}

impl Sockets {
    pub fn total(self) -> usize {
        self.syn_sent + self.established
    }
}

/// One line of a TCP table: the fields read from it, in `/proc/net` hex.
#[derive(Debug, Clone)]
struct Row {
    local: String,
    remote: String,
    state: String,
    inode: String,
}

/// A socket's identity in the tables: its two addresses and its inode. The
/// inode tells apart two sockets that used the same addresses one after the
/// other, and the remote address two that share a local port.
type Identity = (String, String, String);

/// One read of the TCP tables, the rows a filter kept: each socket once, in
/// the last state the read saw it in. The kernel resumes each page where its
/// hash chain left off, so a socket inserted during the read can be listed
/// twice.
#[derive(Debug, Default)]
pub struct Reading {
    states: HashMap<Identity, String>,
}

impl Reading {
    fn of(rows: impl IntoIterator<Item = Row>, keep: impl Fn(&Row) -> bool) -> Self {
        let states = rows
            .into_iter()
            .filter(|row| keep(row))
            .map(|row| ((row.local, row.remote, row.inode), row.state))
            .collect();
        Self { states }
    }

    /// What this read alone counted: for a wait until no socket is left,
    /// never for a peak (see [`agreed`]).
    pub fn count(&self) -> Sockets {
        count(self.states.values())
    }

    /// The sockets in `ESTABLISHED` or `SYN_SENT`, as (local, remote)
    /// address pairs.
    fn connections(self) -> Vec<(String, String)> {
        self.states
            .into_iter()
            .filter(|(_, state)| state == SYN_SENT || state == ESTABLISHED)
            .map(|((local, remote, _), _)| (local, remote))
            .collect()
    }
}

/// The sockets two consecutive reads agree on: those both reads saw, in the
/// same state. The one rule for a peak (#514).
///
/// Each such socket was in that state from its sighting in `earlier` to its
/// sighting in `later` (a socket that leaves `SYN_SENT` or `ESTABLISHED`
/// never comes back to it), and every sighting in `earlier` came before
/// every sighting in `later`, so all of them were in their states at once,
/// when `earlier` ended. The count is therefore never above the sockets
/// open at that instant, wherever in either read a socket closed or opened.
/// The lower of the two reads' counts per state would not do: under steady
/// replacement every read counts the same few extra, and the lower of two
/// over-counts is still one.
pub fn agreed(earlier: &Reading, later: &Reading) -> Sockets {
    count(
        earlier
            .states
            .iter()
            .filter(|(identity, state)| later.states.get(*identity) == Some(*state))
            .map(|(_, state)| state),
    )
}

/// Peak counts from reads taken one after another: each read counts what it
/// agrees on with the read before it ([`agreed`]).
#[derive(Debug, Default)]
pub struct Agreement {
    previous: Option<Reading>,
}

impl Agreement {
    /// The sockets `now` agrees on with the read before it; none for the
    /// first read.
    pub fn next(&mut self, now: Reading) -> Sockets {
        let sockets = self
            .previous
            .as_ref()
            .map(|previous| agreed(previous, &now))
            .unwrap_or_default();
        self.previous = Some(now);
        sockets
    }
}

/// Every line of the TCP tables.
fn table_rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(table) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() > 9 {
                rows.push(Row {
                    local: f[1].into(),
                    remote: f[2].into(),
                    state: f[3].into(),
                    inode: f[9].into(),
                });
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
/// to a loopback server.
pub fn to_port(port: u16) -> Reading {
    Reading::of(table_rows(), |row| {
        let remote_port = row
            .remote
            .rsplit(':')
            .next()
            .and_then(|hex| u16::from_str_radix(hex, 16).ok());
        remote_port == Some(port)
    })
}

/// The inodes of this process's sockets, from its file descriptors.
fn own_inodes() -> HashSet<String> {
    std::fs::read_dir("/proc/self/fd")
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
        .collect()
}

/// This process's own sockets, by the inodes of its file descriptors.
pub fn own() -> Reading {
    let inodes = own_inodes();
    Reading::of(table_rows(), |row| inodes.contains(&row.inode))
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

/// This process's own sockets in `ESTABLISHED` or `SYN_SENT` in one read, as
/// (local, remote) address pairs in `/proc/net` hex: which hosts and how
/// many distinct connections.
pub fn own_connections() -> Vec<(String, String)> {
    own().connections()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client socket to port 0x1F90 from local port `local`.
    fn row(local: u16, state: &str, inode: u32) -> Row {
        Row {
            local: format!("0100007F:{local:04X}"),
            remote: "0100007F:1F90".into(),
            state: state.into(),
            inode: inode.to_string(),
        }
    }

    fn read(rows: Vec<Row>) -> Reading {
        Reading::of(rows, |_| true)
    }

    fn syn_sent(n: usize) -> Sockets {
        Sockets {
            syn_sent: n,
            established: 0,
        }
    }

    #[test]
    fn a_socket_closing_and_its_replacement_opening_within_one_read_count_once() {
        // The first read listed socket 1 before it closed and socket 2,
        // opened to replace it, after: two where one was ever open.
        let first = read(vec![row(40001, SYN_SENT, 1), row(40002, SYN_SENT, 2)]);
        let second = read(vec![row(40002, SYN_SENT, 2)]);
        assert_eq!(first.count(), syn_sent(2));
        assert_eq!(agreed(&first, &second), syn_sent(1));
    }

    #[test]
    fn reads_over_counting_alike_do_not_add_up_to_an_excess() {
        // Two sockets open at every instant, one replaced during each read
        // and one between them: each read counts three, so the lower of the
        // two would too.
        let first = read(vec![
            row(40001, SYN_SENT, 1),
            row(40002, SYN_SENT, 2),
            row(40003, SYN_SENT, 3),
        ]);
        let second = read(vec![
            row(40003, SYN_SENT, 3),
            row(40004, SYN_SENT, 4),
            row(40005, SYN_SENT, 5),
        ]);
        assert_eq!(first.count(), syn_sent(3));
        assert_eq!(second.count(), syn_sent(3));
        assert!(agreed(&first, &second).total() <= 2);
    }

    #[test]
    fn sockets_both_reads_see_are_counted_in_full() {
        let rows = |state| (0..300).map(|n| row(40000 + n, state, n.into())).collect();
        let first = read(rows(SYN_SENT));
        let second = read(rows(SYN_SENT));
        assert_eq!(agreed(&first, &second), syn_sent(300));
        let first = read(rows(ESTABLISHED));
        let second = read(rows(ESTABLISHED));
        assert_eq!(
            agreed(&first, &second),
            Sockets {
                syn_sent: 0,
                established: 300,
            }
        );
    }

    #[test]
    fn a_socket_that_changed_state_between_reads_counts_in_neither() {
        // Which state it was in when the first read ended is not known.
        let first = read(vec![row(40001, SYN_SENT, 1), row(40002, ESTABLISHED, 2)]);
        let second = read(vec![row(40001, ESTABLISHED, 1), row(40002, ESTABLISHED, 2)]);
        assert_eq!(
            agreed(&first, &second),
            Sockets {
                syn_sent: 0,
                established: 1,
            }
        );
    }

    #[test]
    fn a_new_socket_on_the_same_addresses_is_another_socket() {
        let first = read(vec![row(40001, SYN_SENT, 1)]);
        let second = read(vec![row(40001, SYN_SENT, 2)]);
        assert_eq!(agreed(&first, &second), Sockets::default());
    }

    #[test]
    fn a_socket_listed_twice_in_one_read_counts_once_in_its_last_state() {
        let reading = read(vec![row(40001, SYN_SENT, 1), row(40001, ESTABLISHED, 1)]);
        assert_eq!(
            reading.count(),
            Sockets {
                syn_sent: 0,
                established: 1,
            }
        );
    }

    #[test]
    fn a_read_keeps_only_the_rows_its_filter_keeps() {
        let reading = Reading::of(
            vec![row(40001, SYN_SENT, 1), row(40002, SYN_SENT, 2)],
            |row| row.inode == "2",
        );
        assert_eq!(reading.count(), syn_sent(1));
    }

    #[test]
    fn each_read_agrees_with_the_one_before_it() {
        let mut agreement = Agreement::default();
        let one = || read(vec![row(40001, SYN_SENT, 1)]);
        assert_eq!(agreement.next(one()), Sockets::default(), "a first read");
        assert_eq!(agreement.next(one()), syn_sent(1));
        assert_eq!(agreement.next(read(vec![])), Sockets::default());
        assert_eq!(
            agreement.next(one()),
            Sockets::default(),
            "agreed with the empty read before it, not the one before that"
        );
    }
}
