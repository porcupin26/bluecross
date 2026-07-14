//! Frame tile encoding for the remote desktop stream.
//!
//! A frame is sent as a set of damaged rectangles ("tiles"), each compressed
//! independently with zstd (raw fallback when compression does not help).
//! Pixels are XRGB8888 little-endian (B,G,R,X byte order), tightly packed.
//!
//! Tile wire format (all integers big-endian, matching the protocol framing):
//! ```text
//! u32 x | u32 y | u32 w | u32 h | u8 codec | u32 raw_len | payload...
//! ```

pub const CODEC_RAW: u8 = 0;
pub const CODEC_ZSTD: u8 = 1;

/// Bytes per pixel on the wire (XRGB8888).
pub const BPP: usize = 4;

/// Fixed tile header size.
const TILE_HEADER: usize = 21;

/// Maximum raw (uncompressed) bytes per tile. Keeps every tile message far
/// below `protocol::MAX_PAYLOAD` even if compression expands, and bounds the
/// viewer's per-tile allocation.
pub const MAX_TILE_RAW: usize = 8 * 1024 * 1024;

/// Maximum number of damage rects sent per frame before collapsing to the
/// bounding box; more tiles than this means per-tile overhead dominates.
const MAX_RECTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            w: width,
            h: height,
        }
    }

    fn raw_len(&self) -> usize {
        self.w as usize * self.h as usize * BPP
    }

    /// Clamp to frame bounds; returns None if nothing remains.
    fn clamped(&self, width: u32, height: u32) -> Option<Rect> {
        let x = self.x.min(width);
        let y = self.y.min(height);
        let w = self.w.min(width - x);
        let h = self.h.min(height - y);
        if w == 0 || h == 0 {
            None
        } else {
            Some(Rect { x, y, w, h })
        }
    }

    fn bounding(a: &Rect, b: &Rect) -> Rect {
        let x1 = a.x.min(b.x);
        let y1 = a.y.min(b.y);
        let x2 = (a.x + a.w).max(b.x + b.w);
        let y2 = (a.y + a.h).max(b.y + b.h);
        Rect {
            x: x1,
            y: y1,
            w: x2 - x1,
            h: y2 - y1,
        }
    }
}

/// Normalize damage rects for sending: clamp to the frame, collapse to the
/// bounding box when there are too many, and split rects that would exceed
/// `MAX_TILE_RAW` into horizontal bands.
pub fn plan_tiles(rects: &[Rect], width: u32, height: u32) -> Vec<Rect> {
    let mut clamped: Vec<Rect> = rects
        .iter()
        .filter_map(|r| r.clamped(width, height))
        .collect();
    if clamped.is_empty() {
        return Vec::new();
    }
    if clamped.len() > MAX_RECTS {
        let bbox = clamped
            .iter()
            .skip(1)
            .fold(clamped[0], |acc, r| Rect::bounding(&acc, r));
        clamped = vec![bbox];
    }

    let mut out = Vec::with_capacity(clamped.len());
    for r in clamped {
        if r.raw_len() <= MAX_TILE_RAW {
            out.push(r);
            continue;
        }
        // Split into horizontal bands that each fit the raw cap.
        let max_rows = (MAX_TILE_RAW / (r.w as usize * BPP)).max(1) as u32;
        let mut y = r.y;
        while y < r.y + r.h {
            let rows = max_rows.min(r.y + r.h - y);
            out.push(Rect {
                x: r.x,
                y,
                w: r.w,
                h: rows,
            });
            y += rows;
        }
    }
    out
}

/// Extract `rect` from a tightly packed frame buffer (`width` pixels per row)
/// and encode it as a tile, compressing with zstd at `level` unless raw is
/// smaller.
pub fn encode_tile(frame: &[u8], width: u32, rect: &Rect, level: i32) -> Vec<u8> {
    let mut raw = Vec::with_capacity(rect.raw_len());
    let row_bytes = rect.w as usize * BPP;
    for row in 0..rect.h as usize {
        let start = ((rect.y as usize + row) * width as usize + rect.x as usize) * BPP;
        raw.extend_from_slice(&frame[start..start + row_bytes]);
    }

    let compressed = zstd::bulk::compress(&raw, level).unwrap_or_default();
    let (codec, payload) = if !compressed.is_empty() && compressed.len() < raw.len() {
        (CODEC_ZSTD, compressed)
    } else {
        (CODEC_RAW, raw.clone())
    };

    let mut out = Vec::with_capacity(TILE_HEADER + payload.len());
    out.extend_from_slice(&rect.x.to_be_bytes());
    out.extend_from_slice(&rect.y.to_be_bytes());
    out.extend_from_slice(&rect.w.to_be_bytes());
    out.extend_from_slice(&rect.h.to_be_bytes());
    out.push(codec);
    out.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    out
}

