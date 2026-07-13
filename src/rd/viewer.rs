//! Remote-desktop viewer: a native Wayland window showing the remote screen.
//!
//! Two threads:
//!  - the main thread owns the Wayland connection (window, buffers, input);
//!  - a network thread runs tokio (encrypted connection, frame assembly,
//!    clipboard).
//!
//! Frames travel network -> window through a shared queue plus a wake pipe
//! (the Wayland thread sleeps in poll(2) on both the compositor fd and the
//! pipe). Input events travel window -> network through an unbounded channel.
//!
//! The local cursor is hidden inside the window; the remote cursor is
//! composited into the stream by the capture side, so exactly one cursor is
//! visible.

use std::collections::{HashSet, VecDeque};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::clipboard::ClipboardManager;
use crate::config::RdClientConfig;
use crate::protocol::{Message, MessageType, ProtocolReader, ProtocolWriter};
use crate::rd::encode::{self, Rect, BPP};
use crate::secure;

/// Wayland axis units per scroll notch (libinput convention).
const AXIS_PER_NOTCH: f64 = 15.0;

/// A fully decoded frame update, ready to blit.
struct FrameUpdate {
    width: u32,
    height: u32,
    keyframe: bool,
    tiles: Vec<(Rect, Vec<u8>)>,
}

enum NetToWl {
    Frame(FrameUpdate),
    Disconnected(String),
}

type SharedQueue = Arc<Mutex<VecDeque<NetToWl>>>;

fn wake(fd: &OwnedFd) {
    let b = [1u8];
    unsafe {
        libc::write(fd.as_raw_fd(), b.as_ptr() as *const libc::c_void, 1);
    }
}

// --- Network side -----------------------------------------------------------

async fn network_main(
    config: RdClientConfig,
    queue: SharedQueue,
    wake_fd: OwnedFd,
    mut input_rx: mpsc::UnboundedReceiver<Message>,
) {
    let disconnect = |reason: String| {
        queue
            .lock()
            .unwrap()
            .push_back(NetToWl::Disconnected(reason));
        wake(&wake_fd);
    };
    match network_run(&config, &queue, &wake_fd, &mut input_rx).await {
        Ok(()) => disconnect("connection closed".to_string()),
        Err(e) => disconnect(format!("{:#}", e)),
    }
}

