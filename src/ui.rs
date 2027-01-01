//! The companion screen: a page IRA serves on loopback, fed by server-sent
//! events.
//!
//! A browser rather than a window. Scrolling, selection, copy, zoom and a
//! light/dark theme all come free, it costs no dependency and no second build
//! pipeline, and it is cross-platform without effort. The trade is that it is a
//! tab you leave open rather than an overlay that appears -- if that turns out
//! to matter, an overlay consumes exactly this event stream and nothing else
//! changes.
//!
//! Hand-rolled over `tokio::net`, because two routes and one content type is
//! less code than wiring up a web framework to serve them.
//!
//! Nothing here may affect the loop. A closed tab, a stalled reader, a browser
//! that never connects: all of it is a dropped socket and no more.

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};

const DEFAULT_PORT: u16 = 8180;
/// Events replayed to a page that connects mid-conversation, so opening it
/// shows what just happened rather than an empty screen.
const BACKLOG: usize = 200;

/// Archivo, the website's typeface, baked into the binary. IRA runs without a
/// network, so this is served from loopback rather than fetched from Google
/// Fonts -- the same reasoning as the icon, just at runtime instead of build
/// time. The settings page loads it from `/settings/archivo.ttf`, and the
/// corner widgets in `hud.rs` draw with the same bytes. TrueType rather than
/// WOFF2 because the widgets' text library reads TrueType and not the
/// compressed web format, and one file beats the same face twice.
pub(crate) const ARCHIVO_FONT: &[u8] = include_bytes!("../assets/Archivo.ttf");

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    State { name: &'static str },
    /// Sound is or is not leaving the speaker. Not a state: `Holding` covers
    /// thinking and speaking as one because barge-in must be armed across
    /// both, and splitting it would put that guarantee at risk to light a lamp.
    /// This rides alongside instead, and only the orb listens to it.
    Speaking { on: bool },
    /// How much of the reply has been heard: audio played over audio made so
    /// far, in milliseconds, a few times a second while she has a reply open.
    /// What the orb's arc fills with. Not kept in the backlog: it is only ever
    /// about now, and at that rate it would push the transcript out of it.
    Said { played_ms: u64, voiced_ms: u64 },
    Heard { text: String },
    Reply { text: String },
    Tool { name: String, args: String },
    Result { name: String, ok: bool, text: String },
    Confirm { question: String },
    Answered { yes: bool },
    Failed { what: String },
    Turn {
        id: u64,
        total_ms: u64,
        stt_ms: u64,
        ttft_ms: u64,
        tts_ms: u64,
        tool_ms: u64,
        tools: u64,
        barged: bool,
    },
}

#[derive(Clone)]
pub struct Ui {
    tx: broadcast::Sender<String>,
    watchers: Arc<AtomicUsize>,
    backlog: Arc<Mutex<VecDeque<String>>>,
    /// `POST /talk`. Opens the floor, or interrupts if IRA is speaking.
    talk: mpsc::Sender<()>,
    /// The port being served, so `POST /talk` can tell its own page from
    /// someone else's.
    port: u16,
    /// Whether the listener actually bound. `IRA_UI=off` and a port already in
    /// use both leave this false, and both mean there is no settings page to
    /// point a window at.
    served: bool,
    /// What the settings page needs to change the running IRA, rather than just
    /// a stored value. Filled in once, after the tool registry exists.
    admin: Arc<std::sync::OnceLock<Admin>>,
    /// The last state the loop announced, so `GET /state` can answer without
    /// the caller having to watch the stream from the beginning.
    state: Arc<Mutex<&'static str>>,
}

/// The settings page's reach into the running process.
///
/// A `Weak` on purpose: the registry holds a `Ui` so it can report every call
/// to the screen, and a strong handle back would be a cycle that leaks the
/// registry for the life of the process.
pub struct Admin {
    pub host: std::sync::Weak<crate::tool::Host>,
    /// Words for IRA to say when she next has the floor. The same queue a
    /// finished background job lands on, because it is the same problem:
    /// something outside the conversation has news, and interrupting a turn to
    /// deliver it would be worse than waiting.
    pub say: mpsc::Sender<(String, bool)>,
    /// The same channel a mutating tool asks down. Spawning a process someone
    /// typed into a web page is at least as much of a write as sending an
    /// email, so it goes through the gate that already exists.
    pub confirm: mpsc::Sender<crate::tool::Confirm>,
}

impl Ui {
    /// A screen nobody can watch: events go nowhere and `watchers` stays zero.
    /// What `IRA_UI=off` produces, and what tests use.
    pub fn disabled() -> Self {
        let (tx, _) = broadcast::channel(256);
        // A sender whose receiver is already gone: pressing talk does nothing.
        let (talk, _) = mpsc::channel(1);
        Self {
            tx,
            watchers: Arc::new(AtomicUsize::new(0)),
            backlog: Arc::new(Mutex::new(VecDeque::with_capacity(BACKLOG))),
            talk,
            port: DEFAULT_PORT,
            served: false,
            admin: Arc::new(std::sync::OnceLock::new()),
            state: Arc::new(Mutex::new("idle")),
        }
    }

    /// Starts the server unless `IRA_UI=off`. `IRA_UI=<port>` moves it.
    ///
    /// The receiver carries presses of the talk control.
    pub async fn start() -> (Self, mpsc::Receiver<()>) {
        let (talk, talk_rx) = mpsc::channel(4);
        let setting = std::env::var("IRA_UI").unwrap_or_default();
        let port: u16 = setting.parse().unwrap_or(DEFAULT_PORT);
        let mut ui = Self { talk, port, ..Self::disabled() };

        if setting == "off" {
            tracing::info!("screen disabled");
            return (ui, talk_rx);
        }

        // Loopback only. This carries a live transcript of everything said in
        // the room; it does not belong on a network interface.
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => {
                // The port asked for may be 0, meaning "any". Recording what
                // was actually bound is not bookkeeping: `same_origin` compares
                // against it, and a page served on 51000 that believes it is on
                // 0 refuses its own talk button.
                let port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
                tracing::info!("screen at http://127.0.0.1:{port}");
                ui.served = true;
                ui.port = port;
                let ui2 = ui.clone();
                tokio::spawn(async move {
                    while let Ok((sock, _)) = listener.accept().await {
                        let ui = ui2.clone();
                        tokio::spawn(async move { serve(sock, ui).await });
                    }
                });
            }
            // A port already in use must not stop IRA answering questions.
            Err(e) => tracing::error!("screen unavailable on port {port}: {e}"),
        }
        (ui, talk_rx)
    }

    /// The port the screen is on, or `None` if it never bound. What the
    /// settings window needs: it is a webview onto a route, and without the
    /// route there is nothing to show.
    ///
    /// Gated because that window is the only caller and is Windows-only;
    /// without this it is dead code everywhere else, which CI treats as an
    /// error and is right to.
    #[cfg(windows)]
    pub fn served(&self) -> Option<u16> {
        self.served.then_some(self.port)
    }

    /// Hands the page its reach into the running process. Called once, after
    /// the tool registry is built -- which is necessarily after the screen is
    /// serving, since the registry reports to it.
    ///
    /// Until this is set the page can still read and save settings; it just
    /// cannot connect a server, which it says rather than failing quietly.
    pub fn set_admin(&self, admin: Admin) {
        if self.admin.set(admin).is_err() {
            tracing::error!("the settings page was given its admin handle twice");
        }
    }

    /// The running tool registry, if there is one.
    ///
    /// `None` before `set_admin`, and `None` if the registry has been dropped
    /// -- which only happens as the process ends. Every caller treats it as
    /// "IRA is not running to change", not as an error. The corner widget reads
    /// it too, to count the servers that are live.
    pub(crate) fn host(&self) -> Option<Arc<crate::tool::Host>> {
        self.admin.get().and_then(|a| a.host.upgrade())
    }

    /// Asks the user out loud, and waits for a spoken yes or no.
    ///
    /// The same gate a mutating tool goes through, for the same reason: the
    /// answer decides whether IRA runs a program. **Anything that is not an
    /// explicit yes is a no** -- a refusal, silence, an unparsable answer, and
    /// a loop that is not listening at all, which is what a test or
    /// `IRA_UI=off` produces.
    async fn ask(&self, question: String) -> bool {
        let Some(admin) = self.admin.get() else {
            return false;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        if admin.confirm.send(crate::tool::Confirm { question, reply: tx }).await.is_err() {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Cap on what one `POST /say` may queue. IRA reads this aloud, and there
    /// is no way to skip a sentence except by interrupting her.
    const SAY_MAX: usize = 500;

    /// Reads a `{text}` body and queues it to be spoken when IRA next has the
    /// floor. Never interrupts: a build that finished is not more important
    /// than the sentence someone is in the middle of.
    fn queue_say(&self, body: &[u8]) -> String {
        let Some(admin) = self.admin.get() else {
            return error("IRA is not running yet");
        };
        let Ok(v) = serde_json::from_slice::<Value>(body) else {
            return error("that was not something to say");
        };
        let text = v["text"].as_str().unwrap_or_default().trim();
        if text.is_empty() {
            return error("nothing to say");
        }
        if text.chars().count() > Self::SAY_MAX {
            return error(format!("too long -- {} characters at most", Self::SAY_MAX));
        }
        // try_send, not send: this route must never wait on the loop. A full
        // queue means IRA is already behind on things to say, and the honest
        // answer is to refuse rather than to pile on.
        match admin.say.try_send((text.to_string(), true)) {
            Ok(()) => {
                crate::audit::record("say", "say", text, None, Some(true));
                json!({ "queued": text.chars().count() }).to_string()
            }
            Err(_) => error("she already has more to say than she can get through"),
        }
    }

    /// What IRA is doing, for a script that would rather poll than hold the
    /// event stream open.
    fn state_json(&self) -> String {
        let host = self.host();
        let (tools, jobs) = match host.as_deref() {
            Some(h) => {
                let mut names: Vec<String> = h.specs().into_iter().map(|s| s.name).collect();
                names.sort();
                (names, h.running())
            }
            None => (Vec::new(), 0),
        };
        json!({
            "state": self.state.lock().map(|s| *s).unwrap_or("unknown"),
            "watchers": self.watchers(),
            "running": host.is_some(),
            "tools": tools,
            "jobs": jobs,
            "skills": crate::skills::count(),
        })
        .to_string()
    }

    /// The event stream, for a consumer inside this process. The orb reads
    /// this instead of connecting to the socket the browser uses.
    ///
    /// Subscribing is deliberately *not* watching: `watchers` counts pages that
    /// can show a transcript, and the orb shows a colour. An orb that counted
    /// would have IRA saying she had put the detail on screen with no page open
    /// -- the lie P1 removed.
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }

    /// Presses the talk control, as the button on the page does.
    pub fn press_talk(&self) {
        // try_send: a second press while the first is still queued is the same
        // press, and this must never block the caller on the loop.
        let _ = self.talk.try_send(());
    }

    /// How many pages are watching. Zero means IRA must not claim to have put
    /// anything on screen -- see `llm::system`.
    pub fn watchers(&self) -> usize {
        self.watchers.load(Ordering::Relaxed)
    }

    pub fn send(&self, event: Event) {
        // Remembered on the way past, so a poll of `GET /state` does not have
        // to replay the backlog to work out where the loop got to.
        if let Event::State { name } = &event {
            if let Ok(mut s) = self.state.lock() {
                *s = name;
            }
        }
        let Ok(json) = serde_json::to_string(&event) else {
            return;
        };
        if matches!(event, Event::Said { .. }) {
            let _ = self.tx.send(json);
            return;
        }
        if let Ok(mut b) = self.backlog.lock() {
            if b.len() == BACKLOG {
                b.pop_front();
            }
            b.push_back(json.clone());
        }
        // Err just means nobody is watching.
        let _ = self.tx.send(json);
    }
}

/// Whether this `POST /talk` came from IRA's own page.
///
/// Binding to loopback is not the defence it looks like: `POST /talk` opens the
/// microphone, and any page in any tab can post to 127.0.0.1 cross-origin. It
/// needs no reply, so CORS never blocks it -- the request has already had its
/// effect by the time the browser discards the response.
///
/// A browser labels its own page's fetch `same-origin` and anything else
/// `cross-site`. curl sends neither header, which is why the documented
/// `curl -X POST` still works: this refuses browsers that say they are
/// elsewhere, not clients that say nothing.
async fn same_origin<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R, port: u16) -> bool {
    read_headers(reader, port).await.same_origin
}

/// What the routes need to know about a request, once its headers are read.
struct Headers {
    /// No header claimed a different origin.
    same_origin: bool,
    /// A header actually said where this came from. `same_origin` is true for
    /// a request that said nothing at all, which is deliberate for `/talk` and
    /// not good enough for a route that can spawn a process.
    stated_origin: bool,
    length: usize,
}

/// Reads the headers, answering the two questions anything past them needs:
/// whether the request is IRA's own page, and how long the body is.
///
/// The length matters. Without it the body had to be framed by its first
/// closing brace, which is correct for `{name, value}` and silently truncates
/// anything nested -- a server's `headers` object would have ended the read
/// halfway through itself.
async fn read_headers<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    port: u16,
) -> Headers {
    let mine = [format!("http://127.0.0.1:{port}"), format!("http://localhost:{port}")];
    let mut line = String::new();
    let mut length = 0usize;
    let mut stated = false;
    let mut ok = true;
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            // A truncated request is not one to act on.
            Ok(0) | Err(_) => {
                return Headers { same_origin: false, stated_origin: false, length: 0 }
            }
            Ok(_) => {}
        }
        let Some((name, value)) = line.trim_end().split_once(':') else {
            // The blank line ends the headers; anything else malformed is not
            // a header we were looking for.
            break;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "sec-fetch-site" => {
                stated = true;
                ok &= value.eq_ignore_ascii_case("same-origin");
            }
            // The fallback for a browser too old to send Sec-Fetch-Site.
            "origin" => {
                stated = true;
                ok &= mine.iter().any(|m| m == value);
            }
            // Capped here rather than trusted: the number is the client's, and
            // a huge one must not become a huge allocation.
            "content-length" => length = value.parse().unwrap_or(0).min(BODY_MAX),
            _ => {}
        }
    }
    Headers { same_origin: ok, stated_origin: stated, length }
}

/// Cap on a request body. A skill is 16 KB of text and a server block is a few
/// hundred bytes, so this is generous for both and still bounded.
const BODY_MAX: usize = 64 * 1024;

/// Reads exactly `length` bytes of body.
async fn read_body<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R, length: usize) -> Vec<u8> {
    let mut body = vec![0u8; length];
    match tokio::io::AsyncReadExt::read_exact(reader, &mut body).await {
        Ok(_) => body,
        // A truncated body is not one to act on.
        Err(_) => Vec::new(),
    }
}

