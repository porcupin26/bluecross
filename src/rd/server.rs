//! Remote-desktop server: captures the local Wayland screen, streams it to a
//! single connected viewer, and injects the viewer's input via uinput.
//!
//! Frame flow is ack-gated: at most one frame is in flight, and the next
//! capture is only requested once the viewer acknowledged the previous frame.
//! This self-throttles to available bandwidth and keeps latency flat instead
//! of building a send queue.

use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::clipboard::ClipboardManager;
use crate::config::RdServerConfig;
use crate::input_inject::RdInjector;
use crate::protocol::{Message, MessageType, ProtocolReader, ProtocolWriter};
use crate::rd::capture::{self, CaptureCmd, CapturedFrame};
use crate::rd::encode;
use crate::secure;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Outbound queue depth in messages. A full frame is FrameBegin + at most a
/// few dozen tiles + FrameEnd, and only one frame is ever in flight.
const VIEWER_QUEUE: usize = 128;

enum ServerEvent {
    ViewerConnected {
        name: String,
        tx: mpsc::Sender<Message>,
    },
    ViewerMessage(Message),
    ViewerDisconnected,
    ClipboardChanged(String),
    /// A captured frame, already encoded into protocol messages.
    EncodedFrame(Vec<Message>),
}

fn apply_keepalive(stream: &TcpStream) {
    let ka = TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5))
        .with_retries(3);
    if let Err(e) = SockRef::from(stream).set_tcp_keepalive(&ka) {
        log::debug!("Could not set TCP keepalive: {}", e);
    }
}

/// Encode a captured frame into the message sequence for the wire.
fn encode_frame(frame: CapturedFrame, seq: u64, level: i32) -> Vec<Message> {
    let tiles = encode::plan_tiles(&frame.damage, frame.width, frame.height);
    let mut msgs = Vec::with_capacity(tiles.len() + 2);
    msgs.push(Message::frame_begin(
        seq,
        frame.width,
        frame.height,
        frame.keyframe,
    ));
    let mut bytes = 0usize;
    for rect in &tiles {
        let tile = encode::encode_tile(&frame.data, frame.width, rect, level);
        bytes += tile.len();
        msgs.push(Message::frame_tile(tile));
    }
    msgs.push(Message::frame_end(seq));
    log::debug!(
        "frame {}: {}x{}, {} tile(s), {} KiB{}",
        seq,
        frame.width,
        frame.height,
        tiles.len(),
        bytes / 1024,
        if frame.keyframe { " (keyframe)" } else { "" }
    );
    msgs
}

async fn handle_new_connection(
    stream: TcpStream,
    addr: std::net::SocketAddr,
    psk: Arc<String>,
    event_tx: mpsc::Sender<ServerEvent>,
) -> anyhow::Result<()> {
    log::info!("Viewer connecting from {}", addr);
    apply_keepalive(&stream);
    if let Err(e) = stream.set_nodelay(true) {
        log::debug!("Could not set TCP_NODELAY: {}", e);
    }

    let (secure_reader, secure_writer) =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, secure::server_handshake(stream, &psk)).await
        {
            Ok(res) => res?,
            Err(_) => anyhow::bail!("secure handshake timed out for {}", addr),
        };
    let mut reader = ProtocolReader::new(secure_reader);
    let mut writer = ProtocolWriter::new(secure_writer);

    let msg = match tokio::time::timeout(HANDSHAKE_TIMEOUT, reader.receive()).await {
        Ok(res) => res?.ok_or_else(|| anyhow::anyhow!("Connection closed during handshake"))?,
        Err(_) => anyhow::bail!("application handshake timed out for {}", addr),
    };
    if msg.msg_type != MessageType::Handshake {
        anyhow::bail!("Invalid handshake from {}", addr);
    }
    let viewer_name = msg
        .payload
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("viewer")
        .to_string();

    // Screen dimensions travel in every FrameBegin; the ack carries none.
    writer.send(&Message::handshake_ack("viewer", 0, 0)).await?;
    writer.flush().await?;
    log::info!("Viewer '{}' connected from {}", viewer_name, addr);

    let (out_tx, mut out_rx) = mpsc::channel::<Message>(VIEWER_QUEUE);
    let writer_event_tx = event_tx.clone();
    tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if writer.send(&msg).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer_event_tx.send(ServerEvent::ViewerDisconnected).await;
    });

    event_tx
        .send(ServerEvent::ViewerConnected {
            name: viewer_name,
            tx: out_tx,
        })
        .await?;

    let reader_event_tx = event_tx.clone();
    tokio::spawn(async move {
        loop {
            match reader.receive().await {
                Ok(Some(msg)) => {
                    if reader_event_tx
                        .send(ServerEvent::ViewerMessage(msg))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                _ => {
                    let _ = reader_event_tx.send(ServerEvent::ViewerDisconnected).await;
                    break;
                }
            }
        }
    });

    Ok(())
}

