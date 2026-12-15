//! A DevTools websocket as an [`Endpoint`]: the handshake, frame limits and keepalive stay here, so the connection
//! above sees CDP text and one closing reason, as it does from any other host.

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, timeout};
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use super::{APPROVAL_HINT, Capabilities, Endpoint, Frame, RETRYABLE_STATUS, secs};
use crate::error::BrowserError;

/// websockets' handshake deadline, which cdp-use connects with.
const OPEN_SECONDS: f64 = 10.0;
/// websockets' keepalive: a ping every 20 seconds, and the connection is dropped when one goes 20 seconds unanswered.
const PING_SECONDS: f64 = 20.0;
/// cdp-use's frame bound: a full-page screenshot or a large document's evaluation fits under it.
const MAX_MESSAGE_BYTES: usize = 100 * 1024 * 1024;
/// Why a DevTools socket ended, whichever way it did.
const CLOSED: &str = "ConnectionClosed";

/// `_unreachable`: a connection the browser's endpoint dropped or refused for now, as a cloud browser still starting
/// does. A malformed reply, such as a proxy's bare 401, and a TLS failure both need the configuration changed.
fn unreachable(error: &WsError) -> bool {
    match error {
        WsError::Http(response) => RETRYABLE_STATUS.contains(&response.status().as_u16()),
        WsError::Io(io) => !tls_failure(io),
        // A handshake the endpoint closed before its status line is Python's `InvalidMessage` from an EOF.
        WsError::Protocol(ProtocolError::HandshakeIncomplete) => true,
        WsError::ConnectionClosed | WsError::AlreadyClosed => true,
        _ => false,
    }
}

/// rustls reports a refused certificate through the stream as an I/O error carrying its own error.
fn tls_failure(io: &std::io::Error) -> bool {
    io.get_ref().is_some_and(|inner| inner.downcast_ref::<rustls::Error>().is_some())
}

/// The exception class name Python reports for a handshake failure; its text can carry the credential in the URL.
fn handshake_detail(error: &WsError) -> &'static str {
    match error {
        WsError::Http(_) => "InvalidStatus",
        WsError::Io(io) if tls_failure(io) => "SSLError",
        WsError::Io(io) => match io.kind() {
            std::io::ErrorKind::ConnectionRefused => "ConnectionRefusedError",
            std::io::ErrorKind::ConnectionReset => "ConnectionResetError",
            std::io::ErrorKind::TimedOut => "TimeoutError",
            _ => "OSError",
        },
        WsError::Tls(_) => "SSLError",
        WsError::Url(_) => "InvalidURI",
        WsError::ConnectionClosed | WsError::AlreadyClosed => "ConnectionClosed",
        _ => "InvalidMessage",
    }
}

/// `_BrowserClient.start`: open the DevTools socket at `url`.
// ring is deprecated upstream for lacking post-quantum key exchange; see `tls_config` in adapters/http.rs.
#[allow(deprecated)]
pub(super) async fn connect(url: &str) -> Result<Endpoint, BrowserError> {
    // The websocket's TLS provider for wss:// (cloud browsers); a second install is refused and harmless.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_MESSAGE_BYTES);
    config.max_frame_size = Some(MAX_MESSAGE_BYTES);
    // Nagle's algorithm holds a command written while an earlier one is unacknowledged, so the second and third
    // of a burst sent together waited a whole round trip more: 210ms, not 105, to a cloud browser.
    let connecting = tokio_tungstenite::connect_async_with_config(url, Some(config), true);
    let ws = match timeout(secs(OPEN_SECONDS), connecting).await {
        Ok(Ok((ws, _))) => ws,
        Ok(Err(error)) if unreachable(&error) => {
            return Err(BrowserError::BrowserUnresponsive(format!(
                "CDP.start failed ({}): the browser did not complete the DevTools handshake. {APPROVAL_HINT}",
                handshake_detail(&error)
            )));
        }
        Ok(Err(error)) => {
            return Err(BrowserError::failed(
                "CDP.start/handshake",
                format!("CDP.start failed ({})", handshake_detail(&error)),
            ));
        }
        Err(_) => {
            return Err(BrowserError::BrowserUnresponsive(format!(
                "CDP.start failed (TimeoutError): the browser did not complete the DevTools handshake. {APPROVAL_HINT}"
            )));
        }
    };
    let (mut sink, mut stream) = ws.split();
    let (commands, mut outgoing) = mpsc::unbounded_channel::<String>();
    // The reader asks for each keepalive ping here, so the writer is the only task that writes to the socket.
    let (ping, mut pings) = mpsc::unbounded_channel::<()>();
    let (to_cdp, frames) = mpsc::unbounded_channel::<Frame>();
    // The writer ends when the connection drops its command sender or the reader drops its ping sender, and closes
    // the socket either way. It does not wait on the reader.
    tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                command = outgoing.recv() => match command {
                    Some(text) => Message::text(text),
                    None => break,
                },
                asked = pings.recv() => match asked {
                    Some(()) => Message::Ping(Vec::new().into()),
                    None => break,
                },
            };
            if sink.send(message).await.is_err() {
                return;
            }
        }
        let _ = sink.close().await;
    });
    // One task sends every frame the connection reads, its closing reason included, so nothing overtakes a text frame
    // the socket delivered before it.
    tokio::spawn(async move {
        let period = secs(PING_SECONDS);
        let mut keepalive = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut pong = true;
        loop {
            tokio::select! {
                message = stream.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        if to_cdp.send(Frame::Text(text.to_string())).is_err() {
                            return;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => pong = true,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
                _ = keepalive.tick() => {
                    if to_cdp.is_closed() {
                        return;
                    }
                    // websockets drops a connection whose keepalive went unanswered; a dead route is found here.
                    if !std::mem::replace(&mut pong, false) {
                        break;
                    }
                    let _ = ping.send(());
                }
            }
        }
        let _ = to_cdp.send(Frame::Closed(CLOSED.into()));
    });
    Ok(Endpoint { commands, frames, capabilities: Capabilities::default() })
}
