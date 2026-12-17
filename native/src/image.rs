//! Read the same headers as avs.term.image_size. Malformed or unusually
//! long headers go to Python. Never allocate a decoded copy of a photo.
use base64::{Engine, engine::general_purpose::STANDARD};

pub fn dimensions(data: &str) -> Option<(u32, u32)> {
    let bytes = data.as_bytes();
    // Check the full body for noncanonical encodings, which Python may tolerate.
    let plain = data.trim_end_matches('=');
    if !bytes.len().is_multiple_of(4)
        || data.len() - plain.len() > 2
        || !plain
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/'))
    {
        return None;
    }
    let mut head = [0u8; 66];
    let size = STANDARD
        .decode_slice(&bytes[..bytes.len().min(88)], &mut head)
        .ok()?;
    let h = &head[..size];
    let le = |i| u16::from_le_bytes([head[i], head[i + 1]]) as u32;
    let triple = |i| le(i) | ((head[i + 2] as u32) << 16);
    if h.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((
            u32::from_be_bytes(h.get(16..20)?.try_into().ok()?),
            u32::from_be_bytes(h.get(20..24)?.try_into().ok()?),
        ));
    }
    if h.len() >= 10 && (h.starts_with(b"GIF87a") || h.starts_with(b"GIF89a")) {
        return Some((le(6), le(8)));
    }
    if h.starts_with(b"RIFF") && h.get(8..12) == Some(b"WEBP") && h.len() >= 30 {
        return match &h[12..16] {
            b"VP8 " => Some((le(26) & 16383, le(28) & 16383)),
            b"VP8L" => {
                let bits = le(21) | (le(23) << 16);
                Some(((bits & 16383) + 1, ((bits >> 14) & 16383) + 1))
            }
            b"VP8X" => Some((triple(24) + 1, triple(27) + 1)),
            _ => None,
        };
    }
    if h.starts_with(&[255, 216]) {
        // Decode only groups containing JPEG markers, skipping EXIF payloads.
        let byte = |i: usize| -> Option<u8> {
            let start = i / 3 * 4;
            let mut buf = [0; 3];
            let n = STANDARD
                .decode_slice(bytes.get(start..start + 4)?, &mut buf)
                .ok()?;
            buf[..n].get(i % 3).copied()
        };
        let word = |i| Some(u16::from_be_bytes([byte(i)?, byte(i + 1)?]) as usize);
        let mut i = 2;
        while i < bytes.len() {
            if byte(i)? != 255 {
                return None;
            }
            let marker = byte(i + 1)?;
            i += 2;
            if matches!(marker, 1 | 0xd0..=0xd8) {
                continue;
            }
            if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                return Some((word(i + 5)? as u32, word(i + 3)? as u32));
            }
            let length = word(i)?;
            if length < 2 {
                return None;
            }
            i += length;
        }
    }
    None
}
