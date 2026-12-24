mod mpv;

mod net;

use std::{ffi::{c_int, CStr}, path::PathBuf, time::Instant};

use mpv::{ClientMessage, Handle, Mpv};
use serde::Deserialize;
use serde_json::{json, Value};
use net::{Connection, NetEvent};

const SHUTDOWN: c_int = 1;
const START_FILE: c_int = 6;
const END_FILE: c_int = 7;
const CLIENT_MESSAGE: c_int = 16;
const SEEK: c_int = 20;
const PLAYBACK_RESTART: c_int = 21;

// ASS colors are written blue-green-red
const WHITE: &str = "FFFFFF";
const GREEN: &str = "6EE66E";
const YELLOW: &str = "4DE1FF";
const ORANGE: &str = "3DA5FF";
const RED: &str = "5C5CFF";
const CYAN: &str = "FFE08A";

fn paint(color: &str, text: &str) -> String {
    format!("{{\\c&H{color}&}}{text}")
}

#[derive(Deserialize)]
struct Room {
    paused: bool,
    speed: f64,
    position: f64,
    position_set_time: f64,
    server_time: f64,
    is_online: bool,
    link: String,
    rev: u64,
    by: u64,
    ack: u64,
    denied: u64,
    waiting: String,
}

#[derive(Deserialize)]
struct User {
    id: u64,
    name: String,
    host: bool,
    rtt: f64,
    offset: Option<f64>,
    mismatch: bool,
    loading: bool,
    buffering: bool,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Incoming {
    Welcome { id: u64, fresh: bool },
    State(Room),
    Users { users: Vec<User>, host_only: bool },
    Notice { text: String },
    Pong { t: f64 },
}

impl Room {
    // Where playback should be now; `delay` is the one-way network delay
    fn target(&self, received: Instant, delay: f64) -> f64 {
        if self.paused {
            return self.position;
        }
        let age = self.server_time - self.position_set_time + received.elapsed().as_secs_f64() + delay;
        self.position + age * self.speed
    }
}

// Read mpvsync-<key>=<value> from mpv's script-opts
fn script_opt(mpv: Mpv, key: &str) -> Option<String> {
    let opts = mpv.get("options/script-opts")?;
    let prefix = format!("mpvsync-{key}=");
    opts.split(',')
        .find_map(|kv| kv.strip_prefix(prefix.as_str()))
        .map(str::to_owned)
}

struct Config {
    drift_tolerance: f64,  // while playing, jump if further out than this
    resync_tolerance: f64, // seek precision after a remote pause or speed change
}

impl Default for Config {
    fn default() -> Self {
        Config {
            drift_tolerance: 0.5,
            resync_tolerance: 0.05,
        }
    }
}

impl Config {
    fn load(mpv: Mpv) -> Self {
        let d = Config::default();
        // Invalid values fall back to the default; others are kept in range
        let num = |key: &str, default: f64, min: f64, max: f64| {
            script_opt(mpv, key)
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .unwrap_or(default)
                .clamp(min, max)
        };
        Config {
            drift_tolerance: num("drift_tolerance", d.drift_tolerance, 0.1, 60.0),
            resync_tolerance: num("resync_tolerance", d.resync_tolerance, 0.01, 60.0),
        }
    }
}

// Priority: mpv config, then environment variable, then the default
fn server_url(mpv: Mpv) -> String {
    script_opt(mpv, "server")
        .or_else(|| std::env::var("MPVSYNC_SERVER").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "wss://ontake.dev/mpvsync".into())
        .trim_end_matches('/')
        .to_owned()
}

fn username(mpv: Mpv) -> String {
    script_opt(mpv, "username")
        .or_else(|| std::env::var("USERNAME").or_else(|_| std::env::var("USER")).ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "anonymous".into())
}

// Where the last joined room is remembered
fn room_file() -> Option<PathBuf> {
    let dir = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?).join("mpv")
    } else {
        PathBuf::from(std::env::var_os("HOME")?).join(".config/mpv")
    };
    Some(dir.join("mpvsync_room"))
}

fn last_room() -> String {
    let saved = room_file().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    saved.trim().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(64).collect()
}

// Keep names from being read as ASS formatting
fn plain(s: &str) -> String {
    s.replace(['\\', '{', '}', '\n'], "")
}

fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

#[derive(Default)]
struct Sync {
    conn: Option<Connection>,
    room_name: String,
    room: Option<(Room, Instant)>,
    id: u64,
    fresh: bool,
    seq: u64,
    loading: bool,
    buffering: bool,
    own_seek: bool,
    user_seek: bool,
    config: Config,
    last_check: Option<Instant>,
    last_status: Option<Instant>,
    last_ping: Option<Instant>,
    sent_flags: (bool, bool),
    rtt: f64, // milliseconds
    clock: Option<Instant>,
    users: Vec<User>,
    host_only: bool,
    notice: Option<(String, Instant)>,
    notice_drawn: String,
    hide_users: bool,
    warned: bool,
    drawn: String,
    prompt_open: bool,
}

impl Sync {
    fn osd(&mut self, text: &str, color: &str) {
        let ass = format!("{{\\an7\\fs28\\bord2\\c&H{color}&}}{}", plain(text));
        self.notice = Some((ass, Instant::now()));
    }

    fn draw_notice(&mut self, mpv: Mpv) {
        // Hidden while the room name prompt is open
        let text = match &self.notice {
            Some((t, at)) if !self.prompt_open && at.elapsed().as_secs() < 3 => t.clone(),
            _ => String::new(),
        };
        if text != self.notice_drawn {
            mpv.overlay(2, &text);
            self.notice_drawn = text;
        }
    }

    fn connect(&mut self, mpv: Mpv, name: &str) {
        self.leave();
        self.config = Config::load(mpv);
        self.room_name = name.to_owned();
        let url = format!("{}/{name}", server_url(mpv));
        let hello = json!({ "type": "hello", "name": username(mpv) }).to_string();
        self.conn = Some(Connection::open(url, hello));
        if let Some(path) = room_file() {
            let _ = std::fs::write(path, name);
        }
        self.osd(&format!("Connecting to {name}..."), CYAN);
    }

    fn leave(&mut self) {
        self.conn = None; // stops the network thread
        self.reset();
    }

    fn reset(&mut self) {
        self.room = None;
        self.users.clear();
        self.seq = 0;
        self.rtt = 0.0;
        self.warned = false;
    }

    fn send(&self, v: Value) {
        if let Some(conn) = &self.conn {
            conn.send(v.to_string());
        }
    }

    // A change to the shared playback state
    fn set(&mut self, mut v: Value) {
        self.seq += 1;
        v["type"] = json!("set");
        v["seq"] = json!(self.seq);
        self.send(v);
    }

    fn poll(&mut self, mpv: Mpv) {
        while let Some(event) = self.conn.as_ref().and_then(Connection::try_recv) {
            match event {
                NetEvent::Connected => {
                    self.reset();
                    self.osd(&format!("Joined room {}", self.room_name), GREEN);
                }
                NetEvent::Lost(why) => {
                    if self.room.is_some() {
                        self.osd("Disconnected, reconnecting...", RED);
                    } else {
                        self.osd(&format!("Connection failed, retrying: {why}"), RED);
                    }
                    self.reset();
                }
                NetEvent::Text(text) => match serde_json::from_str::<Incoming>(&text) {
                    Ok(Incoming::Welcome { id, fresh }) => (self.id, self.fresh) = (id, fresh),
                    Ok(Incoming::State(room)) => self.apply(mpv, room),
                    Ok(Incoming::Notice { text }) => self.osd(&text, CYAN),
                    Ok(Incoming::Pong { t }) => {
                        if let Some(clock) = self.clock {
                            self.rtt = (clock.elapsed().as_secs_f64() - t) * 1000.0;
                        }
                    }
                    Ok(Incoming::Users { users, host_only }) => {
                        let mismatch = users.iter().any(|u| u.id == self.id && u.mismatch);
                        if mismatch && !self.warned {
                            self.osd("Warning: your file doesn't match the host's", ORANGE);
                        }
                        self.warned = mismatch;
                        (self.users, self.host_only) = (users, host_only);
                    }
                    Err(e) => eprintln!("[mpvsync] bad message: {e}"),
                },
            }
        }
    }