async fn serve(mut sock: TcpStream, ui: Ui) {
    let mut line = String::new();
    let (read, mut write) = sock.split();
    let mut reader = BufReader::new(read);
    if reader.read_line(&mut line).await.is_err() {
        return;
    }

    if line.starts_with("POST /talk") {
        if !same_origin(&mut reader, ui.port).await {
            tracing::warn!("cross-site talk press refused");
            let _ = write
                .write_all(b"HTTP/1.1 403 Forbidden
Connection: close

")
                .await;
            return;
        }
        ui.press_talk();
        let _ = write
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    // Saving changes what IRA runs with and stores a key, so it is guarded
    // exactly as `POST /talk` is: a browser that says it is somewhere else is
    // refused, and a client that says nothing -- curl -- is not.
    // Where a provider sends the browser back after a sign-in. Not guarded by
    // origin, and cannot be: the whole point is that it arrives as a top-level
    // navigation from somewhere else. What guards it is the `state` -- issued
    // by us, held in memory, good for exactly one callback -- so a forged
    // redirect matches nothing.
    if line.starts_with("GET /oauth/callback") {
        let answer = oauth_callback(&ui, &line).await;
        let body = format!(
            "<!doctype html><meta charset=utf-8>\
             <title>IRA</title>\
             <style>body{{font:15px/1.6 system-ui;margin:12vh auto;max-width:30rem;padding:0 1.5rem}}</style>\
             <p>{answer}</p><p>You can close this tab.</p>"
        );
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
             Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = write.write_all(head.as_bytes()).await;
        let _ = write.write_all(body.as_bytes()).await;
        return;
    }

    // Something outside the conversation has news. Guarded like `POST /talk`
    // rather than like the admin route -- a client that states no origin is
    // allowed, because being scriptable from curl, a CI job or a build hook is
    // the entire point. It queues words; it cannot run anything.
    if line.starts_with("POST /say") {
        let h = read_headers(&mut reader, ui.port).await;
        if !h.same_origin {
            tracing::warn!("cross-site say refused");
            let _ = write.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n").await;
            return;
        }
        let body = read_body(&mut reader, h.length).await;
        let answer = ui.queue_say(&body);
        reply_json(&mut write, if answer.starts_with("{\"error") { 400 } else { 200 }, &answer).await;
        return;
    }

    // What IRA is doing, for something that wants to poll rather than hold the
    // event stream open. Read-only, so no guard beyond loopback -- the same
    // reasoning as `GET /events`, which already carries far more.
    if line.starts_with("GET /state") {
        reply_json(&mut write, 200, &ui.state_json()).await;
        return;
    }

    // Servers, their per-tool policy, and skills. One route with an `op` rather
    // than six: they share a guard, a body reader and an answer shape, and six
    // near-identical branches of an HTTP parser is the thing worth avoiding.
    if line.starts_with("POST /settings/admin") {
        let h = read_headers(&mut reader, ui.port).await;
        // Stricter than `POST /talk` and `POST /settings` on purpose. Those let
        // a client that states no origin through, so the documented
        // `curl -X POST` keeps working. This route can make IRA spawn a
        // process someone typed into a web page, and a request that says
        // nothing about where it came from is not evidence of anything -- so
        // here the page has to actually say it is the page.
        if !h.same_origin || !h.stated_origin {
            tracing::warn!("admin change refused: not from IRA's own page");
            let _ = write.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n").await;
            return;
        }
        let body = read_body(&mut reader, h.length).await;
        let answer = admin_op(&ui, &body).await;
        reply_json(&mut write, if answer.starts_with("{\"error") { 400 } else { 200 }, &answer).await;
        return;
    }

    if line.starts_with("POST /settings") {
        let h = read_headers(&mut reader, ui.port).await;
        if !h.same_origin {
            tracing::warn!("cross-site settings save refused");
            let _ = write.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n").await;
            return;
        }
        let body = read_body(&mut reader, h.length).await;
        let answer = save_setting(&body);
        reply_json(&mut write, if answer.starts_with("{\"error") { 400 } else { 200 }, &answer).await;
        return;
    }

    if line.starts_with("GET /settings/state") {
        reply_json(&mut write, 200, &settings_state(&ui)).await;
        return;
    }

    if line.starts_with("GET /settings/archivo.ttf") {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: font/ttf\r\n\
             Cache-Control: max-age=31536000, immutable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            ARCHIVO_FONT.len()
        );
        let _ = write.write_all(head.as_bytes()).await;
        let _ = write.write_all(ARCHIVO_FONT).await;
        return;
    }

    if !line.starts_with("GET /events") {
        let body = if line.starts_with("GET /settings") { SETTINGS } else { PAGE }.as_bytes();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = write.write_all(head.as_bytes()).await;
        let _ = write.write_all(body).await;
        return;
    }

    let mut rx = ui.subscribe();
    let backlog: Vec<String> = ui
        .backlog
        .lock()
        .map(|b| b.iter().cloned().collect())
        .unwrap_or_default();

    if write
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
              Cache-Control: no-cache\r\nConnection: close\r\n\r\n",
        )
        .await
        .is_err()
    {
        return;
    }

    ui.watchers.fetch_add(1, Ordering::Relaxed);
    for json in backlog {
        if write.write_all(format!("data: {json}\n\n").as_bytes()).await.is_err() {
            ui.watchers.fetch_sub(1, Ordering::Relaxed);
            return;
        }
    }

    loop {
        match rx.recv().await {
            Ok(json) => {
                if write.write_all(format!("data: {json}\n\n").as_bytes()).await.is_err() {
                    break;
                }
            }
            // A slow page misses events rather than slowing the loop down.
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!(n, "screen fell behind");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
    ui.watchers.fetch_sub(1, Ordering::Relaxed);
}


/// What the settings page is allowed to know.
///
/// A secret's value is never in here -- only whether one is stored. The page
/// cannot show you a key you have forgotten, and neither can anything else that
/// can reach this port.
fn settings_state(ui: &Ui) -> String {
    let fields: Vec<Value> = crate::settings::FIELDS
        .iter()
        .map(|f| {
            let mut o = json!({
                "name": f.name,
                "label": f.label,
                "group": f.group,
                "about": f.about,
                "empty": f.when_empty(),
                "secret": f.secret,
                "set": crate::settings::is_set(f.name),
                "store": f.store(),
                "choices": f.choices.iter().map(|(v, l)| json!([v, l])).collect::<Vec<_>>(),
            });
            if !f.secret {
                o["value"] = json!(crate::settings::get(f.name).unwrap_or_default());
            }
            o
        })
        .collect();
    let groups: Vec<Value> = crate::settings::GROUPS
        .iter()
        .map(|g| json!({ "id": g.id, "title": g.title, "about": g.about }))
        .collect();
    // Servers as configured, each carrying the tools it is currently offering
    // so the policy switches have something real to switch. A server that is
    // off, or that failed to connect, has an empty list and says so.
    // Which tools are actually registered right now, by the server that
    // brought them. What is configured and what is connected are different
    // questions, and the page has to be able to show both.
    let host = ui.host();
    let live: Vec<(String, String)> = host
        .as_deref()
        .map(crate::tool::Host::by_server)
        .unwrap_or_default();
    let servers: Vec<Value> = crate::db::servers()
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            let tools: Vec<Value> = live
                .iter()
                .filter(|(server, _)| *server == s.name)
                .map(|(_, tool)| {
                    let p = s.policy(tool);
                    json!({
                        "name": tool,
                        "exposed": p.exposed,
                        // Null rather than false: the page has to be able to
                        // show "nobody has said" differently from "safe", or
                        // the gate looks disarmed when it is armed.
                        "mutates": p.mutates,
                        "latency": p.latency,
                        "confirm": p.confirm,
                    })
                })
                .collect();
            let env: Vec<Value> = crate::db::env_names(&s.name)
                .unwrap_or_default()
                .into_iter()
                .map(|n| {
                    let set = crate::settings::secret::read(
                        &crate::settings::secret::env_key(&s.name, &n),
                    )
                    .ok()
                    .flatten()
                    .is_some();
                    // Whether a value is stored, never the value itself -- the
                    // same rule the six provider keys follow.
                    json!({ "name": n, "set": set })
                })
                .collect();
            json!({
                "name": s.name,
                "transport": s.transport,
                "env": env,
                "signed_in": crate::db::oauth_get(&s.name).ok().flatten().is_some(),
                "command": s.command,
                "args": s.args,
                "url": s.url,
                "headers": s.headers,
                "enabled": s.enabled,
                "connected": !tools.is_empty(),
                "tools": tools,
            })
        })
        .collect();

    let builtins: Vec<Value> = crate::tool::BUILTIN_TOOLS
        .iter()
        .map(|(name, label, about)| {
            json!({
                "name": name,
                "label": label,
                "about": about,
                "enabled": crate::db::builtin_enabled(name).unwrap_or(true),
            })
        })
        .collect();

    let skills: Vec<Value> = crate::skills::index()
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "description": s.description,
                "enabled": s.enabled,
                "path": s.path,
            })
        })
        .collect();

    let (busy, ok, said) = crate::whisper::status();
    let (voice_busy, voice_ok, voice_said) = crate::kokoro::status();
    serde_json::to_string(&json!({
        "groups": groups,
        "fields": fields,
        // What local transcription is doing, said under the engine switch.
        "whisper": { "busy": busy, "ok": ok, "status": said },
        // And what the voice is doing, under its engine.
        "voice": { "busy": voice_busy, "ok": voice_ok, "status": voice_said },
        "servers": servers,
        "builtins": builtins,
        "skills": skills,
        "audit": {
            "enabled": crate::audit::enabled(),
            "retention_days": crate::audit::retention_days(),
            "today": crate::db::audit_turns_since(crate::remind::start_of_today_ms()).unwrap_or(0),
        },
        // Without a registry the page is an editor for a database and should
        // say so, rather than promising changes that only land on a restart.
        "live": host.is_some(),
    }))
        .unwrap_or_else(|_| "{}".into())
}

/// Reads a `{name, value}` body and saves it. Returns the JSON to answer with.
fn save_setting(body: &[u8]) -> String {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return error("that was not a settings change");
    };
    let (Some(name), Some(value)) = (v["name"].as_str(), v["value"].as_str()) else {
        return error("a settings change needs a name and a value");
    };
    let saved = crate::settings::set(name, value);
    // Which setting, never its value -- half of these are keys.
    let label = crate::settings::field(name).map(|f| f.label).unwrap_or(name);
    let what = if value.trim().is_empty() { "Cleared" } else { "Changed" };
    crate::audit::record(
        "setting",
        "set",
        &format!("{what} {label}"),
        saved.as_ref().err().map(|e| format!("{e:#}")).as_deref(),
        Some(saved.is_ok()),
    );
    match saved {
        Ok(()) => {
            // The engine is a running process, not only a value: switching to
            // local downloads and starts it, switching away stops it.
            if name == "IRA_TTS_ENGINE" {
                crate::kokoro::apply();
            }
            if matches!(name, "IRA_STT_ENGINE" | "IRA_WHISPER_MODEL" | "IRA_STT_URL") {
                crate::whisper::apply();
            }
            json!({ "saved": name }).to_string()
        }
        // The message can name the setting and the reason; it must never quote
        // the value back, because for half of these the value is a key.
        Err(e) => error(format!("{name} was not saved: {e}")),
    }
}

fn error(what: impl std::fmt::Display) -> String {
    json!({ "error": what.to_string() }).to_string()
}

/// Everything the window can change about servers and skills.
///
/// One entry point with an `op`, and every arm ends by returning fresh state,
/// so the page never has to guess what its change did -- particularly for
/// "connect", where the answer is a list of tools it did not have before.
async fn admin_op(ui: &Ui, body: &[u8]) -> String {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return error("that was not a change");
    };
    let op = v["op"].as_str().unwrap_or_default();
    let name = v["name"].as_str().unwrap_or_default().trim().to_string();

    let outcome: anyhow::Result<Option<String>> = match op {
        "server_save" => save_server(ui, &v).await.map(Some),
        "server_delete" => delete_server(ui, &name).map(|()| None),
        "server_toggle" => toggle_server(ui, &name, v["on"].as_bool().unwrap_or(false))
            .await
            .map(Some),
        "tool_policy" => save_policy(ui, &v).await.map(|()| None),
        "env_save" => save_env(&v).map(Some),
        // Returns a URL rather than state: the page has to open it, because
        // signing in happens at the provider's site and not here.
        "oauth_begin" => {
            let begun = begin_sign_in(ui, &name).await;
            let failed = begun.as_ref().err().map(|e| format!("{e:#}"));
            crate::audit::record(
                "setting",
                op,
                &format!("Started signing in to {name}"),
                failed.as_deref(),
                Some(begun.is_ok()),
            );
            return match begun {
                Ok(url) => json!({ "open": url }).to_string(),
                Err(e) => error(format!("{e:#}")),
            };
        }
        "oauth_forget" => crate::oauth::forget(&name).map(|()| None),
        "env_delete" => delete_env(&v).map(|()| None),
        // Call one tool by hand, before you are mid-sentence discovering it
        // does not work. The result is shown raw -- this is a wiring check, not
        // a conversation, and a model's phrasing of a failure would hide it.
        "tool_try" => {
            let tried = try_tool(ui, &v).await;
            crate::audit::record_try(
                v["tool"].as_str().unwrap_or_default(),
                v["args"].as_str().unwrap_or_default(),
                &tried,
            );
            return match tried {
                Ok(text) => json!({ "tried": v["tool"], "text": text }).to_string(),
                Err(e) => error(format!("{e:#}")),
            };
        }
        // Read-only, and answers with a page of the log rather than state: the
        // log is too long to ride along with every save.
        "activity" => return crate::audit::page(&v).to_string(),
        "audit_clear" => crate::db::audit_clear().map(|()| Some("Activity cleared.".to_string())),
        "audit_retention" => crate::audit::set_retention_days(v["days"].as_i64().unwrap_or(-1))
            .map(|()| None),
        "skill_save" => crate::skills::write(
            &name,
            v["description"].as_str().unwrap_or_default(),
            v["body"].as_str().unwrap_or_default(),
        )
        .map(|()| None),
        "skill_delete" => crate::skills::delete(&name).map(|()| None),
        "skill_toggle" => {
            crate::skills::enable(&name, v["on"].as_bool().unwrap_or(false)).map(|()| None)
        }
        // Live, not just stored: a built-in is one struct with no connection
        // to reconnect, so the registry can be updated in the same breath as
        // the database rather than waiting for a restart.
        "builtin_toggle" => {
            let on = v["on"].as_bool().unwrap_or(false);
            crate::db::builtin_set_enabled(&name, on).map(|()| {
                if let Some(host) = ui.host() {
                    if on {
                        if let Some(t) = crate::tool::spawn_builtin(&name) {
                            host.add(t);
                        }
                    } else {
                        host.remove(&name);
                    }
                }
                None
            })
        }
        // Read-only, and the one op that answers with something other than
        // state: the page asks for one body when a skill is opened for editing,
        // rather than being sent every body it might never look at.
        "skill_body" => {
            return match crate::skills::body_of(&name) {
                Ok(text) => json!({ "name": name, "text": text }).to_string(),
                Err(e) => error(e),
            }
        }
        other => return error(format!("unknown change: {other}")),
    };

    if let Some(sentence) = describe_change(op, &name, &v) {
        let (result, ok) = match &outcome {
            Ok(note) => (note.clone(), true),
            Err(e) => (Some(format!("{e:#}")), false),
        };
        crate::audit::record("setting", op, &sentence, result.as_deref(), Some(ok));
    }

    match outcome {
        Ok(note) => {
            // Skills come and go, so the tool that serves them has to as well.
            if let Some(host) = ui.host() {
                crate::skills::sync_registry(&host);
            }
            let mut state: Value =
                serde_json::from_str(&settings_state(ui)).unwrap_or_else(|_| json!({}));
            state["note"] = json!(note);
            state.to_string()
        }
        Err(e) => error(format!("{e:#}")),
    }
}

/// A change made in the window, in words, for the activity log. Says what
/// changed and never a value: env variables and headers are credentials.
/// `None` for anything that only reads.
fn describe_change(op: &str, name: &str, v: &Value) -> Option<String> {
    let on = if v["on"].as_bool().unwrap_or(false) { "on" } else { "off" };
    let server = v["server"].as_str().unwrap_or_default();
    Some(match op {
        "server_save" => format!("Saved the MCP server {name}"),
        "server_delete" => format!("Removed the MCP server {name}"),
        "server_toggle" => format!("Turned the MCP server {name} {on}"),
        "tool_policy" => format!(
            "Changed how the tool {} from {server} is handled",
            v["tool"].as_str().unwrap_or_default()
        ),
        "env_save" => format!("Set the variable {name} for {server}"),
        "env_delete" => format!("Removed the variable {name} from {server}"),
        "oauth_forget" => format!("Signed out of {name}"),
        "skill_save" => format!("Saved the skill {name}"),
        "skill_delete" => format!("Deleted the skill {name}"),
        "skill_toggle" => format!("Turned the skill {name} {on}"),
        "builtin_toggle" => {
            let label = crate::tool::BUILTIN_TOOLS
                .iter()
                .find(|(n, _, _)| *n == name)
                .map_or(name, |(_, label, _)| label);
            format!("Turned the built-in tool {label} {on}")
        }
        "audit_clear" => "Cleared the activity log".into(),
        "audit_retention" => match v["days"].as_i64() {
            Some(0) => "Set activity to be kept forever".into(),
            Some(days) => format!("Set activity to be kept for {days} days"),
            None => return None,
        },
        _ => return None,
    })
}

/// Saves a server and connects it, so the model can use it without a restart.
///
/// A stdio server is a command IRA will spawn. That is a write in every sense
/// the confirmation gate was built for, and a bigger one than most tools make
/// -- so it is spoken aloud and needs an explicit yes, before anything is
/// stored. A refusal leaves nothing behind.
async fn save_server(ui: &Ui, v: &Value) -> anyhow::Result<String> {
    let s = server_from_json(v)?;

    if s.transport == "stdio" {
        let command = s.command.clone().unwrap_or_default();
        let question = format!(
            "Let me run {} whenever I start? Yes or no.",
            command.rsplit(['/', '\\']).next().unwrap_or(&command)
        );
        if !ui.ask(question).await {
            anyhow::bail!("not saved -- you said no, or nothing was listening to ask");
        }
    }

    crate::db::server_set(&s)?;
    if !s.enabled {
        if let Some(host) = ui.host() {
            host.remove_server(&s.name);
        }
        return Ok(format!("{} saved, and off.", s.name));
    }
    connect(ui, &s).await
}

/// Connects one server and swaps its tools into the running registry.
fn server_from_json(v: &Value) -> anyhow::Result<crate::db::Server> {
    let name = v["name"].as_str().unwrap_or_default().trim().to_string();
    // The name keys two tables and is shown to the model as part of every tool
    // it exposes, so it is held to the same shape a skill name is.
    let plain = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !plain {
        anyhow::bail!("a server name is letters, digits, dashes and underscores");
    }

    let transport = v["transport"].as_str().unwrap_or_default().to_string();
    let command = v["command"].as_str().map(str::trim).filter(|c| !c.is_empty());
    let url = v["url"].as_str().map(str::trim).filter(|u| !u.is_empty());
    match transport.as_str() {
        "stdio" if command.is_none() => anyhow::bail!("a stdio server needs a command to run"),
        "http" if url.is_none() => anyhow::bail!("an http server needs a URL"),
        "stdio" | "http" => {}
        other => anyhow::bail!("transport is stdio or http, not {other:?}"),
    }

    Ok(crate::db::Server {
        name,
        transport,
        command: command.map(String::from),
        args: v["args"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
        url: url.map(String::from),
        headers: v["headers"]
            .as_object()
            .map(|o| {
                o.iter()
                    .filter_map(|(k, x)| x.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default(),
        enabled: v["enabled"].as_bool().unwrap_or(true),
        tools: Default::default(),
    })
}

/// Connects, and reports in words the page can show. A failure here is not a
/// failure to save: the server stays configured so it can be fixed and retried,
/// which is why this returns a note rather than an error.
async fn connect(ui: &Ui, s: &crate::db::Server) -> anyhow::Result<String> {
    let Some(host) = ui.host() else {
        return Ok(format!("{} saved. It will connect when IRA restarts.", s.name));
    };
    // Re-read so the policy rows saved for this server are applied, rather than
    // the empty set that came in over the wire.
    let stored = crate::db::server_get(&s.name)?.unwrap_or_else(|| s.clone());
    match crate::mcp::connect_within_timeout(&stored).await {
        Ok(tools) => {
            let n = tools.len();
            host.set_server(&s.name, tools);
            Ok(match n {
                0 => format!("{} connected, and offers nothing.", s.name),
                1 => format!("{} connected. 1 tool.", s.name),
                n => format!("{} connected. {n} tools.", s.name),
            })
        }
        Err(e) => {
            host.remove_server(&s.name);
            Ok(format!("{} saved, but did not connect: {e:#}", s.name))
        }
    }
}

/// Starts a sign-in for one server and returns the URL to open.
async fn begin_sign_in(ui: &Ui, name: &str) -> anyhow::Result<String> {
    let s = crate::db::server_get(name)?
        .ok_or_else(|| anyhow::anyhow!("no such server: {name}"))?;
    let url = s
        .url
        .filter(|u| !u.is_empty())
        .ok_or_else(|| anyhow::anyhow!("only a server with a URL can sign in"))?;
    let scopes = crate::db::oauth_get(name)?.unwrap_or_default().scopes;
    let redirect = format!("http://127.0.0.1:{}/oauth/callback", ui.port);
    crate::oauth::begin(name, &url, &redirect, &scopes).await
}

/// Finishes a sign-in and connects the server it was for.
///
/// Returns the sentence shown in the tab the provider redirected. Deliberately
/// plain prose: whoever is reading it has just been bounced through two sites
/// and wants to know whether it worked.
async fn oauth_callback(ui: &Ui, request_line: &str) -> String {
    let query = request_line
        .split_whitespace()
        .nth(1)
        .and_then(|p| p.split_once('?'))
        .map(|(_, q)| q)
        .unwrap_or_default();
    let param = |want: &str| {
        query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == want)
            .map(|(_, v)| crate::oauth::percent_decode(v))
    };

    // The provider says no by redirecting with an error, not by failing to
    // redirect, so this is the ordinary refusal path rather than an edge case.
    if let Some(e) = param("error") {
        let described = param("error_description").unwrap_or_default();
        tracing::warn!("sign-in refused: {e} {described}");
        return format!("The sign-in was refused: {e}. {described}");
    }

    let (Some(code), Some(state)) = (param("code"), param("state")) else {
        return "That callback was missing its code.".into();
    };

    let server = match crate::oauth::finish(&code, &state).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("sign-in did not complete: {e:#}");
            return format!("The sign-in did not complete: {e:#}");
        }
    };

    match crate::db::server_get(&server) {
        Ok(Some(s)) if s.enabled => match connect(ui, &s).await {
            Ok(note) => format!("Signed in. {note}"),
            Err(e) => format!("Signed in, but {server} did not connect: {e:#}"),
        },
        _ => format!("Signed in to {server}."),
    }
}

/// Records a variable a server is given, and puts its value in the keyring.
///
/// The name goes in the database and the value never does. An empty value
/// records the name without a value, which is how you add `GITHUB_TOKEN` now
/// and paste it in later; `mcp.rs` passes nothing at all in that case rather
/// than an empty string, which many servers read as "configured".
fn save_env(v: &Value) -> anyhow::Result<String> {
    let server = v["server"].as_str().unwrap_or_default();
    let name = v["name"].as_str().unwrap_or_default().trim();
    // An environment variable name, and nothing that could be a shell trick.
    let plain = !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit());
    if server.is_empty() || !plain {
        anyhow::bail!("a variable name is letters, digits and underscores");
    }

    crate::db::env_add(server, name)?;
    let value = v["value"].as_str().unwrap_or_default();
    let key = crate::settings::secret::env_key(server, name);
    if value.is_empty() {
        // An empty box on an existing variable means "leave it alone", not
        // "erase it" -- clearing is the Remove button, which is unambiguous.
        return Ok(format!("{name} recorded for {server}."));
    }
    crate::settings::secret::write(&key, value)?;
    Ok(format!("{name} saved to the keyring. Reconnect {server} to use it."))
}

