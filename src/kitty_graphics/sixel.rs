//! Opt-in host-side SIXEL rendering. Pane programs continue to use Kitty.
//! Only the final, occlusion-clipped placements enter this module.
use super::{
    clipped_placement, image_signature, ClippedPlacement, HostCellSize, HostPlacement,
    ImageSignature,
};
use crate::protocol::FrameData;
use std::borrow::Cow;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const MAX_EDGE: usize = 8192;
const MAX_OUTPUT_PIXELS: usize = 4 * 1024 * 1024;
const MAX_DECODE: usize = 64 * 1024 * 1024;
const MAX_BYTES: usize = 24 * 1024 * 1024;

// One host terminal per client process. All endpoint handshakes and the
// compositor must agree on the output protocol throughout the attachment.
static ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_enabled(enabled: bool) {
    ACTIVE.store(enabled, Ordering::Release);
}

pub(crate) fn enabled() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    image: ImageSignature,
    clip: ClippedPlacement,
    cell: HostCellSize,
    z: i32,
}

#[derive(Clone, Debug)]
pub(crate) struct Tile {
    stamp: Stamp,
    data: Arc<[u8]>,
}

pub(super) fn collect(placements: &[HostPlacement]) -> Vec<Tile> {
    let mut tiles: Vec<_> = placements
        .iter()
        .filter_map(|p| {
            let (clip, format) = clipped_placement(p)?;
            Some(Tile {
                stamp: Stamp {
                    image: image_signature(p, format),
                    clip,
                    cell: p.cell_size,
                    z: p.placement.z,
                },
                data: p.raw_data.clone()?,
            })
        })
        .collect();
    // Unicode placeholder images often arrive as one placement per text row,
    // in a different order per scene. Coalesce contiguous strips of one asset.
    tiles.sort_by_key(|t| (t.stamp.z, t.stamp.clip.x, t.stamp.clip.y));
    tiles.dedup_by(|next, prior| {
        let a = &mut prior.stamp.clip;
        let b = next.stamp.clip;
        if !Arc::ptr_eq(&prior.data, &next.data)
            || prior.stamp.image != next.stamp.image
            || prior.stamp.z != next.stamp.z
            || prior.stamp.cell != next.stamp.cell
            || a.x != b.x
            || a.cols != b.cols
            || a.x_offset != b.x_offset
            || a.y_offset != 0
            || b.y_offset != 0
            || u32::from(a.y) + a.rows != u32::from(b.y)
            || a.source_x != b.source_x
            || a.source_width != b.source_width
            // The VT rounds both the starting row and the row height down.
            // A one-pixel gap is part of this contiguous source slice.
            || b.source_y.checked_sub(a.source_y).and_then(|delta| delta.checked_sub(a.source_height)).is_none_or(|gap|gap > 1)
            || b.source_y
                .checked_add(b.source_height)
                .is_none_or(|end| end > next.stamp.image.image_height)
            || (a.rows + b.rows).saturating_mul(next.stamp.cell.height_px) > MAX_EDGE as u32
        {
            return false;
        }
        a.rows += b.rows;
        a.source_height = (b.source_y + b.source_height) - a.source_y;
        true
    });
    tiles
}

impl Stamp {
    fn fits(&self, frame: &FrameData) -> bool {
        let c = self.clip;
        u32::from(c.x) + c.cols <= u32::from(frame.width)
            && u32::from(c.y) + c.rows <= u32::from(frame.height)
    }

    fn touched(&self, a: &FrameData, b: &FrameData) -> bool {
        let c = self.clip;
        (0..c.rows as usize).any(|row| {
            let start = (c.y as usize + row) * b.width as usize + c.x as usize;
            let range = start..start + c.cols as usize;
            a.cells.get(range.clone()) != b.cells.get(range)
        })
    }
}

/// SIXEL has no delete-by-id. Restore the underlying text on removal, replacement,
/// or movement. Unrelated changes (e.g. a spinner) must not re-upload the image.
pub(crate) fn prepare(
    previous: &[Stamp],
    tiles: &mut Vec<Tile>,
    old: Option<&FrameData>,
    frame: &FrameData,
    repaint: &mut bool,
) -> Vec<Stamp> {
    tiles.retain(|t| t.stamp.fits(frame));
    let next: Vec<_> = tiles.iter().map(|t| t.stamp).collect();
    let changed = previous != next;
    *repaint |= changed && !previous.is_empty();
    if !changed
        && !*repaint
        && old.is_some_and(|a| {
            a.width == frame.width
                && a.height == frame.height
                && !next.iter().any(|stamp| stamp.touched(a, frame))
        })
    {
        tiles.clear();
    }
    next
}

struct Pixels<'a> {
    bytes: Cow<'a, [u8]>,
    channels: usize,
}

