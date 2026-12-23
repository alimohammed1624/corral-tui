//! Decode Kitty APCs in isolation. No source command or compressed image is
//! copied to the outer tty. Only direct, validated RGB(A) pixels are uploaded.
use crate::backend::Size;
use base64::{
    Engine, alphabet,
    engine::{
        DecodePaddingMode,
        general_purpose::{GeneralPurpose, GeneralPurposeConfig},
    },
};
const B64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);
use flate2::read::ZlibDecoder;
use ratatui::layout::Rect;
use std::{
    collections::{HashMap, HashSet},
    io::{Cursor, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

const LIMIT: usize = 16 * 1024 * 1024;
// icat emits 128 KiB of payload per chunk in addition to its control header.
const MAX_APC: usize = 128 * 1024 + 4096;
const LAYER_ID: u32 = 0x42ffff;
static NEXT: AtomicU32 = AtomicU32::new(0x430000);
fn next() -> u32 {
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        // Keep both the layer reservation and Kitty's auto-id unavailable
        // to pane images and placements, even after counter wrap.
        if !matches!(id, 0 | LAYER_ID) {
            return id;
        }
    }
}

#[derive(Default)]
pub struct Parser {
    esc: bool,
    apc: Option<Vec<u8>>,
}
pub enum Part {
    Text(Vec<u8>),
    Graphics(Vec<u8>),
}
impl Parser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Part> {
        let mut parts = vec![];
        let mut text = vec![];
        for &b in bytes {
            if let Some(buf) = &mut self.apc {
                if self.esc && b == b'\\' {
                    let mut data = self.apc.take().unwrap();
                    if data.len() <= MAX_APC && data.first() == Some(&b'G') {
                        if !text.is_empty() {
                            parts.push(Part::Text(std::mem::take(&mut text)))
                        }
                        data.pop();
                        parts.push(Part::Graphics(data.split_off(1)))
                    }
                    self.esc = false;
                } else if b == 24 || b == 26 {
                    self.apc = None;
                    self.esc = false;
                } else {
                    if buf.len() <= MAX_APC {
                        buf.push(b)
                    }
                    self.esc = b == 27;
                }
                continue;
            }
            if self.esc {
                self.esc = false;
                if b == b'_' {
                    self.apc = Some(vec![]);
                    continue;
                }
                text.push(27);
            }
            if b == 27 {
                self.esc = true
            } else {
                text.push(b)
            }
        }
        if !text.is_empty() {
            parts.push(Part::Text(text))
        }
        parts
    }
}

type Params = HashMap<char, String>;
fn num(h: &Params, k: char) -> u32 {
    h.get(&k).and_then(|s| s.parse().ok()).unwrap_or_default()
}
fn tag(h: &Params, k: char, default: char) -> char {
    h.get(&k).and_then(|s| s.chars().next()).unwrap_or(default)
}
#[derive(Debug)]
struct Image {
    number: u32,
    outer: u32,
    width: u32,
    height: u32,
    format: u8,
    bytes: Vec<u8>,
}
#[derive(Debug, Clone)]
pub(crate) struct Placement {
    image: u32,
    local: u32,
    outer: u32,
    pub(crate) x: i32,
    pub(crate) y: i32,
    cols: u16,
    rows: u16,
    source: [u32; 4],
    z: i32,
    offset: [u16; 2],
    cell: [u16; 2],
    natural: bool,
    // Visible interval relative to the original image, in rows. A margin
    // scroll can permanently crop this interval, unlike a viewport change.
    visible: std::ops::Range<i32>,
    alt: bool,
    virtual_image: bool,
}
#[derive(Clone, Debug)]
pub struct Draw {
    image: Arc<Image>,
    pub placement: u32,
    pub area: Rect,
    pub source: [u32; 4],
    pub z: i32,
    pub offset: [u16; 2],
    natural: bool,
    virtual_image: bool,
    covered: bool,
}
impl Draw {
    // Virtual images follow their glyphs, which the overlay itself replaces.
    // Keep covered uploads resident so uncovering only needs a place command.
    pub(crate) fn cover(draws: &mut [Self], rect: Rect) {
        for draw in draws {
            draw.covered |= !draw.virtual_image && draw.area.intersects(rect);
        }
    }