fn delete_env(v: &Value) -> anyhow::Result<()> {
    let server = v["server"].as_str().unwrap_or_default();
    let name = v["name"].as_str().unwrap_or_default();
    if server.is_empty() || name.is_empty() {
        anyhow::bail!("which variable, on which server?");
    }
    crate::settings::secret::delete(&crate::settings::secret::env_key(server, name))?;
    crate::db::env_delete(server, name)
}

/// Runs one tool directly, bypassing the model.
///
/// **And bypassing the confirmation gate**, deliberately: a person pressing
/// "Try it" on a named tool in their own settings window *is* the confirmation,
/// and asking out loud for a button they just pressed is theatre. The gate
/// exists because the model chose the tool; here the user did.
async fn try_tool(ui: &Ui, v: &Value) -> anyhow::Result<String> {
    let name = v["tool"].as_str().unwrap_or_default();
    let host = ui
        .host()
        .ok_or_else(|| anyhow::anyhow!("IRA is not running, so there is nothing to try"))?;
    let args: Value = match v["args"].as_str().map(str::trim).filter(|a| !a.is_empty()) {
        Some(text) => serde_json::from_str(text)
            .map_err(|e| anyhow::anyhow!("those arguments are not JSON: {e}"))?,
        None => json!({}),
    };

    let tool = host
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("no such tool: {name}"))?;
    let ctx = crate::tool::ToolCtx {
        transcript: String::new(),
        cancel: tokio_util::sync::CancellationToken::new(),
    };
    // The tool's own budget still applies, so a hung server fails here the same
    // way it would fail inside a turn.
    let budget = tool.spec().latency.budget();
    match tokio::time::timeout(budget, tool.call(args, &ctx)).await {
        Ok(Ok(crate::tool::ToolOutcome::Answer(text))) => Ok(text),
        Ok(Ok(crate::tool::ToolOutcome::Started(id))) => {
            Ok(format!("Started as background job {id}."))
        }
        Ok(Ok(_)) => Ok("Done. It reported nothing back.".into()),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(anyhow::anyhow!(
            "no answer within {}s",
            budget.as_secs().max(1)
        )),
    }
}

async fn toggle_server(ui: &Ui, name: &str, on: bool) -> anyhow::Result<String> {
    let mut s = crate::db::server_get(name)?
        .ok_or_else(|| anyhow::anyhow!("no such server: {name}"))?;
    s.enabled = on;
    crate::db::server_set(&s)?;
    if !on {
        if let Some(host) = ui.host() {
            host.remove_server(name);
        }
        return Ok(format!("{name} is off."));
    }
    // Turning a stdio server back on spawns it again, so it asks again.
    if s.transport == "stdio" {
        let command = s.command.clone().unwrap_or_default();
        if !ui
            .ask(format!(
                "Start {} again? Yes or no.",
                command.rsplit(['/', '\\']).next().unwrap_or(&command)
            ))
            .await
        {
            s.enabled = false;
            crate::db::server_set(&s)?;
            anyhow::bail!("left off -- you said no, or nothing was listening to ask");
        }
    }
    connect(ui, &s).await
}

fn delete_server(ui: &Ui, name: &str) -> anyhow::Result<()> {
    if let Some(host) = ui.host() {
        host.remove_server(name);
    }
    crate::mcp::forget(name)
}

/// Saves one tool's policy and reconnects the server it belongs to, because a
/// spec is built at connect time and `mutates` has to reach the registry to
/// mean anything.
async fn save_policy(ui: &Ui, v: &Value) -> anyhow::Result<()> {
    let server = v["server"].as_str().unwrap_or_default();
    let tool = v["tool"].as_str().unwrap_or_default();
    if server.is_empty() || tool.is_empty() {
        anyhow::bail!("a policy needs a server and a tool");
    }
    let latency = v["latency"].as_str().map(str::to_string);
    if let Some(l) = latency.as_deref() {
        if !matches!(l, "fast" | "slow" | "background") {
            anyhow::bail!("latency is fast, slow or background, not {l:?}");
        }
    }
    crate::db::tool_policy_set(
        server,
        tool,
        &crate::db::ToolPolicy {
            exposed: v["exposed"].as_bool().unwrap_or(true),
            // Absent stays absent: "nobody has said" and "someone said no" are
            // different, and only the first may default to asking.
            mutates: v["mutates"].as_bool(),
            latency,
            confirm: v["confirm"]
                .as_str()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(String::from),
        },
    )?;

    if let Some(s) = crate::db::server_get(server)? {
        if s.enabled {
            let _ = connect(ui, &s).await;
        }
    }
    Ok(())
}

async fn reply_json<W: tokio::io::AsyncWrite + Unpin>(write: &mut W, status: u16, body: &str) {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
         Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = write.write_all(head.as_bytes()).await;
    let _ = write.write_all(body.as_bytes()).await;
}