    fn apply(&mut self, mpv: Mpv, room: Room) {
        // Sent before the server saw our latest change, so it's out of date
        if room.ack < self.seq {
            return;
        }
        let path = mpv.get("path").unwrap_or_default();

        // We created the room, so share what we're watching
        if self.room.is_none() && self.fresh {
            self.fresh = false;
            let mut msg = self.local_state(mpv);
            if is_url(&path) {
                msg["link"] = json!(path);
            }
            let paused = msg["paused"] == json!(true);
            self.room = Some((Room { paused, ..room }, Instant::now()));
            self.set(msg);
            self.osd("Room created", GREEN);
            return;
        }

        let (changed, denied, was_waiting) = match &self.room {
            Some((old, _)) => (old.rev != room.rev, old.denied != room.denied, !old.waiting.is_empty()),
            None => (true, false, false),
        };
        let mine = room.by == self.id && !denied;
        let new_link = room.is_online && is_url(&room.link) && room.link != path;
        let link = room.link.clone();
        if !room.waiting.is_empty() && !was_waiting {
            self.osd(&format!("Waiting for {}", room.waiting), ORANGE);
        }
        if changed || denied {
            mpv.set("pause", if room.paused { "yes" } else { "no" });
            mpv.set("speed", &room.speed.to_string());
        }
        self.room = Some((room, Instant::now()));

        if new_link && (changed || denied) {
            self.loading = mpv.command(&["loadfile", &link]);
        } else if (changed && !mine) || denied {
            self.seek_to_room(mpv, self.config.resync_tolerance);
        }
    }

    fn seek_to_room(&mut self, mpv: Mpv, tolerance: f64) {
        let Some((room, at)) = &self.room else { return };
        let Some(pos) = mpv.get("time-pos").and_then(|s| s.parse::<f64>().ok()) else { return };
        let target = room.target(*at, self.rtt / 2000.0);
        if !self.loading && (pos - target).abs() > tolerance {
            self.own_seek = true;
            if !mpv.command(&["seek", &target.to_string(), "absolute+exact"]) {
                self.own_seek = false;
            }
        }
    }
    fn correct_drift(&mut self, mpv: Mpv) {
        // At most one jump every 5 seconds, so slow streams can recover
        if self.last_check.is_some_and(|t| t.elapsed().as_secs() < 5) {
            return;
        }
        let busy = self.loading
            || self.own_seek
            || self.user_seek
            || mpv.get("seeking").as_deref() == Some("yes")
            || mpv.get("paused-for-cache").as_deref() == Some("yes");
        let playing = self.room.as_ref().is_some_and(|(room, _)| !room.paused);
        if busy || !playing {
            return;
        }
        self.last_check = Some(Instant::now());
        self.seek_to_room(mpv, self.config.drift_tolerance);
    }

    fn local_state(&self, mpv: Mpv) -> Value {
        let speed = mpv.get("speed").and_then(|s| s.parse::<f64>().ok()).unwrap_or(1.0);
        let mut v = json!({
            "paused": mpv.get("pause").as_deref() == Some("yes"),
            "speed": speed,
        });
        if let Some(pos) = mpv.get("time-pos").and_then(|s| s.parse::<f64>().ok()) {
            v["position"] = json!(pos);
        }
        v
    }

    // Anything that differs from the room was changed by this user
    fn detect_changes(&mut self, mpv: Mpv) {
        if self.loading || self.own_seek || self.user_seek {
            return;
        }
        let msg = self.local_state(mpv);
        let Some((room, at)) = &mut self.room else { return };
        let paused = msg["paused"] == json!(true);
        let speed = msg["speed"].as_f64().unwrap_or(1.0);
        if paused != room.paused || (speed - room.speed).abs() > 0.001 {
            // Update our copy now so we don't send this twice
            room.position = msg["position"].as_f64().unwrap_or(room.position);
            room.position_set_time = room.server_time;
            room.paused = paused;
            room.speed = speed;
            *at = Instant::now();
            self.set(msg);
        }
    }

