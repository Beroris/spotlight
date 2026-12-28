//! The little of HTTP that the hub needs, with a time limit on all of it.
//!
//! A phone that leaves the network while it sends never says so. The web library used before
//! waited for the rest of that log for ever, and everyone else waited behind it. Their
//! connections used up the files a program may have open, and at the first one it couldn't
//! take, the library stopped listening for good. The program looked alive and answered nobody.
//!
//! Here each connection has a thread of its own and is let go when its time is up, and the hub
//! goes on listening whatever happens to one of them.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// The largest head of a request taken. A phone's is under a kilobyte.
const LARGEST_HEAD: usize = 16 << 10;
/// After its answer, a device that sends nothing for this long is let go.
const LAST_WORDS: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub struct Limits {
    /// How long a device may take to send its request, and again to take the answer. A Spotlight
    /// gives up after 30 s.
    pub each: Duration,
    /// How many connections may be open. One more is closed at once, and that device sends its
    /// log another time.
    pub at_once: usize,
    /// How long no connection can be taken before the hub gives up. Longer than `each`, twice
    /// over: those that are stuck are gone by then, and it goes on by itself.
    pub deaf: Duration,
    /// A connection open for this long hangs on something no limit here reaches, such as a disk
    /// that doesn't answer. The others end up behind it, so the hub gives up. Well over twice
    /// `each`, so a device alone can't bring that about.
    pub stuck: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        // Well under the 1024 files a program may usually have open.
        Self { each: Duration::from_secs(60), at_once: 64, deaf: Duration::from_secs(180), stuck: Duration::from_secs(600) }
    }
}

/// A connection that fails once its time is up, however slowly the bytes come.
struct Timed {
    stream: TcpStream,
    until: Instant,
}

impl Timed {
    fn left(&self) -> io::Result<Option<Duration>> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() { Err(ErrorKind::TimedOut.into()) } else { Ok(Some(left)) }
    }
}

impl Read for Timed {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(self.left()?)?;
        self.stream.read(into)
    }
}