impl Tile {
    fn pixels(&self) -> Option<Pixels<'_>> {
        let img = self.stamp.image;
        let len = (img.image_width as usize).checked_mul(img.image_height as usize)?;
        if len == 0 || len > MAX_DECODE / 4 || self.data.len() != img.data_len {
            return None;
        }
        if matches!(img.format_code, 24 | 32) {
            let channels = img.format_code as usize / 8;
            return (self.data.len() == len * channels).then_some(Pixels {
                bytes: Cow::Borrowed(&self.data),
                channels,
            });
        }
        if img.format_code != 100 {
            return None;
        }
        let mut decoder =
            png::Decoder::new_with_limits(&self.data[..], png::Limits { bytes: MAX_DECODE });
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().ok()?;
        let info = reader.info();
        if info.width != img.image_width
            || info.height != img.image_height
            || info.animation_control.is_some()
            || reader.output_buffer_size() > MAX_DECODE
        {
            return None;
        }
        let mut bytes = vec![0; reader.output_buffer_size()];
        let output = reader.next_frame(&mut bytes).ok()?;
        let channels = output.color_type.samples();
        if output.buffer_size() != len * channels {
            return None;
        }
        Some(Pixels {
            bytes: Cow::Owned(bytes),
            channels,
        })
    }
}

// 216 RGB cube colours plus a 40-step grey ramp. Register numbers stay below 256.
fn index(pixel: &[u8]) -> Option<usize> {
    let (r, g, b, a) = match pixel {
        [v] => (*v, *v, *v, 255),
        [v, a] => (*v, *v, *v, *a),
        [r, g, b] => (*r, *g, *b, 255),
        [r, g, b, a] => (*r, *g, *b, *a),
        _ => return None,
    };
    if a < 128 {
        return None;
    }
    let q = |v: u8| (usize::from(v) + 25) / 51;
    Some(if r == g && g == b {
        216 + (usize::from(r) * 39 + 127) / 255
    } else {
        36 * q(r) + 6 * q(g) + q(b)
    })
}

fn palette(i: usize) -> (usize, usize, usize) {
    if i >= 216 {
        let grey = ((i - 216) * 100 + 19) / 39;
        (grey, grey, grey)
    } else {
        (i / 36 * 20, i / 6 % 6 * 20, i % 6 * 20)
    }
}

fn run(out: &mut Vec<u8>, bits: u8, n: usize) {
    if n >= 4 {
        let _ = write!(out, "!{n}");
        out.push(63 + bits);
    } else {
        out.resize(out.len() + n, 63 + bits);
    }
}

fn raster(tile: &Tile, pixels: Pixels<'_>, w: usize, h: usize, limit: usize) -> Option<Vec<u8>> {
    let stamp = tile.stamp;
    let c = stamp.clip;
    let ox = c.x_offset as usize;
    let oy = c.y_offset as usize;
    let mut out = Vec::new();
    write!(
        out,
        "\x1b[{};{}H\x1bP0;1;0q\"1;1;{w};{h}",
        u32::from(c.y) + 1,
        u32::from(c.x) + 1
    )
    .ok()?;
    let mut masks = vec![0u8; 256 * w];
    let mut defined = [false; 256];
    let mut used = Vec::new();
    let mut end = [0usize; 256];
    for row in (0..h).step_by(6) {
        if row > 0 {
            out.push(b'-');
        }
        for y in row.max(oy)..(row + 6).min(h) {
            let sy = c.source_y as usize + (y - oy) * c.source_height as usize / (h - oy);
            for x in ox..w {
                let sx = c.source_x as usize + (x - ox) * c.source_width as usize / (w - ox);
                let pos = (sy * stamp.image.image_width as usize + sx) * pixels.channels;
                if let Some(i) = index(&pixels.bytes[pos..pos + pixels.channels]) {
                    if end[i] == 0 {
                        used.push(i);
                    }
                    end[i] = end[i].max(x + 1);
                    masks[i * w + x] |= 1 << (y - row);
                }
            }
        }
        for (plane, i) in used.drain(..).enumerate() {
            if plane > 0 {
                out.push(b'$');
            }
            write!(out, "#{i}").ok()?;
            if !defined[i] {
                let (r, g, b) = palette(i);
                write!(out, ";2;{r};{g};{b}").ok()?;
                defined[i] = true;
            }
            let line = &mut masks[w * i..w * i + end[i]];
            let mut start = 0;
            for x in 1..=line.len() {
                if x == line.len() || line[x] != line[start] {
                    run(&mut out, line[start], x - start);
                    start = x;
                }
            }
            if out.len() + 2 > limit {
                return None;
            }
            line.fill(0);
            end[i] = 0;
        }
    }
    out.extend_from_slice(b"\x1b\\");
    (out.len() <= limit).then_some(out)
}