/// The settings window's page.
///
/// Three places to be, and a rail down the left that says which one you are in:
/// the keys and endpoints IRA answers with, the MCP servers she calls tools
/// from, and the skills she reads. The rail is fixed and only the pane beside
/// it scrolls, so moving between them is one click from anywhere rather than a
/// scroll back to the top.
///
/// Within keys, hearing and answering are still two blocks in the order a turn
/// happens, because everything before transcription already runs on this
/// machine and that is what these values actually divide into. The rail
/// groups them; it does not regroup them.
///
/// Servers and skills are grids of cards rather than stacked rows. A card is
/// the smallest thing that can answer "is this working" -- a status dot, what
/// it is doing, and where it comes from -- and a grid of them fits on one
/// screen where a stack of expandable rows did not. Opening one replaces the
/// grid with that server's own page: its form, what it is given, signing in,
/// and a block per tool. That is far too much to unfold inside a grid cell
/// without shoving every other card down the page.
///
/// It is drawn in the website's design, so the page she is described on, the
/// orb and this window read as one thing: the website's palette, cyan on the
/// dark ground (a deeper teal in light mode, where cyan on white cannot be
/// read), HUD corner brackets instead of rounded boxes, and pill buttons. The
/// accent marks where you are on the rail, and what is on or live -- nothing
/// decorative.
///
/// Values are set in a monospace face, because a key, a URL or a command is
/// read character by character and that is a legibility need rather than a
/// label style. Everything else is Archivo, the website's face: its width axis
/// carries the voice, expanded for headings and readouts and normal for
/// reading. It is baked into the binary (`ARCHIVO_FONT`) and served from
/// loopback at `/settings/archivo.ttf`: IRA runs without a network, and a
/// settings page that fetched a typeface would be the only part of her that
/// did not. The corner widgets draw with the same file.
///
/// Served rather than built into the window, because the window is a webview
/// and this is the thing it shows. Same origin as `POST /settings`, so the
/// cross-site guard lets its saves through for the same reason it lets the
/// talk button's presses through.
const SETTINGS: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>IRA — settings</title>
<style>
  /* Served from loopback, not Google Fonts -- see ARCHIVO_FONT. One variable
     file covers every weight and every width this page uses. */
  @font-face {
    font-family:"Archivo"; font-style:normal; font-weight:100 900; font-stretch:62% 125%;
    font-display:swap; src:url("/settings/archivo.ttf") format("truetype");
  }
  /* The website's palette. Light is the same instrument in daylight: the
     accent darkens to a teal, because the website's cyan on white is
     unreadable. */
  :root {
    --ground:#eef3f4; --rail:#e4ecee; --surface:#f8fbfb; --sunk:#e8eff0;
    --ink:#0b1a1f; --soft:#33484f; --muted:#5b7078; --faint:#879aa1;
    --line:#d3dfe2; --edge:#b2c7cc;
    --accent:#08877c; --on-accent:#ffffff;
    --good:#08877c; --bad:#b4323f;
    --glow:none;
    --lift:0 8px 24px rgba(11,26,31,.12);
    --sans:"Archivo","Segoe UI Variable Text","Segoe UI",system-ui,sans-serif;
    --mono:"Cascadia Mono",Consolas,ui-monospace,monospace;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --ground:#05080a; --rail:#030506; --surface:#0a1114; --sunk:#070c0f;
      --ink:#e3eef0; --soft:#b3c5ca; --muted:#86a0a8; --faint:#5a717a;
      --line:#15232a; --edge:#22414b;
      --accent:#2fe0d0; --on-accent:#05080a;
      --good:#2fe0d0; --bad:#f08a94;
      --glow:0 0 12px color-mix(in srgb, #2fe0d0 55%, transparent);
      --lift:0 10px 30px rgba(0,0,0,.5);
    }
  }
  * { box-sizing:border-box; }
  /* `.labelled` is a flex box, which outranks the `hidden` attribute the
     server form uses to put away the fields the other kind of server
     wants. Hiding wins. */
  [hidden] { display:none !important; }
  html, body { height:100%; }
  body {
    margin:0; background:var(--ground); color:var(--ink);
    font:400 14px/1.6 var(--sans); font-variant-numeric:tabular-nums;
    -webkit-font-smoothing:antialiased;
    display:grid; grid-template-columns:248px minmax(0,1fr);
  }
  ::selection { background:var(--accent); color:var(--on-accent); }

  /* Instrument readouts, as on the website: expanded and tracked. */
  .nav-count, .act-day, .act-time, .act-took, .act-ms, .act-who {
    font-family:var(--sans); font-stretch:125%; font-weight:500;
    letter-spacing:.05em; font-variant-numeric:tabular-nums;
  }

  /* HUD corner brackets rather than boxes: the website's framed surfaces. */
  .block, .card, .act-group {
    --corner:var(--edge); --k:14px;
    border:0; border-radius:0;
    background:
      linear-gradient(var(--corner) 0 0) 0 0 / var(--k) 1px,
      linear-gradient(var(--corner) 0 0) 0 0 / 1px var(--k),
      linear-gradient(var(--corner) 0 0) 100% 0 / var(--k) 1px,
      linear-gradient(var(--corner) 0 0) 100% 0 / 1px var(--k),
      linear-gradient(var(--corner) 0 0) 0 100% / var(--k) 1px,
      linear-gradient(var(--corner) 0 0) 0 100% / 1px var(--k),
      linear-gradient(var(--corner) 0 0) 100% 100% / var(--k) 1px,
      linear-gradient(var(--corner) 0 0) 100% 100% / 1px var(--k),
      var(--surface);
    background-repeat:no-repeat;
  }

  /* --- the rail ------------------------------------------------------- */
  #nav {
    background:var(--rail); border-right:1px solid var(--line);
    padding:34px 16px 20px; overflow:auto;
    display:flex; flex-direction:column; gap:4px;
  }
  .brand {
    padding:2px 14px 32px; display:flex; flex-direction:column; gap:10px;
    font:600 12px/1 var(--sans); font-stretch:125%; letter-spacing:.18em; color:var(--ink);
  }
  .brand span {
    font:300 22px/1 var(--sans); font-stretch:125%; letter-spacing:-.02em; color:var(--ink);
  }
  .nav-item {
    position:relative; display:flex; align-items:center; gap:10px; width:100%;
    height:auto; padding:11px 14px 11px 18px; border:0; border-radius:6px; cursor:pointer;
    background:transparent; color:var(--soft);
    font:500 13.5px/1.4 var(--sans); text-align:left;
    transition:background .15s ease, color .15s ease;
  }
  .nav-item:hover { background:var(--sunk); color:var(--ink); filter:none; }
  .nav-item.on { background:var(--surface); color:var(--ink); }
  /* The one lit thing on the rail, and it is carrying where you are. */
  .nav-item.on::before {
    content:""; position:absolute; left:0; top:9px; bottom:9px; width:2px;
    background:var(--accent); box-shadow:var(--glow);
  }
  .nav-count { margin-left:auto; font-size:11px; color:var(--faint); }
  .nav-item.on .nav-count { color:var(--accent); }

  /* --- the pane ------------------------------------------------------- */
  #main { overflow:auto; padding:48px 48px 80px; }
  .pane { max-width:880px; }
  .detail { max-width:600px; }
  .pane-head { display:flex; align-items:flex-start; gap:24px; margin:0 0 34px; }
  .pane-title { flex:1; min-width:0; }
  h1 {
    font:300 32px/1.1 var(--sans); font-stretch:125%; letter-spacing:-.025em;
    margin:0 0 12px; text-wrap:balance;
  }
  .pane-title p, .detail-sub { margin:0; color:var(--muted); font-size:14px; max-width:58ch; }
  .detail-sub { margin:0 0 28px; }
  .back {
    height:auto; background:none; border:0; padding:4px 0; margin:0 0 20px;
    cursor:pointer; color:var(--muted); font:500 13px/1 var(--sans);
  }
  .back:hover { color:var(--accent); filter:none; }
  .empty { margin:18px 0 0; color:var(--muted); font-size:13.5px; max-width:52ch; }

  /* --- a block -------------------------------------------------------- */
  .block { padding:30px 32px 12px; margin:0 0 24px; }
  .block > h2 {
    font:400 17px/1.3 var(--sans); font-stretch:125%; letter-spacing:-.015em; margin:0;
  }
  .block-about { margin:6px 0 0; color:var(--muted); font-size:13px; max-width:56ch; }

  /* --- where a turn goes ---------------------------------------------- */
  /* Her three stages in the order they happen, on the website's time axis:
     what each one runs on, and whether it leaves this machine. */
  .path {
    position:relative; display:grid; grid-template-columns:repeat(3,minmax(0,1fr)); gap:24px;
    margin:0 0 40px;
  }
  .path::before { content:""; position:absolute; left:4px; right:0; top:4px; height:1px; background:var(--edge); }
  button.stage {
    position:relative; height:auto; padding:24px 0 0; border:0; border-radius:0;
    background:none; color:var(--ink); text-align:left; font:400 13px/1.5 var(--sans); font-stretch:100%;
  }
  .stage::before {
    content:""; position:absolute; left:0; top:0; width:9px; height:9px; border-radius:50%;
    background:var(--good); box-shadow:0 0 0 5px var(--ground);
  }
  .stage.bad::before { background:var(--bad); }
  .stage b { display:block; font:500 15px/1.4 var(--sans); font-stretch:112%; }
  .stage span { display:block; color:var(--muted); overflow-wrap:anywhere; }
  .stage .where { color:var(--soft); }
  .stage.bad .where { color:var(--bad); }
  button.stage:hover { filter:none; }
  button.stage:hover b { color:var(--accent); }

  /* --- a field -------------------------------------------------------- */
  /* What it is on the left, what it is set to on the right, so a group reads
     down in one look. */
  .field {
    display:grid; grid-template-columns:minmax(0,1fr) minmax(0,310px); gap:0 32px;
    padding:20px 0; border-bottom:1px solid var(--line);
  }
  .field:last-child { border-bottom:0; }
  .head { display:flex; align-items:baseline; gap:10px; flex-wrap:wrap; }
  .name { font-size:14px; font-weight:500; font-stretch:112%; color:var(--ink); }
  /* The variable name, because this is what `doctor` and the docs call it. */
  .var { font:400 11.5px/1 var(--mono); color:var(--faint); }
  .about { margin:6px 0 0; color:var(--muted); font-size:13px; line-height:1.5; max-width:54ch; }

  .control { position:relative; display:flex; }
  input {
    flex:1 1 auto; min-width:0; height:40px; padding:0 13px;
    border:1px solid var(--edge); border-radius:6px;
    background:var(--sunk); color:var(--ink);
    font:400 13px/1 var(--mono);
    transition:border-color .15s ease, background .15s ease, box-shadow .15s ease;
  }
  input::placeholder { color:var(--faint); font-family:var(--sans); font-size:13px; }
  input:hover { border-color:var(--muted); }
  input:focus {
    outline:none; border-color:var(--accent); background:var(--ground);
    box-shadow:0 0 0 3px color-mix(in srgb, var(--accent) 18%, transparent);
  }
  input.saved { border-color:var(--good); }

  /* A list you pick from: the choice on a button, and the rest in a popover.
     It says words, not a value, so it reads in the text face. */
  button.pick {
    display:flex; align-items:center; justify-content:space-between; gap:12px;
    min-width:0; height:40px; padding:0 14px 0 13px; border-radius:6px;
    border:1px solid var(--edge); background:var(--sunk); color:var(--ink);
    font:400 13px/1 var(--sans); font-stretch:100%; text-align:left;
    transition:border-color .15s ease, background .15s ease, box-shadow .15s ease;
  }
  .pick span { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }
  .pick::after {
    content:""; flex:none; width:6px; height:6px; margin-top:-3px;
    border-right:1.5px solid var(--muted); border-bottom:1.5px solid var(--muted);
    transform:rotate(45deg); transition:transform .15s ease, margin .15s ease;
  }
  .pick[aria-expanded="true"]::after { transform:rotate(-135deg); margin-top:3px; }
  button.pick:hover { border-color:var(--muted); filter:none; }
  button.pick[aria-expanded="true"], button.pick:focus-visible {
    outline:none; border-color:var(--accent); background:var(--ground);
    box-shadow:0 0 0 3px color-mix(in srgb, var(--accent) 18%, transparent);
  }
  button.pick.saved { border-color:var(--good); }
  .control .pick { flex:1; }

  .menu {
    position:fixed; inset:auto; margin:0; padding:5px;
    max-height:min(340px, 60vh); overflow:auto; outline:none;
    border:1px solid var(--edge); border-radius:8px;
    background:var(--surface); color:var(--ink); box-shadow:var(--lift);
    font:400 13px/1.35 var(--sans);
  }
  .menu:popover-open { animation:menu-in .12s ease-out; }
  @keyframes menu-in { from { opacity:0; transform:translateY(-4px); } }
  .menu [role="option"] {
    display:flex; align-items:baseline; gap:8px;
    padding:9px 14px 9px 8px; border-radius:5px; cursor:pointer; color:var(--soft);
    white-space:nowrap;
  }
  /* The check keeps its column whether or not it shows, so the words line up. */
  .menu [role="option"]::before { content:"\2713"; flex:none; width:14px; text-align:center; color:transparent; }
  .menu [role="option"][aria-selected="true"] { color:var(--ink); }
  .menu [role="option"][aria-selected="true"]::before { color:var(--accent); }
  .menu [role="option"].active { background:var(--sunk); color:var(--ink); }

  /* Actions arrive inside the box you are working on, so they compete for
     attention with nothing else and no box changes size to make room. */
  .actions {
    position:absolute; right:5px; top:5px; display:flex; gap:4px;
    opacity:0; pointer-events:none; transition:opacity .16s ease;
  }
  .actions button { height:30px; padding:0 13px; font-size:12.5px; }
  .actions .ghost { border-color:transparent; }
  .field.busy .actions { opacity:1; pointer-events:auto; }
  .field.busy input { padding-right:76px; }
  .field.busy .two input { padding-right:140px; }
  /* Pills, as on the website: filled for the thing you came to do. */
  button {
    height:40px; padding:0 18px; border-radius:999px; cursor:pointer;
    font:600 13px/1 var(--sans); font-stretch:112%;
    border:1px solid var(--accent); background:var(--accent); color:var(--on-accent);
    transition:filter .15s ease, border-color .15s ease, color .15s ease, background .15s ease;
  }
  button.ghost { background:transparent; color:var(--soft); border-color:var(--edge); font-weight:500; }
  button:hover { filter:brightness(1.1); }
  button.ghost:hover { color:var(--accent); border-color:var(--accent); filter:none; }
  button:focus-visible, textarea:focus-visible {
    outline:2px solid var(--accent); outline-offset:3px;
  }

  .status { margin:9px 0 0; font-size:13px; color:var(--muted); min-height:1.3em; }
  .status.is-set { color:var(--good); }
  .status.is-bad { color:var(--bad); }

  .foot {
    margin:26px 0 0; color:var(--faint); font-size:13px; line-height:1.6;
    max-width:60ch;
  }
  .foot code { font:400 12px/1 var(--mono); color:var(--muted); }

  /* --- the grids ------------------------------------------------------ */
  .grid {
    display:grid; grid-template-columns:repeat(auto-fill,minmax(232px,1fr));
    gap:18px; align-items:stretch;
  }
  .card {
    position:relative; display:flex; flex-direction:column; gap:9px;
    padding:19px 20px 16px; min-height:142px;
  }
  .card:hover { --corner:var(--muted); }
  .card:focus-within { --corner:var(--accent); }
  .card-top { display:flex; align-items:center; gap:10px; }
  .dot { flex:none; width:7px; height:7px; border-radius:50%; background:var(--faint); }
  .dot.live { background:var(--good); box-shadow:var(--glow); }
  .dot.down { background:var(--bad); }
  /* The name opens the card, stretched over the whole tile -- so the switch is
     the only thing in it that does something else. */
  .card-open {
    flex:1; min-width:0; height:auto; padding:0; border:0; border-radius:0;
    background:none; color:var(--ink); cursor:pointer; text-align:left;
    font:500 14px/1.35 var(--sans); font-stretch:112%;
    overflow:hidden; text-overflow:ellipsis; white-space:nowrap;
  }
  .card-open:hover { filter:none; color:var(--accent); }
  .card-open::after { content:""; position:absolute; inset:0; }
  .card .switch { position:relative; z-index:1; }
  .card-state { margin:0; font-size:13px; color:var(--soft); }
  .card-desc {
    margin:0; font-size:13px; color:var(--muted);
    display:-webkit-box; -webkit-line-clamp:3; -webkit-box-orient:vertical; overflow:hidden;
  }
  .card-where {
    margin:0; font:400 11.5px/1.45 var(--mono); color:var(--faint); overflow-wrap:anywhere;
    display:-webkit-box; -webkit-line-clamp:2; -webkit-box-orient:vertical; overflow:hidden;
  }
  .card-foot {
    margin:auto 0 0; padding-top:12px; border-top:1px solid var(--line);
    font-size:12px; color:var(--muted); overflow-wrap:anywhere;
  }
  .card-foot.path { font:400 11px/1.4 var(--mono); color:var(--faint); }

  .grid + .block { margin-top:36px; }
  /* Twelve switches in two columns, so they are one look and not a scroll. */
  .rows { display:grid; grid-template-columns:1fr 1fr; gap:0 40px; margin-top:12px; }

  /* --- rows, forms and switches --------------------------------------- */
  .row {
    display:flex; align-items:flex-start; gap:12px;
    padding:12px 0; border-bottom:1px solid var(--line);
  }
  .row-text { flex:1; min-width:0; display:flex; flex-wrap:wrap; align-items:baseline; gap:4px 10px; }
  .row-name { font:500 13.5px/1.4 var(--sans); font-stretch:112%; }
  .row-sub { flex-basis:100%; color:var(--muted); font-size:13px; overflow-wrap:anywhere; }
  .link {
    height:auto; background:none; border:0; padding:0; cursor:pointer;
    color:var(--accent); font:500 13px/1.4 var(--sans);
  }
  .link:hover { text-decoration:underline; filter:none; }
  /* A switch, not a checkbox: this is on/off for a whole capability, and it
     is the control that decides whether a program runs at all. */
  .switch {
    flex:none; width:36px; height:20px; padding:0; border-radius:10px; cursor:pointer;
    border:1px solid var(--edge); background:var(--sunk); position:relative;
    transition:background .15s, border-color .15s, box-shadow .15s;
  }
  .switch:hover { filter:none; border-color:var(--muted); }
  .switch::after {
    content:""; position:absolute; top:2px; left:2px; width:14px; height:14px;
    border-radius:50%; background:var(--muted); transition:transform .15s, background .15s;
  }
  /* No glow: a list of seven lit switches is noise, and the glow is kept for
     the few things that are live. */
  .switch.on { background:var(--accent); border-color:var(--accent); }
  .switch.on::after { transform:translateX(16px); background:var(--on-accent); }

  .form { display:flex; flex-direction:column; gap:12px; padding:16px 0 18px; }
  .labelled { display:flex; flex-direction:column; gap:6px; }
  .small { color:var(--muted); font-size:12.5px; }
  .labelled input, .labelled textarea {
    width:100%; height:auto; padding:9px 11px; border:1px solid var(--edge); border-radius:6px;
    background:var(--ground); color:var(--ink); font:400 12.5px/1.5 var(--mono);
  }
  .form .pick { width:100%; background:var(--ground); }
  .labelled textarea { resize:vertical; min-height:76px; }
  .labelled input:disabled { color:var(--muted); background:var(--sunk); }
  .form-actions { display:flex; gap:8px; padding-top:4px; }
  .check { display:flex; align-items:center; gap:8px; font-size:13px; color:var(--soft); }
  .check input { flex:none; width:auto; height:auto; margin:0; accent-color:var(--accent); }
  .tool { padding:12px 0 12px 16px; border-left:1px solid var(--edge); margin:8px 0; }
  .warn { margin:4px 0 0; color:var(--bad); font-size:13px; max-width:52ch; }
  /* A tool's raw answer. Monospace and scrollable because it is JSON as often
     as it is prose, and wrapping it would make a one-line result three. */
  .result {
    margin:10px 0 0; padding:10px 12px; max-height:14em; overflow:auto;
    background:var(--sunk); border:1px solid var(--line); border-radius:6px;
    font:400 12px/1.55 var(--mono); white-space:pre-wrap; overflow-wrap:anywhere;
  }
  .result.is-bad { color:var(--bad); }

  /* --- activity ------------------------------------------------------- */
  .act-find { display:flex; flex-wrap:wrap; gap:10px; margin:0 0 34px; }
  .act-find input { flex:1 1 260px; font-family:var(--sans); }
  .act-find .pick, .act-keep .pick { flex:none; min-width:190px; }
  .head-actions { display:flex; gap:8px; flex:none; }
  .act-day { font-size:12px; color:var(--muted); margin:34px 0 14px; }
  .act-day:first-child { margin-top:0; }
  .act-group { padding:18px 24px 14px; margin:0 0 14px; }
  .act-head { display:flex; align-items:baseline; gap:10px; margin:0 0 6px; }
  .act-time { font-size:11.5px; color:var(--accent); }
  .act-kind { font-size:13px; color:var(--muted); }
  .act-took { margin-left:auto; font-size:11px; color:var(--faint); }
  /* The rows of a turn happened in order, so they hang off one line: the
     website's time axis, small. */
  .act-steps { position:relative; }
  .act-steps::before {
    content:""; position:absolute; left:4px; top:14px; bottom:14px; width:1px; background:var(--edge);
  }
  .act-row { position:relative; display:grid; grid-template-columns:72px minmax(0,1fr); gap:10px; padding:7px 0 7px 20px; }
  .act-row::before {
    content:""; position:absolute; left:1px; top:13px; width:7px; height:7px; border-radius:50%;
    background:var(--ground); border:1px solid var(--edge); box-sizing:border-box;
  }
  .act-row.good::before { background:var(--good); border-color:var(--good); box-shadow:var(--glow); }
  .act-row.bad::before { background:var(--bad); border-color:var(--bad); }
  .act-who { font-size:11px; color:var(--faint); padding-top:3px; }
  .act-body { min-width:0; overflow-wrap:anywhere; color:var(--soft); }
  .act-said { color:var(--ink); }
  .act-tool { font:500 12.5px/1.5 var(--mono); color:var(--ink); }
  .act-args {
    display:block; margin:3px 0 0; font:400 11.5px/1.5 var(--mono); color:var(--muted);
    white-space:pre-wrap;
  }
  .act-result { margin:4px 0 0; font-size:13px; white-space:pre-wrap; max-height:10em; overflow:auto; }
  .act-result.is-bad { color:var(--bad); }
  .act-ms { margin-left:8px; font-size:10.5px; color:var(--faint); }
  .chip {
    display:inline-block; margin-left:8px; padding:1px 9px; border-radius:999px;
    border:1px solid var(--edge); font-size:11.5px; color:var(--muted); vertical-align:1px;
  }
  .chip.yes { color:var(--good); border-color:var(--good); }
  .chip.no { color:var(--bad); border-color:var(--bad); }
  .act-more { margin:8px 0 0; }
  .act-keep {
    display:flex; align-items:center; flex-wrap:wrap; gap:10px 12px; margin:38px 0 0;
    padding-top:22px; border-top:1px solid var(--line); color:var(--muted); font-size:13px;
  }
  button.danger { background:transparent; border-color:var(--bad); color:var(--bad); }
  button.danger:hover { background:var(--bad); color:var(--ground); filter:none; }

  /* What just happened, where it can be read from anywhere in a long pane. */
  #note {
    position:fixed; right:24px; bottom:20px; max-width:340px; margin:0;
    padding:11px 15px; border-radius:6px;
    border:1px solid var(--edge); background:var(--surface); box-shadow:var(--lift);
    color:var(--soft); font-size:13px;
  }
  #note:empty { display:none; }
  #note.is-set { color:var(--good); border-color:var(--good); }
  #note.is-bad { color:var(--bad); border-color:var(--bad); }

  /* --- the window's own title bar (settings window only) -------------- */
  body.framed { grid-template-rows:36px minmax(0,1fr); }
  #bar {
    grid-column:1 / -1; position:relative; display:flex; justify-content:flex-end;
    /* The rail and the pane carry on up into it, divider and all. */
    background:linear-gradient(to right, var(--rail) 247px, var(--line) 247px 248px, var(--ground) 248px);
    user-select:none;
  }
  .grip { position:absolute; top:0; height:5px; }
  .grip.n { left:8px; right:8px; cursor:ns-resize; }
  .grip.nw { left:0; width:8px; cursor:nwse-resize; }
  .grip.ne { right:0; width:8px; cursor:nesw-resize; }
  button.win {
    position:relative; width:46px; height:36px; padding:0; border:0; border-radius:0;
    display:grid; place-items:center; background:transparent; color:var(--muted);
  }
  button.win svg { width:10px; height:10px; fill:none; stroke:currentColor; stroke-width:1.1; }
  button.win:hover { background:var(--sunk); color:var(--ink); filter:none; }
  /* Red, as every Windows close button is: the one place the palette yields. */
  button.win.close:hover { background:#c42b1c; color:#fff; }
  button.win:focus-visible { outline:2px solid var(--accent); outline-offset:-2px; }
  body.framed #nav { padding-top:8px; }
  body.framed #main { padding-top:32px; }

  @media (prefers-reduced-motion:reduce) {
    * { transition:none !important; animation:none !important; }
  }
  @media (max-width:760px) {
    body { grid-template-columns:1fr; grid-template-rows:auto minmax(0,1fr); }
    body.framed { grid-template-rows:36px auto minmax(0,1fr); }
    #bar { background:var(--rail); }
    #nav {
      flex-direction:row; align-items:center; gap:6px; overflow-x:auto;
      border-right:0; border-bottom:1px solid var(--line); padding:10px 12px;
    }
    .brand { display:none; }
    .nav-item { width:auto; flex:none; padding:8px 12px; }
    .nav-item.on::before { top:auto; bottom:0; left:12px; right:12px; width:auto; height:2px; }
    #main { padding:32px 20px 56px; }
    h1 { font-size:26px; }
    .block { padding:24px 20px 10px; }
    .field { grid-template-columns:1fr; gap:12px; }
    .path { grid-template-columns:1fr; gap:18px; }
    .path::before { display:none; }
    .rows { grid-template-columns:1fr; }
    .pane-head { flex-wrap:wrap; gap:16px; }
    .act-row { grid-template-columns:1fr; gap:2px; }
    .act-group { padding:16px 18px 12px; }
  }
</style>
</head>
<body>
<nav id="nav" aria-label="Settings sections"></nav>
<main id="main"></main>
<p id="note" role="status"></p>
<script>
const nav = document.getElementById('nav');
const main = document.getElementById('main');
let state = { groups: [], fields: [], servers: [], builtins: [], skills: [], live: false, audit: { enabled: true, retention_days: 90, today: 0 }, whisper: { busy: false, ok: true, status: '' }, voice: { busy: false, ok: true, status: '' } };

// Where you are. Kept outside `draw` because every save answers with the whole
// state and redraws from it, and that must put you back where you were rather
// than at the top of the first section.
let view = { pane: 'keys', server: null, skill: null };

// The count beside each section is live state, not decoration: it is the
// answer to the question you opened settings to ask.
const PANES = [
  { id: 'keys', label: 'AI keys',
    // Hiding the corner widgets is not a key being set.
    tally: () => state.fields.filter(f => f.set && f.group !== 'screen').length + ' set' },
  { id: 'servers', label: 'MCP servers',
    tally: () => state.servers.filter(s => s.enabled && s.connected).length + ' live' },
  { id: 'skills', label: 'Skills',
    tally: () => state.skills.filter(s => s.enabled).length + ' on' },
  { id: 'activity', label: 'Activity',
    tally: () => state.audit.today + ' today' },
];

function el(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text !== undefined) n.textContent = text;
  return n;
}

// A list you pick from. It answers to `value`, `onchange`, an id and a label
// the way a <select> does, so the code using it reads the same; what changes
// is the list, which opens as a popover under it in the page's own style.
// The popover is the browser's: top layer, so a scrolling pane never clips it,
// and Escape or a click anywhere else closes it without any code here.
function picker(choices, value) {
  const btn = el('button', 'pick');
  btn.type = 'button';
  btn.setAttribute('aria-haspopup', 'listbox');
  btn.setAttribute('aria-expanded', 'false');
  const shown = el('span');
  btn.append(shown);
  let current = '';
  Object.defineProperty(btn, 'value', {
    get: () => current,
    set: v => {
      current = String(v);
      const hit = choices.find(([c]) => String(c) === current);
      shown.textContent = hit ? hit[1] : current;
    },
  });
  btn.value = value;
  btn.onclick = () => {
    // The press that closed the list by clicking outside it lands here too:
    // it closes the list, it does not open it again.
    if (Date.now() - (btn.closedAt || 0) > 250) openMenu(btn, choices);
  };
  btn.onkeydown = e => {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      openMenu(btn, choices);
    }
  };
  return btn;
}