impl Write for Timed {
    fn write(&mut self, from: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(self.left()?)?;
        self.stream.write(from)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// A request of which the head has come. The body is only read when it's asked for, so nobody
/// without the key can send one.
pub struct Request {
    pub method: String,
    /// Without what follows a "?".
    pub path: String,
    headers: Vec<(String, String)>,
    /// What of the body came along with the head.
    body: Vec<u8>,
    wire: Timed,
    from: SocketAddr,
}

/// Why a body didn't come: the status to answer with, and the words.
pub type NoBody = (u16, &'static str);

impl Request {
    /// The next request, or `None` if the connection ended without one.
    fn read(mut wire: Timed, from: SocketAddr) -> Result<Option<Self>, (Timed, NoBody)> {
        let mut came = Vec::new();
        loop {
            let mut headers = [httparse::EMPTY_HEADER; 64];
            let mut head = httparse::Request::new(&mut headers);
            match head.parse(&came) {
                Ok(httparse::Status::Complete(ends)) => {
                    let path = head.path.unwrap_or_default().split('?').next().unwrap_or_default().to_string();
                    let headers = head.headers.iter().map(|header| (header.name.to_string(), String::from_utf8_lossy(header.value).trim().to_string())).collect();
                    let method = head.method.unwrap_or_default().to_string();
                    return Ok(Some(Self { method, path, headers, body: came.split_off(ends), wire, from }));
                }
                Ok(httparse::Status::Partial) if came.len() < LARGEST_HEAD => (),
                _ => return Err((wire, (400, "That isn't a request."))),
            }
            let mut some = [0; 4096];
            match wire.read(&mut some) {
                Ok(0) | Err(_) => return Ok(None),
                Ok(more) => came.extend_from_slice(&some[..more]),
            }
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(known, _)| known.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    /// The body, if it's no larger than `largest` and all of it comes in time.
    pub fn body(&mut self, largest: usize) -> Result<Vec<u8>, NoBody> {
        if self.header("Transfer-Encoding").is_some() {
            return Err((411, "Say how long it is."));
        }
        let length = match self.header("Content-Length").map(str::parse::<usize>) {
            None => 0,
            Some(Ok(length)) if length <= largest => length,
            Some(Ok(_)) => return Err((413, "That is too large.")),
            Some(Err(_)) => return Err((400, "That isn't a length.")),
        };
        if self.body.len() < length && self.header("Expect").is_some_and(|expects| expects.eq_ignore_ascii_case("100-continue")) {
            self.wire.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").map_err(|_| (408, "Nobody is there."))?;
        }
        let mut body = std::mem::take(&mut self.body);
        body.truncate(length);
        let rest = (length - body.len()) as u64;
        let came = (&mut self.wire).take(rest).read_to_end(&mut body);
        if came.is_err() || body.len() < length {
            println!("{} went away while it was sending: {} of {length} bytes came.", self.from.ip(), body.len());
            return Err((408, "Not all of it came."));
        }
        Ok(body)
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    }
}

fn respond(wire: &mut Timed, limit: Duration, status: u16, body: &[u8]) -> io::Result<()> {
    wire.until = Instant::now() + limit;
    let kind = if status == 200 && body.starts_with(&[0x1f, 0x8b]) { "application/gzip" } else { "application/json" };
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    wire.write_all(head.as_bytes())?;
    wire.write_all(body)?;
    wire.flush()?;
    // Closed with something unread, the other side can lose the answer. The phone only looks
    // for one once its whole log is sent, so a log that wasn't wanted is let run out.
    wire.stream.shutdown(Shutdown::Write)?;
    let until = wire.until;
    let mut unread = [0; 4096];
    loop {
        wire.until = until.min(Instant::now() + LAST_WORDS);
        if wire.read(&mut unread)? == 0 {
            return Ok(());
        }
    }
}

/// When each of the connections that are open now began.
#[derive(Clone, Default)]
struct Connections(Arc<Mutex<Vec<Instant>>>);

impl Connections {
    fn held(&self) -> MutexGuard<'_, Vec<Instant>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one more, if there is room for it.
    fn one_more(&self, at_once: usize) -> Option<Open> {
        let mut open = self.held();
        let began = Instant::now();
        (open.len() < at_once).then(|| {
            open.push(began);
            Open { all: self.clone(), began }
        })
    }

    fn longest(&self) -> Duration {
        self.held().iter().map(Instant::elapsed).max().unwrap_or_default()
    }
}

/// A connection that counts as open for as long as this is kept.
struct Open {
    all: Connections,
    began: Instant,
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut open = self.all.held();
        if let Some(place) = open.iter().position(|began| *began == self.began) {
            open.swap_remove(place);
        }
    }
}

/// Takes connections from `accept` and has `answer` answer them, each on its own thread. When
/// none could be taken for `limits.deaf` it returns what was wrong, and when one hangs for
/// `limits.stuck` it calls `hangs`: the program is then better started again.
pub fn serve(
    mut accept: impl FnMut() -> io::Result<(TcpStream, SocketAddr)>,
    limits: Limits,
    answer: impl Fn(&mut Request) -> (u16, Vec<u8>) + Send + Sync + 'static,
    hangs: impl Fn() + Send + 'static,
) -> io::Error {
    let answer = Arc::new(answer);
    let open = Connections::default();
    let watched = open.clone();
    thread::spawn(move || loop {
        thread::sleep(limits.stuck / 20);
        if watched.longest() >= limits.stuck {
            hangs();
        }
    });
    // Since when no connection could be taken, and when that was last tried.
    let mut deaf: Option<(Instant, Instant)> = None;
    loop {
        let (stream, from) = match accept() {
            Ok(taken) => taken,
            // The one that wanted in is gone again. That says nothing about the next.
            Err(error) if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset) => continue,
            Err(error) => {
                // It fails at once, or waits for somebody to connect. After such a wait it wasn't
                // deaf, and this is a new trouble.
                let since = match deaf {
                    Some((since, tried)) if tried.elapsed() < limits.deaf / 10 => since,
                    _ => {
                        println!("No connection can be taken just now: {error}");
                        Instant::now()
                    }
                };
                if since.elapsed() >= limits.deaf {
                    return error;
                }
                thread::sleep(limits.deaf / 100);
                deaf = Some((since, Instant::now()));
                continue;
            }
        };
        if deaf.take().is_some() {
            println!("Connections are taken again.");
        }
        let Some(counted) = open.one_more(limits.at_once) else {
            println!("{} was turned away: {} connections are open.", from.ip(), limits.at_once);
            continue;
        };
        let answer = Arc::clone(&answer);
        let wire = Timed { stream, until: Instant::now() + limits.each };
        let began = thread::Builder::new().spawn(move || {
            let _counted = counted;
            let (mut wire, (status, body)) = match Request::read(wire, from) {
                Ok(None) => return,
                Ok(Some(mut request)) => {
                    let said = answer(&mut request);
                    (request.wire, said)
                }
                Err((wire, (status, words))) => (wire, crate::said(status, words)),
            };
            let _ = respond(&mut wire, limits.each, status, &body);
        });
        if let Err(error) = began {
            println!("{} was turned away: {error}", from.ip());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    const QUICK: Limits = Limits { each: Duration::from_millis(1500), at_once: 4, deaf: Duration::from_secs(2), stuck: Duration::from_secs(60) };

    /// A server that answers with the path and the body it was sent.
    fn echo(limits: Limits) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || serve(move || listener.accept(), limits, |request| match request.body(1000) {
            Ok(body) => (200, [request.path.as_bytes(), b" ", &body].concat()),
            Err((status, words)) => (status, words.into()),
        }, || ()));
        address
    }

    fn connect(to: SocketAddr) -> TcpStream {
        let stream = TcpStream::connect(to).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        stream
    }

    /// The status and the body of the answer to what is sent.
    fn asks(to: SocketAddr, sends: &str) -> (String, String) {
        let mut stream = connect(to);
        let _ = stream.write_all(sends.as_bytes());
        hears(stream)
    }

    fn hears(mut stream: TcpStream) -> (String, String) {
        let mut said = Vec::new();
        let _ = stream.read_to_end(&mut said);
        let said = String::from_utf8(said).unwrap();
        let (head, body) = said.split_once("\r\n\r\n").unwrap_or_default();
        (head.split(' ').nth(1).unwrap_or_default().to_string(), body.to_string())
    }

    fn answered(status: &str, body: &str) -> (String, String) {
        (status.to_string(), body.to_string())
    }

    #[test]
    fn a_request_is_answered_however_it_is_cut_up() {
        let to = echo(QUICK);
        assert_eq!(asks(to, "GET /hello?x=1 HTTP/1.1\r\nHost: hub\r\n\r\n"), answered("200", "/hello "));
        assert_eq!(asks(to, "POST /a HTTP/1.1\r\ncontent-length: 5\r\n\r\nplays"), answered("200", "/a plays"));
        let mut slow = connect(to);
        for piece in ["PO", "ST /b HTTP/1.1\r\nContent-Le", "ngth: 6\r\n\r\nli", "st", "en"] {
            slow.write_all(piece.as_bytes()).unwrap();
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(hears(slow), answered("200", "/b listen"));
    }

    #[test]
    fn what_is_no_request_or_too_large_is_told_so() {
        let to = echo(QUICK);
        assert_eq!(asks(to, "\x01\x02\r\n\r\n").0, "400");
        assert_eq!(asks(to, &format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "x".repeat(LARGEST_HEAD * 2))).0, "400");
        assert_eq!(asks(to, "POST / HTTP/1.1\r\nContent-Length: ten\r\n\r\n").0, "400");
        assert_eq!(asks(to, "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n").0, "411");
        // Refused by its length, with the body on its way: the answer still gets there.
        let large = format!("POST / HTTP/1.1\r\nContent-Length: 300000\r\n\r\n{}", "x".repeat(300_000));
        assert_eq!(asks(to, &large).0, "413");
    }

    /// A phone went away in the middle of sending, and until the hub was restarted nobody else
    /// was answered.
    #[test]
    fn one_that_goes_away_while_sending_holds_up_nobody() {
        let to = echo(QUICK);
        let mut gone = connect(to);
        gone.write_all(b"POST /phone HTTP/1.1\r\nContent-Length: 900\r\n\r\nonly this").unwrap();
        let began = Instant::now();
        for _ in 0..10 {
            assert_eq!(asks(to, "GET /pc HTTP/1.1\r\n\r\n"), answered("200", "/pc "));
        }
        assert!(began.elapsed() < QUICK.each, "they waited behind it");
        assert_eq!(hears(gone).0, "408", "it's let go");
        assert!(began.elapsed() < QUICK.each * 4);
    }

    /// A byte now and then would keep a limit on each read from ever passing.
    #[test]
    fn one_that_sends_ever_so_slowly_is_let_go_too() {
        let to = echo(QUICK);
        let mut slow = connect(to);
        slow.write_all(b"POST / HTTP/1.1\r\nContent-Length: 900\r\n\r\n").unwrap();
        let began = Instant::now();
        while began.elapsed() < QUICK.each * 2 && slow.write_all(b"x").is_ok() {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(asks(to, "GET / HTTP/1.1\r\n\r\n").0, "200");
        assert!(began.elapsed() < QUICK.each * 4);
    }

    #[test]
    fn it_goes_on_listening_once_too_many_have_gone_quiet() {
        let to = echo(QUICK);
        let quiet: Vec<_> = (0..QUICK.at_once * 3).map(|_| connect(to)).collect();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(asks(to, "GET / HTTP/1.1\r\n\r\n").0, "", "there is no room");
        thread::sleep(QUICK.each * 2);
        assert_eq!(asks(to, "GET / HTTP/1.1\r\n\r\n").0, "200");
        drop(quiet);
    }

    #[test]
    fn a_connection_that_cannot_be_taken_is_no_reason_to_stop() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let mut failures = 3;
        thread::spawn(move || {
            let accept = move || {
                if failures > 0 {
                    failures -= 1;
                    return Err(io::Error::other("too many open files"));
                }
                listener.accept()
            };
            serve(accept, QUICK, |_| (200, vec![]), || ())
        });
        assert_eq!(asks(to, "GET / HTTP/1.1\r\n\r\n").0, "200");
    }

    #[test]
    fn a_hub_that_stays_deaf_says_so_and_ends() {
        let began = Instant::now();
        let error = serve(|| Err(io::Error::other("no listener")), QUICK, |_| (200, vec![]), || ());
        assert_eq!(error.to_string(), "no listener");
        assert!(began.elapsed() >= QUICK.deaf);
    }

    /// Two failures with a quiet time between them aren't one long one.
    #[test]
    fn a_quiet_time_is_not_a_deaf_one() {
        let mut tries = 0;
        let began = Instant::now();
        let accept = move || {
            tries += 1;
            if tries == 2 {
                // Nobody connects for a good while.
                thread::sleep(QUICK.deaf);
            }
            Err(io::Error::other("no listener"))
        };
        serve(accept, QUICK, |_| (200, vec![]), || ());
        assert!(began.elapsed() >= QUICK.deaf * 2);
    }

    /// What no limit reaches, such as a disk that doesn't answer.
    #[test]
    fn a_hub_that_hangs_on_something_ends() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let (says, hears) = std::sync::mpsc::channel();
        let limits = Limits { stuck: Duration::from_secs(1), ..QUICK };
        thread::spawn(move || {
            let hang = |request: &mut Request| {
                if request.path == "/hang" {
                    thread::sleep(Duration::from_secs(20));
                }
                (200, vec![])
            };
            serve(move || listener.accept(), limits, hang, move || { let _ = says.send(()); })
        });
        assert_eq!(asks(to, "GET / HTTP/1.1\r\n\r\n").0, "200");
        assert!(hears.recv_timeout(limits.stuck * 2).is_err(), "nothing hangs");
        let mut hangs = connect(to);
        hangs.write_all(b"GET /hang HTTP/1.1\r\n\r\n").unwrap();
        assert!(hears.recv_timeout(Duration::from_secs(10)).is_ok());
    }

    #[test]
    fn one_that_never_takes_its_answer_is_let_go() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        thread::spawn(move || serve(move || listener.accept(), QUICK, |request| (200, vec![b'x'; if request.path == "/large" { 40 << 20 } else { 1 }]), || ()));
        let deaf: Vec<_> = (0..QUICK.at_once)
            .map(|_| {
                let mut stream = connect(to);
                stream.write_all(b"GET /large HTTP/1.1\r\n\r\n").unwrap();
                stream
            })
            .collect();
        thread::sleep(QUICK.each * 3);
        assert_eq!(asks(to, "GET / HTTP/1.1\r\n\r\n"), answered("200", "x"));
        drop(deaf);
    }

    /// One that goes wrong takes neither the hub nor its place with it.
    #[test]
    fn an_answer_that_fails_leaves_the_others_be() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        thread::spawn(move || serve(move || listener.accept(), QUICK, |request| if request.path == "/bad" { panic!("on purpose") } else { (200, vec![]) }, || ()));
        for _ in 0..QUICK.at_once * 2 {
            assert_eq!(asks(to, "GET /bad HTTP/1.1\r\n\r\n").0, "");
        }
        assert_eq!(asks(to, "GET / HTTP/1.1\r\n\r\n").0, "200");
    }
}
