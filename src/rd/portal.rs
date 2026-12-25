//! GNOME-compatible capture backend: xdg-desktop-portal ScreenCast + PipeWire.
//!
//! This is the sanctioned capture path on compositors without wlr-screencopy
//! (GNOME/Mutter). Flow: a D-Bus handshake with the portal yields a PipeWire
//! fd + stream node, then frames arrive as a PipeWire video stream.
//!
//! First run pops the portal's consent dialog once; the returned
//! `restore_token` is persisted (`persist_mode=2`) so every later start —
//! including systemd autostart — is dialog-free.
//!
//! PipeWire *pushes* frames, unlike wlr-screencopy's pull model, so ack
//! pacing is adapted: the process callback always overwrites the latest
//! frame, and each requested capture waits for a frame whose content
//! actually differs (client-side bounding-box diff stands in for
//! compositor damage).
//!
//! Links libpipewire — only compiled with the `portal-capture` feature
//! (dynamic .deb/.rpm builds; the static musl binary stays wlr-only).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::{properties::properties, spa};
use spa::pod::{ChoiceValue, Object as PodObject, Property, PropertyFlags, Value as PodValue};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use crate::rd::capture::{CaptureCmd, CapturedFrame};
use crate::rd::encode::{self, Rect, BPP};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

// --- Portal D-Bus handshake --------------------------------------------------

fn state_dir() -> PathBuf {
    let base = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        format!("{}/.local/state", home)
    });
    let dir = PathBuf::from(base).join("bluecross");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn restore_token_file() -> PathBuf {
    state_dir().join("portal-restore-token")
}

fn load_restore_token() -> Option<String> {
    std::fs::read_to_string(restore_token_file())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn save_restore_token(token: &str) {
    if let Err(e) = std::fs::write(restore_token_file(), token) {
        log::warn!("could not persist portal restore token: {}", e);
    }
}

struct PortalStream {
    fd: std::os::fd::OwnedFd,
    node_id: u32,
    /// The portal closes the screencast session when the D-Bus connection
    /// that created it goes away, so it must stay alive for the whole
    /// capture lifetime.
    _conn: Connection,
}

/// Wait for the portal Request's Response signal and return its results map.
fn wait_response(
    signals: &mut zbus::blocking::proxy::SignalIterator<'_>,
    what: &str,
) -> anyhow::Result<HashMap<String, OwnedValue>> {
    let msg = signals
        .next()
        .ok_or_else(|| anyhow::anyhow!("portal connection closed during {}", what))?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
    match code {
        0 => Ok(results),
        1 => anyhow::bail!(
            "screen sharing was cancelled in the portal dialog ({})",
            what
        ),
        _ => anyhow::bail!("portal request {} failed (response code {})", what, code),
    }
}

/// Build a Request proxy + signal stream for the *next* portal call. Must be
/// subscribed before the method call to avoid racing the response.
fn prepare_request<'a>(
    conn: &'a Connection,
    sender: &str,
    token: &str,
) -> anyhow::Result<zbus::blocking::proxy::SignalIterator<'a>> {
    let path = format!(
        "/org/freedesktop/portal/desktop/request/{}/{}",
        sender, token
    );
    let proxy: Proxy<'a> = Proxy::new(conn, PORTAL_DEST, path, "org.freedesktop.portal.Request")?;
    Ok(proxy.receive_signal("Response")?)
}

