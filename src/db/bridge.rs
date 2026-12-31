use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::time::Duration;

use nix::sys::socket::{SockaddrIn, getpeername, getsockname};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::task::JoinSet;
use tokio::time::sleep;

const ACCEPT_AGAIN: Duration = Duration::from_millis(100);

// `mysql_async` drops TLS without a word when it is given a socket file, and has no other way in
// than a port. So it gets a port that only this process can use, and the bytes go on to the socket
pub struct Bridge {
    pub port: u16,
    _tasks: JoinSet<()>,
}

impl Bridge {
    pub async fn new(socket: PathBuf) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let SocketAddr::V4(own) = listener.local_addr()? else {
            return Err(io::Error::other("the port is not an IPv4 one"));
        };

        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            // Dropped with this task, and every connection with it
            let mut open = JoinSet::new();
            loop {
                let accepted = listener.accept().await;
                while open.try_join_next().is_some() {}
                match accepted {
                    // Any user of this computer can reach the port, and is turned away here
                    Ok((stream, SocketAddr::V4(peer))) if is_ours(peer, own) => {
                        open.spawn(carry(stream, socket.clone()));
                    }
                    Ok(_) => {}
                    // Too many open files, and there may be fewer in a moment
                    Err(_) => sleep(ACCEPT_AGAIN).await,
                }
            }
        });

        Ok(Self {
            port: own.port(),
            _tasks: tasks,
        })
    }
}

async fn carry(mut stream: TcpStream, socket: PathBuf) {
    let _ = stream.set_nodelay(true);
    if let Ok(mut tunnel) = UnixStream::connect(socket).await {
        let _ = copy_bidirectional(&mut stream, &mut tunnel).await;
    }
}

// Both ends of a connection of our own are open files of this process
pub fn is_ours(peer: SocketAddrV4, own: SocketAddrV4) -> bool {
    let Ok(files) = std::fs::read_dir("/dev/fd") else {
        return false;
    };

    files
        .flatten()
        .filter_map(|file| file.file_name().to_str()?.parse().ok())
        .any(|file| {
            getsockname::<SockaddrIn>(file).is_ok_and(|address| SocketAddrV4::from(address) == peer)
                && getpeername::<SockaddrIn>(file)
                    .is_ok_and(|address| SocketAddrV4::from(address) == own)
        })
}