    fn unchanged(&self, other: &Self) -> bool {
        self.placement == other.placement
            && self.image_id() == other.image_id()
            && self.covered == other.covered
            && self.area == other.area
            && self.source == other.source
            && self.offset == other.offset
    }

    pub fn image_id(&self) -> u32 {
        self.image.outer
    }
}
#[derive(Default)]
pub struct Graphics {
    pending: Option<(Params, Vec<u8>)>,
    images: HashMap<u32, Arc<Image>>,
    placements: Vec<Placement>,
    latest: u32,
}
#[derive(Default)]
pub struct Response {
    pub reply: Vec<u8>,
    pub advance: Option<(u16, u16)>,
}

fn decode(h: &Params, mut data: Vec<u8>) -> Option<Image> {
    if tag(h, 'o', ' ') == 'z' {
        let mut raw = vec![];
        ZlibDecoder::new(&data[..])
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut raw)
            .ok()?;
        data = raw;
    }
    if data.len() > LIMIT {
        return None;
    }
    let mut width = num(h, 's');
    let mut height = num(h, 'v');
    let mut format = num(h, 'f');
    if format == 0 {
        format = 32
    }
    if format == 100 {
        let mut decoder = png::Decoder::new(Cursor::new(&data));
        decoder.set_limits(png::Limits { bytes: LIMIT });
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().ok()?;
        let n = reader.output_buffer_size()?;
        if n > LIMIT {
            return None;
        }
        let mut pixels = vec![0; n];
        let info = reader.next_frame(&mut pixels).ok()?;
        width = info.width;
        height = info.height;
        if u64::from(width) * u64::from(height) > LIMIT as u64 / 4 {
            return None;
        }
        format = 32;
        data = match info.color_type {
            png::ColorType::Rgba => pixels,
            png::ColorType::Rgb => {
                format = 24;
                pixels
            }
            png::ColorType::Grayscale => pixels.iter().flat_map(|&v| [v, v, v, 255]).collect(),
            png::ColorType::GrayscaleAlpha => pixels
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[0], p[0], p[1]])
                .collect(),
            _ => return None,
        };
    }
    if width == 0
        || height == 0
        || width > 32768
        || height > 32768
        || !matches!(format, 24 | 32)
        || u64::from(width) * u64::from(height) * u64::from(format / 8) != data.len() as u64
    {
        return None;
    }
    Some(Image {
        number: num(h, 'I'),
        outer: next(),
        format: format as u8,
        width,
        height,
        bytes: data,
    })
}