pub fn run(config_path: &str, foreground: bool, debug: bool) -> anyhow::Result<()> {
    use crate::daemon;

    if daemon::is_running("rd-server") {
        eprintln!("BlueCross rd-server is already running");
        std::process::exit(1);
    }

    let config = crate::config::load_rd_server_config(config_path)?;

    if !foreground {
        daemon::daemonize()?;
    }

    daemon::setup_logging("rd-server", debug, foreground)?;
    daemon::write_pid_file("rd-server")?;

    if foreground {
        println!("BlueCross Remote Desktop Server");
        println!("===============================");
        println!("Press Ctrl+C to stop");
        println!();
    }

    log::info!("BlueCross rd-server starting");

    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(async { run_async(config).await });

    daemon::cleanup_pid("rd-server");
    log::info!("BlueCross rd-server stopped");

    result
}

/// Resolve the configured backend name to a concrete one, probing for
/// wlr-screencopy in "auto" mode.
fn resolve_backend(configured: &str) -> anyhow::Result<&'static str> {
    let portal_built = cfg!(feature = "portal-capture");
    match configured {
        "wlr" => Ok("wlr"),
        "portal" if portal_built => Ok("portal"),
        "portal" => anyhow::bail!(
            "backend 'portal' requested but this binary was built without the \
             portal-capture feature (the static binary is wlr-only; use the .deb/.rpm)"
        ),
        _ => {
            if capture::wlr_available() {
                Ok("wlr")
            } else if portal_built {
                log::info!("wlr-screencopy not available; falling back to the portal backend");
                Ok("portal")
            } else {
                anyhow::bail!(
                    "compositor does not support zwlr_screencopy_manager_v1 v3 and this \
                     binary was built without the portal-capture feature. On GNOME install \
                     the .deb/.rpm build; otherwise use a wlroots-family compositor"
                )
            }
        }
    }
}