fn get_string(results: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let v = results.get(key)?;
    match &**v {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

/// Run the ScreenCast portal handshake, returning the PipeWire connection fd
/// and the stream node to consume.
fn portal_connect() -> anyhow::Result<PortalStream> {
    let conn = Connection::session()
        .map_err(|e| anyhow::anyhow!("cannot connect to the D-Bus session bus ({})", e))?;
    let sender = conn
        .unique_name()
        .ok_or_else(|| anyhow::anyhow!("no unique D-Bus name"))?
        .trim_start_matches(':')
        .replace('.', "_");

    let screencast: Proxy<'_> = Proxy::new(
        &conn,
        PORTAL_DEST,
        PORTAL_PATH,
        "org.freedesktop.portal.ScreenCast",
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "ScreenCast portal not available ({}). Is xdg-desktop-portal running?",
            e
        )
    })?;

    // CreateSession
    let mut signals = prepare_request(&conn, &sender, "bluecross_cs")?;
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::from("bluecross_cs"));
    opts.insert("session_handle_token", Value::from("bluecross_session"));
    screencast.call_method("CreateSession", &(opts,))?;
    let results = wait_response(&mut signals, "CreateSession")?;
    let session = get_string(&results, "session_handle")
        .ok_or_else(|| anyhow::anyhow!("portal returned no session handle"))?;
    let session_path = ObjectPath::try_from(session.as_str())?;

    // SelectSources: monitors, embedded cursor when supported, persistable.
    let cursor_modes: u32 = screencast
        .get_property("AvailableCursorModes")
        .unwrap_or(1u32);
    let cursor_mode: u32 = if cursor_modes & 2 != 0 { 2 } else { 1 };
    if cursor_mode != 2 {
        log::warn!("portal does not support embedded cursor; remote cursor will be invisible");
    }

    let mut signals = prepare_request(&conn, &sender, "bluecross_ss")?;
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::from("bluecross_ss"));
    opts.insert("types", Value::from(1u32)); // monitors
    opts.insert("multiple", Value::from(false));
    opts.insert("cursor_mode", Value::from(cursor_mode));
    opts.insert("persist_mode", Value::from(2u32)); // persist until revoked
    let saved_token = load_restore_token();
    if let Some(token) = &saved_token {
        opts.insert("restore_token", Value::from(token.as_str()));
    }
    screencast.call_method("SelectSources", &(&session_path, opts))?;
    wait_response(&mut signals, "SelectSources")?;

    // Start: pops the consent dialog on the very first run only.
    if saved_token.is_none() {
        log::info!(
            "No portal restore token yet: approve the screen sharing dialog once; \
             the choice is remembered for future starts"
        );
    }
    let mut signals = prepare_request(&conn, &sender, "bluecross_st")?;
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::from("bluecross_st"));
    screencast.call_method("Start", &(&session_path, "", opts))?;
    let results = wait_response(&mut signals, "Start")?;

    if let Some(token) = get_string(&results, "restore_token") {
        save_restore_token(&token);
    }

    // streams: a(ua{sv}) — take the first stream's PipeWire node id.
    let node_id = results
        .get("streams")
        .and_then(|v| match &**v {
            Value::Array(arr) => arr.iter().next().and_then(|item| match item {
                Value::Structure(s) => s.fields().first().and_then(|f| match f {
                    Value::U32(id) => Some(*id),
                    _ => None,
                }),
                _ => None,
            }),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("portal Start returned no streams"))?;

    let fd: zbus::zvariant::OwnedFd = screencast.call(
        "OpenPipeWireRemote",
        &(&session_path, HashMap::<&str, Value>::new()),
    )?;

    log::info!(
        "Portal screencast session ready (PipeWire node {})",
        node_id
    );
    Ok(PortalStream {
        fd: fd.into(),
        node_id,
        _conn: conn.clone(),
    })
}

// --- PipeWire stream consumption ----------------------------------------------

/// Latest-frame mailbox filled by the PipeWire thread.
#[derive(Default)]
struct SharedInner {
    width: u32,
    height: u32,
    /// spa video format (raw), valid once width > 0.
    format: u32,
    /// Raw frame bytes as delivered (per-row stride below).
    latest: Vec<u8>,
    stride: usize,
    seq: u64,
    dead: bool,
}

#[derive(Default)]
struct Shared {
    inner: Mutex<SharedInner>,
    cond: Condvar,
}

/// PipeWire stream user-data (shared by every listener callback): the frame
/// mailbox plus the per-fd mmap cache owned by add/remove/process callbacks.
struct PwData {
    shared: Arc<Shared>,
    mappings: HashMap<i64, (usize, usize)>,
}

impl Drop for PwData {
    fn drop(&mut self) {
        for (_, (ptr, len)) in self.mappings.drain() {
            unsafe { libc::munmap(ptr as *mut libc::c_void, len) };
        }
    }
}

