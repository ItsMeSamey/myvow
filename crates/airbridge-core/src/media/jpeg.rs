//! Checks the encoded size, frame dimensions and scan structure before artwork
//! reaches a platform decoder. Pixel decoding remains the platform's job.

use super::{MAX_MEDIA_ARTWORK_BYTES, MAX_MEDIA_ARTWORK_EDGE};

fn word(bytes: &[u8]) -> usize {
    usize::from(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn quantization_tables(mut data: &[u8], tables: &mut u8) -> bool {
    if data.is_empty() {
        return false;
    }
    while let Some((&index, rest)) = data.split_first() {
        // Baseline quantization uses 64 nonzero, 8-bit coefficients.
        let Some((values, remaining)) = rest.split_at_checked(64) else {
            return false;
        };
        if index > 3 || values.contains(&0) {
            return false;
        }
        *tables |= 1 << index;
        data = remaining;
    }
    true
}

fn huffman_tables(mut data: &[u8], tables: &mut [u8; 2]) -> bool {
    if data.is_empty() {
        return false;
    }
    while let Some((&descriptor, rest)) = data.split_first() {
        let class = usize::from(descriptor >> 4);
        let index = descriptor & 15;
        let Some((counts, rest)) = rest.split_at_checked(16) else {
            return false;
        };
        if class > 1 || index > 1 {
            return false;
        }
        let mut leaves = 1i32;
        for &count in counts {
            leaves = leaves * 2 - i32::from(count);
            if leaves <= 0 {
                return false;
            }
        }
        let count: usize = counts.iter().copied().map(usize::from).sum();
        let Some((symbols, remaining)) = rest.split_at_checked(count) else {
            return false;
        };
        if symbols.is_empty() || count > 256 {
            return false;
        }
        if symbols.iter().any(|&s| {
            if class == 0 {
                s > 11
            } else {
                !matches!(s, 0 | 0xf0) && !(1..=10).contains(&(s & 15))
            }
        }) {
            return false;
        }
        tables[class] |= 1 << index;
        data = remaining;
    }
    true
}

fn valid_frame(data: &[u8]) -> bool {
    if data.len() < 6 || data[0] != 8 || !matches!(data[5], 1 | 3) {
        return false;
    }
    let components = &data[6..];
    if components.len() != usize::from(data[5]) * 3
        || ![word(&data[1..3]), word(&data[3..5])]
            .into_iter()
            .all(|edge| (1..=MAX_MEDIA_ARTWORK_EDGE).contains(&edge))
    {
        return false;
    }
    let mut blocks = 0usize;
    for (index, c) in components.chunks_exact(3).enumerate() {
        let (h, v) = (c[1] >> 4, c[1] & 15);
        if !(1..=4).contains(&h)
            || !(1..=4).contains(&v)
            || c[2] > 3
            || components[..index * 3]
                .chunks_exact(3)
                .any(|p| p[0] == c[0])
        {
            return false;
        }
        blocks += usize::from(h * v);
    }
    blocks <= 10
}

fn valid_scan(frame: &[u8], scan: &[u8], quant: u8, huffman: [u8; 2]) -> bool {
    let count = usize::from(frame[5]);
    if scan.len() != 4 + 2 * count || scan[0] != frame[5] || !scan.ends_with(&[0, 63, 0]) {
        return false;
    }
    for component in frame[6..].chunks_exact(3) {
        let Some(select) = scan[1..1 + count * 2]
            .chunks_exact(2)
            .find(|s| s[0] == component[0])
        else {
            return false;
        };
        let dc = select[1] >> 4;
        let ac = select[1] & 15;
        if dc > 1
            || ac > 1
            || huffman[0] & (1 << dc) == 0
            || huffman[1] & (1 << ac) == 0
            || quant & (1 << component[2]) == 0
        {
            return false;
        }
    }
    true
}

fn valid_entropy(mut data: &[u8], restart: bool) -> bool {
    let mut samples = false;
    let mut expected_restart = 0xd0;
    while let Some((&byte, rest)) = data.split_first() {
        data = rest;
        if byte != 0xff {
            samples = true;
            continue;
        }
        // Ignore marker fill bytes before a restart marker or EOI.
        let fill = data.iter().take_while(|&&b| b == 0xff).count();
        let Some((&marker, rest)) = data[fill..].split_first() else {
            return false;
        };
        data = rest;
        match marker {
            0 if fill == 0 => samples = true,
            0xd9 => return samples && rest.is_empty(),
            m if restart && m == expected_restart && samples => {
                expected_restart = 0xd0 + ((m - 0xd0 + 1) % 8);
                samples = false;
            }
            _ => return false,
        }
    }
    false
}

pub(super) fn bounded_jpeg(bytes: &[u8]) -> bool {
    if bytes.len() > MAX_MEDIA_ARTWORK_BYTES || !bytes.starts_with(&[0xff, 0xd8]) {
        return false;
    }
    let mut data = &bytes[2..];
    let mut frame = None;
    let mut quant = 0u8;
    let mut huffman = [0; 2];
    let mut restart = false;
    while data.first() == Some(&0xff) {
        let fill = data.iter().take_while(|&&b| b == 0xff).count();
        data = &data[fill..];
        if data.len() < 3 {
            return false;
        }
        let marker = data[0];
        let length = word(&data[1..3]);
        if length < 2 || length > data.len() - 1 {
            return false;
        }
        let segment = &data[3..1 + length];
        data = &data[1 + length..];
        match marker {
            0xc0 if frame.is_none() && valid_frame(segment) => frame = Some(segment),
            0xc4 if huffman_tables(segment, &mut huffman) => (),
            0xdb if quantization_tables(segment, &mut quant) => (),
            0xdd if segment.len() == 2 => restart = word(segment) != 0,
            0xe0..=0xef | 0xfe => (),
            0xda => {
                return frame.is_some_and(|f| valid_scan(f, segment, quant, huffman))
                    && valid_entropy(data, restart)
            }
            _ => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const COVER: &[u8] = include_bytes!("test-cover.jpg");

    #[test]
    fn generated_cover_and_strict_dimensions() {
        assert!(bounded_jpeg(COVER));
        let sof = COVER.windows(2).position(|m| m == [0xff, 0xc0]).unwrap();
        for edge in [0u16, 193, u16::MAX] {
            for i in [sof + 5, sof + 7] {
                let mut bad = COVER.to_owned();
                bad[i..i + 2].copy_from_slice(&edge.to_be_bytes());
                assert!(!bounded_jpeg(&bad));
            }
        }
        let mut progressive = COVER.to_owned();
        progressive[sof + 1] = 0xc2;
        assert!(!bounded_jpeg(&progressive));
    }

    #[test]
    fn malformed_and_truncated_covers() {
        for n in 0..COVER.len() {
            assert!(!bounded_jpeg(&COVER[..n]));
        }
        let mut padded = COVER.to_owned();
        padded.resize(MAX_MEDIA_ARTWORK_BYTES + 1, 0);
        assert!(!bounded_jpeg(&padded));
        let mut nested = COVER[..COVER.len() - 2].to_vec();
        nested.extend_from_slice(COVER);
        assert!(!bounded_jpeg(&nested));
        let mut unsupported_scan = COVER.to_owned();
        let sos = COVER.windows(2).position(|m| m == [0xff, 0xda]).unwrap();
        unsupported_scan[sos + 6] = 0xff;
        assert!(!bounded_jpeg(&unsupported_scan));
        for length in [0, 1, u16::MAX] {
            let mut bad = COVER.to_owned();
            bad[4..6].copy_from_slice(&length.to_be_bytes());
            assert!(!bounded_jpeg(&bad));
        }
    }
}
