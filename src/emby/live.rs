//! Emby's websocket: what the server pushes while the app is open (the
//! admin's dashboard message, the companion plugins' events). The connection
//! is kept up, and reopened, until its [`LiveHandle`] is dropped.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tracing::{debug, info};

use super::{EmbyClient, is_unauthorized};
use crate::runtime;

/// Emby's own path, and the one a proxy that only forwards `/emby` allows.
const PATHS: [&str; 2] = ["/embywebsocket", "/emby/embywebsocket"];
/// Opening the socket, or one request or send on the way, takes no longer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const PING_EVERY: Duration = Duration::from_secs(30);
/// A connection this long without any frame (pongs included) is dead.
const SILENCE_LIMIT: Duration = Duration::from_secs(75);
/// How often the connection's timers and the clocks are looked at.
const TICK: Duration = Duration::from_secs(5);
/// Wall and monotonic clock this far apart mean the machine slept.
const CLOCK_JUMP: Duration = Duration::from_secs(10);
/// After a sleep or a network change, a frame has to arrive within this.
const PROBE_LIMIT: Duration = Duration::from_secs(10);
/// A connection that lived this long starts the backoff over.
const STABLE_AFTER: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Largest message or frame accepted from the server.
const MAX_MESSAGE: usize = 4 << 20;

type Socket = WebSocketStream<reqwest::Upgraded>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveEvent {
    Connected,
    Disconnected,
    Display(DisplayMessage),
    Plugin(PluginEvent),
}

/// Emby's `DisplayMessage` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMessage {
    pub header: Option<String>,
    pub text: String,
    /// How long to show it; `None` asks for it to stay until dismissed.
    pub timeout: Option<Duration>,
}

/// A companion plugin saying something changed; the content is fetched over
/// REST, never taken from the socket.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PluginEvent {
    pub plugin: String,
    pub event: String,
    pub id: Option<String>,
}

/// The server answered the websocket request with something else than 101.
#[derive(Debug)]
pub(super) struct NotSwitched(pub(super) reqwest::StatusCode);

impl fmt::Display for NotSwitched {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the server answered {} to the websocket request", self.0)
    }
}

impl std::error::Error for NotSwitched {}

/// Dropping it closes the connection and ends the worker.
#[derive(Debug)]
pub struct LiveHandle {
    wake: mpsc::Sender<()>,
    /// Never sent on: the worker ends when this is dropped.
    _stop: oneshot::Sender<()>,
}

impl LiveHandle {
    /// Network changed: check the connection now, or retry at once.
    pub fn poke(&self) {
        // A full channel already holds a wake-up.
        let _ = self.wake.try_send(());
    }
}

/// Connects `client`, which must be signed in, and keeps it connected.
pub fn start(client: Arc<EmbyClient>) -> (LiveHandle, mpsc::UnboundedReceiver<LiveEvent>) {
    let (wake, woken) = mpsc::channel(1);
    let (stop, stopped) = oneshot::channel();
    let (events, received) = mpsc::unbounded_channel();
    runtime::spawn_detached(async move {
        let gone = events.clone();
        // Dropping the worker's future also closes its connection, whether
        // it is connecting, reading or waiting.
        tokio::select! {
            () = run(&client, events, woken) => {}
            _ = stopped => {}
            () = gone.closed() => {}
        }
    });
    (LiveHandle { wake, _stop: stop }, received)
}

async fn run(
    client: &EmbyClient,
    events: mpsc::UnboundedSender<LiveEvent>,
    mut wake: mpsc::Receiver<()>,
) {
    let mut backoff = Backoff::default();
    let mut path = 0;
    // Only the first failure after a success is worth an `info!`.
    let mut failing = false;
    loop {
        let failure = match connect(client, PATHS[path]).await {
            Ok(mut socket) => {
                info!("websocket connected");
                failing = false;
                match within(client.announce_capabilities()).await {
                    Err(error) if is_unauthorized(&error) => {
                        info!("websocket stopped: the server rejected the sign-in");
                        return;
                    }
                    Err(error) => debug!("announcing capabilities: {error:#}"),
                    Ok(()) => {}
                }
                if events.send(LiveEvent::Connected).is_err() {
                    return;
                }
                let connected = Instant::now();
                let failure = serve(&mut socket, &events, &mut wake).await;
                if connected.elapsed() >= STABLE_AFTER {
                    backoff.reset();
                }
                if events.send(LiveEvent::Disconnected).is_err() {
                    return;
                }
                failure
            }
            Err(error) => {
                if error.is::<NotSwitched>() {
                    path = (path + 1) % PATHS.len();
                }
                error
            }
        };
        if failing {
            debug!("websocket: {failure:#}");
        } else {
            info!("websocket unavailable, retrying: {failure:#}");
            failing = true;
        }
        tokio::select! {
            () = tokio::time::sleep(backoff.next(jitter())) => {}
            Some(()) = wake.recv() => backoff.reset(),
        }
    }
}