pub(crate) fn write_tiles(writer: &mut impl Write, tiles: &[Tile]) -> io::Result<()> {
    let mut remaining = MAX_OUTPUT_PIXELS;
    let mut bytes = MAX_BYTES;
    let mut decode_budget = 2 * MAX_DECODE;
    for tile in tiles {
        let s = tile.stamp;
        let c = s.clip;
        let w = c.cols.saturating_mul(s.cell.width_px) as usize;
        let h = c.rows.saturating_mul(s.cell.height_px) as usize;
        if w > MAX_EDGE
            || h > MAX_EDGE
            || w * h > remaining
            || w <= c.x_offset as usize
            || h <= c.y_offset as usize
            || c.source_width == 0
            || c.source_height == 0
            || c.source_x
                .checked_add(c.source_width)
                .is_none_or(|x| x > s.image.image_width)
            || c.source_y
                .checked_add(c.source_height)
                .is_none_or(|y| y > s.image.image_height)
        {
            continue;
        }
        if s.image.format_code == 100 {
            let size = (s.image.image_width as usize)
                .saturating_mul(s.image.image_height as usize)
                .saturating_mul(4);
            if size > decode_budget {
                continue;
            }
            decode_budget -= size;
        }
        remaining -= w * h;
        if let Some(buf) = tile.pixels().and_then(|p| raster(tile, p, w, h, bytes)) {
            bytes -= buf.len();
            writer.write_all(&buf)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile() -> Tile {
        Tile {
            stamp: Stamp {
                image: ImageSignature {
                    image_width: 2,
                    image_height: 1,
                    format_code: 32,
                    data_len: 8,
                    data_fingerprint: 1,
                },
                cell: HostCellSize {
                    width_px: 1,
                    height_px: 1,
                },
                clip: ClippedPlacement {
                    x: 3,
                    y: 1,
                    cols: 2,
                    rows: 1,
                    source_x: 0,
                    source_y: 0,
                    source_width: 2,
                    source_height: 1,
                    x_offset: 0,
                    y_offset: 0,
                },
                z: 0,
            },
            data: Arc::from([255, 0, 0, 255, 0, 0, 255, 255]),
        }
    }
    fn encoded(t: Tile) -> Vec<u8> {
        let mut v = vec![];
        write_tiles(&mut v, &[t]).unwrap();
        v
    }
    #[test]
    fn coordinates_alpha_and_crop() {
        assert_eq!(
            encoded(tile()),
            b"\x1b[2;4H\x1bP0;1;0q\"1;1;2;1#180;2;100;0;0@$#5;2;0;0;100?@\x1b\\"
        );
        let mut t = tile();
        t.stamp.clip.source_x = 1;
        t.stamp.clip.source_width = 1;
        t.stamp.clip.x_offset = 1;
        assert_eq!(
            encoded(t),
            b"\x1b[2;4H\x1bP0;1;0q\"1;1;2;1#5;2;0;0;100?@\x1b\\"
        );
        let mut t = tile();
        t.data = Arc::from([255, 0, 0, 0, 0, 0, 255, 255]);
        assert_eq!(
            encoded(t),
            b"\x1b[2;4H\x1bP0;1;0q\"1;1;2;1#5;2;0;0;100?@\x1b\\"
        );
    }

    #[test]
    fn bad_asset_or_size_is_ignored() {
        let mut t = tile();
        t.data = Arc::from([1, 2]);
        assert!(encoded(t).is_empty());
        let mut t = tile();
        t.stamp.cell.width_px = u32::MAX;
        assert!(encoded(t).is_empty());
        let mut t = tile();
        t.stamp.clip.source_x = u32::MAX;
        assert!(encoded(t).is_empty());
        let mut t = tile();
        t.stamp.image.format_code = 100;
        assert!(encoded(t).is_empty());
    }

    #[test]
    fn png_and_rgb_have_identical_bands() {
        let mut t = tile();
        t.stamp.cell.height_px = 7;
        t.stamp.cell.width_px = 4;
        t.stamp.image.format_code = 24;
        t.data = Arc::from([255, 0, 0, 0, 0, 255]);
        t.stamp.image.data_len = t.data.len();
        let rgb = encoded(t.clone());
        assert!(rgb.windows(3).any(|w| w == b"!4~"));
        assert!(rgb.contains(&b'-'));
        let mut png = Vec::new();
        {
            let mut e = png::Encoder::new(&mut png, 2, 1);
            e.set_color(png::ColorType::Rgb);
            e.set_depth(png::BitDepth::Eight);
            e.write_header().unwrap().write_image_data(&t.data).unwrap();
        }
        t.stamp.image.format_code = 100;
        t.stamp.image.data_len = png.len();
        t.data = png.into();
        assert_eq!(rgb, encoded(t));
    }

    #[test]
    fn removal_requires_text_repaint_but_sidebar_changes_do_not() {
        let frame = FrameData::from_ratatui_buffer(
            &ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 8, 3)),
            None,
        );
        let mut new_frame = frame.clone();
        new_frame.cells[0].symbol = "x".into();
        let mut repaint = false;
        let mut tiles = vec![tile()];
        let first = prepare(&[], &mut tiles, None, &frame, &mut repaint);
        assert_eq!(tiles.len(), 1);
        let same = prepare(&first, &mut tiles, Some(&frame), &new_frame, &mut repaint);
        assert_eq!(same, first);
        assert!(tiles.is_empty());
        assert!(!repaint);
        new_frame.cells[11].symbol = "z".into();
        tiles.push(tile());
        prepare(&same, &mut tiles, Some(&frame), &new_frame, &mut repaint);
        assert_eq!(tiles.len(), 1);
        tiles.clear();
        prepare(&same, &mut tiles, Some(&frame), &new_frame, &mut repaint);
        assert!(repaint);
    }
}