    fn on_start_file(&mut self, mpv: Mpv) {
        self.loading = true;
        let path = mpv.get("path").unwrap_or_default();
        let Some((room, _)) = &mut self.room else { return };

        if is_url(&path) && path != room.link {
            room.link = path.clone();
            room.is_online = true;
            room.position = 0.0;
            room.position_set_time = room.server_time;
            self.set(json!({ "link": path }));
        } else if !is_url(&path) && room.is_online {
            room.is_online = false;
            room.link.clear();
            self.set(json!({ "is_online": false }));
        }
    }

    fn on_restart(&mut self, mpv: Mpv) {
        if self.loading {
            self.loading = false;
            self.user_seek = false;
            let paused = self.room.as_ref().is_some_and(|(room, _)| room.paused);
            let tolerance = if paused {
                self.config.resync_tolerance
            } else {
                self.config.drift_tolerance
            };
            self.seek_to_room(mpv, tolerance);
        } else if self.own_seek {
            self.own_seek = false;
        } else if self.user_seek {
            self.user_seek = false;
            let msg = self.local_state(mpv);
            if let (Some((room, at)), Some(pos)) = (&mut self.room, msg["position"].as_f64()) {
                room.position = pos;
                room.position_set_time = room.server_time;
                *at = Instant::now();
                self.set(msg);
            }
        }
    }

    // Tell the server how we're doing, and measure ping
    fn report(&mut self, mpv: Mpv) {
        let yes = |p: &str| mpv.get(p).as_deref() == Some("yes");
        let num = |p: &str| mpv.get(p).and_then(|s| s.parse::<f64>().ok());

        // Once stalled, stay "buffering" until there's a few seconds in reserve
        if yes("paused-for-cache") {
            self.buffering = true;
        } else if self.buffering
            && (yes("demuxer-cache-idle") || num("demuxer-cache-duration").is_none_or(|d| d >= 3.0))
        {
            self.buffering = false;
        }

        if self.room.is_none() {
            return;
        }
        let clock = *self.clock.get_or_insert_with(Instant::now);
        if self.last_ping.is_none_or(|t| t.elapsed().as_secs() >= 2) {
            self.last_ping = Some(Instant::now());
            self.send(json!({ "type": "ping", "t": clock.elapsed().as_secs_f64() }));
        }
        let flags = (self.loading, self.buffering);
        if flags != self.sent_flags || self.last_status.is_none_or(|t| t.elapsed().as_millis() >= 500) {
            self.sent_flags = flags;
            self.last_status = Some(Instant::now());
            let path = mpv.get("path").unwrap_or_default();
            let file = if is_url(&path) { String::new() } else { mpv.get("filename").unwrap_or_default() };
            self.send(json!({
                "type": "status", "pos": num("time-pos"), "loading": flags.0, "buffering": flags.1,
                "file": file, "duration": num("duration").unwrap_or(0.0), "rtt": self.rtt,
            }));
        }
    }

    // The user list in the top-right corner
    fn draw_users(&mut self, mpv: Mpv) {
        let mut text = String::new();
        if !self.hide_users && self.room.is_some() {
            text = format!("{{\\an9\\fs16\\bord1.5}}{}", paint(CYAN, &plain(&self.room_name)));
            if self.host_only {
                text.push_str(&paint(ORANGE, " (host control)"));
            }
            for u in &self.users {
                text.push_str("\\N");
                if u.host {
                    text.push_str(&paint(YELLOW, "★ "));
                }
                text.push_str(&paint(WHITE, &plain(&u.name)));
                let ping = if u.rtt < 80.0 { GREEN } else if u.rtt < 200.0 { YELLOW } else { RED };
                text.push_str(&paint(ping, &format!("  {:.0} ms", u.rtt)));
                if let Some(o) = u.offset {
                    let c = if o.abs() < 0.5 { GREEN } else if o.abs() < 1.5 { YELLOW } else { RED };
                    text.push_str(&paint(c, &format!("  {o:+.1}s")));
                }
                if u.loading {
                    text.push_str(&paint(ORANGE, "  loading"));
                } else if u.buffering {
                    text.push_str(&paint(ORANGE, "  buffering"));
                } else if u.mismatch {
                    text.push_str(&paint(RED, "  different file"));
                }
            }
        }
        if text != self.drawn {
            mpv.overlay(1, &text);
            self.drawn = text;
        }
    }
}

