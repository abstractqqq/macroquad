//! Fast path PNG decoder for opaque images: 8-bit RGB, not interlaced, no `tRNS`. Every other
//! PNG returns `Ok(None)` and goes through the `png` crate instead.
//!
//! The `png` crate expands RGB to RGBA with a slow generic per-pixel loop after unfiltering, and
//! inflates in small streaming steps. Here the whole file is already in memory: all `IDAT`
//! chunks are inflated in one go, each row is unfiltered in a small cache-hot scratch row, and
//! then widened to RGBA. Measured ~1.4x faster than the `png` crate on 1280x720 backgrounds.
//!
//! RGBA is deliberately left to the `png` crate: it interleaves inflate and unfilter so the data
//! is still in cache, and it measured faster than this approach for RGBA.
//!
//! Ancillary chunks (text, ICC profiles, gamma, ...) are skipped without being parsed, and chunk
//! CRCs are never checked. The zlib Adler-32 is only checked in debug builds.

use super::MAX_PNG_PIXELS;
use crate::Error;

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Decodes `bytes` into `(width, height, rgba8)`, or returns `Ok(None)` when the image is not
/// one this decoder handles (the caller should then use the general decoder).
pub(crate) fn decode(bytes: &[u8]) -> Result<Option<(u16, u16, Vec<u8>)>, Error> {
    let Some(mut rest) = bytes.strip_prefix(PNG_MAGIC.as_slice()) else {
        return Err(Error::UnknownError("not a PNG file"));
    };

    let mut size = None;
    let mut idat: Vec<&[u8]> = Vec::new();
    loop {
        if rest.len() < 12 {
            return Err(Error::UnknownError("truncated PNG chunk"));
        }
        let len = u32::from_be_bytes(rest[0..4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = rest[4..8].try_into().unwrap();
        let Some(data) = rest.get(8..8 + len) else {
            return Err(Error::UnknownError("truncated PNG chunk"));
        };
        // Skip the data and its CRC.
        rest = rest.get(12 + len..).unwrap_or(&[]);

        match &kind {
            b"IHDR" => {
                if data.len() != 13 {
                    return Err(Error::UnknownError("bad PNG IHDR chunk"));
                }
                // depth 8, color type RGB, deflate, adaptive filtering, not interlaced.
                if data[8..13] != [8, 2, 0, 0, 0] {
                    return Ok(None);
                }
                let width = u32::from_be_bytes(data[0..4].try_into().unwrap());
                let height = u32::from_be_bytes(data[4..8].try_into().unwrap());
                size = Some((width, height));
            }
            b"IDAT" => idat.push(data),
            b"IEND" => break,
            // A transparency key needs alpha masking; leave it to the general decoder.
            b"tRNS" => return Ok(None),
            // Bit 5 of the first type byte clear = a critical chunk we do not understand.
            _ if kind[0] & 0x20 == 0 => return Ok(None),
            _ => {}
        }
        if rest.is_empty() {
            break;
        }
    }

    let Some((width, height)) = size else {
        return Err(Error::UnknownError("PNG has no IHDR chunk"));
    };
    let width = u16::try_from(width)
        .map_err(|_| Error::UnknownError("PNG image width exceeds 65535 pixels"))?;
    let height = u16::try_from(height)
        .map_err(|_| Error::UnknownError("PNG image height exceeds 65535 pixels"))?;
    let (w, h) = (width as usize, height as usize);
    if w * h > MAX_PNG_PIXELS {
        return Err(Error::UnknownError(
            "PNG image exceeds MAX_PNG_PIXELS (64 megapixels)",
        ));
    }
    if w == 0 || h == 0 {
        return Err(Error::UnknownError("PNG image has zero size"));
    }

    // One buffer is both the inflate target and the RGBA output. The filtered rows (1 filter
    // byte + 3w bytes each) are inflated into its tail, starting at `off` = h(w-1), and widened
    // forward into its head. Output row r ends at 4w(r+1), which is never past the start of
    // filtered row r+1 (off + (r+1)(3w+1)), so writes never clobber unread input.
    let stride = 1 + w * 3;
    let filtered_len = stride * h;
    let out_len = w * h * 4;
    let off = out_len - filtered_len;
    let mut buf = vec![0u8; out_len];

    let filtered = &mut buf[off..];
    let mut inflater = fdeflate::Decompressor::new();
    #[cfg(not(debug_assertions))]
    inflater.ignore_adler32();
    let mut written = 0;
    for (index, mut chunk) in idat.iter().copied().enumerate() {
        let last = index + 1 == idat.len();
        while !chunk.is_empty() && !inflater.is_done() && written < filtered_len {
            let (consumed, produced) = inflater
                .read(chunk, filtered, written, last)
                .map_err(|_| Error::UnknownError("corrupt PNG image data"))?;
            chunk = &chunk[consumed..];
            written += produced;
        }
    }
    if written < filtered_len {
        return Err(Error::UnknownError("PNG image data is truncated"));
    }

    // Unfilter in two small scratch rows (cache-hot, simple loops), then widen into the output.
    let row_out = w * 4;
    let mut cur = vec![0u8; stride - 1];
    let mut prev = vec![0u8; stride - 1];
    for row in 0..h {
        let src = &buf[off + row * stride..][..stride];
        let filter = src[0];
        cur.copy_from_slice(&src[1..]);
        let prev_row: &[u8] = if row == 0 { &[] } else { &prev };
        unfilter_rgb(filter, prev_row, &mut cur)?;
        let dst = &mut buf[row * row_out..][..row_out];
        for (d, s) in dst.chunks_exact_mut(4).zip(cur.chunks_exact(3)) {
            d.copy_from_slice(&[s[0], s[1], s[2], 255]);
        }
        std::mem::swap(&mut cur, &mut prev);
    }

    Ok(Some((width, height, buf)))
}

/// Unfilters one RGB row in place. `prev` is the previous unfiltered row, or empty for the
/// first row.
#[inline(always)]
fn unfilter_rgb(filter: u8, prev: &[u8], cur: &mut [u8]) -> Result<(), Error> {
    // With no previous row, Up is None and Paeth is Sub (the above pixels are all zero).
    let filter = match (filter, prev.is_empty()) {
        (2, true) => 0,
        (4, true) => 1,
        (f, _) => f,
    };
    match filter {
        0 => {}
        1 => {
            let mut a = [0u8; 3];
            for x in cur.chunks_exact_mut(3) {
                for i in 0..3 {
                    x[i] = x[i].wrapping_add(a[i]);
                }
                a.copy_from_slice(x);
            }
        }
        2 => {
            for (x, &b) in cur.iter_mut().zip(prev) {
                *x = x.wrapping_add(b);
            }
        }
        3 if prev.is_empty() => {
            let mut a = [0u8; 3];
            for x in cur.chunks_exact_mut(3) {
                for i in 0..3 {
                    x[i] = x[i].wrapping_add(a[i] >> 1);
                }
                a.copy_from_slice(x);
            }
        }
        3 => {
            let mut a = [0u8; 3];
            for (x, b) in cur.chunks_exact_mut(3).zip(prev.chunks_exact(3)) {
                for i in 0..3 {
                    x[i] = x[i].wrapping_add(((a[i] as u16 + b[i] as u16) >> 1) as u8);
                }
                a.copy_from_slice(x);
            }
        }
        4 => {
            // Note: this per-lane form measured ~2x faster than computing all lanes and then
            // shifting `a`/`c` as arrays. Codegen here is touchy; re-benchmark when changing it.
            let mut a = [0i16; 3];
            let mut c = [0i16; 3];
            for (x, b) in cur.chunks_exact_mut(3).zip(prev.chunks_exact(3)) {
                for i in 0..3 {
                    let b = b[i] as i16;
                    x[i] = x[i].wrapping_add(paeth(a[i], b, c[i]));
                    a[i] = x[i] as i16;
                    c[i] = b;
                }
            }
        }
        _ => return Err(Error::UnknownError("unknown PNG row filter")),
    }
    Ok(())
}

/// Branch-free Paeth predictor (stb_image formulation, same as the `png` crate on x86_64).
#[inline(always)]
fn paeth(a: i16, b: i16, c: i16) -> u8 {
    let thresh = c * 3 - (a + b);
    let lo = a.min(b);
    let hi = a.max(b);
    let t0 = if hi <= thresh { lo } else { c };
    let t1 = if thresh <= lo { hi } else { t0 };
    t1 as u8
}