impl Graphics {
    pub(crate) fn frozen(&self, alternate: bool) -> Self {
        let placements = self
            .placements
            .iter()
            .filter(|p| p.alt == alternate)
            .cloned()
            .map(|mut p| {
                p.alt = false;
                p
            })
            .collect();
        Self {
            images: self.images.clone(),
            placements,
            latest: self.latest,
            pending: None,
        }
    }
    pub fn command(&mut self, body: &[u8], cursor: (u16, u16), size: Size, alt: bool) -> Response {
        let mut parts = body.splitn(2, |&b| b == b';');
        let control = std::str::from_utf8(parts.next().unwrap_or_default()).unwrap_or_default();
        let mut h: Params = control
            .split(',')
            .filter_map(|s| {
                let (name, value) = s.split_once('=')?;
                (name.len() == 1 && value.len() <= 16)
                    .then(|| (name.chars().next().unwrap(), value.into()))
            })
            .collect();
        if tag(&h, 'a', 't') == 'd' {
            self.pending = None;
        }
        let more = num(&h, 'm') == 1;
        let (mut header, mut bytes) = self
            .pending
            .take()
            .unwrap_or_else(|| (std::mem::take(&mut h), vec![]));
        let mut response = Response::default();
        let result = (|| {
            if tag(&header, 't', 'd') != 'd' || tag(&h, 't', 'd') != 'd' {
                return Err("EACCES:direct transmission only");
            }
            let payload = parts.next().unwrap_or_default();
            let decoded = B64.decode(payload).map_err(|_| "EINVAL:invalid base64")?;
            if bytes.len() + decoded.len() > LIMIT {
                return Err("E2BIG:image too large");
            }
            bytes.extend_from_slice(&decoded);
            if more {
                self.pending = Some((std::mem::take(&mut header), bytes));
                return Ok(());
            }
            let action = tag(&header, 'a', 't');
            let mut id = num(&header, 'i');
            let p = num(&header, 'p');
            let z = header
                .get(&'z')
                .and_then(|v| v.parse::<i32>().ok())
                .unwrap_or_default();
            let number = num(&header, 'I');
            if number != 0 && matches!(action, 'p' | 'd') {
                id = self
                    .images
                    .iter()
                    .filter(|(_, img)| img.number == number)
                    .max_by_key(|(_, img)| img.outer)
                    .map(|(&id, _)| id)
                    .ok_or("ENOENT:unknown image number")?;
            }
            if action == 'd' {
                let code = tag(&header, 'd', 'a');
                let kind = code.to_ascii_lowercase();
                let (x, y) = if kind == 'c' {
                    (i32::from(cursor.0), i32::from(cursor.1))
                } else {
                    (
                        num(&header, 'x').min(65535) as i32 - 1,
                        num(&header, 'y').min(65535) as i32 - 1,
                    )
                };
                if !"ainrcpqxyz".contains(kind) {
                    return Err("ENOTSUP:deletion type");
                }
                let mut removed = HashSet::new();
                if matches!(kind, 'i' | 'n') && p == 0 {
                    removed.insert(id);
                }
                if kind == 'r' {
                    removed.extend(
                        self.images
                            .keys()
                            .copied()
                            .filter(|i| (num(&header, 'x')..=num(&header, 'y')).contains(i)),
                    );
                }
                self.placements.retain(|q| {
                    let horizontal = (q.x..q.x + i32::from(q.cols)).contains(&x);
                    let vertical = (q.y + q.visible.start..q.y + q.visible.end).contains(&y);
                    let remove = match kind {
                        'i' | 'n' => q.image == id && (p == 0 || p == q.local),
                        'r' => removed.contains(&q.image),
                        _ if q.virtual_image || q.alt != alt => false,
                        'a' => {
                            q.y + q.visible.end > 0 && q.y + q.visible.start < i32::from(size.rows)
                        }
                        'p' | 'c' => horizontal && vertical,
                        'q' => horizontal && vertical && q.z == z,
                        'x' => horizontal,
                        'y' => vertical,
                        'z' => q.z == z,
                        _ => false,
                    };
                    if remove {
                        removed.insert(q.image);
                    }
                    !remove
                });
                if code.is_ascii_uppercase() {
                    for q in &self.placements {
                        removed.remove(&q.image);
                    }
                    self.images.retain(|id, _| !removed.contains(id));
                }
                return Ok(());
            }
            if matches!(action, 't' | 'T' | 'q') {
                let image = decode(&header, bytes).ok_or("EINVAL:invalid image")?;
                if action == 'q' {
                    return Ok(());
                }
                if id == 0 {
                    id = next()
                }
                let mut used: usize = self
                    .images
                    .iter()
                    .filter(|(k, _)| **k != id)
                    .map(|(_, i)| i.bytes.len())
                    .sum();
                // Preserve explicit IDs for later a=p as long as possible.
                // Evict unplaced images before scrollback, then the oldest
                // visible image. Never reject the newest valid transmission.
                while used + image.bytes.len() > LIMIT
                    || self.images.len() >= 128 && !self.images.contains_key(&id)
                {
                    let victim = self
                        .images
                        .iter()
                        .filter(|(k, _)| **k != id)
                        .min_by_key(|(k, img)| {
                            let priority = self
                                .placements
                                .iter()
                                .filter(|p| p.image == **k)
                                .map(|p| {
                                    if p.virtual_image
                                        || (p.alt == alt
                                            && p.y + p.visible.end > 0
                                            && p.y + p.visible.start < i32::from(size.rows))
                                    {
                                        2
                                    } else {
                                        1
                                    }
                                })
                                .max()
                                .unwrap_or(0);
                            (priority, img.outer)
                        })
                        .map(|(k, _)| *k)
                        .ok_or("ENOSPC:image budget exhausted")?;
                    used -= self.images.remove(&victim).unwrap().bytes.len();
                    self.placements.retain(|p| p.image != victim);
                }
                self.placements.retain(|q| q.image != id);
                self.images.insert(id, Arc::new(image));
                self.latest = id;
                if action == 't' {
                    return Ok(());
                }
            } else if action != 'p' {
                return Err("ENOTSUP:action");
            }
            if id == 0 {
                id = self.latest
            }
            let image = self.images.get(&id).ok_or("ENOENT:unknown image")?;
            let sx = num(&header, 'x');
            let sy = num(&header, 'y');
            let width = image.width.saturating_sub(sx);
            let height = image.height.saturating_sub(sy);
            if width == 0 || height == 0 {
                return Err("EINVAL:crop");
            }
            let w = match num(&header, 'w') {
                0 => width,
                n => n.min(width),
            };
            let height = match num(&header, 'h') {
                0 => height,
                n => n.min(height),
            };
            let (mut cols, mut rows) = (num(&header, 'c').min(32768), num(&header, 'r').min(32768));
            let cw = f64::from(size.cell_width.max(1));
            let ch = f64::from(size.cell_height.max(1));
            let offset = [
                num(&header, 'X').min(u32::from(size.cell_width.saturating_sub(1))) as u16,
                num(&header, 'Y').min(u32::from(size.cell_height.saturating_sub(1))) as u16,
            ];
            let natural = cols == 0 && rows == 0;
            if natural {
                cols = ((w + u32::from(offset[0])) as f64 / cw).ceil() as u32;
                rows = ((height + u32::from(offset[1])) as f64 / ch).ceil() as u32
            } else if cols == 0 {
                cols = (rows as f64 * ch * w as f64 / height as f64 / cw).ceil() as u32
            } else if rows == 0 {
                rows = (cols as f64 * cw * height as f64 / w as f64 / ch).ceil() as u32
            }
            let (cols, rows) = (cols.clamp(1, 32768) as u16, rows.clamp(1, 32768) as u16);
            let virtual_image = num(&header, 'U') == 1;
            if p != 0 || virtual_image {
                self.placements.retain(|q| q.image != id || q.local != p)
            }
            if self.placements.len() >= 512 {
                return Err("ENOSPC:placement limit");
            }
            self.placements.push(Placement {
                image: id,
                local: p,
                outer: next(),
                x: cursor.0.into(),
                y: cursor.1.into(),
                cols,
                rows,
                source: [sx, sy, w, height],
                z,
                offset,
                natural,
                cell: [size.cell_width.max(1), size.cell_height.max(1)],
                visible: 0..i32::from(rows),
                alt,
                virtual_image,
            });
            if num(&header, 'C') != 1 && !virtual_image {
                response.advance = Some((cols, rows))
            }
            Ok(())
        })();
        let id = num(&header, 'i');
        let quiet = num(&header, 'q');
        if !more && id != 0 && quiet < 2 && (result.is_err() || quiet == 0) {
            let p = num(&header, 'p');
            let placement = if p == 0 {
                String::new()
            } else {
                format!(",p={p}")
            };
            let msg = result.err().unwrap_or("OK");
            response.reply = format!("\x1b_Gi={id}{placement};{msg}\x1b\\").into_bytes();
        }
        response
    }