async fn run_async(config: RdServerConfig) -> anyhow::Result<()> {
    let mut injector = RdInjector::setup()?;

    let backend = resolve_backend(&config.backend)?;

    // Capture thread owns the compositor connection; commands are ack-gated
    // frame requests, results come back as raw frames.
    let (cmd_tx, cmd_rx) = std_mpsc::channel::<CaptureCmd>();
    let (frame_tx, mut frame_rx) = mpsc::channel::<CapturedFrame>(2);
    let output = config.output.clone();
    let max_fps = config.max_fps;
    let capture_thread = std::thread::spawn(move || {
        let result = match backend {
            #[cfg(feature = "portal-capture")]
            "portal" => {
                if !output.is_empty() {
                    log::warn!(
                        "rd_server.output is ignored by the portal backend; the captured \
                         source is chosen in the portal dialog (remembered via restore token)"
                    );
                }
                crate::rd::portal::run_capture(max_fps, cmd_rx, frame_tx)
            }
            _ => capture::run_capture(output, max_fps, cmd_rx, frame_tx),
        };
        if let Err(e) = result {
            log::error!("Screen capture failed: {:#}", e);
        }
    });

    let (event_tx, mut event_rx) = mpsc::channel::<ServerEvent>(4096);

    // Encoder task: turns raw frames into wire messages off the main loop so
    // input injection never waits on zstd.
    let enc_event_tx = event_tx.clone();
    let level = config.compression;
    tokio::spawn(async move {
        let mut seq: u64 = 0;
        while let Some(frame) = frame_rx.recv().await {
            seq += 1;
            let msgs =
                match tokio::task::spawn_blocking(move || encode_frame(frame, seq, level)).await {
                    Ok(m) => m,
                    Err(_) => break,
                };
            if enc_event_tx
                .send(ServerEvent::EncodedFrame(msgs))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let listener = TcpListener::bind((&*config.host, config.port)).await?;
    let addr = listener.local_addr()?;
    log::info!("rd-server listening on {}:{}", addr.ip(), addr.port());
    if config.host == "0.0.0.0" || config.host == "::" {
        log::warn!(
            "Listening on all interfaces ({}). Ensure the network is trusted; access is \
             protected only by the pre-shared key.",
            config.host
        );
    }
    log::info!(
        "Capture: backend {}, output '{}', max {} fps, zstd level {}",
        backend,
        if config.output.is_empty() {
            "<first>"
        } else {
            &config.output
        },
        config.max_fps,
        config.compression
    );

    let psk = Arc::new(config.psk.clone());
    let listener_tx = event_tx.clone();
    let listener_psk = psk.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, addr)) => {
                    let tx = listener_tx.clone();
                    let psk = listener_psk.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_new_connection(stream, addr, psk, tx).await {
                            log::error!("Connection error from {}: {}", addr, e);
                        }
                    });
                }
                Err(e) => log::error!("Accept error: {}", e),
            }
        }
    });

    let clipboard = ClipboardManager::new();
    if config.clipboard_sharing {
        let clip_tx = event_tx.clone();
        let monitor = clipboard.clone();
        let (content_tx, mut content_rx) = mpsc::channel::<String>(32);
        tokio::spawn(async move {
            monitor.monitor(content_tx).await;
        });
        tokio::spawn(async move {
            while let Some(content) = content_rx.recv().await {
                let _ = clip_tx.send(ServerEvent::ClipboardChanged(content)).await;
            }
        });
    }

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    // At most one active viewer; a second connection is turned away.
    let mut viewer: Option<mpsc::Sender<Message>> = None;

    loop {
        tokio::select! {
            Some(event) = event_rx.recv() => match event {
                ServerEvent::ViewerConnected { name, tx } => {
                    if viewer.is_some() {
                        log::warn!(
                            "Rejecting viewer '{}': another viewer is already connected",
                            name
                        );
                        // Dropping tx ends its writer task and closes the socket.
                        continue;
                    }
                    viewer = Some(tx);
                    // Fresh viewer starts with a full keyframe.
                    if cmd_tx.send(CaptureCmd::Frame { keyframe: true }).is_err() {
                        anyhow::bail!("capture thread is gone");
                    }
                }
                ServerEvent::ViewerDisconnected => {
                    if viewer.take().is_some() {
                        log::info!("Viewer disconnected");
                    }
                }
                ServerEvent::EncodedFrame(msgs) => {
                    if let Some(tx) = &viewer {
                        let mut ok = true;
                        for msg in msgs {
                            if tx.send(msg).await.is_err() {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            viewer = None;
                        }
                    }
                    // No viewer: frame is dropped; next viewer gets a keyframe.
                }
                ServerEvent::ViewerMessage(msg) => match msg.msg_type {
                    MessageType::FrameAck => {
                        if viewer.is_some()
                            && cmd_tx.send(CaptureCmd::Frame { keyframe: false }).is_err()
                        {
                            anyhow::bail!("capture thread is gone");
                        }
                    }
                    MessageType::KeyEvent => {
                        let code =
                            msg.payload.get("code").and_then(|v| v.as_i64()).unwrap_or(0) as u16;
                        let value =
                            msg.payload.get("value").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        injector.inject_key(code, value);
                    }
                    MessageType::PointerAbs => {
                        let x = msg.payload.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as u16;
                        let y = msg.payload.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as u16;
                        injector.inject_pointer_abs(x, y);
                    }
                    MessageType::MouseButton => {
                        let button =
                            msg.payload.get("button").and_then(|v| v.as_i64()).unwrap_or(0) as u16;
                        let value =
                            msg.payload.get("value").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        injector.inject_button(button, value);
                    }
                    MessageType::MouseScroll => {
                        let dx = msg.payload.get("dx").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        let dy = msg.payload.get("dy").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        injector.inject_scroll(dx, dy);
                    }
                    MessageType::ClipboardData => {
                        if config.clipboard_sharing {
                            if let Some(content) = msg.payload.get("content").and_then(|v| v.as_str()) {
                                clipboard.set(content).await;
                            }
                        }
                    }
                    MessageType::Heartbeat => {}
                    other => log::debug!("Ignoring viewer message {}", other),
                },
                ServerEvent::ClipboardChanged(content) => {
                    if let Some(tx) = &viewer {
                        let _ = tx.try_send(Message::clipboard_data(&content));
                    }
                }
            },
            _ = sigterm.recv() => {
                log::info!("Received SIGTERM, shutting down");
                break;
            }
            _ = sigint.recv() => {
                log::info!("Received SIGINT, shutting down");
                break;
            }
        }
    }

    drop(cmd_tx);
    drop(capture_thread); // detached; process exit tears down the Wayland connection
    Ok(())
}
