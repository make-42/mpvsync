use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{net::{TcpListener, TcpStream}, sync::mpsc};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        handshake::server::{Request, Response},
        Error, Message,
    },
};

// A client stuck loading or buffering longer than this stops holding the room
const MAX_HOLD: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum In {
    Hello { name: String },
    Set {
        seq: u64,
        paused: Option<bool>,
        speed: Option<f64>,
        position: Option<f64>,
        link: Option<String>,
        is_online: Option<bool>,
    },
    Status { pos: Option<f64>, loading: bool, buffering: bool, file: String, duration: f64, rtt: f64 },
    Ping { t: f64 },
    HostOnly,
}

struct Member {
    tx: mpsc::UnboundedSender<String>,
    name: String,
    busy_since: Option<Instant>,
    buffering: bool,
    rtt: f64,
    offset: Option<f64>,
    file: String,
    duration: f64,
    ack: u64,
    denied: u64,
}

struct Room {
    members: BTreeMap<u64, Member>, // the lowest id (longest connected) is the host
    want_paused: bool,
    held: bool, // waiting for someone to load or buffer
    speed: f64,
    position: f64,
    set_at: f64,
    link: String,
    host_only: bool,
    rev: u64,
    by: u64,
}

type Rooms = Arc<Mutex<HashMap<String, Room>>>;

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

fn clock(t: f64) -> String {
    let t = t.max(0.0) as u64;
    format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
}

impl Room {
    fn new() -> Self {
        Room {
            members: BTreeMap::new(), want_paused: true, held: false,
            speed: 1.0, position: 0.0, set_at: now(), link: String::new(),
            host_only: false, rev: 1, by: 0,
        }
    }

    fn paused(&self) -> bool {
        self.want_paused || self.held
    }

    fn host(&self) -> u64 {
        self.members.keys().next().copied().unwrap_or(0)
    }

    // Move the stored position up to the present before changing anything
    fn bank(&mut self) {
        let t = now();
        if !self.paused() {
            self.position += (t - self.set_at) * self.speed;
        }
        self.set_at = t;
    }

    fn changed(&mut self, by: u64) {
        self.rev += 1;
        self.by = by;
    }

    fn notice(&self, text: String) {
        let msg = json!({ "type": "notice", "text": text }).to_string();
        for m in self.members.values() {
            let _ = m.tx.send(msg.clone());
        }
    }

    fn new_media(&mut self) {
        self.bank();
        self.position = 0.0;
        self.changed(0);
    }

    // Recheck who we're waiting for
    fn update(&mut self) {
        let held = self.members.values().any(|m| m.busy_since.is_some_and(|t| t.elapsed() < MAX_HOLD));
        if held != self.held {
            self.bank();
            self.held = held;
            self.changed(0);
        }
    }

    fn send_state(&self) {
        let waiting: Vec<&str> = self.members.values()
            .filter(|m| m.busy_since.is_some())
            .map(|m| m.name.as_str())
            .collect();
        for m in self.members.values() {
            let msg = json!({
                "type": "state", "paused": self.paused(), "speed": self.speed,
                "position": self.position, "position_set_time": self.set_at, "server_time": now(),
                "is_online": !self.link.is_empty(), "link": self.link,
                "rev": self.rev, "by": self.by, "ack": m.ack, "denied": m.denied,
                "waiting": if self.held { waiting.join(", ") } else { String::new() },
            });
            let _ = m.tx.send(msg.to_string());
        }
    }

    fn send_users(&self) {
        let host = self.host();
        let reference = self.members.get(&host).map(|m| (m.file.clone(), m.duration));
        let users: Vec<Value> = self.members.iter().map(|(id, m)| {
            // Local files match if their lengths do (or names, if length is unknown)
            let mismatch = self.link.is_empty() && !m.file.is_empty() && reference.as_ref().is_some_and(|(file, dur)| {
                !file.is_empty() && if *dur > 0.0 && m.duration > 0.0 {
                    (dur - m.duration).abs() > 2.0
                } else {
                    *file != m.file
                }
            });
            json!({
                "id": id, "name": m.name, "host": *id == host, "rtt": m.rtt, "offset": m.offset, "mismatch": mismatch,
                "loading": m.busy_since.is_some() && !m.buffering, "buffering": m.buffering,
            })
        }).collect();
        let msg = json!({ "type": "users", "users": users, "host_only": self.host_only }).to_string();
        for m in self.members.values() {
            let _ = m.tx.send(msg.clone());
        }
    }