    pub(crate) fn has_placements(&self) -> bool {
        !self.placements.is_empty()
    }
    fn release_unplaced(&mut self, removed: HashSet<u32>) {
        // A transmit-only image may still be placed by a subsequent command.
        // A page clear releases images whose last placement it removed.
        self.images.retain(|id, _| {
            !removed.contains(id) || self.placements.iter().any(|p| p.image == *id)
        });
    }
    pub fn clear_screen(&mut self, alt: bool) {
        let mut removed = HashSet::new();
        self.placements.retain(|p| {
            let keep = p.alt != alt || (!alt && !p.virtual_image && p.y + p.visible.end <= 0);
            if !keep {
                removed.insert(p.image);
            }
            keep
        });
        self.release_unplaced(removed);
    }
    pub fn clear_history(&mut self) {
        let mut removed = HashSet::new();
        self.placements.retain(|p| {
            let keep = p.virtual_image || p.y + p.visible.end > 0;
            if !keep {
                removed.insert(p.image);
            }
            keep
        });
        self.release_unplaced(removed);
    }
    /// Scroll images completely inside the page margins. Crossing images stay
    /// fixed, and clipped rows may not reappear on a later reverse index.
    pub fn scroll_region(&mut self, start: i32, end: i32, lines: i32, alt: bool) {
        self.placements.retain_mut(|p| {
            if p.virtual_image
                || p.alt != alt
                || p.y + p.visible.start < start
                || p.y + p.visible.end > end
            {
                return true;
            }
            p.y -= lines;
            p.visible.start = p.visible.start.max(start - p.y);
            p.visible.end = p.visible.end.min(end - p.y);
            !p.visible.is_empty()
        });
    }
    /// Primary pins in source cell order, independent of their paint order.
    /// Placeholder cells already move with the text grid.
    pub(crate) fn primary_pins(&mut self) -> Vec<&mut Placement> {
        let mut pins: Vec<_> = self
            .placements
            .iter_mut()
            .filter(|p| !p.alt && !p.virtual_image)
            .collect();
        pins.sort_unstable_by_key(|p| (p.y, p.x));
        pins
    }