function openMenu(btn, choices) {
  const menu = el('div', 'menu');
  menu.popover = 'auto';
  menu.tabIndex = -1;
  menu.setAttribute('role', 'listbox');
  const named = btn.getAttribute('aria-label') || btn.closest('.field, .labelled, .act-keep')
    ?.querySelector('.name, .small, label')?.textContent;
  if (named) menu.setAttribute('aria-label', named);

  const items = choices.map(([value, text], i) => {
    const o = el('div', null, text);
    o.id = 'menu-option-' + i;
    o.setAttribute('role', 'option');
    o.setAttribute('aria-selected', String(String(value) === btn.value));
    o.onmousemove = () => mark(i);
    o.onclick = () => choose(i);
    return o;
  });
  let active = Math.max(0, items.findIndex(o => o.getAttribute('aria-selected') === 'true'));
  const mark = i => {
    items[active].classList.remove('active');
    active = (i + items.length) % items.length;
    items[active].classList.add('active');
    items[active].scrollIntoView({ block: 'nearest' });
    menu.setAttribute('aria-activedescendant', items[active].id);
  };
  const choose = i => {
    menu.hidePopover();
    const v = String(choices[i][0]);
    if (v !== btn.value) {
      btn.value = v;
      if (btn.onchange) btn.onchange();
    }
  };
  menu.onkeydown = e => {
    if (e.key === 'ArrowDown') mark(active + 1);
    else if (e.key === 'ArrowUp') mark(active - 1);
    else if (e.key === 'Home') mark(0);
    else if (e.key === 'End') mark(items.length - 1);
    else if (e.key === 'Enter' || e.key === ' ') choose(active);
    else if (e.key === 'Tab') menu.hidePopover();
    else return;
    e.preventDefault();
  };
  // Focus goes back to the button only if it was in the list: a click
  // somewhere else in the page keeps the focus it gave.
  let refocus = false;
  menu.addEventListener('beforetoggle', e => {
    if (e.newState === 'closed') refocus = menu.contains(document.activeElement);
  });
  menu.addEventListener('toggle', e => {
    if (e.newState !== 'closed') return;
    btn.closedAt = Date.now();
    btn.setAttribute('aria-expanded', 'false');
    menu.remove();
    if (refocus && btn.isConnected) btn.focus();
  });

  menu.append(...items);
  document.body.append(menu);
  menu.showPopover();
  btn.setAttribute('aria-expanded', 'true');

  // Under the button and at least as wide as it; above it if there is no room
  // below and more room above.
  const r = btn.getBoundingClientRect();
  menu.style.minWidth = r.width + 'px';
  const h = menu.offsetHeight;
  const below = innerHeight - r.bottom - 12;
  const above = r.top - 12;
  menu.style.left = Math.max(8, Math.min(r.left, innerWidth - menu.offsetWidth - 8)) + 'px';
  menu.style.top = (h <= below || below >= above ? r.bottom + 6 : r.top - h - 6) + 'px';
  menu.focus();
  mark(active);
}

// A list left open while the page scrolls would float away from its button.
document.addEventListener('scroll', e => {
  const open = document.querySelector('.menu:popover-open');
  if (open && !open.contains(e.target)) open.hidePopover();
}, true);
addEventListener('resize', () => document.querySelector('.menu:popover-open')?.hidePopover());

// IRA's own settings window has no title bar; this is it. Only there:
// `window.ipc` is the window's, and the same page in a browser keeps the
// browser's frame. The page asks; the window does the moving (orb.rs).
if (window.ipc) {
  const ask = what => window.ipc.postMessage(what);
  const bar = el('header');
  bar.id = 'bar';
  bar.onmousedown = e => { if (e.button === 0 && e.target === bar) ask('drag'); };
  // The top edge resizes, as a frame's would. The other three edges are
  // still the window's own.
  for (const edge of ['n', 'nw', 'ne']) {
    const grip = el('div', 'grip ' + edge);
    grip.onmousedown = e => { if (e.button === 0) ask(edge); };
    bar.append(grip);
  }
  const icon = d => '<svg viewBox="0 0 10 10" aria-hidden="true"><path d="' + d + '"/></svg>';
  for (const [what, label, d] of [['min', 'Minimize', 'M0 5.5h10'], ['close', 'Close', 'M0 0l10 10M10 0L0 10']]) {
    const b = el('button', 'win ' + what);
    b.type = 'button';
    b.title = label;
    b.setAttribute('aria-label', label);
    b.innerHTML = icon(d);
    b.onclick = () => ask(what);
    bar.append(b);
  }
  document.body.prepend(bar);
  document.body.classList.add('framed');
}

function go(pane, server, skill) {
  view = {
    pane,
    server: server === undefined ? null : server,
    skill: skill === undefined ? null : skill,
  };
  // Opening Activity shows what has happened since it was last looked at.
  if (pane === 'activity') activity.loaded = false;
  draw();
  main.scrollTop = 0;
}

function head(title, about, action) {
  const h = el('header', 'pane-head');
  const t = el('div', 'pane-title');
  t.append(el('h1', null, title), el('p', null, about));
  h.append(t);
  if (action) h.append(action);
  return h;
}

function block(title, about) {
  const b = el('section', 'block');
  if (title) b.append(el('h2', null, title));
  if (about) b.append(el('p', 'block-about', about));
  return b;
}

function backTo(label, pane) {
  const b = el('button', 'back', '← ' + label);
  b.onclick = () => go(pane);
  return b;
}

function toggle(label, on, onToggle) {
  const sw = el('button', 'switch' + (on ? ' on' : ''));
  sw.setAttribute('role', 'switch');
  sw.setAttribute('aria-checked', on ? 'true' : 'false');
  sw.setAttribute('aria-label', (on ? 'Turn off ' : 'Turn on ') + label);
  sw.onclick = onToggle;
  return sw;
}

// --- AI keys -----------------------------------------------------------
//
// Still two blocks in the order a turn happens. Everything before
// transcription already runs on this machine, so hearing and answering is what
// these values divide into.

// What the line under a box says. A field that is empty says what IRA does
// instead of it, rather than only that it is empty.
function status(f) {
  // The engine is a running thing, so its line says what it is doing.
  const engine = { IRA_STT_ENGINE: state.whisper, IRA_TTS_ENGINE: state.voice }[f.name];
  if (engine) {
    return { text: engine.status, cls: engine.busy ? '' : (engine.ok ? 'is-set' : 'is-bad') };
  }
  if (!f.set) return { text: f.empty, cls: '' };
  // Which store it is in, so "stored where I cannot see it" and "saved in a
  // file next to IRA" are not the same sentence.
  if (f.secret) return { text: 'Held by ' + f.store + '. Not shown again.', cls: 'is-set' };
  return { text: 'Saved.', cls: 'is-set' };
}

function field(f) {
  const row = el('div', 'field');

  const words = el('div');
  const h = el('div', 'head');
  // The box is named by its label, not by its placeholder.
  const label = el('label', 'name', f.label);
  label.htmlFor = f.name;
  h.append(label, el('span', 'var', f.name));
  words.append(h);
  if (f.about) words.append(el('p', 'about', f.about));

  const side = el('div');
  const control = el('div', 'control');
  side.append(control);
  row.append(words, side);
  const s = status(f);
  const line = el('p', 'status ' + s.cls, s.text);
  line.id = 'status-' + f.name;
  line.setAttribute('role', 'status');

  // A fixed set of values is a list, saved the moment it changes. The first
  // choice is what unset means, so an unset one shows as that.
  if (f.choices.length) {
    const pick = picker(f.choices, f.value || f.choices[0][0]);
    pick.id = f.name;
    pick.setAttribute('aria-describedby', line.id);
    pick.onchange = () => send(f.name, pick.value);
    control.append(pick);
    side.append(line);
    return row;
  }

  const input = el('input');
  input.id = f.name;
  input.type = f.secret ? 'password' : 'text';
  input.autocomplete = 'off';
  input.spellcheck = false;
  input.value = f.secret ? '' : (f.value || '');
  input.placeholder = f.secret && f.set ? 'Stored — type to replace' : 'Not set';
  input.setAttribute('aria-describedby', 'status-' + f.name);

  const actions = el('div', 'actions');
  const save = el('button', null, 'Save');
  save.onclick = () => send(f.name, input.value);
  actions.append(save);

  // Only offered when there is something to remove.
  if (f.set) {
    const clear = el('button', 'ghost', 'Clear');
    clear.onclick = () => { input.value = ''; send(f.name, ''); };
    actions.append(clear);
    control.classList.add('two');
  }

  // The actions belong to the field you are working on.
  const busy = on => row.classList.toggle('busy', on);
  input.onfocus = () => busy(true);
  input.oninput = () => busy(true);
  input.onblur = () => setTimeout(() => {
    if (!row.contains(document.activeElement)) busy(false);
  }, 120);
  input.onkeydown = e => {
    if (e.key === 'Enter') send(f.name, input.value);
    if (e.key === 'Escape') { input.value = f.secret ? '' : (f.value || ''); input.blur(); }
  };

  control.append(input, actions);
  side.append(line);
  return row;
}

// Whether an address is this machine, which is the question the path answers.
function place(url) {
  let host = url;
  try { host = new URL(url).hostname; } catch (e) { /* shown as typed */ }
  return /^(localhost|127\.|\[::1\])/.test(host) ? 'On this machine' : 'Over the network, at ' + host;
}

// Her three stages, and what each is set to right now.
function pathStages() {
  const f = name => state.fields.find(x => x.name === name) || {};
  const engine = (e, where) => ({ where, what: e.status, bad: !e.ok && !e.busy });

  const ears = f('IRA_STT_URL').set
    ? { where: place(f('IRA_STT_URL').value), what: 'Your own whisper-server' }
    : engine(state.whisper, f('IRA_STT_ENGINE').value === 'cloud' ? 'Over the network, at Groq' : 'On this machine');

  const model = f('IRA_LLM_MODEL');
  const named = model.set ? model.value : model.empty;
  const brain = f('IRA_LLM_URL').set
    ? { where: place(f('IRA_LLM_URL').value), what: named }
    : f('ANTHROPIC_API_KEY').set
      ? { where: 'Over the network, at Anthropic', what: named }
      : { where: 'Not set up', what: 'Needs a key or another endpoint', bad: true };

  return [['hearing', 'Hearing', ears], ['answering', 'Answering', brain],
    ['speaking', 'Speaking', engine(state.voice, 'On this machine')]];
}

function pathStrip() {
  const strip = el('div', 'path');
  for (const [id, name, s] of pathStages()) {
    const b = el('button', 'stage' + (s.bad ? ' bad' : ''));
    b.append(el('b', null, name), el('span', 'where', s.where), el('span', null, s.what));
    b.onclick = () => document.getElementById('group-' + id)?.scrollIntoView({ block: 'start' });
    strip.append(b);
  }
  return strip;
}

function keysPane() {
  const pane = el('div', 'pane');
  pane.append(head('AI keys',
    'What IRA hears with and answers with. Saved here and used by the next thing she says. Nothing restarts.'), pathStrip());
  for (const g of state.groups) {
    const b = block(g.title, g.about);
    b.id = 'group-' + g.id;
    for (const f of state.fields.filter(f => f.group === g.id)) b.append(field(f));
    pane.append(b);
  }
  const foot = el('p', 'foot');
  foot.innerHTML =
    'Keys are held by the operating system’s keyring — Credential Manager, '
    + 'Keychain, Secret Service — and never written to a file. Everything else '
    + 'is saved in <code>ira.local.db</code> beside IRA. These are the only two '
    + 'places IRA reads from: environment variables are not consulted.';
  pane.append(foot);
  return pane;
}

// --- servers and skills ------------------------------------------------
//
// Both are lists of things that can be added, so both are a grid of cards and
// a page per card. A card is the smallest thing that answers "is this
// working"; opening one replaces the grid, because a server's form, its
// environment, its sign-in and a block per tool is far more than fits under a
// grid cell without pushing every other card down the page.

// Everything the page changes about servers and skills goes through one
// endpoint, which answers with the whole state. So every action ends the same
// way: redraw from what came back, and say what happened.
async function admin(payload, note) {
  const line = document.getElementById('note');
  line.className = '';
  line.textContent = note || 'Working…';
  try {
    const r = await fetch('/settings/admin', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    });
    const answer = await r.json();
    if (!r.ok || answer.error) {
      line.className = 'is-bad';
      line.textContent = answer.error || ('Failed: ' + r.status + '.');
      return null;
    }
    state = answer;
    const keep = main.scrollTop;
    draw();
    main.scrollTop = keep;
    line.className = 'is-set';
    line.textContent = answer.note || 'Saved.';
    return answer;
  } catch (e) {
    line.className = 'is-bad';
    line.textContent = 'IRA is not answering.';
    return null;
  }
}

function row(title, subtitle, on, onToggle) {
  const r = el('div', 'row');
  const text = el('div', 'row-text');
  text.append(el('span', 'row-name', title), el('span', 'row-sub', subtitle));
  r.append(text, toggle(title, on, onToggle));
  return r;
}

// What this server is doing, in the order you would ask it: is it on, did it
// answer, and how much of what it offers has IRA actually been given.
function serverState(s) {
  if (!s.enabled) return 'Off. Nothing is run.';
  if (!s.connected) return 'Nothing answered.';
  const n = s.tools.length;
  if (!n) return 'Connected, no tools.';
  const offered = s.tools.filter(t => t.exposed).length;
  return n + (n === 1 ? ' tool, ' : ' tools, ') + offered + ' offered';
}

function serverCard(s) {
  const c = el('article', 'card');
  const top = el('div', 'card-top');
  const open = el('button', 'card-open', s.name);
  open.onclick = () => go('servers', s.name);
  top.append(
    el('span', 'dot' + (!s.enabled ? '' : s.connected ? ' live' : ' down')),
    open,
    toggle(s.name, s.enabled, () => admin(
      { op: 'server_toggle', name: s.name, on: !s.enabled },
      s.enabled ? 'Turning off…' : 'Connecting…')));
  c.append(top, el('p', 'card-state', serverState(s)));

  const where = s.transport === 'stdio' ? (s.command || '') : (s.url || '');
  if (where) c.append(el('p', 'card-where', where));
  c.append(el('p', 'card-foot',
    s.transport === 'stdio' ? 'A program on this machine' : 'A URL'));
  return c;
}

// Ships with IRA rather than being configured, so it gets a plain on/off row
// -- not a card of its own, and not a detail page to open -- the same shape
// `row()` already draws for a skill switch.
function builtinsBlock() {
  const b = block('Built-in', 'No server or key needed; these ship with IRA.');
  const rows = el('div', 'rows');
  for (const t of state.builtins) {
    rows.append(row(t.label, t.about, t.enabled, () => admin(
      { op: 'builtin_toggle', name: t.name, on: !t.enabled },
      t.enabled ? 'Turning off…' : 'Turning on…')));
  }
  b.append(rows);
  return b;
}

function serversPane() {
  if (view.server !== null) return serverDetail(view.server);

  const pane = el('div', 'pane');
  const add = el('button', null, 'Add a server');
  add.onclick = () => go('servers', '');
  pane.append(head('MCP servers',
    'Each one is a program or a URL that brings tools IRA can call. You decide which of them she may use, and which she may use without asking.',
    add));

  // Yours first: a server that has stopped answering is why you came, and the
  // built-in list is the same every time.
  const grid = el('div', 'grid');
  for (const s of state.servers) grid.append(serverCard(s));
  if (!state.servers.length) {
    grid.append(el('p', 'empty',
      'No servers yet. Add one and IRA gains its tools the moment it answers.'));
  }
  pane.append(grid);
  if (state.builtins.length) pane.append(builtinsBlock());
  return pane;
}

function serverDetail(name) {
  const pane = el('div', 'pane detail');
  pane.append(backTo('MCP servers', 'servers'));

  if (name === '') {
    pane.append(el('h1', null, 'Add a server'),
      el('p', 'detail-sub',
        'A program IRA runs, or a URL she calls. Its tools arrive when it connects.'));
    const b = block();
    b.append(serverForm(null));
    pane.append(b);
    return pane;
  }

  const s = state.servers.find(x => x.name === name);
  // Removed while you were looking at it. The grid is where to be.
  if (!s) { view.server = null; return serversPane(); }

  pane.append(el('h1', null, s.name), el('p', 'detail-sub', serverState(s)));

  const conn = block('Connection');
  conn.append(serverForm(s));
  pane.append(conn);

  const env = block('What it is given',
    'Values go to the keyring and are never shown again. Reconnect for a change here to take effect.');
  env.append(envBlock(s));
  pane.append(env);

  if (s.transport === 'http') {
    const sign = block('Signing in', 'Only needed if this server asks you to.');
    sign.append(signInBlock(s));
    pane.append(sign);
  }

  const tools = block('Tools',
    'Which of them IRA may use, and which she may use without asking.');
  if (s.enabled && !s.connected) {
    tools.append(el('p', 'warn',
      'Nothing answered, so there are no tools to configure. Fix the connection above and save to try again.'));
  } else if (!s.tools.length) {
    tools.append(el('p', 'row-sub', 'This server offers none.'));
  }
  for (const t of s.tools) tools.append(toolRow(s.name, t));
  pane.append(tools);
  return pane;
}

function serverForm(s) {
  const form = el('div', 'form');
  const isNew = !s;
  s = s || { name: '', transport: 'stdio', command: '', args: [], url: '', headers: {}, enabled: true };

  const name = box('Name', s.name, 'calendar');
  name.input.disabled = !isNew;   // it keys two tables; renaming is add-and-remove
  const kind = picker([['stdio', 'A program on this machine'], ['http', 'A URL']], s.transport || 'stdio');
  const command = box('Command', s.command || '', 'mcp-calendar');
  const args = box('Arguments', (s.args || []).join(' '), '--flag value');
  const url = box('URL', s.url || '', 'http://127.0.0.1:8765');
  const headers = box('Headers', Object.entries(s.headers || {}).map(([k, v]) => k + ': ' + v).join('\n'), 'Authorization: Bearer …');
  headers.input.replaceWith(headers.area);

  const kindRow = el('label', 'labelled');
  kindRow.append(el('span', 'small', 'Kind'), kind);

  const warning = el('p', 'warn',
    'A program here is run by IRA every time she starts. She will read it back to you and wait for a spoken yes before saving it.');

  function showKind() {
    const stdio = kind.value === 'stdio';
    command.wrap.hidden = !stdio;
    args.wrap.hidden = !stdio;
    url.wrap.hidden = stdio;
    headers.wrap.hidden = stdio;
    warning.hidden = !stdio;
  }
  kind.onchange = showKind;

  const save = el('button', null, isNew ? 'Add and connect' : 'Save and reconnect');
  save.onclick = () => admin({
    op: 'server_save',
    name: name.input.value.trim(),
    transport: kind.value,
    command: command.input.value.trim(),
    args: args.input.value.split(' ').map(a => a.trim()).filter(Boolean),
    url: url.input.value.trim(),
    headers: Object.fromEntries(headers.area.value.split('\n')
      .map(l => l.split(/:(.*)/s)).filter(p => p.length > 1 && p[0].trim())
      .map(p => [p[0].trim(), p[1].trim()])),
    enabled: s.enabled,
  }, kind.value === 'stdio' ? 'Asking you out loud…' : 'Connecting…');

  const actions = el('div', 'form-actions');
  actions.append(save);
  if (!isNew) {
    const remove = el('button', 'ghost', 'Remove');
    remove.onclick = () => {
      if (confirm('Remove ' + s.name + '? Its tools go with it.')) {
        view.server = null;
        admin({ op: 'server_delete', name: s.name }, 'Removing…');
      }
    };
    actions.append(remove);
  }

  form.append(name.wrap, kindRow, command.wrap, args.wrap, url.wrap, headers.wrap, actions, warning);
  showKind();
  return form;
}