// ANY_UNICODE catches typed characters; "force" overrides normal keybinds
const PROMPT_KEYS: &str = "\
ANY_UNICODE script-binding mpvsync-char
BS script-binding mpvsync-backspace
ENTER script-binding mpvsync-enter
KP_ENTER script-binding mpvsync-enter
ESC script-binding mpvsync-cancel
";

fn draw_prompt(mpv: Mpv, text: &str) {
    let ass = format!("{{\\an7\\fs28\\bord2}}{}{}", paint(CYAN, "Room name: "), paint(WHITE, &format!("{text}_")));
    mpv.overlay(3, &ass);
}

fn close_prompt(mpv: Mpv) {
    mpv.command(&["disable-section", "mpvsync-prompt"]);
    mpv.overlay(3, "");
}

fn handle_message(mpv: Mpv, args: &[String], prompt: &mut Option<String>, sync: &mut Sync) {
    let first = args.first().map(String::as_str);

    match first {
        Some("mpvsync-users") => sync.hide_users = !sync.hide_users,
        Some("mpvsync-hostonly") => sync.send(json!({ "type": "host_only" })),
        Some("mpvsync-leave") if sync.conn.is_some() => {
            sync.leave();
            sync.osd("Left the room", CYAN);
        }
        _ => {}
    }

    if first == Some("mpvsync-join") {
        let name = last_room(); // pre-filled: press Enter to rejoin
        sync.prompt_open = true;
        *prompt = Some(name.clone());
        mpv.command(&["define-section", "mpvsync-prompt", PROMPT_KEYS, "force"]);
        mpv.command(&["enable-section", "mpvsync-prompt"]);
        draw_prompt(mpv, &name);
        return;
    }

    // Key presses arrive as: key-binding <name> <state> <key> <text>
    if first != Some("key-binding") || args.len() < 3 || args[2].starts_with('u') {
        return; // not a key press, or a key release
    }
    let Some(text) = prompt else { return };

    match args[1].as_str() {
        "mpvsync-char" => {
            let typed = args.get(4).map(String::as_str).unwrap_or("");
            let allowed = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            if text.len() < 64 {
                text.extend(typed.chars().filter(|c| allowed(*c)));
            }
            draw_prompt(mpv, text);
        }
        "mpvsync-backspace" => {
            text.pop();
            draw_prompt(mpv, text);
        }
        "mpvsync-enter" => {
            let name = prompt.take().unwrap_or_default();
            close_prompt(mpv);
            sync.prompt_open = false;
            if !name.is_empty() {
                sync.connect(mpv, &name);
            }
        }
        "mpvsync-cancel" => {
            *prompt = None;
            sync.prompt_open = false;
            close_prompt(mpv);
        }
        _ => {}
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mpv_open_cplugin(handle: *mut Handle) -> c_int {
    let mpv = Mpv(handle);
    for (key, message) in [("a", "join"), ("u", "users"), ("l", "leave"), ("g", "hostonly")] {
        mpv.command(&["keybind", &format!("Ctrl+{key}"), &format!("script-message mpvsync-{message}")]);
    }

    let mut sync = Sync::default();
    let mut prompt: Option<String> = None;

    if script_opt(mpv, "autojoin").as_deref() == Some("yes") && !last_room().is_empty() {
        sync.connect(mpv, &last_room());
    }

    loop {
        let event = mpv.wait(0.01);
        match event.id {
            SHUTDOWN => return 0,
            CLIENT_MESSAGE => {
                let m = unsafe { &*(event.data as *const ClientMessage) };
                // Copy the strings before making any other mpv calls
                let args: Vec<String> = (0..m.num_args as usize)
                    .map(|i| unsafe { CStr::from_ptr(*m.args.add(i)) }.to_string_lossy().into_owned())
                    .collect();
                handle_message(mpv, &args, &mut prompt, &mut sync);
            }
            START_FILE => sync.on_start_file(mpv),
            END_FILE => sync.loading = false,
            SEEK => sync.user_seek |= !sync.own_seek,
            PLAYBACK_RESTART => sync.on_restart(mpv),
            _ => {}
        }

        sync.poll(mpv);
        sync.detect_changes(mpv);
        sync.correct_drift(mpv);
        sync.report(mpv);
        sync.draw_users(mpv);
        sync.draw_notice(mpv);
    }
}