async fn network_run(
    config: &RdClientConfig,
    queue: &SharedQueue,
    wake_fd: &OwnedFd,
    input_rx: &mut mpsc::UnboundedReceiver<Message>,
) -> anyhow::Result<()> {
    log::info!(
        "Connecting to rd-server at {}:{}",
        config.server_host,
        config.server_port
    );
    let stream = TcpStream::connect((&*config.server_host, config.server_port)).await?;
    if let Err(e) = stream.set_nodelay(true) {
        log::debug!("Could not set TCP_NODELAY: {}", e);
    }
    let ka = TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5))
        .with_retries(3);
    if let Err(e) = SockRef::from(&stream).set_tcp_keepalive(&ka) {
        log::debug!("Could not set TCP keepalive: {}", e);
    }

    let (secure_reader, secure_writer) = secure::client_handshake(stream, &config.psk).await?;
    let mut reader = ProtocolReader::new(secure_reader);
    let mut writer = ProtocolWriter::new(secure_writer);

    writer.send(&Message::handshake("viewer", 0, 0)).await?;
    writer.flush().await?;
    let msg = reader
        .receive()
        .await?
        .ok_or_else(|| anyhow::anyhow!("Connection closed during handshake"))?;
    if msg.msg_type != MessageType::HandshakeAck {
        anyhow::bail!("Handshake failed");
    }
    log::info!("Connected; waiting for first frame");

    let clipboard = ClipboardManager::new();
    let (clip_tx, mut clip_rx) = mpsc::channel::<String>(32);
    if config.clipboard_sharing {
        let monitor = clipboard.clone();
        tokio::spawn(async move {
            monitor.monitor(clip_tx).await;
        });
    }

    // Reader task: assemble frames, decode tiles, hand them to the window
    // thread, and ack so the server captures the next frame.
    let (ack_tx, mut ack_rx) = mpsc::unbounded_channel::<Message>();
    let reader_queue = queue.clone();
    let reader_wake = wake_fd.try_clone()?;
    let reader_clipboard = clipboard.clone();
    let clipboard_sharing = config.clipboard_sharing;
    let mut reader_task = tokio::spawn(async move {
        let mut pending: Option<(u64, FrameUpdate)> = None;
        loop {
            let msg = match reader.receive().await {
                Ok(Some(m)) => m,
                _ => return anyhow::Ok(()),
            };
            match msg.msg_type {
                MessageType::FrameBegin => {
                    let seq = msg.payload.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                    let width = msg
                        .payload
                        .get("width")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    let height = msg
                        .payload
                        .get("height")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    let keyframe = msg
                        .payload
                        .get("keyframe")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    // Bound the viewer's framebuffer allocation (32 Mpx covers 8K).
                    if width == 0 || height == 0 || width as u64 * height as u64 > 32 * 1024 * 1024
                    {
                        anyhow::bail!("invalid frame dimensions {}x{}", width, height);
                    }
                    pending = Some((
                        seq,
                        FrameUpdate {
                            width,
                            height,
                            keyframe,
                            tiles: Vec::new(),
                        },
                    ));
                }
                MessageType::FrameTile => {
                    if let Some((_, update)) = &mut pending {
                        let (rect, raw) = encode::decode_tile(&msg.bin)?;
                        update.tiles.push((rect, raw));
                    }
                }
                MessageType::FrameEnd => {
                    if let Some((seq, update)) = pending.take() {
                        reader_queue
                            .lock()
                            .unwrap()
                            .push_back(NetToWl::Frame(update));
                        wake(&reader_wake);
                        if ack_tx.send(Message::frame_ack(seq)).is_err() {
                            return Ok(());
                        }
                    }
                }
                MessageType::ClipboardData if clipboard_sharing => {
                    if let Some(content) = msg.payload.get("content").and_then(|v| v.as_str()) {
                        reader_clipboard.set(content).await;
                    }
                }
                _ => {}
            }
        }
    });

    let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
    loop {
        tokio::select! {
            maybe = input_rx.recv() => {
                match maybe {
                    // Window closed: leave; dropping the connection stops the
                    // reader task with it.
                    None => return Ok(()),
                    Some(msg) => {
                        writer.send(&msg).await?;
                        writer.flush().await?;
                        // Coalesce whatever else is already queued.
                        while let Ok(more) = input_rx.try_recv() {
                            writer.send(&more).await?;
                        }
                        writer.flush().await?;
                    }
                }
            }
            maybe = ack_rx.recv() => {
                if let Some(msg) = maybe {
                    writer.send(&msg).await?;
                    writer.flush().await?;
                }
            }
            res = &mut reader_task => {
                return match res {
                    Ok(Ok(())) => Err(anyhow::anyhow!("server closed the connection")),
                    Ok(Err(e)) => Err(e),
                    Err(e) => Err(e.into()),
                };
            }
            Some(content) = clip_rx.recv() => {
                writer.send(&Message::clipboard_data(&content)).await?;
                writer.flush().await?;
            }
            _ = heartbeat.tick() => {
                writer.send(&Message::heartbeat()).await?;
                writer.flush().await?;
            }
        }
    }
}

// --- Wayland side ------------------------------------------------------------

struct ViewSlot {
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    ptr: *mut u8,
    size: usize,
    width: u32,
    height: u32,
    busy: bool,
    _fd: OwnedFd,
}

impl Drop for ViewSlot {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.size);
        }
    }
}