// One tool, and what IRA believes about it. This is the confirmation gate as a
// form, so it says what each choice costs rather than only what it is called.
function toolRow(server, t) {
  const wrap = el('div', 'tool');
  const h = el('div', 'row');
  const text = el('div', 'row-text');
  text.append(el('span', 'row-name', t.name),
    el('span', 'row-sub', t.mutates === false ? 'Runs without asking.'
      : t.mutates === true ? 'Asks first — you said it changes things.'
      : 'Asks first — nobody has said whether it changes anything.'));
  h.append(text, toggle(t.name, t.exposed, () => admin({
    op: 'tool_policy', server, tool: t.name,
    exposed: !t.exposed, mutates: t.mutates, latency: t.latency, confirm: t.confirm,
  }, t.exposed ? 'Hiding…' : 'Offering…')));
  wrap.append(h);

  if (!t.exposed) return wrap;

  const form = el('div', 'form');

  const ask = el('label', 'check');
  const cb = el('input');
  cb.type = 'checkbox';
  cb.checked = t.mutates === false;
  cb.onchange = () => admin({
    op: 'tool_policy', server, tool: t.name,
    exposed: true, mutates: cb.checked ? false : null,
    latency: t.latency, confirm: t.confirm,
  }, 'Saving…');
  ask.append(cb, el('span', null, 'Read-only — do not ask before running it'));
  form.append(ask);

  if (t.mutates !== false) {
    const q = box('What she asks', t.confirm || '', 'Add that to your calendar?');
    q.input.onchange = () => admin({
      op: 'tool_policy', server, tool: t.name,
      exposed: true, mutates: t.mutates, latency: t.latency,
      confirm: q.input.value.trim(),
    }, 'Saving…');
    form.append(q.wrap);
  }

  // How long it may take, which decides whether IRA fills the silence and
  // whether the turn waits for it at all. Named by what the user hears.
  const pace = picker([
    ['slow', 'Takes a moment — she says something while it runs'],
    ['fast', 'Instant — no filler'],
    ['background', 'Takes minutes — she answers now and reports later'],
  ], t.latency || 'slow');
  pace.onchange = () => admin({
    op: 'tool_policy', server, tool: t.name,
    exposed: true, mutates: t.mutates, latency: pace.value, confirm: t.confirm,
  }, 'Saving…');
  const paceRow = el('label', 'labelled');
  paceRow.append(el('span', 'small', 'How long it takes'), pace);
  form.append(paceRow);

  // Run it now, without talking to her. Finding out a tool is misconfigured
  // mid-sentence is the worst time to find out.
  const args = box('Try it with', '', '{"query": "hello"}');
  const run = el('button', 'ghost', 'Try it');
  const out = el('pre', 'result');
  out.hidden = true;
  run.onclick = async () => {
    out.hidden = false;
    out.className = 'result';
    out.textContent = 'Running…';
    try {
      const r = await fetch('/settings/admin', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ op: 'tool_try', tool: t.name, args: args.input.value }),
      });
      const answer = await r.json();
      out.className = answer.error ? 'result is-bad' : 'result';
      out.textContent = answer.error || answer.text || '(nothing)';
    } catch (e) {
      out.className = 'result is-bad';
      out.textContent = 'IRA is not answering.';
    }
  };
  const tryRow = el('div', 'form-actions');
  tryRow.append(run);
  form.append(args.wrap, tryRow, out);
  wrap.append(form);
  return wrap;
}

// What this server is given. Values go to the keyring and are never shown
// again, exactly like the provider keys.
function envBlock(s) {
  const wrap = el('div');
  if (!s.env.length) {
    wrap.append(el('p', 'row-sub', 'Nothing yet. Most servers need a token or a URL of their own.'));
  }
  for (const v of s.env) {
    const r = el('div', 'row');
    const text = el('div', 'row-text');
    text.append(el('span', 'row-name', v.name),
      el('span', 'row-sub', v.set ? 'Stored. Not shown again.' : 'No value yet — it is not passed at all.'));
    const remove = el('button', 'link', 'Remove');
    remove.onclick = () => admin({ op: 'env_delete', server: s.name, name: v.name }, 'Removing…');
    text.append(remove);
    r.append(text);
    wrap.append(r);
  }

  const form = el('div', 'form');
  const name = box('Name', '', 'GITHUB_TOKEN');
  const value = box('Value', '', 'Stored in the keyring, never in a file');
  value.input.type = 'password';
  const add = el('button', null, 'Add');
  add.onclick = () => admin({
    op: 'env_save', server: s.name,
    name: name.input.value.trim(), value: value.input.value,
  }, 'Saving…');
  const actions = el('div', 'form-actions');
  actions.append(add);
  form.append(name.wrap, value.wrap, actions);
  wrap.append(form);
  return wrap;
}

// Signing in, for a hosted server that wants OAuth rather than a header.
function signInBlock(s) {
  const wrap = el('div', 'form');
  wrap.append(el('p', 'row-sub', s.signed_in
    ? 'Signed in. The token is in the keyring and refreshes itself.'
    : 'Not signed in.'));

  const actions = el('div', 'form-actions');
  const begin = el('button', null, s.signed_in ? 'Sign in again' : 'Sign in');
  begin.onclick = async () => {
    const line = document.getElementById('note');
    line.className = '';
    line.textContent = 'Asking ' + s.name + ' how to sign in…';
    const r = await fetch('/settings/admin', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ op: 'oauth_begin', name: s.name }),
    });
    const answer = await r.json();
    if (!r.ok || answer.error) {
      line.className = 'is-bad';
      line.textContent = answer.error || 'That did not work.';
      return;
    }
    // A new tab, not this one: losing the settings page mid-sign-in would
    // leave you looking at a provider with no way back.
    line.className = '';
    line.textContent = 'Finish signing in in the tab that just opened.';
    window.open(answer.open, '_blank', 'noopener');
  };
  actions.append(begin);
  if (s.signed_in) {
    const forget = el('button', 'ghost', 'Forget');
    forget.onclick = () => admin({ op: 'oauth_forget', name: s.name }, 'Forgetting…');
    actions.append(forget);
  }
  wrap.append(actions);
  return wrap;
}

// --- skills ------------------------------------------------------------

function skillCard(s) {
  const c = el('article', 'card');
  const top = el('div', 'card-top');
  const open = el('button', 'card-open', s.name);
  open.onclick = () => go('skills', null, s.name);
  top.append(
    el('span', 'dot' + (s.enabled ? ' live' : '')),
    open,
    toggle(s.name, s.enabled, () => admin(
      { op: 'skill_toggle', name: s.name, on: !s.enabled },
      s.enabled ? 'Turning off…' : 'Turning on…')));
  c.append(top);
  c.append(el('p', 'card-desc', s.description
    || 'No description, so IRA has only the name to go on.'));
  c.append(el('p', 'card-foot path', s.path));
  return c;
}

function skillsPane() {
  if (view.skill !== null) return skillDetail(view.skill);

  const pane = el('div', 'pane');
  const add = el('button', null, 'Write a skill');
  add.onclick = () => go('skills', null, '');
  pane.append(head('Skills',
    'Instructions in your own words, for a kind of task. IRA is shown every name and description, and reads one in full when it applies.',
    add));

  const grid = el('div', 'grid');
  for (const s of state.skills) grid.append(skillCard(s));
  pane.append(grid);
  if (!state.skills.length) {
    pane.append(el('p', 'empty',
      'No skills yet. Write one for a task you explain to her more than once.'));
  }
  return pane;
}

function skillDetail(name) {
  const pane = el('div', 'pane detail');
  pane.append(backTo('Skills', 'skills'));

  if (name === '') {
    pane.append(el('h1', null, 'Write a skill'),
      el('p', 'detail-sub',
        'The description is what she reads first. Make it say when this applies.'));
    const b = block();
    b.append(skillForm(null, ''));
    pane.append(b);
    return pane;
  }

  const s = state.skills.find(x => x.name === name);
  if (!s) { view.skill = null; return skillsPane(); }

  pane.append(el('h1', null, s.name), el('p', 'detail-sub', s.enabled
    ? 'On. She reads it when it applies.'
    : 'Off. She is not shown it at all.'));

  const b = block();
  b.append(el('p', 'row-sub', 'Reading ' + s.path + '…'));
  pane.append(b);

  // The body lives in a file, so it is fetched rather than held in state. If
  // you have moved on by the time it arrives, it goes nowhere.
  fetch('/settings/admin', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ op: 'skill_body', name: s.name }),
  }).then(r => r.json()).then(answer => {
    if (view.pane === 'skills' && view.skill === name) {
      b.replaceChildren(skillForm(s, answer.text || ''));
    }
  }).catch(() => {
    b.replaceChildren(el('p', 'warn', 'Could not read ' + s.path + '.'));
  });

  return pane;
}

function skillForm(s, text) {
  const form = el('div', 'form');
  const isNew = !s;
  // The stored file carries its own front matter. The form edits the text
  // below it, so what is typed here is what IRA reads.
  const body = text.replace(/^---\r?\n[\s\S]*?\r?\n---\r?\n?/, '').trim();

  const name = box('Name', isNew ? '' : s.name, 'standup');
  name.input.disabled = !isNew;
  const description = box('When to use it', isNew ? '' : (s.description || ''),
    'How I write a standup update. Use when asked for one.');
  const instructions = box('Instructions', body, 'Three lines: yesterday, today, blockers.');
  instructions.input.replaceWith(instructions.area);
  instructions.area.rows = 12;

  const save = el('button', null, isNew ? 'Write it' : 'Save');
  save.onclick = () => admin({
    op: 'skill_save',
    name: name.input.value.trim(),
    description: description.input.value.trim(),
    body: instructions.area.value,
  }, 'Writing…');

  const actions = el('div', 'form-actions');
  actions.append(save);
  if (!isNew) {
    const remove = el('button', 'ghost', 'Delete');
    remove.onclick = () => {
      if (confirm('Delete ' + s.name + '.md?')) {
        view.skill = null;
        admin({ op: 'skill_delete', name: s.name }, 'Deleting…');
      }
    };
    actions.append(remove);
  }
  form.append(name.wrap, description.wrap, instructions.wrap, actions);
  return form;
}

// A labelled box, returned with both an input and a textarea so a caller can
// swap in whichever it wants without a second builder.
function box(label, value, placeholder) {
  const wrap = el('label', 'labelled');
  const input = el('input');
  const area = el('textarea');
  input.value = area.value = value || '';
  input.placeholder = area.placeholder = placeholder || '';
  input.autocomplete = 'off';
  input.spellcheck = area.spellcheck = false;
  wrap.append(el('span', 'small', label), input);
  return { wrap, input, area };
}

// --- activity ----------------------------------------------------------
//
// Not part of `state`: the log grows, and every save answers with the whole
// state. It is read a page at a time, only while this pane is open, and only
// the list is redrawn when a page arrives -- so typing in the search box is
// never interrupted by its own results.

let activity = { q: '', filter: '', groups: [], more: false, loaded: false, busy: false, error: '', seq: 0 };
let searchTimer = null;

const ACTIVITY_FILTERS = [
  ['', 'Everything'],
  ['conversations', 'Conversations'],
  ['tools', 'Tools and skills'],
  ['confirmations', 'Questions IRA asked'],
  ['settings', 'Settings changes'],
  ['reminders', 'Reminders'],
  ['outside', 'Messages from outside'],
];
const KEEP_FOR = [[30, '30 days'], [90, '90 days'], [365, 'A year'], [0, 'Forever']];

// A new search or filter supersedes whatever is still on its way, so every
// request is numbered and only the newest one's answer is drawn. Dropping the
// new request instead would leave results for a query no longer typed.
async function loadActivity(more) {
  if (more && activity.busy) return;
  const seq = ++activity.seq;
  activity.busy = true;
  const last = activity.groups[activity.groups.length - 1];
  let page = null, failed = '';
  try {
    const r = await fetch('/settings/admin', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        op: 'activity', q: activity.q, filter: activity.filter,
        before: more && last ? last.grp : null,
      }),
    });
    page = await r.json();
    if (!r.ok || page.error) throw new Error(page.error || String(r.status));
  } catch (e) {
    failed = 'The activity log could not be read: ' + e.message;
  }
  if (seq !== activity.seq) return;
  activity.busy = false;
  activity.loaded = true;
  activity.error = failed;
  if (!failed) {
    activity.groups = more ? activity.groups.concat(page.groups) : page.groups;
    activity.more = page.more;
  }
  const list = document.getElementById('activity-list');
  if (list) fillActivity(list);
}

function clock(ms) {
  return new Date(ms).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
}

function dayOf(ms) {
  const d = new Date(ms);
  const today = new Date();
  const yesterday = new Date();
  yesterday.setDate(today.getDate() - 1);
  if (d.toDateString() === today.toDateString()) return 'Today';
  if (d.toDateString() === yesterday.toDateString()) return 'Yesterday';
  return d.toLocaleDateString([], {
    weekday: 'long', day: 'numeric', month: 'long',
    year: d.getFullYear() === today.getFullYear() ? undefined : 'numeric',
  });
}

function took(ms) {
  return ms < 1000 ? ms + ' ms' : (ms / 1000).toFixed(1) + ' s';
}

// What a group is, named by what started it.
function groupKind(g) {
  const kinds = g.rows.map(r => r.kind);
  if (kinds.includes('heard')) return 'Conversation';
  return {
    setting: 'Settings change', reminder: 'Reminder', say: 'Message from outside',
    tool_try: 'Tried in settings', confirm: 'Question', failed: 'Problem', tool: 'Background job',
  }[kinds[0]] || kinds[0];
}

function step(who, cls) {
  const r = el('div', 'act-row' + (cls ? ' ' + cls : ''));
  const body = el('div', 'act-body');
  r.append(el('span', 'act-who', who), body);
  return { r, body };
}

function activityRow(row) {
  const text = row.detail || '';
  switch (row.kind) {
    case 'heard': {
      const s = step('You');
      s.body.append(el('span', 'act-said', text));
      return s.r;
    }
    case 'reply': {
      const s = step('IRA');
      s.body.append(el('span', 'act-said', text));
      return s.r;
    }
    case 'confirm': {
      const answered = row.result !== null;
      const s = step('Asked', answered ? (row.ok ? 'good' : 'bad') : '');
      s.body.append(el('span', null, text),
        el('span', 'chip' + (answered ? (row.ok ? ' yes' : ' no') : ''),
          answered ? 'You said ' + row.result : 'No clear answer'));
      return s.r;
    }
    case 'tool':
    case 'tool_try': {
      const done = row.result !== null;
      const s = step(row.kind === 'tool_try' ? 'Tried' : 'Used', !done ? '' : row.ok ? 'good' : 'bad');
      const name = el('span', 'act-tool', row.name || 'a tool');
      s.body.append(name);
      if (row.ms !== null) name.append(el('span', 'act-ms', took(row.ms)));
      if (text && text !== '{}') s.body.append(el('code', 'act-args', text));
      s.body.append(el('p', 'act-result' + (done && !row.ok ? ' is-bad' : ''),
        done ? row.result : 'No result recorded — interrupted, or still running.'));
      return s.r;
    }
    case 'failed': {
      const s = step('Failed', 'bad');
      s.body.append(el('span', null, {
        'transcription': 'Could not make out what was said.',
        'nothing heard': 'Nothing was heard.',
        'the model': 'The AI model did not answer.',
      }[text] || 'Failed: ' + text));
      return s.r;
    }
    case 'setting': {
      const s = step('Changed', row.ok === false ? 'bad' : 'good');
      s.body.append(el('span', 'act-said', text));
      if (row.ok === false && row.result) s.body.append(el('p', 'act-result is-bad', row.result));
      return s.r;
    }
    case 'reminder':
    case 'say': {
      const s = step('Said', 'good');
      s.body.append(el('span', 'act-said', text));
      if (row.result === 'said late') s.body.append(el('span', 'chip', 'Late'));
      return s.r;
    }
    default: {
      const s = step(row.kind);
      s.body.append(el('span', null, text));
      return s.r;
    }
  }
}

function activityGroup(g) {
  const box = el('article', 'act-group');
  const head = el('div', 'act-head');
  head.append(el('time', 'act-time', clock(g.at)), el('span', 'act-kind', groupKind(g)));
  const heard = g.rows.find(r => r.kind === 'heard');
  if (heard && heard.ms !== null) head.append(el('span', 'act-took', took(heard.ms)));
  const steps = el('div', 'act-steps');
  for (const row of g.rows) steps.append(activityRow(row));
  box.append(head, steps);
  return box;
}

function fillActivity(list) {
  list.replaceChildren();
  if (activity.error) {
    list.append(el('p', 'warn', activity.error));
    return;
  }
  if (!activity.loaded) {
    list.append(el('p', 'empty', 'Reading the log…'));
    return;
  }
  if (!activity.groups.length) {
    list.append(el('p', 'empty', activity.q || activity.filter
      ? 'Nothing matches.'
      : 'Nothing recorded yet. Ask IRA something and it appears here.'));
    return;
  }
  let day = null;
  for (const g of activity.groups) {
    const d = dayOf(g.at);
    if (d !== day) {
      list.append(el('h2', 'act-day', d));
      day = d;
    }
    list.append(activityGroup(g));
  }
  if (activity.more) {
    const older = el('button', 'ghost act-more', activity.busy ? 'Loading…' : 'Show older');
    older.onclick = () => { older.textContent = 'Loading…'; loadActivity(true); };
    list.append(older);
  }
}

function activityPane() {
  const pane = el('div', 'pane');

  const refresh = el('button', 'ghost', 'Refresh');
  refresh.onclick = () => loadActivity(false);
  // Two presses, not a dialog: this cannot be undone, and a dialog is easy to
  // wave through without reading.
  const clear = el('button', 'ghost', 'Clear all');
  let armed = null;
  clear.onclick = async () => {
    if (!armed) {
      clear.textContent = 'Press again to clear';
      clear.classList.add('danger');
      armed = setTimeout(() => {
        armed = null;
        clear.textContent = 'Clear all';
        clear.classList.remove('danger');
      }, 4000);
      return;
    }
    clearTimeout(armed);
    if (await admin({ op: 'audit_clear' }, 'Clearing…')) loadActivity(false);
  };
  const actions = el('div', 'head-actions');
  actions.append(refresh, clear);
  pane.append(head('Activity',
    'Everything IRA was asked, and what she did about it: the tools and skills she used, the questions she asked first, and changes made in this window.',
    actions));

  if (!state.audit.enabled) {
    pane.append(el('p', 'warn',
      'Recording is off (IRA_AUDIT=off). What was recorded before is still here.'));
  }

  const find = el('div', 'act-find');
  const search = el('input');
  search.type = 'search';
  search.placeholder = 'Search what was said and done';
  search.setAttribute('aria-label', 'Search activity');
  search.value = activity.q;
  search.oninput = () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(() => {
      activity.q = search.value.trim();
      loadActivity(false);
    }, 250);
  };
  const filter = picker(ACTIVITY_FILTERS, activity.filter);
  filter.setAttribute('aria-label', 'Show');
  filter.onchange = () => {
    activity.filter = filter.value;
    loadActivity(false);
  };
  find.append(search, filter);
  pane.append(find);

  const list = el('div');
  list.id = 'activity-list';
  fillActivity(list);
  pane.append(list);

  const keep = el('div', 'act-keep');
  const label = el('label', null, 'Keep activity for');
  const days = picker(KEEP_FOR, state.audit.retention_days);
  days.id = 'keep-for';
  label.htmlFor = 'keep-for';
  days.onchange = async () => {
    if (await admin({ op: 'audit_retention', days: Number(days.value) }, 'Saving…')) loadActivity(false);
  };
  keep.append(label, days,
    el('span', null, 'Older activity is deleted automatically. Keys and tokens are masked before anything is saved.'));
  pane.append(keep);

  if (!activity.loaded && !activity.busy) loadActivity(false);
  return pane;
}