    fn handle(&mut self, id: u64, msg: In) {
        let host = self.host();
        let allowed = !self.host_only || id == host;
        let Some(me) = self.members.get_mut(&id) else { return };
        let name = me.name.clone();
        match msg {
            In::Hello { .. } => {}
            In::Ping { t } => {
                let _ = me.tx.send(json!({ "type": "pong", "t": t }).to_string());
            }
            In::Status { pos, loading, buffering, file, duration, rtt } => {
                let new_file = id == host && !me.file.is_empty() && !file.is_empty() && me.file != file;
                if !file.is_empty() {
                    me.file = file;
                    me.duration = duration;
                }
                me.rtt = rtt;
                me.buffering = buffering;
                if loading || buffering {
                    me.busy_since.get_or_insert_with(Instant::now);
                } else {
                    me.busy_since = None;
                }
                let expected = self.position + if self.paused() { 0.0 } else { (now() - self.set_at) * self.speed };
                let lag = if self.paused() { 0.0 } else { rtt / 2000.0 * self.speed };
                if let Some(me) = self.members.get_mut(&id) {
                    me.offset = pos.map(|p| p + lag - expected);
                }
                // Online videos are tracked by link instead
                if new_file && self.link.is_empty() {
                    self.new_media();
                }
                let before = self.rev;
                self.update();
                if self.rev != before || new_file {
                    self.send_state();
                }
            }
            In::HostOnly => {
                if id == host {
                    self.host_only = !self.host_only;
                    let who = if self.host_only { "only the host" } else { "everyone" };
                    self.notice(format!("Now {who} can control playback"));
                    self.send_users();
                } else {
                    let _ = me.tx.send(json!({ "type": "notice", "text": "Only the host can change that" }).to_string());
                }
            }
            In::Set { seq, paused, speed, position, link, is_online } => {
                me.ack = seq;
                if !allowed {
                    me.denied += 1;
                    let why = "Only the host can control playback";
                    let _ = me.tx.send(json!({ "type": "notice", "text": why }).to_string());
                    self.send_state();
                    return;
                }
                let link = link.filter(|l| l.len() <= 2048 && (l.starts_with("https://") || l.starts_with("http://")));
                if let Some(link) = link.filter(|l| *l != self.link) {
                    self.link = link;
                    self.notice(format!("{name} changed the video"));
                    self.new_media();
                } else if is_online == Some(false) && !self.link.is_empty() {
                    self.link.clear();
                    self.new_media();
                } else {
                    self.bank();
                    let mut did = None;
                    if let Some(p) = position.filter(|p| p.is_finite()) {
                        if (p - self.position).abs() > 1.0 {
                            did = Some(format!("seeked to {}", clock(p)));
                        }
                        self.position = p;
                    }
                    if let Some(v) = speed.filter(|v| v.is_finite() && *v > 0.0) {
                        if (v - self.speed).abs() > 0.001 {
                            did = Some(format!("set speed to {v:.2}x"));
                        }
                        self.speed = v;
                    }
                    if let Some(p) = paused {
                        // While held, the player is already paused, so "play" means "pause"
                        let p = p || (self.held && !self.want_paused);
                        if p != self.want_paused {
                            did = Some(if p { "paused" } else { "resumed" }.into());
                        }
                        self.want_paused = p;
                    }
                    self.changed(id);
                    if let Some(did) = did {
                        self.notice(format!("{name} {did}"));
                    }
                }
                self.send_state();
            }
        }
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:9001").await?;
    let rooms = Rooms::default();

    // Refresh the user lists and expire stuck holds once a second
    let ticker = rooms.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(1));
        loop {
            every.tick().await;
            for room in ticker.lock().unwrap().values_mut() {
                let before = room.rev;
                room.update();
                if room.rev != before {
                    room.send_state();
                }
                room.send_users();
            }
        }
    });

    let mut next_id = 0;
    loop {
        let (stream, addr) = listener.accept().await?;
        next_id += 1;
        let (rooms, id) = (rooms.clone(), next_id);
        tokio::spawn(async move {
            if let Err(e) = handle(stream, rooms, id).await {
                eprintln!("{addr}: {e}");
            }
        });
    }
}

async fn handle(stream: TcpStream, rooms: Rooms, id: u64) -> Result<(), Error> {
    let mut key = String::new();
    let mut ws = accept_hdr_async(stream, |req: &Request, res: Response| {
        key = req.uri().path().trim_start_matches('/').to_owned();
        Ok(res)
    })
    .await?;

    // The first message must say who this is
    let Ok(Some(Ok(first))) = tokio::time::timeout(Duration::from_secs(10), ws.next()).await else {
        return Ok(());
    };
    let Ok(In::Hello { name }) = serde_json::from_str(first.to_text()?) else {
        return Ok(());
    };
    let name: String = name.chars().filter(|c| !c.is_control()).take(32).collect();

    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let mut map = rooms.lock().unwrap();
        let room = map.entry(key.clone()).or_insert_with(Room::new);
        let fresh = room.members.is_empty();
        let _ = tx.send(json!({ "type": "welcome", "id": id, "fresh": fresh }).to_string());
        room.notice(format!("{name} joined"));
        room.members.insert(id, Member {
            tx, name, busy_since: None, buffering: false,
            rtt: 0.0, offset: None, file: String::new(), duration: 0.0, ack: 0, denied: 0,
        });
        room.send_state();
        room.send_users();
    }

    let result = async {
        loop {
            tokio::select! {
                Some(out) = rx.recv() => ws.send(Message::text(out)).await?,
                msg = ws.next() => {
                    let Some(msg) = msg else { return Ok::<(), Error>(()) };
                    let msg = msg?;
                    if !msg.is_text() { continue; }
                    let Ok(msg) = serde_json::from_str::<In>(msg.to_text()?) else { continue };
                    if let Some(room) = rooms.lock().unwrap().get_mut(&key) {
                        room.handle(id, msg);
                    }
                }
            }
        }
    }
    .await;

    let mut map = rooms.lock().unwrap();
    if let Some(room) = map.get_mut(&key) {
        let was_host = room.host() == id;
        if let Some(me) = room.members.remove(&id) {
            room.notice(format!("{} left", me.name));
        }
        if room.members.is_empty() {
            map.remove(&key);
        } else {
            if was_host {
                let next = room.members[&room.host()].name.clone();
                room.notice(format!("{next} is now the host"));
            }
            room.update();
            room.send_state();
            room.send_users();
        }
    }
    result
}