    pub(crate) fn clamp_columns(&mut self, cols: u16) {
        for pin in self.placements.iter_mut().filter(|p| !p.virtual_image) {
            pin.x = pin.x.min(i32::from(cols) - 1);
        }
    }
    pub fn scroll(&mut self, lines: i32, alt: bool) {
        for p in &mut self.placements {
            if p.alt == alt && !p.virtual_image {
                p.y = p.y.saturating_sub(lines)
            }
        }
        self.placements.retain(|p| p.y >= -65536);
    }
    pub fn virtual_ids(&self, image: u32, placement: u32) -> Option<(u32, u32)> {
        let p = self.placements.iter().find(|p| {
            p.virtual_image && p.image == image && (placement == 0 || p.local == placement)
        })?;
        Some((self.images.get(&image)?.outer, p.outer))
    }
    pub fn visible(&self, rect: Rect, offset: usize, alt: bool) -> Vec<Draw> {
        self.viewport(rect, offset, alt, (0, 0), None)
    }
    pub fn viewport(
        &self,
        rect: Rect,
        offset: usize,
        alt: bool,
        origin: (u16, u16),
        cell: Option<(u16, u16)>,
    ) -> Vec<Draw> {
        self.placements
            .iter()
            .filter_map(|p| {
                let image = self.images.get(&p.image)?.clone();
                if alt != p.alt {
                    return None;
                }
                if p.virtual_image {
                    return Some(Draw {
                        z: p.z,
                        offset: p.offset,
                        natural: false,
                        image,
                        placement: p.outer,
                        area: Rect::new(0, 0, p.cols, p.rows),
                        source: p.source,
                        virtual_image: true,
                        covered: false,
                    });
                }
                let x = p.x - i32::from(origin.0);
                let y = p.y + offset as i32 - i32::from(origin.1);
                let (cols, rows) = (i32::from(p.cols), i32::from(p.rows));
                let left = x.max(0);
                let top = (y + p.visible.start).max(0);
                let right = (x + cols).min(rect.width.into());
                let bottom = (y + p.visible.end).min(rect.height.into());
                if left >= right || top >= bottom {
                    return None;
                }
                let area = Rect::new(
                    rect.x + left as u16,
                    rect.y + top as u16,
                    (right - left) as u16,
                    (bottom - top) as u16,
                );
                let [sx, sy, w, h] = p.source;
                let dimensions =
                    cell.map_or(p.cell, |(width, height)| [width.max(1), height.max(1)]);
                let inset = [
                    p.offset[0].min(dimensions[0] - 1),
                    p.offset[1].min(dimensions[1] - 1),
                ];
                // Clip in pixels. X/Y consume part of the first cell only;
                // natural-size placements must never be upscaled to full cells.
                let crop = |start: i32, end: i32, count: i32, pixels: u32, axis: usize| {
                    let cell = u64::from(dimensions[axis]);
                    let inset = u64::from(inset[axis]);
                    let span = if p.natural {
                        u64::from(pixels)
                    } else {
                        count as u64 * cell - inset
                    };
                    let map = |n: i32| {
                        (n as u64 * cell).saturating_sub(inset).min(span) * u64::from(pixels)
                    };
                    ((map(start) / span) as u32, map(end).div_ceil(span) as u32)
                };
                let (x0, x1) = crop(left - x, right - x, cols, w, 0);
                let (y0, y1) = crop(top - y, bottom - y, rows, h, 1);
                if x0 >= x1 || y0 >= y1 {
                    return None;
                }
                Some(Draw {
                    image,
                    placement: p.outer,
                    area,
                    source: [sx + x0, sy + y0, x1 - x0, y1 - y0],
                    z: p.z,
                    offset: [
                        if x == left { inset[0] } else { 0 },
                        if y == top { inset[1] } else { 0 },
                    ],
                    natural: p.natural,
                    virtual_image: false,
                    covered: false,
                })
            })
            .collect()
    }
}

