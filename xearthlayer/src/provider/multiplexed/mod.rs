//! The imagery client that carries a `network.connections` level's requests
//! in flight on as few sockets as each host allows: HTTP/2 hosts on a few
//! multiplexed connections, HTTP/1.1 hosts as before under #503's limits.

mod route;
