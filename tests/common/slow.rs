use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

// The code of a cancel request of PostgreSQL, after the length of the message
const CANCEL_REQUEST: [u8; 8] = [0, 0, 0, 16, 4, 210, 22, 46];

// A slow way to a server, which sees what goes through it while it is not encrypted
pub struct SlowWay {
    pub address: String,
    traffic: Arc<Traffic>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Loses {
    Nothing,
    Cancels,
    // All that connections after the first one say, so that they never get as far as a cancel
    LaterConnections,
}

struct Traffic {
    delay: Duration,
    loses: Loses,
    // What must never be on its way together with a cancel
    watched: &'static [&'static str],
    cancels: AtomicUsize,
    sleeps: AtomicUsize,
    unanswered_cancels: AtomicUsize,
    unanswered_watched: AtomicBool,
    overlaps: Mutex<Vec<String>>,
}

impl SlowWay {
    pub async fn to(address: &str, delay: Duration, watched: &'static [&'static str]) -> Self {
        Self::open(address, delay, watched, Loses::Nothing).await
    }

    pub async fn that(address: &str, loses: Loses) -> Self {
        Self::open(address, Duration::ZERO, &[], loses).await
    }

    async fn open(
        address: &str,
        delay: Duration,
        watched: &'static [&'static str],
        loses: Loses,
    ) -> Self {
        let start = address.find('@').unwrap() + 1;
        let end = start + address[start..].find('/').unwrap();
        let server = address[start..end].to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let own = listener.local_addr().unwrap();
        let traffic = Arc::new(Traffic {
            delay,
            loses,
            watched,
            cancels: AtomicUsize::new(0),
            sleeps: AtomicUsize::new(0),
            unanswered_cancels: AtomicUsize::new(0),
            unanswered_watched: AtomicBool::new(false),
            overlaps: Mutex::default(),
        });
        tokio::spawn({
            let traffic = Arc::clone(&traffic);
            async move {
                let mut is_first = true;
                while let Ok((client, _)) = listener.accept().await {
                    let is_silent = !is_first && loses == Loses::LaterConnections;
                    is_first = false;
                    let server = TcpStream::connect(&server).await.unwrap();
                    let _ = (client.set_nodelay(true), server.set_nodelay(true));
                    let (from_client, to_client) = client.into_split();
                    let (from_server, to_server) = server.into_split();
                    let has_cancel = Arc::new(AtomicBool::new(false));
                    let up = Arc::clone(&traffic).up(
                        from_client,
                        to_server,
                        has_cancel.clone(),
                        is_silent,
                    );
                    tokio::spawn(up);
                    let down = Arc::clone(&traffic).down(from_server, to_client, has_cancel);
                    tokio::spawn(down);
                }
            }
        });

        Self {
            address: format!("{}{own}{}", &address[..start], &address[end..]),
            traffic,
        }
    }

    pub fn cancels(&self) -> usize {
        self.traffic.cancels.load(Ordering::SeqCst)
    }

    // The statements that sleep, once they run and not only are prepared
    pub fn sleeps(&self) -> usize {
        self.traffic.sleeps.load(Ordering::SeqCst)
    }

    pub fn overlaps(&self) -> Vec<String> {
        self.traffic.overlaps.lock().unwrap().clone()
    }
}

impl Traffic {
    async fn up(
        self: Arc<Self>,
        from: OwnedReadHalf,
        to: OwnedWriteHalf,
        has_cancel: Arc<AtomicBool>,
        is_silent: bool,
    ) {
        let see = |bytes: &[u8]| {
            if is_silent {
                return false;
            }
            let text = String::from_utf8_lossy(bytes);
            if bytes.starts_with(&CANCEL_REQUEST) || text.contains("KILL QUERY") {
                has_cancel.store(true, Ordering::SeqCst);
                self.cancels.fetch_add(1, Ordering::SeqCst);
                self.unanswered_cancels.fetch_add(1, Ordering::SeqCst);
                if self.unanswered_watched.load(Ordering::SeqCst) {
                    self.overlap("a cancel was sent after", &text);
                }
                return self.loses != Loses::Cancels;
            }
            if bytes.starts_with(b"Q") && text.contains("sleep") {
                self.sleeps.fetch_add(1, Ordering::SeqCst);
            }
            // COM_QUERY of MySQL: a KILL QUERY between two commands of a text takes away an answer
            if bytes.get(3..5).is_some_and(|head| head == [0, 3]) && text.contains(';') {
                self.overlap("several commands in one text", &text);
            }
            if self.watched.iter().any(|watched| text.contains(watched)) {
                self.unanswered_watched.store(true, Ordering::SeqCst);
                if self.unanswered_cancels.load(Ordering::SeqCst) > 0 {
                    self.overlap("sent after a cancel", &text);
                }
            }
            true
        };
        carry(from, to, self.delay, see, || {}).await;
    }

    async fn down(
        self: Arc<Self>,
        from: OwnedReadHalf,
        to: OwnedWriteHalf,
        has_cancel: Arc<AtomicBool>,
    ) {
        let arrives = || {
            if has_cancel.swap(false, Ordering::SeqCst) {
                self.unanswered_cancels.fetch_sub(1, Ordering::SeqCst);
            } else {
                self.unanswered_watched.store(false, Ordering::SeqCst);
            }
        };
        carry(from, to, self.delay, |_: &[u8]| true, arrives).await;
    }

    fn overlap(&self, what: &str, text: &str) {
        let text = text.escape_debug();
        self.overlaps
            .lock()
            .unwrap()
            .push(format!("{what}: {text}"));
    }
}

// The end of the stream is an empty piece, and is held as long as any other
async fn carry(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    delay: Duration,
    mut see: impl FnMut(&[u8]) -> bool,
    mut arrives: impl FnMut(),
) {
    let (sent, mut held) = mpsc::channel::<(Instant, Vec<u8>)>(64);
    let read = async move {
        loop {
            let mut bytes = vec![0; 64 * 1024];
            let count = from.read(&mut bytes).await.unwrap_or(0);
            bytes.truncate(count);
            if see(&bytes) && sent.send((Instant::now() + delay, bytes)).await.is_err() {
                return;
            }
            if count == 0 {
                return;
            }
        }
    };
    let write = async move {
        while let Some((at, bytes)) = held.recv().await {
            sleep_until(at).await;
            arrives();
            let is_over = if bytes.is_empty() {
                let _ = to.shutdown().await;
                true
            } else {
                to.write_all(&bytes).await.is_err()
            };
            if is_over {
                return;
            }
        }
    };
    tokio::join!(read, write);
}