/// Decode a tile message payload into its rect and raw pixel data.
pub fn decode_tile(bin: &[u8]) -> anyhow::Result<(Rect, Vec<u8>)> {
    if bin.len() < TILE_HEADER {
        anyhow::bail!("tile too short: {} bytes", bin.len());
    }
    let be32 = |o: usize| u32::from_be_bytes([bin[o], bin[o + 1], bin[o + 2], bin[o + 3]]);
    let rect = Rect {
        x: be32(0),
        y: be32(4),
        w: be32(8),
        h: be32(12),
    };
    let codec = bin[16];
    let raw_len = be32(17) as usize;
    if raw_len > MAX_TILE_RAW {
        anyhow::bail!(
            "tile raw length {} exceeds maximum {}",
            raw_len,
            MAX_TILE_RAW
        );
    }
    if rect.raw_len() != raw_len {
        anyhow::bail!(
            "tile raw length {} does not match rect {}x{}",
            raw_len,
            rect.w,
            rect.h
        );
    }
    let payload = &bin[TILE_HEADER..];
    let raw = match codec {
        CODEC_RAW => {
            if payload.len() != raw_len {
                anyhow::bail!("raw tile payload length mismatch");
            }
            payload.to_vec()
        }
        CODEC_ZSTD => {
            let out = zstd::bulk::decompress(payload, raw_len)?;
            if out.len() != raw_len {
                anyhow::bail!("zstd tile decompressed to unexpected length");
            }
            out
        }
        other => anyhow::bail!("unknown tile codec {}", other),
    };
    Ok((rect, raw))
}

/// Copy decoded tile pixels into a tightly packed frame buffer.
pub fn apply_tile(frame: &mut [u8], width: u32, height: u32, rect: &Rect, raw: &[u8]) {
    if rect.x + rect.w > width || rect.y + rect.h > height {
        log::warn!("dropping out-of-bounds tile {:?}", rect);
        return;
    }
    let row_bytes = rect.w as usize * BPP;
    for row in 0..rect.h as usize {
        let dst = ((rect.y as usize + row) * width as usize + rect.x as usize) * BPP;
        let src = row * row_bytes;
        frame[dst..dst + row_bytes].copy_from_slice(&raw[src..src + row_bytes]);
    }
}

