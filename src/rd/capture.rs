//! Wayland screen capture via the wlr-screencopy protocol.
//!
//! Runs on a dedicated thread that owns the Wayland connection. Frames are
//! captured on request (ack-gated by the network side) with
//! `copy_with_damage`, so the compositor blocks the copy until something on
//! screen actually changed — no polling, no idle traffic.
//!
//! Requires `zwlr_screencopy_manager_v1` version >= 3 (wlroots-family
//! compositors: Sway, Hyprland, labwc, cage, ...). GNOME/Mutter does not
//! implement this protocol.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use crate::rd::encode::{Rect, BPP};

pub enum CaptureCmd {
    /// Capture the next frame. `keyframe` forces an immediate full-frame copy
    /// instead of waiting for damage.
    Frame { keyframe: bool },
}

pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// Tightly packed XRGB8888 little-endian pixels.
    pub data: Vec<u8>,
    /// Damaged regions; the whole frame for keyframes.
    pub damage: Vec<Rect>,
    pub keyframe: bool,
}

struct OutputEntry {
    output: wl_output::WlOutput,
    name: Option<String>,
}

/// One mmap'd wl_shm buffer the compositor copies frames into.
struct ShmSlot {
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    ptr: *mut u8,
    size: usize,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    _fd: OwnedFd,
}

impl Drop for ShmSlot {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.size);
        }
    }
}

#[derive(Default)]
struct PendingFrame {
    /// shm formats offered via `buffer` events: (format, w, h, stride).
    offers: Vec<(wl_shm::Format, u32, u32, u32)>,
    buffer_done: bool,
    y_invert: bool,
    damage: Vec<Rect>,
    ready: bool,
    failed: bool,
}

struct CapState {
    shm: Option<wl_shm::WlShm>,
    manager: Option<(ZwlrScreencopyManagerV1, u32)>,
    outputs: Vec<OutputEntry>,
    pending: PendingFrame,
}