async fn connect(client: &EmbyClient, path: &str) -> Result<Socket> {
    let upgraded = within(client.open_socket(path)).await?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    Ok(WebSocketStream::from_raw_socket(upgraded, Role::Client, Some(config)).await)
}

/// `future`, failing after [`CONNECT_TIMEOUT`].
async fn within<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(CONNECT_TIMEOUT, future)
        .await
        .context("timed out")?
}

/// Reads the connection and keeps it alive; returns why it ended.
async fn serve(
    socket: &mut Socket,
    events: &mpsc::UnboundedSender<LiveEvent>,
    wake: &mut mpsc::Receiver<()>,
) -> anyhow::Error {
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pinged = Instant::now();
    let mut heard = Instant::now();
    let mut probe_until: Option<Instant> = None;
    // `Instant` stands still while Linux is suspended; `SystemTime` doesn't.
    let mut clocks = (SystemTime::now(), Instant::now());
    loop {
        let mut check_now = false;
        tokio::select! {
            frame = socket.next() => {
                let message = match frame {
                    Some(Ok(message)) => message,
                    Some(Err(error)) => return error.into(),
                    None => return anyhow!("the connection ended"),
                };
                heard = Instant::now();
                probe_until = None;
                match message {
                    Message::Text(text) => match parse_frame(&text) {
                        Some(event) => {
                            if events.send(event).is_err() {
                                return anyhow!("nobody is listening");
                            }
                        }
                        None => debug!(length = text.len(), "websocket text frame ignored"),
                    },
                    // Reading queued the pong; this sends it.
                    Message::Ping(_) => {
                        if let Err(error) = flush(socket).await {
                            return error;
                        }
                    }
                    Message::Close(_) => {
                        if let Err(error) = flush(socket).await {
                            debug!("answering the close: {error:#}");
                        }
                        return anyhow!("the server closed the connection");
                    }
                    Message::Binary(_) | Message::Pong(_) | Message::Frame(_) => {}
                }
            }
            Some(()) = wake.recv() => check_now = true,
            _ = ticks.tick() => {
                let now = (SystemTime::now(), Instant::now());
                check_now = slept(clocks.0, now.0, now.1 - clocks.1);
                clocks = now;
                if heard.elapsed() >= SILENCE_LIMIT
                    || probe_until.is_some_and(|until| now.1 >= until)
                {
                    return anyhow!("the server stopped answering");
                }
            }
        }
        if check_now {
            // A probe already running keeps its deadline.
            probe_until.get_or_insert_with(|| Instant::now() + PROBE_LIMIT);
        }
        if check_now || pinged.elapsed() >= PING_EVERY {
            pinged = Instant::now();
            let ping = async {
                socket
                    .send(Message::Ping(Default::default()))
                    .await
                    .context("sending a ping")
            };
            if let Err(error) = within(ping).await {
                return error;
            }
        }
    }
}

async fn flush(socket: &mut Socket) -> Result<()> {
    within(async { socket.flush().await.context("flushing") }).await
}

/// Whether the wall clock moved unlike the monotonic one between two looks.
fn slept(before: SystemTime, now: SystemTime, monotonic: Duration) -> bool {
    let apart = match now.duration_since(before) {
        Ok(wall) => wall.abs_diff(monotonic),
        Err(backwards) => backwards.duration() + monotonic,
    };
    apart > CLOCK_JUMP
}