/// Bounding box of differing pixels between two equally-sized frames, or
/// `None` when identical. Used by capture backends that receive pushed frames
/// without compositor damage information (portal/PipeWire): row-level slice
/// compares find the vertical span, then only the changed rows are scanned
/// per-pixel for the horizontal span.
#[cfg_attr(not(feature = "portal-capture"), allow(dead_code))]
pub fn diff_bbox(prev: &[u8], cur: &[u8], width: u32, height: u32) -> Option<Rect> {
    debug_assert_eq!(prev.len(), cur.len());
    let row_bytes = width as usize * BPP;
    fn row(buf: &[u8], y: usize, row_bytes: usize) -> &[u8] {
        &buf[y * row_bytes..(y + 1) * row_bytes]
    }

    let top = (0..height as usize).find(|&y| row(prev, y, row_bytes) != row(cur, y, row_bytes))?;
    let bottom = (top..height as usize)
        .rev()
        .find(|&y| row(prev, y, row_bytes) != row(cur, y, row_bytes))
        .unwrap_or(top);

    let mut left = width as usize;
    let mut right = 0usize;
    for y in top..=bottom {
        let (p, c) = (row(prev, y, row_bytes), row(cur, y, row_bytes));
        if let Some(x) = (0..left).find(|&x| p[x * BPP..(x + 1) * BPP] != c[x * BPP..(x + 1) * BPP])
        {
            left = x;
        }
        if let Some(x) = (right.max(1)..width as usize)
            .rev()
            .find(|&x| p[x * BPP..(x + 1) * BPP] != c[x * BPP..(x + 1) * BPP])
        {
            right = right.max(x);
        }
    }
    // The row compares guarantee at least one differing pixel in the span.
    let right = right.max(left);
    Some(Rect {
        x: left as u32,
        y: top as u32,
        w: (right - left + 1) as u32,
        h: (bottom - top + 1) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_frame(width: u32, height: u32) -> Vec<u8> {
        let mut frame = vec![0u8; (width * height) as usize * BPP];
        for (i, b) in frame.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        frame
    }

    #[test]
    fn tile_roundtrip() {
        let (w, h) = (64u32, 48u32);
        let frame = test_frame(w, h);
        let rect = Rect {
            x: 10,
            y: 5,
            w: 30,
            h: 20,
        };
        let tile = encode_tile(&frame, w, &rect, 3);
        let (drect, raw) = decode_tile(&tile).unwrap();
        assert_eq!(drect, rect);

        let mut out = vec![0u8; frame.len()];
        apply_tile(&mut out, w, h, &drect, &raw);
        for row in 0..rect.h as usize {
            let start = ((rect.y as usize + row) * w as usize + rect.x as usize) * BPP;
            let len = rect.w as usize * BPP;
            assert_eq!(&out[start..start + len], &frame[start..start + len]);
        }
    }

    #[test]
    fn compressible_content_uses_zstd() {
        let (w, h) = (128u32, 128u32);
        let frame = vec![7u8; (w * h) as usize * BPP];
        let tile = encode_tile(&frame, w, &Rect::full(w, h), 3);
        assert_eq!(tile[16], CODEC_ZSTD);
        assert!(tile.len() < frame.len() / 10);
        let (_, raw) = decode_tile(&tile).unwrap();
        assert_eq!(raw, frame);
    }

    #[test]
    fn diff_bbox_finds_changed_region() {
        let (w, h) = (32u32, 16u32);
        let a = test_frame(w, h);
        let mut b = a.clone();
        assert_eq!(diff_bbox(&a, &b, w, h), None);

        // Change two pixels: (3,2) and (20,9) — bbox spans both.
        for (x, y) in [(3usize, 2usize), (20, 9)] {
            let off = (y * w as usize + x) * BPP;
            b[off] ^= 0xff;
        }
        assert_eq!(
            diff_bbox(&a, &b, w, h),
            Some(Rect {
                x: 3,
                y: 2,
                w: 18,
                h: 8
            })
        );

        // Single changed pixel at the origin.
        let mut c = a.clone();
        c[0] ^= 0xff;
        assert_eq!(
            diff_bbox(&a, &c, w, h),
            Some(Rect {
                x: 0,
                y: 0,
                w: 1,
                h: 1
            })
        );
    }

    #[test]
    fn plan_clamps_merges_and_splits() {
        // Out-of-bounds rects are clamped away or trimmed.
        let planned = plan_tiles(
            &[Rect {
                x: 90,
                y: 0,
                w: 50,
                h: 10,
            }],
            100,
            100,
        );
        assert_eq!(
            planned,
            vec![Rect {
                x: 90,
                y: 0,
                w: 10,
                h: 10
            }]
        );

        // Too many rects collapse to a bounding box.
        let many: Vec<Rect> = (0..20)
            .map(|i| Rect {
                x: i,
                y: i,
                w: 1,
                h: 1,
            })
            .collect();
        let planned = plan_tiles(&many, 100, 100);
        assert_eq!(
            planned,
            vec![Rect {
                x: 0,
                y: 0,
                w: 20,
                h: 20
            }]
        );

        // A huge rect splits into bands under the raw cap.
        let big = Rect::full(3840, 2160);
        let planned = plan_tiles(&[big], 3840, 2160);
        assert!(planned.len() > 1);
        assert!(planned.iter().all(|r| r.raw_len() <= MAX_TILE_RAW));
        let total: usize = planned.iter().map(|r| r.raw_len()).sum();
        assert_eq!(total, big.raw_len());
    }
}