/// Serialized SPA Buffers param constraining the stream to CPU-mappable
/// (MemFd/MemPtr) buffers. Without this the portal (both GNOME/Mutter and the
/// wlroots GBM path) may hand out DMA-BUF buffers, whose `data()` cannot be
/// mapped, so no frame ever reaches the process callback.
fn shm_buffers_param() -> Vec<u8> {
    let mask: i32 = (1 << spa::sys::SPA_DATA_MemPtr) | (1 << spa::sys::SPA_DATA_MemFd);
    let obj = PodValue::Object(PodObject {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![Property {
            key: spa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: PropertyFlags::empty(),
            value: PodValue::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags {
                    default: mask,
                    flags: vec![mask],
                },
            ))),
        }],
    });
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &obj)
        .expect("buffers pod serializes")
        .0
        .into_inner()
}

fn pw_thread(fd: std::os::fd::OwnedFd, node_id: u32, shared: Arc<Shared>) {
    let run = || -> anyhow::Result<()> {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&mainloop, None)?;
        let core = context.connect_fd_rc(fd, None)?;

        let stream = pw::stream::StreamBox::new(
            &core,
            "bluecross-rd",
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )?;

        let _listener = stream
            .add_local_listener_with_user_data(PwData {
                shared: shared.clone(),
                mappings: HashMap::new(),
            })
            .state_changed(|_, _, old, new| {
                log::debug!("PipeWire stream state: {:?} -> {:?}", old, new);
            })
            .param_changed(|_, ud, id, param| {
                let Some(param) = param else { return };
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Ok((mt, mst)) = spa::param::format_utils::parse_format(param) else {
                    return;
                };
                if mt != spa::param::format::MediaType::Video
                    || mst != spa::param::format::MediaSubtype::Raw
                {
                    return;
                }
                let mut info = spa::param::video::VideoInfoRaw::default();
                if info.parse(param).is_err() {
                    return;
                }
                let mut inner = ud.shared.inner.lock().unwrap();
                inner.width = info.size().width;
                inner.height = info.size().height;
                inner.format = info.format().as_raw();
                log::info!(
                    "PipeWire stream format: {:?} {}x{}",
                    info.format(),
                    inner.width,
                    inner.height
                );
            })
            // Map each buffer's memfd ourselves rather than trusting
            // MAP_BUFFERS: xdpw/Mutter reallocate buffers and MAP_BUFFERS can
            // leave `data()` pointing at an unmapped region (segfault). Cache
            // the mapping per fd; entries are cleaned up in `remove_buffer`.
            .add_buffer(|_, ud, buffer| {
                let raw = unsafe { &*(*buffer).buffer };
                if raw.n_datas == 0 {
                    return;
                }
                let d = unsafe { &*raw.datas };
                if d.type_ == spa::sys::SPA_DATA_MemFd && d.fd >= 0 {
                    let len = d.mapoffset as usize + d.maxsize as usize;
                    let ptr = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            len,
                            libc::PROT_READ,
                            libc::MAP_SHARED,
                            d.fd as libc::c_int,
                            0,
                        )
                    };
                    if ptr == libc::MAP_FAILED {
                        log::warn!("mmap of PipeWire buffer fd failed");
                    } else {
                        ud.mappings.insert(d.fd, (ptr as usize, len));
                    }
                }
            })
            .remove_buffer(|_, ud, buffer| {
                let raw = unsafe { &*(*buffer).buffer };
                if raw.n_datas == 0 {
                    return;
                }
                let d = unsafe { &*raw.datas };
                if let Some((ptr, len)) = ud.mappings.remove(&d.fd) {
                    unsafe { libc::munmap(ptr as *mut libc::c_void, len) };
                }
            })
            .process(|stream, ud| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let datas = buffer.datas_mut();
                let Some(data) = datas.first_mut() else { return };
                let raw = data.as_raw();
                let (fd, mapoffset, maxsize) =
                    (raw.fd, raw.mapoffset as usize, raw.maxsize as usize);
                let chunk = data.chunk();
                let (size, stride, offset) = (
                    chunk.size() as usize,
                    chunk.stride() as usize,
                    chunk.offset() as usize,
                );
                if size == 0 || offset + size > maxsize {
                    return;
                }
                let Some(&(base, _)) = ud.mappings.get(&fd) else {
                    // Not a mapped memfd buffer (e.g. DMA-BUF): can't read on CPU.
                    return;
                };
                let src = unsafe {
                    std::slice::from_raw_parts((base as *const u8).add(mapoffset + offset), size)
                };
                let mut inner = ud.shared.inner.lock().unwrap();
                if inner.seq == 0 {
                    log::debug!(
                        "first PipeWire buffer via mmap: fd={} size={} stride={} mapoffset={} offset={}",
                        fd, size, stride, mapoffset, offset
                    );
                }
                inner.latest.clear();
                inner.latest.extend_from_slice(src);
                inner.stride = stride;
                inner.seq += 1;
                drop(inner);
                ud.shared.cond.notify_all();
            })
            .register()?;

        // Offer the 32-bit RGB layouts we can convert; sizes/framerates open.
        let obj = spa::pod::object!(
            spa::utils::SpaTypes::ObjectParamFormat,
            spa::param::ParamType::EnumFormat,
            spa::pod::property!(
                spa::param::format::FormatProperties::MediaType,
                Id,
                spa::param::format::MediaType::Video
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::MediaSubtype,
                Id,
                spa::param::format::MediaSubtype::Raw
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                spa::param::video::VideoFormat::BGRx,
                spa::param::video::VideoFormat::BGRx,
                spa::param::video::VideoFormat::BGRA,
                spa::param::video::VideoFormat::RGBx,
                spa::param::video::VideoFormat::RGBA,
                // 24-bit fallbacks (e.g. software/pixman renderers)
                spa::param::video::VideoFormat::BGR,
                spa::param::video::VideoFormat::RGB,
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::VideoSize,
                Choice,
                Range,
                Rectangle,
                spa::utils::Rectangle {
                    width: 1920,
                    height: 1080
                },
                spa::utils::Rectangle {
                    width: 1,
                    height: 1
                },
                spa::utils::Rectangle {
                    width: 16384,
                    height: 16384
                }
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::VideoFramerate,
                Choice,
                Range,
                Fraction,
                spa::utils::Fraction { num: 60, denom: 1 },
                spa::utils::Fraction { num: 0, denom: 1 },
                spa::utils::Fraction {
                    num: 1000,
                    denom: 1
                }
            ),
        );
        let values: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(obj),
        )
        .map_err(|e| anyhow::anyhow!("failed to serialize format pod: {:?}", e))?
        .0
        .into_inner();
        // Constrain buffers to CPU-mappable shm at connect time (not via a
        // later update_params, which reallocates buffers that MAP_BUFFERS
        // then fails to map, yielding an unmapped pointer and a segfault).
        let buffers = shm_buffers_param();
        let mut params = [
            spa::pod::Pod::from_bytes(&values)
                .ok_or_else(|| anyhow::anyhow!("invalid format pod"))?,
            spa::pod::Pod::from_bytes(&buffers)
                .ok_or_else(|| anyhow::anyhow!("invalid buffers pod"))?,
        ];

        // No MAP_BUFFERS: buffers are mapped by hand in add_buffer so the
        // pointer is always valid (MAP_BUFFERS was unreliable across the
        // buffer reallocation the portal triggers).
        stream.connect(
            spa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT,
            &mut params,
        )?;

        mainloop.run();
        Ok(())
    };

    if let Err(e) = run() {
        log::error!("PipeWire capture thread failed: {:#}", e);
    }
    let mut inner = shared.inner.lock().unwrap();
    inner.dead = true;
    drop(inner);
    shared.cond.notify_all();
}