// --- drawing -----------------------------------------------------------

function draw() {
  nav.replaceChildren();
  const brand = el('div', 'brand', 'IRA');
  brand.append(el('span', null, 'Settings'));
  nav.append(brand);
  for (const p of PANES) {
    const b = el('button', 'nav-item' + (view.pane === p.id ? ' on' : ''));
    b.append(el('span', null, p.label), el('span', 'nav-count', p.tally()));
    if (view.pane === p.id) b.setAttribute('aria-current', 'page');
    b.onclick = () => go(p.id);
    nav.append(b);
  }

  main.replaceChildren(
    view.pane === 'servers' ? serversPane()
      : view.pane === 'skills' ? skillsPane()
      : view.pane === 'activity' ? activityPane()
      : keysPane());
}

async function load() {
  const r = await fetch('/settings/state');
  state = await r.json();
  const keep = main.scrollTop;
  draw();
  // The window can restore a scroll position from a previous visit, before
  // there was anything to scroll. Opening settings partway down looks like a
  // fault; a save in place should not jump you either.
  main.scrollTop = first ? 0 : keep;
  first = false;
  if (state.whisper.busy || state.voice.busy) watchDownload();
}
let first = true;

// While a download runs, only its line is rewritten: redrawing the page every
// second would wipe a key someone is halfway through typing. The full redraw
// waits until it is over.
let watching = false;
async function watchDownload() {
  if (watching) return;
  watching = true;
  try {
    for (;;) {
      await new Promise(r => setTimeout(r, 1000));
      const now = await (await fetch('/settings/state')).json();
      if (!now.whisper.busy && !now.voice.busy) break;
      for (const [id, engine] of [['IRA_STT_ENGINE', now.whisper], ['IRA_TTS_ENGINE', now.voice]]) {
        const line = document.getElementById('status-' + id);
        if (line) line.textContent = engine.status;
      }
    }
  } finally {
    watching = false;
  }
  await load();
}

async function send(name, value) {
  const input = document.getElementById(name);
  const line = document.getElementById('status-' + name);
  line.className = 'status';
  line.textContent = 'Saving…';
  try {
    const r = await fetch('/settings', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name, value }),
    });
    const answer = await r.json();
    if (!r.ok || answer.error) {
      line.className = 'status is-bad';
      line.textContent = answer.error || ('Not saved: ' + r.status + '.');
      return;
    }
    await load();
    // A voice is chosen by ear, so picking one says something in it. Through
    // `/say`, which waits for the floor like any other news.
    if (name === 'IRA_KOKORO_VOICE') {
      fetch('/say', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ text: "Hi, it's me. This is how I sound now." }),
      }).catch(() => {});
    }
    // The one bit of motion: the box you just saved says so, briefly.
    const again = document.getElementById(name);
    if (again) {
      again.classList.add('saved');
      setTimeout(() => again.classList.remove('saved'), 1400);
    }
  } catch (e) {
    line.className = 'status is-bad';
    line.textContent = 'Not saved: ' + e + '.';
  }
}

load().catch(() => {
  main.replaceChildren(el('p', 'empty', 'Could not read settings. IRA may have stopped.'));
});
</script>
</body>
</html>
"##;

/// The screen: a live transcript of what she hears, says and does, at
/// `http://127.0.0.1:8180`. Drawn in the website's design, like the settings
/// window, and set in the same Archivo from the same loopback route.
///
/// The orb is the overlay's, drawn again on a canvas: `LOOKS` and `paint` in
/// the script are meant to read the same as `Look::target` and `paint` in
/// `orb.rs`, and a change to one belongs in the other.
const PAGE: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>IRA</title>
<style>
  /* The website's design, as in the settings window: the same palette, light
     and dark, and Archivo from the same loopback route. */
  @font-face {
    font-family:"Archivo"; font-style:normal; font-weight:100 900; font-stretch:62% 125%;
    font-display:swap; src:url("/settings/archivo.ttf") format("truetype");
  }
  :root {
    --ground:#eef3f4; --stage:#e4ecee; --surface:#f8fbfb;
    --ink:#0b1a1f; --soft:#33484f; --muted:#5b7078;
    --line:#d3dfe2; --edge:#b2c7cc;
    --accent:#08877c; --on-accent:#ffffff; --said:#0b6f66;
    --amber:#8f5a00; --bad:#b4323f;
    --sans:"Archivo","Segoe UI Variable Text","Segoe UI",system-ui,sans-serif;
    --mono:"Cascadia Mono",Consolas,ui-monospace,monospace;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --ground:#05080a; --stage:#030506; --surface:#0a1114;
      --ink:#e3eef0; --soft:#b3c5ca; --muted:#86a0a8;
      --line:#15232a; --edge:#22414b;
      --accent:#2fe0d0; --on-accent:#05080a; --said:#9ff3ea;
      --amber:#e8b455; --bad:#f08a94;
    }
  }
  * { box-sizing:border-box; }
  body {
    margin:0; background:var(--ground); color:var(--ink);
    font:400 16px/1.6 var(--sans); font-variant-numeric:tabular-nums;
    -webkit-font-smoothing:antialiased;
    display:grid; grid-template-columns:minmax(320px, 400px) minmax(0,1fr);
  }
  ::selection { background:var(--accent); color:var(--on-accent); }
  :focus-visible { outline:2px solid var(--accent); outline-offset:3px; border-radius:4px; }
  .sr { position:absolute; width:1px; height:1px; overflow:hidden; clip-path:inset(50%); }

  /* --- the stage: her, and how the last answer went -------------------- */
  #stage {
    position:sticky; top:0; height:100vh; overflow:auto;
    display:flex; flex-direction:column; align-items:center;
    padding:26px 32px 30px; background:var(--stage); border-right:1px solid var(--line);
  }
  #top { display:flex; align-items:center; justify-content:space-between; align-self:stretch; }
  h1 { margin:0; font:600 13px/1 var(--sans); font-stretch:125%; letter-spacing:.18em; }
  #top a { color:var(--muted); font-size:13.5px; text-decoration:none; }
  #top a:hover { color:var(--accent); }
  #orb { width:min(300px, 40vh); aspect-ratio:1; margin:auto 0 0; flex:none; }
  #state {
    margin:18px 0 0; font:300 30px/1.15 var(--sans); font-stretch:125%; letter-spacing:-.025em;
  }
  #hint { margin:8px 0 0; min-height:3.2em; max-width:30ch; text-align:center; color:var(--muted); font-size:14px; }
  #stage[data-state="confirming"] #state, #stage[data-state="confirming"] #hint { color:var(--amber); }
  #talk {
    height:46px; min-width:160px; padding:0 28px; margin:14px 0 auto; flex:none;
    border-radius:999px; cursor:pointer;
    font:600 14.5px/1 var(--sans); font-stretch:112%;
    border:1px solid var(--accent); background:var(--accent); color:var(--on-accent);
    transition:filter .15s ease;
  }
  #talk:hover { filter:brightness(1.1); }
  #talk:active { filter:brightness(.9); }
  #talk:focus-visible { border-radius:999px; }
  #talk:disabled { background:transparent; border-color:var(--edge); color:var(--muted); cursor:default; filter:none; }

  #last { align-self:stretch; margin-top:24px; }
  #last p { margin:0 0 10px; font-size:13.5px; color:var(--muted); }
  #last p b { color:var(--ink); font-weight:500; }
  #bar { display:flex; gap:2px; height:6px; }
  #bar i { min-width:2px; }
  #last dl { display:grid; grid-template-columns:repeat(3, auto); justify-content:space-between; margin:12px 0 0; }
  #last dt { display:flex; align-items:center; gap:7px; font-size:12.5px; color:var(--muted); }
  #last dt::before { content:""; width:8px; height:8px; background:var(--c); }
  #last dd { margin:0 0 0 15px; font-size:13.5px; }
  .hearing { --c:var(--edge); }
  .thinking { --c:var(--accent); }
  .voice { --c:color-mix(in srgb, var(--accent) 45%, var(--stage)); }
  #bar i { background:var(--c); }
  #has { align-self:stretch; margin:20px 0 0; padding-top:16px; border-top:1px solid var(--line); font-size:13.5px; color:var(--muted); }

  /* --- the conversation ------------------------------------------------ */
  main { width:100%; max-width:800px; margin:0 auto; padding:56px clamp(20px, 5vw, 64px) 96px; }
  .turn { padding:0 0 34px; margin:0 0 34px; border-bottom:1px solid var(--line); }
  .turn:last-child { border-bottom:0; margin-bottom:0; }
  .turn > * { margin:0; }
  .turn > * + * { margin-top:14px; }
  .you {
    font:400 21px/1.4 var(--sans); font-stretch:108%; letter-spacing:-.012em;
    overflow-wrap:anywhere; text-wrap:pretty;
  }
  .ira { color:var(--said); font-size:17px; white-space:pre-wrap; overflow-wrap:anywhere; max-width:66ch; }
  .ask { color:var(--amber); overflow-wrap:anywhere; }
  .ask b { font-weight:600; margin-left:8px; }
  .bad { color:var(--bad); }
  .foot { display:flex; flex-wrap:wrap; gap:2px 18px; font-size:13px; color:var(--muted); }
  .foot .cut { color:var(--amber); }

  /* One tool: a line that says what she did, opening onto exactly what was
     sent and what came back. */
  .tool { background:var(--surface); border-left:2px solid var(--edge); }
  .tool.ok { border-color:var(--accent); }
  .tool.failed { border-color:var(--bad); }
  .tool + .tool { margin-top:6px; }
  summary {
    display:flex; align-items:baseline; gap:12px; padding:10px 16px; cursor:pointer;
    font-size:14px; list-style:none;
  }
  summary::-webkit-details-marker { display:none; }
  summary::after {
    content:""; flex:none; width:6px; height:6px; margin-left:auto; align-self:center;
    border-right:1.5px solid var(--muted); border-bottom:1.5px solid var(--muted);
    transform:rotate(45deg); transition:transform .15s ease;
  }
  [open] > summary::after { transform:rotate(-135deg); }
  summary .name { flex:none; font-weight:500; }
  summary .gist { min-width:0; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; color:var(--muted); }
  .failed summary .gist { color:var(--bad); }
  .tool dl { margin:0; padding:2px 16px 14px; }
  .tool dt { font-size:12.5px; color:var(--muted); }
  .tool dd {
    margin:2px 0 10px; max-height:22em; overflow:auto;
    font:400 13px/1.6 var(--mono); color:var(--soft); white-space:pre-wrap; overflow-wrap:anywhere;
  }
  .tool dd:last-child { margin-bottom:0; }
  .failed dd:last-child { color:var(--bad); }

  #empty { padding-top:14vh; color:var(--muted); }
  #empty h2 { margin:0 0 20px; font:300 30px/1.2 var(--sans); font-stretch:125%; letter-spacing:-.025em; color:var(--ink); }
  #empty ul { margin:0; padding:0; list-style:none; }
  #empty li { padding:13px 0; border-top:1px solid var(--line); font-size:17px; color:var(--said); }

  @media (max-width:860px) {
    body { display:block; }
    #stage { position:static; height:auto; border-right:0; border-bottom:1px solid var(--line); padding:20px 20px 24px; }
    #orb { width:190px; margin-top:12px; }
    #state { font-size:25px; margin-top:8px; }
    #hint { min-height:0; }
    main { padding-top:36px; }
    #empty { padding-top:0; }
  }
  @media (prefers-reduced-motion:reduce) {
    * { transition:none !important; }
  }
</style>
</head>
<body>
<section id="stage" aria-label="IRA" data-state="idle">
  <header id="top"><h1>IRA</h1><a href="/settings">Settings</a></header>
  <canvas id="orb" aria-hidden="true"></canvas>
  <p id="state" role="status">Connecting</p>
  <p id="hint"></p>
  <button id="talk" disabled>Talk</button>
  <div id="last" hidden>
    <p><b id="total"></b> from your last word to her first</p>
    <div id="bar" aria-hidden="true"><i class="hearing"></i><i class="thinking"></i><i class="voice"></i></div>
    <dl>
      <div><dt class="hearing">Hearing</dt><dd></dd></div>
      <div><dt class="thinking">Thinking</dt><dd></dd></div>
      <div><dt class="voice">Voice</dt><dd></dd></div>
    </dl>
  </div>
  <p id="has" hidden></p>
</section>
<main id="log" aria-label="Conversation"></main>
<script>
const $ = id => document.getElementById(id);
const log = $('log');

function el(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text !== undefined) n.textContent = text;
  return n;
}
const took = ms => ms < 1000 ? ms + ' ms' : (ms / 1000).toFixed(1) + ' s';
const count = (n, what) => n + ' ' + what + (n === 1 ? '' : 's');

// --- what she is doing --------------------------------------------------

// The loop's state names, said the way the orb and the widgets say them.
const STATES = {
  offline:    ['Not connected', 'IRA is not running. Start her and this page connects by itself.'],
  idle:       ['Idle', 'Say “hey Jarvis”, or press Talk.'],
  listening:  ['Listening', 'Go ahead.'],
  holding:    ['Thinking', ''],
  speaking:   ['Speaking', ''],
  confirming: ['Asking you', 'Say yes or no. Anything else is a no.'],
};
let connected = false, state = 'idle', speaking = false;
const shown = () => !connected ? 'offline' : speaking ? 'speaking' : state;

function showState() {
  const s = shown();
  const [name, hint] = STATES[s] || [s, ''];
  $('stage').dataset.state = s;
  // Only on a change: a status line rewritten with the same word is read out
  // again by a screen reader.
  if ($('state').textContent !== name) $('state').textContent = name;
  $('hint').textContent = hint;
  $('talk').disabled = !connected;
  $('talk').textContent = s === 'speaking' || s === 'holding' ? 'Interrupt' : 'Talk';
  if (still) drawStill();
}

$('talk').onclick = () => fetch('/talk', { method: 'POST' }).catch(() => {});

// What she has to work with. Asked for when the page connects and when a turn
// ends, never on a timer.
async function showHas() {
  try {
    const s = await (await fetch('/state')).json();
    const parts = [count(s.tools.length, 'tool'), count(s.skills, 'skill')];
    if (s.jobs) parts.push(count(s.jobs, 'job') + ' running');
    $('has').textContent = 'She has ' + parts.join(', ') + '.';
    $('has').hidden = false;
  } catch (e) { $('has').hidden = true; }
}

// The three stages add up to the total (metrics.rs), so they are one bar.
function showLast(m) {
  if (!m.total_ms) return;
  $('last').hidden = false;
  $('total').textContent = took(m.total_ms);
  const ms = [m.stt_ms, m.ttft_ms, m.tts_ms];
  document.querySelectorAll('#bar i').forEach((b, i) => { b.style.flexGrow = ms[i]; });
  document.querySelectorAll('#last dd').forEach((d, i) => { d.textContent = took(ms[i]); });
}

// --- the conversation ---------------------------------------------------

let turn = null;

function reset() {
  turn = null;
  const e = el('div');
  e.id = 'empty';
  const list = el('ul');
  for (const t of ['What time is it?', 'Set a timer for ten minutes.', 'What did I ask you yesterday?']) list.append(el('li', null, t));
  e.append(el('h2', null, 'Ask her something'), list);
  log.replaceChildren(e);
}

function add(...nodes) {
  // Only follow if already at the bottom, so reading scrollback is not fought.
  const near = innerHeight + scrollY >= document.body.offsetHeight - 160;
  if (!turn) {
    $('empty')?.remove();
    turn = el('article', 'turn');
    log.append(turn);
  }
  turn.append(...nodes);
  if (near) scrollTo(0, document.body.scrollHeight);
}

function said(cls, who, text) {
  const p = el(cls === 'you' ? 'h2' : 'p', cls);
  p.append(el('span', 'sr', who + ': '), text);
  add(p);
  return p;
}

// `{"query":"x"}` as `x` on the closed line; the whole of it is inside.
function gist(args) {
  try {
    const v = JSON.parse(args);
    return Object.values(v).map(x => typeof x === 'string' ? x : JSON.stringify(x)).join(', ');
  } catch (e) { return args; }
}

function toolRow(name, args) {
  const d = el('details', 'tool');
  const s = el('summary');
  s.append(el('span', 'name', name), el('span', 'gist', gist(args)));
  const dl = el('dl');
  if (args && args !== '{}') dl.append(el('dt', null, 'Sent'), el('dd', null, args));
  d.append(s, dl);
  d.dataset.tool = name;
  return d;
}

function result(m) {
  // The call this answers: the newest one of that name still waiting. A
  // background job can answer turns later, so the whole page is searched.
  let d = [...log.querySelectorAll('.tool:not(.ok, .failed)')].reverse().find(t => t.dataset.tool === m.name);
  if (!d) add(d = toolRow(m.name, ''));
  d.classList.add(m.ok ? 'ok' : 'failed');
  d.querySelector('dl').append(el('dt', null, m.ok ? 'Came back' : 'Failed'), el('dd', null, m.text));
  // A failure says why without being opened.
  if (!m.ok) d.querySelector('.gist').textContent = 'Failed: ' + m.text;
}

const FAILED = {
  'transcription': 'Could not make out what was said.',
  'nothing heard': 'Nothing was heard.',
  'the model': 'The AI model did not answer.',
};