// Kitty 0.48.2 selects its layered shader using the *previous* frame's
// visible reference counts (prepare_to_render_os_window checks before
// grman_update_layers). Going from zero to one can leave acknowledged
// images invisible until another redraw. Reserve one transparent pixel in
// Corral's alternate screen, independently of every pane's image lifetime.
// Remove this workaround when Kitty checks the updated counts.
pub fn enable_layer(out: &mut impl Write) -> std::io::Result<()> {
    // DECSC/DECRC keep even the pending-wrap state of the real cursor.
    write!(
        out,
        "\x1b7\x1b[H\x1b_Ga=T,i={LAYER_ID},p=1,s=1,v=1,f=32,C=1,q=2;AAAAAA==\x1b\\\x1b8"
    )?;
    out.flush()
}
pub fn disable_layer(out: &mut impl Write) -> std::io::Result<()> {
    write!(out, "\x1b_Ga=d,d=I,i={LAYER_ID},q=2\x1b\\")?;
    out.flush()
}

#[derive(Default)]
pub struct Painter {
    last: Vec<Draw>,
}
impl Painter {
    pub fn update(&mut self, out: &mut impl Write, draws: Vec<Draw>) -> std::io::Result<()> {
        if self.last.len() == draws.len()
            && self.last.iter().zip(&draws).all(|(a, b)| a.unchanged(b))
        {
            return Ok(());
        }
        let mut uploaded: HashSet<_> = self.last.iter().map(Draw::image_id).collect();
        let wanted: HashSet<_> = draws.iter().map(Draw::image_id).collect();
        write!(out, "\x1b7")?;
        // A place with an existing (image, placement) pair is an update.
        // Deleting all placements first introduced a blank frame and could
        // leave Kitty without any visible placements after an idle retry.
        for id in uploaded.difference(&wanted) {
            write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")?;
        }
        let mut active: HashMap<_, _> = draws
            .iter()
            .filter(|d| !d.covered)
            .map(|d| ((d.image_id(), d.placement), d))
            .collect();
        for previous in self.last.iter().filter(|d| !d.covered) {
            let (id, p) = (previous.image_id(), previous.placement);
            if let Some(draw) = active.get(&(id, p)) {
                if previous.unchanged(draw) {
                    active.remove(&(id, p));
                }
            } else if wanted.contains(&id) {
                write!(out, "\x1b_Ga=d,d=i,i={id},p={p},q=2\x1b\\")?;
            }
        }
        for draw in &draws {
            let img = &draw.image;
            if uploaded.insert(img.outer) {
                let mut chunks = img.bytes.chunks(3072).peekable();
                let mut first = true;
                while let Some(chunk) = chunks.next() {
                    write!(out, "\x1b_G")?;
                    if first {
                        write!(
                            out,
                            "a=t,f={},s={},v={},i={},q=2,",
                            img.format, img.width, img.height, img.outer
                        )?;
                        first = false;
                    }
                    write!(
                        out,
                        "m={};{}\x1b\\",
                        u8::from(chunks.peek().is_some()),
                        B64.encode(chunk)
                    )?;
                }
            }
            if !active.contains_key(&(img.outer, draw.placement)) {
                continue;
            }
            let a = draw.area;
            let [x, y, w, h] = draw.source;
            let [dx, dy] = draw.offset;
            let z = draw.z;
            let (cols, rows) = if draw.natural {
                (0, 0)
            } else {
                (a.width, a.height)
            };
            if !draw.virtual_image {
                write!(out, "\x1b[{};{}H", a.y + 1, a.x + 1)?
            }
            write!(
                out,
                "\x1b_Ga=p,i={},p={},x={x},y={y},w={w},h={h},c={cols},r={rows},X={dx},Y={dy},z={z},C=1,U={},q=2\x1b\\",
                img.outer,
                draw.placement,
                u8::from(draw.virtual_image)
            )?;
        }
        write!(out, "\x1b8")?;
        self.last = draws;
        out.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stacked_overlays_only_change_intersecting_placements_and_reuse_uploads() {
        let mut g = Graphics::default();
        let size = Size::new(32, 6);
        g.command(b"a=t,i=1,s=1,v=1,f=24;AAAA", (0, 0), size, false);
        for x in [0, 10, 20] {
            g.command(b"a=p,i=1,c=4,r=3;", (x, 1), size, false);
        }
        let draws = g.visible(Rect::new(0, 0, 32, 6), 0, false);
        let mut painter = Painter::default();
        let mut render = |overlays: &[Rect]| {
            let mut frame = draws.clone();
            for &area in overlays {
                Draw::cover(&mut frame, area);
            }
            let mut out = Vec::new();
            painter.update(&mut out, frame).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(render(&[]).matches("a=t,").count(), 1);
        let first = Rect::new(3, 3, 7, 1); // touches, but does not cover, the middle image
        let last = Rect::new(20, 1, 1, 1);
        let hidden = render(&[first, last]);
        assert_eq!(hidden.matches("a=d,d=i,").count(), 2);
        assert!(!hidden.contains("a=p,"));
        assert!(render(&[last, first]).is_empty());
        let restored = render(&[]);
        assert_eq!(restored.matches("a=p,").count(), 2);
        assert!(!restored.contains("a=t,"));
        for batch in [hidden, restored] {
            assert!(!batch.contains(&format!(",p={},", draws[1].placement)));
        }
    }
}