/// Convert a raw stride-packed frame in the negotiated spa format into
/// tightly packed wire XRGB8888 (B,G,R,X bytes). SPA video formats are named
/// in memory byte order, so BGRx/BGR match the wire layout directly and the
/// R-first variants need a channel swap.
fn convert_to_wire(inner: &SharedInner) -> anyhow::Result<Vec<u8>> {
    use spa::param::video::VideoFormat;
    let format = VideoFormat::from_raw(inner.format);
    let (src_bpp, swap_rb) = match format {
        VideoFormat::BGRx | VideoFormat::BGRA => (4usize, false),
        VideoFormat::RGBx | VideoFormat::RGBA => (4, true),
        VideoFormat::BGR => (3, false),
        VideoFormat::RGB => (3, true),
        other => anyhow::bail!("unsupported PipeWire video format {:?}", other),
    };
    let w = inner.width as usize;
    let h = inner.height as usize;
    let src_row_bytes = w * src_bpp;
    let row_bytes = w * BPP;
    let stride = if inner.stride > 0 {
        inner.stride
    } else {
        src_row_bytes
    };
    if inner.latest.len() < stride * (h - 1) + src_row_bytes {
        anyhow::bail!(
            "PipeWire frame too small: {} bytes for {}x{} stride {}",
            inner.latest.len(),
            w,
            h,
            stride
        );
    }
    let mut out = vec![0u8; row_bytes * h];
    for row in 0..h {
        let s = &inner.latest[row * stride..];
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
    if swap_rb {
        for px in out.as_chunks_mut::<BPP>().0 {
            px.swap(0, 2);
        }
    }
    Ok(out)
}

/// Entry point for the portal capture thread; same contract as
/// `capture::run_capture`.
pub fn run_capture(
    max_fps: u32,
    cmd_rx: std_mpsc::Receiver<CaptureCmd>,
    frame_tx: tokio::sync::mpsc::Sender<CapturedFrame>,
) -> anyhow::Result<()> {
    let portal = portal_connect()?;
    // Holds the D-Bus connection open; dropping it would end the screencast.
    let _portal_session = &portal;

    let shared = Arc::new(Shared::default());
    let pw_shared = shared.clone();
    let (fd, node_id) = (portal.fd.try_clone()?, portal.node_id);
    std::thread::spawn(move || pw_thread(fd, node_id, pw_shared));

    let min_interval = Duration::from_secs_f64(1.0 / max_fps as f64);
    let mut last_capture = Instant::now() - min_interval;
    let mut last_seq = 0u64;
    let mut prev: Option<(u32, u32, Vec<u8>)> = None;

    while let Ok(CaptureCmd::Frame { keyframe }) = cmd_rx.recv() {
        let elapsed = last_capture.elapsed();
        if elapsed < min_interval {
            std::thread::sleep(min_interval - elapsed);
        }
        last_capture = Instant::now();

        // Wait for a frame that produces visible change (or any frame for a
        // keyframe request), mirroring wlr's block-until-damage behavior.
        let frame = loop {
            let snapshot = {
                let mut inner = shared.inner.lock().unwrap();
                loop {
                    if inner.dead {
                        anyhow::bail!("PipeWire stream ended");
                    }
                    let have_any = inner.seq > 0 && inner.width > 0;
                    if have_any && (keyframe || inner.seq > last_seq) {
                        break;
                    }
                    let (guard, _) = shared
                        .cond
                        .wait_timeout(inner, Duration::from_millis(500))
                        .unwrap();
                    inner = guard;
                }
                last_seq = inner.seq;
                (inner.width, inner.height, convert_to_wire(&inner)?)
            };
            let (width, height, wire) = snapshot;

            let resized = prev
                .as_ref()
                .map(|(pw_, ph, _)| *pw_ != width || *ph != height)
                .unwrap_or(true);
            if keyframe || resized {
                prev = Some((width, height, wire.clone()));
                break CapturedFrame {
                    width,
                    height,
                    data: wire,
                    damage: vec![Rect::full(width, height)],
                    keyframe: true,
                };
            }

            let (_, _, prev_data) = prev.as_ref().expect("checked above");
            match encode::diff_bbox(prev_data, &wire, width, height) {
                Some(bbox) => {
                    prev = Some((width, height, wire.clone()));
                    break CapturedFrame {
                        width,
                        height,
                        data: wire,
                        damage: vec![bbox],
                        keyframe: false,
                    };
                }
                // Identical content (e.g. cursor-only stream metadata update):
                // keep waiting for real damage before answering this request.
                None => continue,
            }
        };

        if frame_tx.blocking_send(frame).is_err() {
            break;
        }
    }
    Ok(())
}
