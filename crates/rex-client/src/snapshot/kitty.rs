//! Re-encode saved RGB/RGBA images as inline Kitty transfers. Saved
//! pinned placements are positioned. No file paths or emulator replies needed.
use super::{BAD, MAX, Read};
use crate::{Error, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{collections::HashMap, fmt::Write};

#[derive(Default)]
pub(super) struct Images<'a> {
    storage: &'a [u8],
    pixels: HashMap<u32, &'a [u8]>,
}

impl<'a> Images<'a> {
    pub fn record(&mut self, tag: u16, mut r: Read<'a>) -> Result<()> {
        if tag == 8 {
            self.storage = r.0;
        } else {
            let id = r.u32()?;
            if r.u32()? == 1 {
                if self.pixels.len() >= 65536 {
                    return Err(Error::TooLarge);
                }
                if r.u64()? != r.0.len() as u64 {
                    return Err(BAD);
                }
                self.pixels.insert(id, r.0);
            }
        }
        Ok(())
    }
    pub fn render(
        &self,
        out: &mut String,
        page_starts: &[u64],
        pins: &mut HashMap<u64, String>,
        columns: u16,
        rows: u16,
    ) -> Result<()> {
        if self.storage.is_empty() {
            return Ok(());
        }
        let mut r = Read(self.storage);
        r.take(8)?;
        let count = r.u32()?;
        let placements = r.u32()?;
        r.byte()?;
        for _ in 0..count {
            let id = r.u32()?;
            r.u32()?;
            let width = r.u32()?;
            let height = r.u32()?;
            let format = r.byte()?;
            r.byte()?;
            let length = r.u64()?;
            if r.byte()? != 0 {
                r.take(17)?;
                let frames = r.u32()?;
                r.take((frames as usize).checked_mul(12).ok_or(BAD)?)?;
            }
            let Some(pixels) = self.pixels.get(&id) else {
                continue;
            };
            let channels = match format {
                0 => 3,
                1 => 4,
                _ => continue,
            };
            if length != pixels.len() as u64
                || (u64::from(width) * u64::from(height)).checked_mul(channels) != Some(length)
            {
                return Err(BAD);
            }
            let mut chunks = pixels.chunks(3072).peekable();
            let mut first = true;
            while let Some(data) = chunks.next() {
                if out.len() + 4300 > MAX {
                    return Err(Error::TooLarge);
                }
                out.push_str("\x1b_G");
                if first {
                    let _ = write!(
                        out,
                        "a=t,t=d,i={id},f={},s={width},v={height},",
                        channels * 8
                    );
                    first = false;
                }
                let _ = write!(out, "q=2,m={};", u8::from(chunks.peek().is_some()));
                STANDARD.encode_string(data, out);
                out.push_str("\x1b\\");
            }
        }
        let mut budget = MAX.saturating_sub(out.len());
        for _ in 0..placements {
            let id = r.u32()?;
            let external = r.byte()? == 1;
            let p = r.u32()?;
            let pin = match r.byte()? {
                0 => {
                    let page = r.u16()?;
                    let y = r.u16()?;
                    let x = r.u16()?;
                    let start = *page_starts.get(usize::from(page)).ok_or(BAD)?;
                    Some((start + u64::from(y), x))
                }
                1 => None,
                2 => {
                    r.take(17)?;
                    None
                }
                _ => return Err(BAD),
            };
            let attrs = Read(r.take(36)?);
            let Some((row, x)) = pin else { continue };
            if x >= columns || !self.pixels.contains_key(&id) {
                continue;
            }
            // Schedule on the original row, before it scrolls into history.
            // The viewer has the cell metrics and clips the image as usual.
            budget = budget.checked_sub(256).ok_or(Error::TooLarge)?;
            let out = pins.entry(row).or_default();
            let _ = write!(
                out,
                "\x1b7\x1b[{};{}H\x1b_Ga=p,i={id},C=1,q=2",
                (row + 1).min(u64::from(rows)),
                x + 1
            );
            if external {
                let _ = write!(out, ",p={p}");
            }
            let mut attrs = attrs;
            for key in ['X', 'Y', 'x', 'y', 'w', 'h', 'c', 'r'] {
                let value = attrs.u32()?;
                if value != 0 {
                    let _ = write!(out, ",{key}={value}");
                }
            }
            let _ = write!(out, ",z={};\x1b\\\x1b8", attrs.u32()? as i32);
        }
        Ok(())
    }
}