/// The event in one text frame; `None` for anything the app doesn't act on.
fn parse_frame(text: &str) -> Option<LiveEvent> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Frame {
        message_type: String,
        data: Value,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Command {
        name: String,
        arguments: Arguments,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Arguments {
        header: Option<String>,
        text: Option<String>,
        /// Emby sends a string.
        timeout_ms: Option<Value>,
    }

    let frame: Frame = serde_json::from_str(text).ok()?;
    match frame.message_type.as_str() {
        "GeneralCommand" => {
            let command: Command = serde_json::from_value(frame.data).ok()?;
            if command.name != "DisplayMessage" {
                return None;
            }
            let arguments = command.arguments;
            let mut header = arguments.header.filter(|header| !header.is_empty());
            // A header alone is the message.
            let text = match arguments.text.filter(|text| !text.is_empty()) {
                Some(text) => text,
                None => header.take()?,
            };
            let timeout = arguments
                .timeout_ms
                .and_then(|value| match value {
                    Value::String(millis) => millis.parse().ok(),
                    value => value.as_u64(),
                })
                .filter(|&millis| millis > 0)
                .map(Duration::from_millis);
            Some(LiveEvent::Display(DisplayMessage {
                header,
                text,
                timeout,
            }))
        }
        "EmbyClientPlus" => {
            let event: PluginEvent = serde_json::from_value(frame.data).ok()?;
            let named = !event.plugin.is_empty() && !event.event.is_empty();
            named.then_some(LiveEvent::Plugin(event))
        }
        _ => None,
    }
}

/// Waits between attempts: 1, 2, 4 … seconds up to [`MAX_BACKOFF`].
#[derive(Debug, Default)]
struct Backoff {
    attempt: u32,
}

impl Backoff {
    /// The next wait, scaled by `jitter` (0.5 to 1).
    fn next(&mut self, jitter: f64) -> Duration {
        // 2^6 s is already past the cap.
        let full = Duration::from_secs(1 << self.attempt.min(6)).min(MAX_BACKOFF);
        self.attempt = self.attempt.saturating_add(1);
        full.mul_f64(jitter.clamp(0.5, 1.0))
    }

    fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// A random factor in 0.5..=1, so clients don't all return at once.
fn jitter() -> f64 {
    let mut bytes = [0u8; 4];
    // Without a random source the full wait is fine.
    if getrandom::fill(&mut bytes).is_err() {
        return 1.0;
    }
    0.5 + 0.5 * f64::from(u32::from_le_bytes(bytes)) / f64::from(u32::MAX)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

    use super::*;

    fn display(header: Option<&str>, text: &str, millis: Option<u64>) -> Option<LiveEvent> {
        Some(LiveEvent::Display(DisplayMessage {
            header: header.map(str::to_string),
            text: text.to_string(),
            timeout: millis.map(Duration::from_millis),
        }))
    }

    fn command(arguments: Value) -> String {
        serde_json::json!({
            "MessageType": "GeneralCommand",
            "Data": {"Name": "DisplayMessage", "Arguments": arguments},
        })
        .to_string()
    }

    #[test]
    fn display_message_is_parsed() {
        let frame = command(serde_json::json!(
            {"Header": "Hi 👋", "Text": "héllo 😀", "TimeoutMs": "5000"}
        ));
        assert_eq!(
            parse_frame(&frame),
            display(Some("Hi 👋"), "héllo 😀", Some(5000))
        );
        let frame = command(serde_json::json!({"Header": "", "Text": "a", "TimeoutMs": 7}));
        assert_eq!(parse_frame(&frame), display(None, "a", Some(7)));
        let frame = command(serde_json::json!({"Header": "only", "Text": ""}));
        assert_eq!(parse_frame(&frame), display(None, "only", None));
        let long = "x".repeat(1 << 20);
        let frame = command(serde_json::json!({"Text": long}));
        assert_eq!(parse_frame(&frame), display(None, &long, None));
    }

    #[test]
    fn unusable_timeout_counts_as_absent() {
        for timeout in [
            serde_json::json!("0"),
            serde_json::json!("-1"),
            serde_json::json!("abc"),
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(true),
            Value::Null,
        ] {
            let frame = command(serde_json::json!({"Text": "a", "TimeoutMs": timeout}));
            assert_eq!(parse_frame(&frame), display(None, "a", None), "{timeout}");
        }
    }

    #[test]
    fn plugin_event_is_parsed() {
        let frame = r#"{"MessageType":"EmbyClientPlus","Data":{"Plugin":"messages","Event":"new","Id":"t-9"}}"#;
        let event = |id: Option<&str>| {
            Some(LiveEvent::Plugin(PluginEvent {
                plugin: "messages".into(),
                event: "new".into(),
                id: id.map(str::to_string),
            }))
        };
        assert_eq!(parse_frame(frame), event(Some("t-9")));
        let frame =
            r#"{"MessageType":"EmbyClientPlus","Data":{"Plugin":"messages","Event":"new"}}"#;
        assert_eq!(parse_frame(frame), event(None));
    }

    #[test]
    fn other_frames_are_ignored() {
        for frame in [
            "",
            "not json",
            "[]",
            r#"{"MessageType":"EmbyClientPlus"}"#,
            r#"{"MessageType":"EmbyClientPlus","Data":{"Plugin":"","Event":"new"}}"#,
            r#"{"MessageType":"EmbyClientPlus","Data":{"Plugin":"p","Event":""}}"#,
            r#"{"MessageType":"EmbyClientPlus","Data":{"Plugin":1,"Event":"new"}}"#,
            r#"{"MessageType":"Sessions","Data":[]}"#,
            r#"{"MessageType":"GeneralCommand","Data":{"Name":"GoHome","Arguments":{}}}"#,
            r#"{"MessageType":"GeneralCommand","Data":{"Name":"DisplayMessage"}}"#,
            &command(serde_json::json!({})),
            &command(serde_json::json!({"Header": "", "Text": ""})),
            &command(serde_json::json!({"Text": 5})),
        ] {
            assert_eq!(parse_frame(frame), None, "{frame}");
        }
    }

    #[test]
    fn backoff_doubles_to_the_cap_and_resets() {
        let mut backoff = Backoff::default();
        let waits: Vec<u64> = (0..9).map(|_| backoff.next(1.0).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        backoff.reset();
        assert_eq!(backoff.next(0.5), Duration::from_millis(500));
        assert_eq!(backoff.next(0.0), Duration::from_secs(1), "lower bound");
        assert_eq!(backoff.next(9.0), Duration::from_secs(4), "upper bound");
        for _ in 0..100 {
            assert!((0.5..=1.0).contains(&jitter()));
        }
    }

    #[test]
    fn a_clock_jump_either_way_counts_as_sleep() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let tick = Duration::from_secs(5);
        assert!(!slept(start, start + tick, tick));
        assert!(!slept(start, start + tick + CLOCK_JUMP, tick));
        assert!(slept(start, start + Duration::from_secs(60), tick));
        assert!(slept(start, start - Duration::from_secs(60), tick));
    }

    /// Reads one HTTP request, body included; returns its head.
    async fn request(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap();
        let length = header(&head, "content-length").map_or(0, |v| v.parse().unwrap());
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        head
    }

    fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
        head.lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }

    async fn answer(stream: &mut TcpStream, status: &str) {
        let response =
            format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    /// The server half of the handshake.
    async fn accept_socket(listener: &TcpListener) -> (String, WebSocketStream<TcpStream>) {
        let (mut stream, _) = listener.accept().await.unwrap();
        let head = request(&mut stream).await;
        let accept = derive_accept_key(header(&head, "sec-websocket-key").unwrap().as_bytes());
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        let socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
        (head, socket)
    }

    async fn accept_capabilities(listener: &TcpListener, status: &str) {
        let (mut stream, _) = listener.accept().await.unwrap();
        let head = request(&mut stream).await;
        assert!(head.starts_with("POST /media/emby/Sessions/Capabilities/Full "));
        answer(&mut stream, status).await;
    }

    async fn listen() -> (TcpListener, Arc<EmbyClient>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/media", listener.local_addr().unwrap());
        let client = Arc::new(EmbyClient::new(base, "device-1").with_token("token-1"));
        (listener, client)
    }

    /// Fails the test instead of hanging it.
    async fn soon<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), future)
            .await
            .expect("nothing happened")
    }

    async fn next_frame(socket: &mut WebSocketStream<TcpStream>) -> Option<Message> {
        soon(socket.next()).await.and_then(Result::ok)
    }

    #[tokio::test]
    async fn connects_reconnects_and_closes() {
        let (listener, client) = listen().await;
        let (handle, mut events) = start(client);

        // A refusal moves on to the other path.
        let (mut stream, _) = soon(listener.accept()).await.unwrap();
        let head = soon(request(&mut stream)).await;
        assert!(
            head.starts_with("GET /media/embywebsocket?api_key=token-1&deviceId=device-1 "),
            "{head}"
        );
        answer(&mut stream, "404 Not Found").await;

        let (head, mut server) = soon(accept_socket(&listener)).await;
        assert!(
            head.starts_with("GET /media/emby/embywebsocket?api_key=token-1&deviceId=device-1 "),
            "{head}"
        );
        soon(accept_capabilities(&listener, "204 No Content")).await;
        assert_eq!(soon(events.recv()).await, Some(LiveEvent::Connected));

        handle.poke();
        assert!(matches!(
            next_frame(&mut server).await,
            Some(Message::Ping(_))
        ));
        let frame = command(serde_json::json!({"Text": "hello"}));
        server.send(Message::text(frame)).await.unwrap();
        assert_eq!(soon(events.recv()).await, display(None, "hello", None));

        server.close(None).await.unwrap();
        assert_eq!(soon(events.recv()).await, Some(LiveEvent::Disconnected));
        let (_, mut server) = soon(accept_socket(&listener)).await;
        soon(accept_capabilities(&listener, "204 No Content")).await;
        assert_eq!(soon(events.recv()).await, Some(LiveEvent::Connected));

        drop(handle);
        assert_eq!(soon(events.recv()).await, None);
        while next_frame(&mut server).await.is_some() {}
    }

    #[tokio::test]
    async fn a_rejected_sign_in_ends_the_worker() {
        let (listener, client) = listen().await;
        let (_handle, mut events) = start(client);
        let (_, _server) = soon(accept_socket(&listener)).await;
        soon(accept_capabilities(&listener, "401 Unauthorized")).await;
        assert_eq!(soon(events.recv()).await, None);
    }
}
