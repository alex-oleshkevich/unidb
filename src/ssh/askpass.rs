use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::sleep;

use super::SignIn;
use crate::db::Password;

// Names the socket for the program that `ssh` starts to ask
pub const SOCKET: &str = "UNIDB_ASKPASS";

const MAX_PROMPT_CHARS: usize = 2_000;
const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const ANSWER: u8 = b'=';
const ACCEPT_AGAIN: Duration = Duration::from_millis(100);

#[derive(Serialize, Deserialize)]
struct Request {
    prompt: String,
    hint: String,
    asked_by: u32,
}

// Runs in place of the window: `ssh` starts it with the question and reads the answer
pub fn ask_program(socket: &Path) -> ExitCode {
    let answer = || -> std::io::Result<Vec<u8>> {
        let request = Request {
            prompt: std::env::args().nth(1).unwrap_or_default(),
            hint: std::env::var("SSH_ASKPASS_PROMPT").unwrap_or_default(),
            asked_by: std::os::unix::process::parent_id(),
        };
        let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
        stream.write_all(format!("{}\n", serde_json::to_string(&request)?).as_bytes())?;
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer)?;

        Ok(answer)
    };

    // Nothing at all is a refusal, and an empty answer is not
    match answer() {
        Ok(answer) if answer.first() == Some(&ANSWER) => {
            let mut out = std::io::stdout();
            let written = out
                .write_all(&answer[1..])
                .and_then(|()| out.write_all(b"\n"));
            ExitCode::from(u8::from(written.is_err()))
        }
        _ => ExitCode::FAILURE,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionKind {
    // The key of a host nobody has seen yet
    HostKey,
    Secret,
    // An agent wants to know whether it may use a key
    Confirm,
    // Nothing to answer: a security key waits for a touch
    Notice,
}

// What `ssh` wants from a person
#[derive(Debug)]
pub struct Question {
    pub kind: QuestionKind,
    // The name of the connection
    pub about: String,
    pub text: String,
    // The stored one was refused
    pub was_refused: bool,
    answer: oneshot::Sender<Option<Password>>,
}

impl Question {
    // None is a refusal, which ends the connecting
    pub fn answer(self, answer: Option<Password>) {
        let _ = self.answer.send(answer);
    }

    // `ssh` has stopped waiting
    pub async fn withdrawn(&mut self) {
        self.answer.closed().await;
    }
}

pub type Asks = mpsc::UnboundedSender<Question>;

// One is for the server, and the other never leaves this computer
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SecretKind {
    Password,
    Passphrase,
}

pub(super) type Secret = (SecretKind, Password);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    HostKey,
    Secret(SecretKind),
    Confirm,
    Notice,
    Other,
}

impl Wanted {
    fn of(request: &Request) -> Self {
        // `ssh` puts (user@host) before the words of a server, which can say what it likes
        let is_of_server = request.prompt.starts_with('(');
        let prompt = request.prompt.to_lowercase();
        match request.hint.as_str() {
            "none" => Self::Notice,
            "confirm" => Self::Confirm,
            _ if !is_of_server
                && (prompt.contains("(yes/no") || prompt.starts_with("please type 'yes'")) =>
            {
                Self::HostKey
            }
            _ if prompt.starts_with("enter passphrase for key '") => {
                Self::Secret(SecretKind::Passphrase)
            }
            _ if prompt.contains("password") => Self::Secret(SecretKind::Password),
            _ => Self::Other,
        }
    }
}

pub(super) struct Asked {
    pub about: String,
    pub asks: Option<Asks>,
    pub sign_in: SignIn,
    // Given in the form, stored, or typed before
    pub secret: Option<Secret>,
    // The `ssh` of the destination itself: a jump host has a process of its own
    pub destination_pid: u32,
}

#[derive(Default)]
pub(super) struct Answers {
    is_secret_used: bool,
    // The question the secret answers. Another one of its kind wants something else: a one-time
    // password, or the passphrase of another key
    own_prompt: Option<String>,
    // What a person typed for the destination, to be used again
    pub typed: Option<Secret>,
    pub accepted_key: bool,
}

pub(super) struct Askpass {
    pub answers: Arc<Mutex<Answers>>,
    // How many questions wait for a person
    pub waiting: watch::Receiver<usize>,
    pub refused: watch::Receiver<bool>,
    _tasks: JoinSet<()>,
}

