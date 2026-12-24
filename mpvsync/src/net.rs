// The socket lives on its own thread, so connecting never stalls the player
use std::{
    io::ErrorKind,
    net::TcpStream,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
    time::Duration,
};

use tungstenite::{stream::MaybeTlsStream, Error, Message, WebSocket};

pub enum NetEvent {
    Connected,
    Text(String),
    Lost(String),
}

// Dropping this stops the thread
pub struct Connection {
    out: Sender<String>,
    events: Receiver<NetEvent>,
}

impl Connection {
    pub fn open(url: String, hello: String) -> Self {
        let (out, out_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        thread::spawn(move || run(url, hello, out_rx, event_tx));
        Connection { out, events }
    }

    pub fn send(&self, text: String) {
        let _ = self.out.send(text);
    }

    pub fn try_recv(&self) -> Option<NetEvent> {
        self.events.try_recv().ok()
    }
}

fn run(url: String, hello: String, out: Receiver<String>, events: Sender<NetEvent>) {
    // Fails harmlessly if already installed
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut delay = 1;
    loop {
        let why = match tungstenite::connect(url.as_str()) {
            Ok((mut ws, _)) => {
                // Discard anything queued for the previous connection
                loop {
                    match out.try_recv() {
                        Ok(_) => {}
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return,
                    }
                }
                delay = 1;
                if events.send(NetEvent::Connected).is_err() {
                    return;
                }
                match session(&mut ws, &hello, &out, &events) {
                    Ok(()) => return,
                    Err(e) => e.to_string(),
                }
            }
            Err(e) => e.to_string(),
        };
        if events.send(NetEvent::Lost(why)).is_err() {
            return;
        }
        // Wait before retrying, but stop promptly if the user leaves
        for _ in 0..delay * 10 {
            if let Err(TryRecvError::Disconnected) = out.try_recv() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        delay = (delay * 2).min(15);
    }
}

fn session(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    hello: &str,
    out: &Receiver<String>,
    events: &Sender<NetEvent>,
) -> Result<(), Error> {
    let tcp = match ws.get_ref() {
        MaybeTlsStream::Plain(s) => Some(s),
        MaybeTlsStream::Rustls(s) => Some(&s.sock),
        _ => None,
    };
    if let Some(tcp) = tcp {
        tcp.set_read_timeout(Some(Duration::from_millis(5)))?;
    }
    ws.send(Message::text(hello))?;
    let mut last_heard = std::time::Instant::now();
    loop {
        loop {
            match out.try_recv() {
                Ok(text) => ws.send(Message::text(text))?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    return Ok(());
                }
            }
        }
        match ws.read() {
            Ok(msg) => {
                last_heard = std::time::Instant::now();
                if let Message::Text(text) = msg {
                    if events.send(NetEvent::Text(text.as_str().to_owned())).is_err() {
                        return Ok(());
                    }
                }
            }
            Err(Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e),
        }
        // The server sends something every second, so silence means a dead link
        if last_heard.elapsed() > Duration::from_secs(15) {
            return Err(Error::Io(ErrorKind::TimedOut.into()));
        }
    }
}