fn create_view_slot(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<ViewState>,
    width: u32,
    height: u32,
) -> anyhow::Result<ViewSlot> {
    let stride = width as usize * BPP;
    let size = stride * height as usize;
    let fd = unsafe {
        let raw = libc::memfd_create(c"bluecross-rd-view".as_ptr(), libc::MFD_CLOEXEC);
        if raw < 0 {
            anyhow::bail!("memfd_create failed: {}", std::io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(raw)
    };
    if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } < 0 {
        anyhow::bail!("ftruncate failed: {}", std::io::Error::last_os_error());
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        anyhow::bail!("mmap failed: {}", std::io::Error::last_os_error());
    }
    let pool = shm.create_pool(fd.as_fd(), size as i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        wl_shm::Format::Xrgb8888,
        qh,
        (),
    );
    Ok(ViewSlot {
        pool,
        buffer,
        ptr: ptr as *mut u8,
        size,
        width,
        height,
        busy: false,
        _fd: fd,
    })
}

#[derive(Default)]
struct ScrollAccum {
    axis_v: f64,
    axis_h: f64,
    steps_v: f64,
    steps_h: f64,
    has_steps: bool,
}

struct ViewState {
    // Globals
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    decoration_mgr: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,

    // Window
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    viewport: Option<wp_viewport::WpViewport>,
    configured: bool,
    closed: bool,
    win_w: u32,
    win_h: u32,

    // Framebuffer
    remote_w: u32,
    remote_h: u32,
    master: Vec<u8>,
    slots: Vec<ViewSlot>,
    accum_damage: Vec<Rect>,
    full_damage: bool,
    need_commit: bool,

    // Input
    input_tx: mpsc::UnboundedSender<Message>,
    pressed_keys: HashSet<u16>,
    pressed_buttons: HashSet<u16>,
    scroll: ScrollAccum,
    pointer_version: u32,
}

impl ViewState {
    fn send_input(&self, msg: Message) {
        let _ = self.input_tx.send(msg);
    }

    /// Map a surface-local pointer position to normalized remote coordinates.
    fn map_pointer(&self, sx: f64, sy: f64) -> (u16, u16) {
        let (dw, dh) = if self.viewport.is_some() && self.win_w > 0 && self.win_h > 0 {
            (self.win_w as f64, self.win_h as f64)
        } else {
            (self.remote_w.max(1) as f64, self.remote_h.max(1) as f64)
        };
        let nx = (sx / dw * 65535.0).clamp(0.0, 65535.0) as u16;
        let ny = (sy / dh * 65535.0).clamp(0.0, 65535.0) as u16;
        (nx, ny)
    }

    fn flush_scroll(&mut self) {
        let s = std::mem::take(&mut self.scroll);
        let (v, h) = if s.has_steps {
            (s.steps_v, s.steps_h)
        } else {
            (s.axis_v / AXIS_PER_NOTCH, s.axis_h / AXIS_PER_NOTCH)
        };
        // Message dx/dy use evdev REL_HWHEEL/REL_WHEEL conventions
        // (wheel: positive = up; Wayland vertical axis: positive = down).
        let dy = -v.round() as i32;
        let dx = h.round() as i32;
        if dx != 0 || dy != 0 {
            self.send_input(Message::mouse_scroll(dx, dy));
        }
    }

    fn release_keys(&mut self) {
        for code in self.pressed_keys.drain() {
            let _ = self.input_tx.send(Message::key_event(code, 0));
        }
    }

    fn release_buttons(&mut self) {
        for button in self.pressed_buttons.drain() {
            let _ = self.input_tx.send(Message::mouse_button(button, 0));
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ViewState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(4),
                        qh,
                        (),
                    ));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind::<xdg_wm_base::XdgWmBase, _, _>(
                        name,
                        version.min(5),
                        qh,
                        (),
                    ));
                }
                "wl_seat" => {
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ()));
                }
                "wp_viewporter" => {
                    state.viewporter =
                        Some(registry.bind::<wp_viewporter::WpViewporter, _, _>(name, 1, qh, ()));
                }
                "zxdg_decoration_manager_v1" => {
                    state.decoration_mgr = Some(
                        registry.bind::<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        ),
                    );
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for ViewState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for ViewState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.configured = true;
            state.need_commit = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for ViewState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                state.win_w = if width > 0 {
                    width as u32
                } else {
                    state.remote_w
                };
                state.win_h = if height > 0 {
                    height as u32
                } else {
                    state.remote_h
                };
            }
            xdg_toplevel::Event::Close => {
                state.closed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ViewState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for ViewState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Key {
                key, state: kstate, ..
            } => {
                // Wayland delivers evdev keycodes directly; forward them as-is.
                let value = match kstate {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => 1,
                    _ => 0,
                };
                let code = key as u16;
                if value == 1 {
                    state.pressed_keys.insert(code);
                } else {
                    state.pressed_keys.remove(&code);
                }
                state.send_input(Message::key_event(code, value));
            }
            wl_keyboard::Event::Leave { .. } => {
                // Do not leave keys stuck down on the remote when focus moves.
                state.release_keys();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for ViewState {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                // Hide the local cursor: the remote cursor is composited into
                // the stream, so only one cursor is visible.
                pointer.set_cursor(serial, None, 0, 0);
                let (x, y) = state.map_pointer(surface_x, surface_y);
                state.send_input(Message::pointer_abs(x, y));
            }
            wl_pointer::Event::Leave { .. } => {
                state.release_buttons();
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let (x, y) = state.map_pointer(surface_x, surface_y);
                state.send_input(Message::pointer_abs(x, y));
            }
            wl_pointer::Event::Button {
                button,
                state: bstate,
                ..
            } => {
                let value = match bstate {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => 1,
                    _ => 0,
                };
                let code = button as u16;
                if value == 1 {
                    state.pressed_buttons.insert(code);
                } else {
                    state.pressed_buttons.remove(&code);
                }
                state.send_input(Message::mouse_button(code, value));
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                match axis {
                    WEnum::Value(wl_pointer::Axis::VerticalScroll) => state.scroll.axis_v += value,
                    WEnum::Value(wl_pointer::Axis::HorizontalScroll) => {
                        state.scroll.axis_h += value
                    }
                    _ => {}
                }
                if state.pointer_version < 5 {
                    state.flush_scroll();
                }
            }
            wl_pointer::Event::AxisDiscrete { axis, discrete } => {
                state.scroll.has_steps = true;
                match axis {
                    WEnum::Value(wl_pointer::Axis::VerticalScroll) => {
                        state.scroll.steps_v += discrete as f64
                    }
                    WEnum::Value(wl_pointer::Axis::HorizontalScroll) => {
                        state.scroll.steps_h += discrete as f64
                    }
                    _ => {}
                }
            }
            wl_pointer::Event::AxisValue120 { axis, value120 } => {
                state.scroll.has_steps = true;
                match axis {
                    WEnum::Value(wl_pointer::Axis::VerticalScroll) => {
                        state.scroll.steps_v += value120 as f64 / 120.0
                    }
                    WEnum::Value(wl_pointer::Axis::HorizontalScroll) => {
                        state.scroll.steps_h += value120 as f64 / 120.0
                    }
                    _ => {}
                }
            }
            wl_pointer::Event::Frame => {
                state.flush_scroll();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for ViewState {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            for slot in &mut state.slots {
                if slot.buffer == *buffer {
                    slot.busy = false;
                }
            }
        }
    }
}

wayland_client::delegate_noop!(ViewState: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(ViewState: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(ViewState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(ViewState: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(ViewState: ignore wl_output::WlOutput);
wayland_client::delegate_noop!(ViewState: ignore wp_viewporter::WpViewporter);
wayland_client::delegate_noop!(ViewState: ignore wp_viewport::WpViewport);
wayland_client::delegate_noop!(ViewState: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
wayland_client::delegate_noop!(ViewState: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);

/// Create the window once the first frame told us the remote size.
fn create_window(
    state: &mut ViewState,
    qh: &QueueHandle<ViewState>,
    title: &str,
    fullscreen: bool,
) -> anyhow::Result<()> {
    let compositor = state
        .compositor
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("compositor lacks wl_compositor"))?;
    let wm_base = state
        .wm_base
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("compositor lacks xdg_wm_base"))?;

    let surface = compositor.create_surface(qh, ());
    let xdg_surf = wm_base.get_xdg_surface(&surface, qh, ());
    let toplevel = xdg_surf.get_toplevel(qh, ());
    toplevel.set_title(title.to_string());
    toplevel.set_app_id("bluecross-rd".to_string());
    if let Some(mgr) = &state.decoration_mgr {
        let deco = mgr.get_toplevel_decoration(&toplevel, qh, ());
        deco.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
    }
    if fullscreen {
        toplevel.set_fullscreen(None);
    }
    if let Some(vp) = &state.viewporter {
        state.viewport = Some(vp.get_viewport(&surface, qh, ()));
    } else {
        log::warn!("compositor lacks wp_viewporter; window scaling disabled");
    }
    surface.commit();

    state.surface = Some(surface);
    state.xdg_surface = Some(xdg_surf);
    state.toplevel = Some(toplevel);
    state.win_w = state.remote_w;
    state.win_h = state.remote_h;
    Ok(())
}

/// Blit the master framebuffer into a free slot and commit it.
fn try_commit(state: &mut ViewState, qh: &QueueHandle<ViewState>) -> anyhow::Result<()> {
    if !state.need_commit || !state.configured || state.surface.is_none() {
        return Ok(());
    }
    if state.remote_w == 0 || state.remote_h == 0 {
        return Ok(());
    }

    // Drop stale-sized slots (after a remote resolution change).
    state
        .slots
        .retain(|s| s.width == state.remote_w && s.height == state.remote_h);
    if state.slots.iter().all(|s| s.busy) {
        if state.slots.len() < 2 {
            let shm = state
                .shm
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("compositor lacks wl_shm"))?;
            state
                .slots
                .push(create_view_slot(shm, qh, state.remote_w, state.remote_h)?);
        } else {
            // Both buffers held by the compositor; retry on the next Release.
            return Ok(());
        }
    }

    let surface = state.surface.as_ref().expect("checked above").clone();
    let full = state.full_damage;
    let damage = std::mem::take(&mut state.accum_damage);
    let slot = state
        .slots
        .iter_mut()
        .find(|s| !s.busy)
        .expect("free slot ensured above");

    let dst = unsafe { std::slice::from_raw_parts_mut(slot.ptr, slot.size) };
    dst.copy_from_slice(&state.master);

    surface.attach(Some(&slot.buffer), 0, 0);
    if full || damage.is_empty() {
        surface.damage_buffer(0, 0, slot.width as i32, slot.height as i32);
    } else {
        for r in &damage {
            surface.damage_buffer(r.x as i32, r.y as i32, r.w as i32, r.h as i32);
        }
    }
    if let Some(vp) = &state.viewport {
        if state.win_w > 0 && state.win_h > 0 {
            vp.set_destination(state.win_w as i32, state.win_h as i32);
        }
    }
    surface.commit();
    slot.busy = true;
    state.full_damage = false;
    state.need_commit = false;
    Ok(())
}

fn apply_frame(state: &mut ViewState, update: FrameUpdate) {
    let resized = update.width != state.remote_w || update.height != state.remote_h;
    if resized {
        if !update.keyframe {
            // A non-keyframe with new dimensions cannot be applied; the next
            // keyframe will resynchronize.
            log::warn!("dropping non-keyframe frame with changed dimensions");
            return;
        }
        state.remote_w = update.width;
        state.remote_h = update.height;
        state.master = vec![0u8; (update.width * update.height) as usize * BPP];
        state.full_damage = true;
    }
    log::debug!(
        "applying frame: {}x{}, {} tile(s){}",
        update.width,
        update.height,
        update.tiles.len(),
        if update.keyframe { " (keyframe)" } else { "" }
    );
    for (rect, raw) in &update.tiles {
        encode::apply_tile(&mut state.master, state.remote_w, state.remote_h, rect, raw);
        if !state.full_damage {
            state.accum_damage.push(*rect);
        }
    }
    if update.keyframe {
        state.full_damage = true;
    }
    state.need_commit = true;
}

fn poll_fds(wl_fd: i32, pipe_fd: i32, timeout_ms: i32) -> (bool, bool) {
    let mut fds = [
        libc::pollfd {
            fd: wl_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: pipe_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let ret = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
    if ret <= 0 {
        return (false, false);
    }
    (fds[0].revents != 0, fds[1].revents != 0)
}

fn drain_pipe(fd: i32) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

pub fn run(config_path: &str, debug: bool) -> anyhow::Result<()> {
    let config = crate::config::load_rd_client_config(config_path)?;
    crate::daemon::setup_logging("rd-client", debug, true)?;
    log::info!("BlueCross rd-client starting");

    // Wake pipe: network thread writes, Wayland thread polls the read end.
    let mut pipe_fds = [0i32; 2];
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
        anyhow::bail!("pipe2 failed: {}", std::io::Error::last_os_error());
    }
    let pipe_read = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let pipe_write = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };

    let shared: SharedQueue = Arc::new(Mutex::new(VecDeque::new()));
    let (input_tx, input_rx) = mpsc::unbounded_channel::<Message>();

    // Connect to the compositor before spawning the network side so a missing
    // Wayland session fails fast.
    let conn = Connection::connect_to_env()
        .map_err(|e| anyhow::anyhow!("cannot connect to Wayland display ({})", e))?;
    let mut queue = conn.new_event_queue::<ViewState>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let net_config = config.clone();
    let net_shared = shared.clone();
    let net_thread = std::thread::spawn(move || {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                log::error!("failed to start network runtime: {}", e);
                return;
            }
        };
        rt.block_on(network_main(net_config, net_shared, pipe_write, input_rx));
    });

    let mut state = ViewState {
        compositor: None,
        shm: None,
        wm_base: None,
        seat: None,
        viewporter: None,
        decoration_mgr: None,
        keyboard: None,
        pointer: None,
        surface: None,
        xdg_surface: None,
        toplevel: None,
        viewport: None,
        configured: false,
        closed: false,
        win_w: 0,
        win_h: 0,
        remote_w: 0,
        remote_h: 0,
        master: Vec::new(),
        slots: Vec::new(),
        accum_damage: Vec::new(),
        full_damage: false,
        need_commit: false,
        input_tx,
        pressed_keys: HashSet::new(),
        pressed_buttons: HashSet::new(),
        scroll: ScrollAccum::default(),
        pointer_version: 0,
    };
    queue.roundtrip(&mut state)?;
    if let Some(seat) = &state.seat {
        state.pointer_version = seat.version();
    }

    let title = format!(
        "BlueCross RD — {}:{}",
        config.server_host, config.server_port
    );
    let mut exit_reason: Option<String> = None;

    while !state.closed {
        // Apply everything the network thread queued.
        loop {
            let ev = shared.lock().unwrap().pop_front();
            match ev {
                Some(NetToWl::Frame(update)) => {
                    apply_frame(&mut state, update);
                    if state.surface.is_none() && state.remote_w > 0 {
                        create_window(&mut state, &qh, &title, config.fullscreen)?;
                    }
                }
                Some(NetToWl::Disconnected(reason)) => {
                    exit_reason = Some(reason);
                }
                None => break,
            }
        }
        if let Some(reason) = &exit_reason {
            log::info!("Disconnected: {}", reason);
            break;
        }

        try_commit(&mut state, &qh)?;

        conn.flush().ok();
        queue.dispatch_pending(&mut state)?;
        if let Some(guard) = conn.prepare_read() {
            let wl_fd = guard.connection_fd().as_raw_fd();
            let (wl_ready, pipe_ready) = poll_fds(wl_fd, pipe_read.as_raw_fd(), 500);
            if wl_ready {
                let _ = guard.read();
            } else {
                drop(guard);
            }
            if pipe_ready {
                drain_pipe(pipe_read.as_raw_fd());
            }
        }
        queue.dispatch_pending(&mut state)?;
    }

    let user_closed = state.closed;
    // Dropping the state (and its input_tx) tells the network thread to exit.
    drop(state);
    let _ = net_thread.join();
    log::info!("BlueCross rd-client stopped");

    match exit_reason {
        Some(reason) if !user_closed => Err(anyhow::anyhow!("{}", reason)),
        _ => Ok(()),
    }
}
