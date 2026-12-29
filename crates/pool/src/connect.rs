//! Connect to an upstream once, even if one IP family has a route that
//! silently drops packets. Only the winning socket carries the request.
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use std::{io, net::SocketAddr, time::Duration};
use tokio::net::{TcpStream, lookup_host};

pub(crate) async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let addresses: Vec<_> = lookup_host((host, port)).await?.collect();
    dial(&addresses).await
}

async fn dial(addresses: &[SocketAddr]) -> io::Result<TcpStream> {
    let Some(order) = olo_net::dual_stack_order(addresses) else {
        return TcpStream::connect(addresses).await;
    };
    // Stagger TCP attempts, advancing immediately on refusal. Dropping
    // the futures cancels the losers and respects the caller's deadline.
    let mut pending = FuturesUnordered::new();
    let mut next = order.into_iter();
    pending.push(TcpStream::connect(next.next().unwrap()));
    loop {
        tokio::select! {
            Some(result) = pending.next() => match result {
                Ok(stream) => return Ok(stream),
                Err(e) if pending.is_empty() && next.len() == 0 => return Err(e),
                Err(_) => {}
            },
            () = tokio::time::sleep(Duration::from_millis(250)), if next.len() > 0 => {}
        }
        if let Some(address) = next.next() {
            pending.push(TcpStream::connect(address));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpSocket};

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn a_stalled_family_does_not_block_the_tunnel() {
        // A full local listen queue drops the next SYN. No packets leave this host.
        let socket = TcpSocket::new_v6().unwrap();
        socket.bind("[::1]:0".parse().unwrap()).unwrap();
        let stalled = socket.listen(0).unwrap();
        let first = stalled.local_addr().unwrap();
        let _full = TcpStream::connect(first).await.unwrap();
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let stalled_v4 = socket.listen(0).unwrap();
        let second = stalled_v4.local_addr().unwrap();
        let _full_v4 = TcpStream::connect(second).await.unwrap();
        let ready = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = ready.local_addr().unwrap();
        let addresses = [first, first, second, other];
        const CONNECT_HANG_GUARD: Duration = Duration::from_secs(15);
        let connected = tokio::time::timeout(CONNECT_HANG_GUARD, dial(&addresses)).await.unwrap().unwrap();
        assert_eq!(connected.peer_addr().unwrap(), other);
    }
}
