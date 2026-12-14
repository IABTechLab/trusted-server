use std::net::TcpStream;

pub(super) fn connected_to_listener(stream: &TcpStream) -> bool {
    // Linux can self-connect when the source port equals the target. A real
    // listener has distinct endpoints; address errors are fixture failures.
    stream.local_addr().expect("should read probe source")
        != stream.peer_addr().expect("should read probe peer")
}