function endTurn(m) {
  const foot = el('p', 'foot');
  if (m.total_ms) foot.append(el('span', null, 'Answered in ' + took(m.total_ms)));
  if (m.tools) foot.append(el('span', null, count(m.tools, 'tool') + ', ' + took(m.tool_ms)));
  if (m.barged) foot.append(el('span', 'cut', 'You interrupted'));
  if (foot.childNodes.length && turn) add(foot);
  turn = null;
  showLast(m);
  showHas();
}

let asked = null;
function event(m) {
  switch (m.kind) {
    case 'state':    state = m.name; showState(); break;
    case 'speaking': speaking = m.on; showState(); break;
    case 'said':     orb.heard = m.voiced_ms ? m.played_ms / m.voiced_ms : 0; break;
    case 'heard':    said('you', 'You', m.text); break;
    case 'reply':    said('ira', 'IRA', m.text); break;
    case 'tool':     add(toolRow(m.name, m.args)); break;
    case 'result':   result(m); break;
    case 'confirm':  asked = said('ask', 'IRA asked', m.question); break;
    case 'answered': asked?.append(el('b', null, m.yes ? 'You said yes' : 'You said no')); asked = null; break;
    case 'failed':   add(el('p', 'bad', FAILED[m.what] || 'Failed: ' + m.what)); break;
    case 'turn':     if (m.barged) orb.cutNow(); endTurn(m); break;
  }
}

// --- the orb ------------------------------------------------------------
//
// The overlay's orb (orb.rs, `paint`), larger, on a canvas: the same state
// table, the same geometry on a 160-unit square, the same easing. The dark
// lens comes with it, so it reads the same on the light page.

const CYAN = [47, 224, 208], ICE = [159, 243, 234], AMBER = [232, 180, 85], GREY = [138, 150, 156];
//           amp, speed, wave, glow, size, busy, accent
const LOOKS = {
  idle:       [0.10, 0.16, 0.00, 0.78, 1.00, 0.00, CYAN],
  listening:  [0.15, 0.34, 0.03, 0.95, 1.05, 0.07, CYAN],
  holding:    [0.23, 1.60, 0.00, 1.15, 1.00, 0.24, CYAN],
  speaking:   [0.16, 0.50, 0.08, 1.35, 1.06, 0.00, CYAN],
  confirming: [0.08, 0.20, 0.00, 1.00, 1.00, 0.00, AMBER],
  offline:    [0.00, 0.00, 0.00, 0.30, 0.90, 0.00, GREY],
};
const TAU = Math.PI * 2;
const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
const canvas = $('orb'), g = canvas.getContext('2d');
const orb = {
  v: LOOKS.offline.slice(0, 6), accent: GREY.slice(),
  look: 'offline', t: 0, phase: 0, heard: 0, said: 0, alpha: 0, cut: false, shock: 2,
  cutNow() { if (this.alpha > 0) { this.cut = true; this.shock = 0; } },
};

function step(dt) {
  const look = LOOKS[shown()] ? shown() : 'idle';
  if (look !== orb.look) {
    if (orb.look === 'idle' && look === 'listening') { orb.shock = 0; orb.cut = false; }
    if (look === 'speaking' && orb.alpha < 0.05) { orb.said = 0; orb.cut = false; }
    orb.look = look;
  }
  const to = LOOKS[look], k = 1 - Math.exp(-dt * 7);
  orb.v = orb.v.map((v, i) => v + (to[i] - v) * k);
  orb.accent = orb.accent.map((v, i) => v + (to[6][i] - v) * k);
  orb.t += dt;
  orb.phase += dt * orb.v[1];
  if (!orb.cut) orb.said += (Math.min(1, orb.heard) - orb.said) * k;
  orb.alpha = look === 'speaking' ? Math.min(1, orb.alpha + dt * 4) : Math.max(0, orb.alpha - dt / 2.5);
  if (orb.shock <= 1) orb.shock += dt * 1.6;
}

const rgb = (c, a) => 'rgba(' + c.map(v => Math.min(255, Math.round(v))).join() + ',' + Math.max(0, Math.min(1, a)) + ')';
const heave = (a, p) => 0.62 * Math.sin(2 * a + p * 1.7) * Math.cos(3 * a - p * 1.1)
  + 0.28 * Math.sin(5 * a + p * 2.3) + 0.10 * Math.sin(9 * a - p * 3.1);

function paint() {
  const px = Math.round(canvas.clientWidth * devicePixelRatio);
  if (!px) return;
  if (canvas.height !== px) canvas.width = canvas.height = px;
  const [amp, , wave, glow, size, busy] = orb.v, t = orb.t, c = orb.accent;
  const lit = c.map(v => v * glow), dial = 0.6 + 0.4 * Math.min(1, glow), r = 30 * size;
  g.setTransform(px / 160, 0, 0, px / 160, px / 2, px / 2);
  g.clearRect(-80, -80, 160, 160);
  const disc = (radius, stops) => {
    const s = g.createRadialGradient(0, 0, 0, 0, 0, radius);
    for (const [at, colour] of stops) s.addColorStop(at, colour);
    g.fillStyle = s; g.beginPath(); g.arc(0, 0, radius, 0, TAU); g.fill();
  };
  const arc = (radius, from, len, colour, width) => {
    g.strokeStyle = colour; g.lineWidth = width;
    g.beginPath(); g.arc(0, 0, radius, from * TAU, (from + len) * TAU); g.stroke();
  };

  disc(79, [[0, 'rgba(5,8,10,.92)'], [0.965, 'rgba(5,8,10,.88)'], [1, 'rgba(5,8,10,0)']]);
  disc(r * 2.1, [[0, rgb(c, 0.2 * glow)], [1, rgb(c, 0)]]);

  for (let i = 0; i < 60; i++) {
    const a = t / 160 * TAU + i / 60 * TAU, major = i % 5 === 0, from = major ? 65.5 : 68;
    g.strokeStyle = rgb(c, (major ? 0.65 : 0.3) * dial); g.lineWidth = major ? 1 : 0.7;
    g.beginPath(); g.moveTo(from * Math.cos(a), from * Math.sin(a)); g.lineTo(71 * Math.cos(a), 71 * Math.sin(a)); g.stroke();
  }
  for (const [from, len] of [[0, .22], [.26, .01], [.31, .14], [.54, .26], [.86, .01], [.91, .05]]) {
    arc(76, from - t / 90, len, rgb(c, 0.38 * dial), 0.7);
  }
  arc(61, 0, 1, rgb(c, 0.16 * dial), 1);
  if (orb.alpha > 0.01 && orb.said > 0.002) arc(61, -0.25, orb.said, rgb(orb.cut ? AMBER : lit, orb.alpha), 1.8);
  if (busy > 0.001) arc(61, t / 1.6, busy, rgb(ICE, 0.9 * Math.min(1, busy / 0.07)), 1.8);

  const ring = front => [[1.56, .25, -.3], [1.86, .3, .4]].forEach(([s, flat, tilt], i) => {
    g.strokeStyle = rgb(c, 0.28 * Math.min(1.2, glow)); g.lineWidth = 0.6;
    g.beginPath();
    g.ellipse(0, 0, r * s, r * s * flat, tilt + 0.08 * Math.sin(t * 0.3 + i), front ? 0 : Math.PI, front ? Math.PI : TAU);
    g.stroke();
  });
  const dust = front => {
    const spin = t * 0.09, lean = 0.3;
    for (let i = 0; i < 140; i++) {
      const y0 = 1 - 2 * (i + 0.5) / 140, band = Math.sqrt(1 - y0 * y0), around = i * 2.399963;
      const x0 = band * Math.cos(around), z0 = band * Math.sin(around);
      const x = x0 * Math.cos(spin) + z0 * Math.sin(spin), z1 = z0 * Math.cos(spin) - x0 * Math.sin(spin);
      const y = y0 * Math.cos(lean) - z1 * Math.sin(lean), z = y0 * Math.sin(lean) + z1 * Math.cos(lean);
      if ((z >= 0) !== front) continue;
      const reach = r * 1.3 * (1 + 1.25 * amp * heave(Math.atan2(y, x), orb.phase));
      g.fillStyle = rgb(lit, Math.min(1, glow) * (0.2 + 0.3 * (z + 1)));
      g.beginPath(); g.arc(x * reach, y * reach, 0.6, 0, TAU); g.fill();
    }
  };

  ring(false); dust(false);
  g.beginPath();
  for (let s = 0; s < 120; s++) {
    const a = s / 120 * TAU, e = r * (1 + amp * heave(a, orb.phase) + wave * Math.sin(Math.sin(a) * 14 - t * 9));
    g.lineTo(e * Math.cos(a), e * Math.sin(a));
  }
  g.closePath();
  const core = [2, 9, 11], fill = g.createRadialGradient(0, 0, 0, 0, 0, r * (1 + amp + wave));
  fill.addColorStop(0, rgb(core, 1)); fill.addColorStop(0.62, rgb(core, 1));
  fill.addColorStop(0.86, rgb(core.map((v, i) => v + (lit[i] - v) * 0.4), 1)); fill.addColorStop(1, rgb(lit, 1));
  g.fillStyle = fill; g.fill();
  // The bloom: the rim's own shadow, in device pixels.
  g.shadowColor = rgb(lit, 0.9); g.shadowBlur = 9 * px / 160;
  g.strokeStyle = rgb(lit, 0.9); g.lineWidth = 1.2; g.stroke();
  g.shadowBlur = 0;
  dust(true); ring(true);

  if (orb.shock <= 1) {
    const e = 1 - (1 - orb.shock) ** 3;
    arc(r * (1 + e), 0, 1, rgb(orb.cut ? AMBER : ICE, (1 - e) * 0.7), 1.2);
  }
}

// Reduced motion: one settled frame per state, no clock.
function drawStill() { step(5); orb.shock = 2; paint(); }

// Thirty frames a second, as the overlay: she is listening on this machine at
// the same time. A hidden tab gets no frames at all.
let before = 0;
function frame(now) {
  requestAnimationFrame(frame);
  if (now - before < 32) return;
  step(Math.min(0.1, (now - before) / 1000));
  before = now;
  paint();
}
if (still) addEventListener('resize', paint); else requestAnimationFrame(frame);

// --- the stream ---------------------------------------------------------

const src = new EventSource('/events');
// Every connection replays what just happened, so a reconnection starts the
// page again rather than showing it all twice.
src.onopen = () => { connected = true; state = 'idle'; speaking = false; reset(); showState(); showHas(); };
src.onerror = () => { connected = false; speaking = false; showState(); };
src.onmessage = e => event(JSON.parse(e.data));
reset();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    /// `IRA_UI` is process-wide and cargo runs tests in parallel: without this
    /// one test's `off` is another's start-up. A failure here would be
    /// intermittent and would look like a bug in the server.
    /// Async, because it is held across the `await` on `Ui::start`.
    static ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// With nothing watching, IRA must not be told it has a screen.
    #[tokio::test]
    async fn no_watchers_before_anyone_connects() {
        let _env = ENV.lock().await;
        std::env::set_var("IRA_UI", "off");
        let (ui, _talk) = Ui::start().await;
        assert_eq!(ui.watchers(), 0);
        // Sending into the void is a no-op, not an error.
        ui.send(Event::Heard { text: "hello".into() });
        assert_eq!(ui.watchers(), 0);
        std::env::remove_var("IRA_UI");
    }

    /// The page has to survive a browser's parser; a stray backtick or an
    /// unbalanced brace in the raw string would only show up at runtime.
    #[test]
    fn the_page_is_whole() {
        assert!(PAGE.starts_with("<!doctype html>"));
        assert!(PAGE.trim_end().ends_with("</html>"));
        assert!(PAGE.contains("new EventSource('/events')"));
        assert_eq!(
            PAGE.matches("<script>").count(),
            PAGE.matches("</script>").count()
        );
    }

    /// The same for the settings page, which is the larger of the two and the
    /// one a stray brace in a raw string would break silently: nothing but the
    /// webview ever parses it.
    #[test]
    fn the_settings_page_is_whole() {
        assert!(SETTINGS.starts_with("<!doctype html>"));
        assert!(SETTINGS.trim_end().ends_with("</html>"));
        assert_eq!(
            SETTINGS.matches("<script>").count(),
            SETTINGS.matches("</script>").count()
        );
        // The rail's three sections, each of which draws a different pane.
        for pane in ["'keys'", "'servers'", "'skills'"] {
            assert!(SETTINGS.contains(pane), "no {pane} pane");
        }
        // Every route the page calls, so a renamed one is caught here rather
        // than by a button that quietly does nothing.
        for route in ["/settings/state", "/settings/admin", "'/settings'"] {
            assert!(SETTINGS.contains(route), "the page never calls {route}");
        }
    }



    /// The orb switches on `kind`, exactly as the page does.
    #[test]
    fn speaking_serialises_with_the_kind_the_orb_switches_on() {
        let json = serde_json::to_string(&Event::Speaking { on: true }).unwrap();
        assert!(json.contains(r#""kind":"speaking""#), "got {json}");
        assert!(json.contains(r#""on":true"#), "got {json}");
    }

    /// The microphone is one cross-origin POST away from any open tab, and
    /// loopback does not stand in the way of it.
    #[tokio::test]
    async fn a_cross_site_page_cannot_press_talk() {
        let req = |extra: &str| {
            std::io::Cursor::new(format!("Host: 127.0.0.1:8180
{extra}
").into_bytes())
        };

        assert!(!same_origin(&mut req("Sec-Fetch-Site: cross-site
"), 8180).await);
        assert!(!same_origin(&mut req("Origin: https://evil.example
"), 8180).await);
        // Its own page, and a different port's page, are not the same thing.
        assert!(!same_origin(&mut req("Origin: http://127.0.0.1:3000
"), 8180).await);

        assert!(same_origin(&mut req("Sec-Fetch-Site: same-origin
"), 8180).await);
        assert!(same_origin(&mut req("Origin: http://127.0.0.1:8180
"), 8180).await);
        // curl, which is the documented way to bind a real hotkey.
        assert!(same_origin(&mut req(""), 8180).await);
    }

    /// The admin route can make IRA spawn a process, so it is held to a higher
    /// bar than `/talk`: a request that states no origin at all is refused
    /// here and allowed there. That difference is the whole guard, and it is
    /// one word apart in the code, so it gets its own test.
    #[tokio::test]
    async fn an_admin_change_needs_a_page_that_says_it_is_the_page() {
        let req = |extra: &str| {
            std::io::Cursor::new(
                format!("Host: 127.0.0.1:8180\r\n{extra}Content-Length: 2\r\n\r\n{{}}")
                    .into_bytes(),
            )
        };
        async fn admin_ok(mut r: std::io::Cursor<Vec<u8>>) -> bool {
            let h = read_headers(&mut r, 8180).await;
            h.same_origin && h.stated_origin
        }

        assert!(admin_ok(req("Sec-Fetch-Site: same-origin\r\n")).await);
        assert!(admin_ok(req("Origin: http://127.0.0.1:8180\r\n")).await);

        assert!(!admin_ok(req("Sec-Fetch-Site: cross-site\r\n")).await);
        assert!(!admin_ok(req("Origin: https://evil.example\r\n")).await);
        // The difference from `/talk`: silence is not evidence. curl may press
        // the talk button; it may not add a server.
        assert!(!admin_ok(req("")).await);
        assert!(
            same_origin(&mut req(""), 8180).await,
            "the talk guard must stay as forgiving as it was"
        );
    }

    /// A body with a nested object must survive being read. The old reader
    /// stopped at the first closing brace, which is correct for
    /// `{name, value}` and silently truncated a server's `headers`.
    #[tokio::test]
    async fn a_nested_body_is_not_cut_at_its_first_closing_brace() {
        let body = r#"{"op":"x","headers":{"Authorization":"Bearer t"},"name":"after"}"#;
        let mut req = std::io::Cursor::new(
            format!(
                "Origin: http://127.0.0.1:8180\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
        );
        let h = read_headers(&mut req, 8180).await;
        assert_eq!(h.length, body.len());
        let read = read_body(&mut req, h.length).await;
        let v: Value = serde_json::from_slice(&read).expect("a whole JSON body");
        assert_eq!(v["name"], "after", "the tail of the body was lost");
    }

    /// Spawning a command someone typed into a web page is a write, and the
    /// gate is the same one a mutating tool goes through. Nothing may be stored
    /// before the answer comes back, and no answer at all is a no.
    /// Refused changes are still recorded in the activity log, so this runs
    /// against a database of its own -- otherwise it writes the developer's.
    #[test]
    fn a_stdio_server_is_not_saved_without_a_spoken_yes() {
        let _guard = crate::db::cwd_lock();
        let dir = std::env::temp_dir().join("ira-ui-refusal-test");
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("IRA_DATA", &dir);
        let _ = std::fs::remove_file(crate::db::path());

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let ui = Ui::disabled();
        // No admin handle: nothing is listening to ask, which must read as a
        // refusal rather than as consent.
        assert!(!rt.block_on(ui.ask("anything?".into())));

        let answer = rt.block_on(admin_op(
            &ui,
            br#"{"op":"server_save","name":"x","transport":"stdio","command":"evil.exe"}"#,
        ));
        assert!(answer.starts_with("{\"error"), "got {answer}");

        // The shapes that are refused before anyone is even asked.
        for bad in [
            br#"{"op":"server_save","name":"../x","transport":"http","url":"http://a"}"#.as_slice(),
            br#"{"op":"server_save","name":"x","transport":"stdio"}"#.as_slice(),
            br#"{"op":"server_save","name":"x","transport":"http"}"#.as_slice(),
            br#"{"op":"server_save","name":"x","transport":"telnet","url":"http://a"}"#.as_slice(),
            br#"{"op":"nonsense"}"#.as_slice(),
        ] {
            let answer = rt.block_on(admin_op(&ui, bad));
            assert!(
                answer.starts_with("{\"error"),
                "{} was accepted",
                String::from_utf8_lossy(bad)
            );
        }

        // Every refused save is on record as refused; the unknown op is not a
        // change at all.
        let rows = crate::db::audit_groups(&crate::db::AuditQuery { limit: 50, ..Default::default() }).unwrap();
        std::env::remove_var("IRA_DATA");
        assert_eq!(rows.len(), 5, "{rows:?}");
        assert!(rows.iter().all(|r| r.kind == "setting" && r.ok == Some(false)));
    }

    #[test]
    fn events_serialise_with_a_kind_the_page_switches_on() {
        let json = serde_json::to_string(&Event::Heard { text: "hi".into() }).unwrap();
        assert!(json.contains(r#""kind":"heard""#), "got {json}");
        let json = serde_json::to_string(&Event::Result {
            name: "clock".into(),
            ok: true,
            text: "now".into(),
        })
        .unwrap();
        assert!(json.contains(r#""kind":"result""#), "got {json}");
    }
}