struct Server {
    asked: Asked,
    answers: Arc<Mutex<Answers>>,
    waiting: watch::Sender<usize>,
    refused: watch::Sender<bool>,
}

impl Askpass {
    pub fn new(listener: UnixListener, asked: Asked) -> Self {
        let answers = Arc::<Mutex<Answers>>::default();
        let waiting = watch::Sender::new(0);
        let refused = watch::Sender::new(false);
        let mut this = Self {
            answers: answers.clone(),
            waiting: waiting.subscribe(),
            refused: refused.subscribe(),
            _tasks: JoinSet::new(),
        };
        let server = Arc::new(Server {
            asked,
            answers,
            waiting,
            refused,
        });
        this._tasks.spawn(async move {
            // Dropped with this task, and every question with it
            let mut asking = JoinSet::new();
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let server = server.clone();
                        asking.spawn(async move { server.serve(stream).await });
                    }
                    // Too many open files, and there may be fewer in a moment
                    Err(_) => sleep(ACCEPT_AGAIN).await,
                }
            }
        });

        this
    }
}

impl Server {
    async fn serve(&self, stream: UnixStream) {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read).take(MAX_REQUEST_BYTES);
        let mut line = String::new();
        if read.read_line(&mut line).await.is_err() {
            return;
        }
        let Ok(request) = serde_json::from_str::<Request>(&line) else {
            return;
        };

        let mut rest = [0; 1];
        let answer = tokio::select! {
            answer = self.answer(&request) => answer,
            // Whoever asked is gone
            _ = read.read(&mut rest) => return,
        };
        if let Some(answer) = answer {
            let secret = answer.expose_secret().as_bytes();
            let _ = write.write_all(&[&[ANSWER], secret].concat()).await;
        } else {
            self.refused.send_replace(true);
        }
    }

    async fn answer(&self, request: &Request) -> Option<Password> {
        let wanted = Wanted::of(request);
        // The secret belongs to the destination: a jump host never gets it
        let is_destination = request.asked_by == self.asked.destination_pid;
        let own = match (&self.asked.sign_in, wanted) {
            (SignIn::Key(_), Wanted::Secret(kind @ SecretKind::Passphrase))
            | (SignIn::Password, Wanted::Secret(kind @ SecretKind::Password))
            | (SignIn::Agent, Wanted::Secret(kind)) => is_destination.then_some(kind),
            _ => None,
        };
        let own = own.filter(|_| {
            let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
            let prompt = answers
                .own_prompt
                .get_or_insert_with(|| request.prompt.clone());
            *prompt == request.prompt
        });
        let mut was_refused = false;
        if let Some((kind, secret)) = &self.asked.secret
            && own == Some(*kind)
        {
            let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
            was_refused = std::mem::replace(&mut answers.is_secret_used, true);
            if !was_refused {
                return Some(secret.clone());
            }
        }

        let (sender, answer) = oneshot::channel();
        let question = Question {
            kind: match wanted {
                Wanted::HostKey => QuestionKind::HostKey,
                Wanted::Confirm => QuestionKind::Confirm,
                Wanted::Notice => QuestionKind::Notice,
                Wanted::Secret(_) | Wanted::Other => QuestionKind::Secret,
            },
            about: self.asked.about.clone(),
            // The dialog marks what is not drawn, so nothing is taken out here
            text: request.prompt.chars().take(MAX_PROMPT_CHARS).collect(),
            was_refused,
            answer: sender,
        };
        self.asked.asks.as_ref()?.send(question).ok()?;
        let _waiting = Waiting::new(&self.waiting);
        let answer = answer.await.ok().flatten()?;

        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kind) = own {
            answers.typed = Some((kind, answer.clone()));
        }
        answers.accepted_key |= is_destination && wanted == Wanted::HostKey;

        Some(answer)
    }
}

struct Waiting<'a>(&'a watch::Sender<usize>);

impl<'a> Waiting<'a> {
    fn new(count: &'a watch::Sender<usize>) -> Self {
        count.send_modify(|count| *count += 1);
        Self(count)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

// A host writes a part of it
pub(crate) fn plain(text: &str) -> String {
    text.chars()
        .filter(|next| *next == '\n' || !next.is_control())
        .take(MAX_PROMPT_CHARS)
        .collect()
}