impl Dispatch<wl_registry::WlRegistry, ()> for CapState {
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
                "wl_shm" => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                }
                "wl_output" => {
                    let output =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                    state.outputs.push(OutputEntry { output, name: None });
                }
                "zwlr_screencopy_manager_v1" => {
                    let v = version.min(3);
                    let mgr = registry.bind::<ZwlrScreencopyManagerV1, _, _>(name, v, qh, ());
                    state.manager = Some((mgr, v));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for CapState {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            for entry in &mut state.outputs {
                if entry.output == *output {
                    entry.name = Some(name);
                    break;
                }
            }
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for CapState {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => match format {
                WEnum::Value(f) => state.pending.offers.push((f, width, height, stride)),
                WEnum::Unknown(raw) => {
                    log::debug!("ignoring unknown shm format {:#x}", raw);
                }
            },
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                state.pending.buffer_done = true;
            }
            zwlr_screencopy_frame_v1::Event::Flags {
                flags: WEnum::Value(f),
            } => {
                state.pending.y_invert = f.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            zwlr_screencopy_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                state.pending.damage.push(Rect {
                    x,
                    y,
                    w: width,
                    h: height,
                });
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.pending.ready = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.pending.failed = true;
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(CapState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(CapState: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(CapState: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(CapState: ignore ZwlrScreencopyManagerV1);

fn create_shm_slot(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<CapState>,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
) -> anyhow::Result<ShmSlot> {
    let size = stride as usize * height as usize;
    let fd = unsafe {
        let raw = libc::memfd_create(c"bluecross-rd".as_ptr(), libc::MFD_CLOEXEC);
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
        format,
        qh,
        (),
    );
    Ok(ShmSlot {
        pool,
        buffer,
        ptr: ptr as *mut u8,
        size,
        width,
        height,
        stride,
        format,
        _fd: fd,
    })
}

/// Preference order for offered shm formats. 32-bit formats are cheapest to
/// convert; 24-bit formats (offered e.g. by wlroots' pixman/headless renderer)
/// are repacked pixel by pixel.
fn format_rank(f: wl_shm::Format) -> Option<u8> {
    match f {
        wl_shm::Format::Xrgb8888 => Some(0),
        wl_shm::Format::Argb8888 => Some(1),
        wl_shm::Format::Xbgr8888 => Some(2),
        wl_shm::Format::Abgr8888 => Some(3),
        wl_shm::Format::Rgb888 => Some(4),
        wl_shm::Format::Bgr888 => Some(5),
        _ => None,
    }
}

/// Bytes per pixel in the compositor's buffer for a supported format.
fn format_bpp(f: wl_shm::Format) -> usize {
    match f {
        wl_shm::Format::Rgb888 | wl_shm::Format::Bgr888 => 3,
        _ => 4,
    }
}

fn needs_rb_swap(f: wl_shm::Format) -> bool {
    // wl_shm formats are little-endian packed, so in memory:
    //   xrgb8888/argb8888 -> B,G,R,X (matches the wire format)
    //   xbgr8888/abgr8888 -> R,G,B,X
    //   rgb888            -> B,G,R
    //   bgr888            -> R,G,B
    matches!(
        f,
        wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 | wl_shm::Format::Bgr888
    )
}

/// Copy the shm buffer out into a tightly packed XRGB8888 vec, handling
/// stride, y-inversion, channel order and 24->32 bit expansion.
fn extract_pixels(slot: &ShmSlot, y_invert: bool) -> Vec<u8> {
    let w = slot.width as usize;
    let h = slot.height as usize;
    let src_bpp = format_bpp(slot.format);
    let row_bytes = w * BPP;
    let mut out = vec![0u8; row_bytes * h];
    let src = unsafe { std::slice::from_raw_parts(slot.ptr, slot.size) };
    for row in 0..h {
        let src_row = if y_invert { h - 1 - row } else { row };
        let s = &src[src_row * slot.stride as usize..];
        let d = &mut out[row * row_bytes..(row + 1) * row_bytes];
        if src_bpp == BPP {
            d.copy_from_slice(&s[..row_bytes]);
        } else {
            for (dst_px, src_px) in d
                .as_chunks_mut::<BPP>()
                .0
                .iter_mut()
                .zip(s.chunks_exact(src_bpp))
            {
                dst_px[..3].copy_from_slice(&src_px[..3]);
                dst_px[3] = 0;
            }
        }
    }
    if needs_rb_swap(slot.format) {
        for px in out.as_chunks_mut::<BPP>().0 {
            px.swap(0, 2);
        }
    }
    out
}

struct Capturer {
    conn: Connection,
    queue: wayland_client::EventQueue<CapState>,
    qh: QueueHandle<CapState>,
    state: CapState,
    manager: ZwlrScreencopyManagerV1,
    output: wl_output::WlOutput,
    slot: Option<ShmSlot>,
}

impl Capturer {
    fn dispatch_until(&mut self, cond: impl Fn(&PendingFrame) -> bool) -> anyhow::Result<()> {
        while !cond(&self.state.pending) && !self.state.pending.failed {
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        Ok(())
    }

    fn capture(&mut self, mut keyframe: bool) -> anyhow::Result<CapturedFrame> {
        self.state.pending = PendingFrame::default();
        let frame = self.manager.capture_output(1, &self.output, &self.qh, ());
        self.conn.flush()?;

        self.dispatch_until(|p| p.buffer_done)?;
        if self.state.pending.failed {
            frame.destroy();
            anyhow::bail!("compositor reported screencopy failure (buffer negotiation)");
        }

        let offer = self
            .state
            .pending
            .offers
            .iter()
            .filter_map(|&(f, w, h, s)| format_rank(f).map(|r| (r, f, w, h, s)))
            .min_by_key(|&(r, ..)| r)
            .map(|(_, f, w, h, s)| (f, w, h, s));
        let Some((format, width, height, stride)) = offer else {
            let offered: Vec<String> = self
                .state
                .pending
                .offers
                .iter()
                .map(|(f, ..)| format!("{:?}", f))
                .collect();
            frame.destroy();
            anyhow::bail!(
                "no supported shm format offered (need xrgb8888/argb8888/xbgr8888/abgr8888, \
                 compositor offered: [{}])",
                offered.join(", ")
            );
        };

        // (Re)allocate the shm buffer on first use or when the output changed.
        let need_alloc = match &self.slot {
            Some(s) => {
                s.width != width || s.height != height || s.stride != stride || s.format != format
            }
            None => true,
        };
        if need_alloc {
            let shm = self
                .state
                .shm
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("compositor lacks wl_shm"))?;
            self.slot = Some(create_shm_slot(
                shm, &self.qh, width, height, stride, format,
            )?);
            keyframe = true;
        }
        let buffer = self
            .slot
            .as_ref()
            .expect("slot allocated above")
            .buffer
            .clone();

        if keyframe {
            frame.copy(&buffer);
        } else {
            frame.copy_with_damage(&buffer);
        }
        self.conn.flush()?;

        self.dispatch_until(|p| p.ready)?;
        if self.state.pending.failed {
            frame.destroy();
            // Output likely changed mid-frame (mode switch, output gone).
            anyhow::bail!("compositor reported screencopy failure (copy)");
        }

        let slot = self.slot.as_ref().expect("slot allocated above");
        let data = extract_pixels(slot, self.state.pending.y_invert);
        let damage = if keyframe || self.state.pending.damage.is_empty() {
            vec![Rect::full(width, height)]
        } else {
            std::mem::take(&mut self.state.pending.damage)
        };
        frame.destroy();
        self.conn.flush()?;

        Ok(CapturedFrame {
            width,
            height,
            data,
            damage,
            keyframe,
        })
    }
}

/// Quick probe: does the compositor we can reach offer wlr-screencopy >= v3?
/// Used for automatic backend selection; failures (no Wayland at all) are
/// reported as unavailable.
pub fn wlr_available() -> bool {
    let Ok(conn) = Connection::connect_to_env() else {
        return false;
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = CapState {
        shm: None,
        manager: None,
        outputs: Vec::new(),
        pending: PendingFrame::default(),
    };
    if queue.roundtrip(&mut state).is_err() {
        return false;
    }
    matches!(state.manager, Some((_, v)) if v >= 3)
}

/// Entry point for the capture thread. Blocks on `cmd_rx`; sends captured
/// frames into `frame_tx`. Returns when the command channel closes or on a
/// fatal Wayland error.
pub fn run_capture(
    output_name: String,
    max_fps: u32,
    cmd_rx: std_mpsc::Receiver<CaptureCmd>,
    frame_tx: tokio::sync::mpsc::Sender<CapturedFrame>,
) -> anyhow::Result<()> {
    let conn = Connection::connect_to_env().map_err(|e| {
        anyhow::anyhow!(
            "cannot connect to Wayland display ({}). rd-server must run inside a Wayland \
             session; on a headless machine start one first (e.g. WLR_BACKEND=headless sway)",
            e
        )
    })?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let display = conn.display();
    display.get_registry(&qh, ());

    let mut state = CapState {
        shm: None,
        manager: None,
        outputs: Vec::new(),
        pending: PendingFrame::default(),
    };
    // Two roundtrips: one for globals, one for wl_output name events.
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let Some((manager, mgr_version)) = state.manager.take() else {
        anyhow::bail!(
            "compositor does not support zwlr_screencopy_manager_v1. The rd-server needs a \
             wlroots-family compositor (Sway, Hyprland, labwc, cage, ...); GNOME is not supported"
        );
    };
    if mgr_version < 3 {
        anyhow::bail!(
            "zwlr_screencopy_manager_v1 version {} is too old (need >= 3)",
            mgr_version
        );
    }

    let output = if output_name.is_empty() {
        state
            .outputs
            .first()
            .map(|e| e.output.clone())
            .ok_or_else(|| anyhow::anyhow!("no Wayland outputs found"))?
    } else {
        state
            .outputs
            .iter()
            .find(|e| e.name.as_deref() == Some(output_name.as_str()))
            .map(|e| e.output.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "output '{}' not found (available: {})",
                    output_name,
                    state
                        .outputs
                        .iter()
                        .filter_map(|e| e.name.as_deref())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?
    };
    log::info!(
        "Screen capture ready (wlr-screencopy v{}, {} output(s))",
        mgr_version,
        state.outputs.len()
    );

    let mut capturer = Capturer {
        conn,
        queue,
        qh,
        state,
        manager,
        output,
        slot: None,
    };

    let min_interval = Duration::from_secs_f64(1.0 / max_fps as f64);
    let mut last_capture = Instant::now() - min_interval;

    while let Ok(CaptureCmd::Frame { keyframe }) = cmd_rx.recv() {
        // FPS cap: ack-gating already paces to the network, this only bounds
        // the capture rate on a fast local link.
        let elapsed = last_capture.elapsed();
        if elapsed < min_interval {
            std::thread::sleep(min_interval - elapsed);
        }
        last_capture = Instant::now();

        let frame = capturer.capture(keyframe)?;
        if frame_tx.blocking_send(frame).is_err() {
            break;
        }
    }
    Ok(())
}
