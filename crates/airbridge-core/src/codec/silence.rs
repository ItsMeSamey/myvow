use super::MAX_PACKET;

// A native 10 ms LC3 unit for digital silence in liblc3 1.1.3 has a zero
// prefix and one of these tails. Match the encoded bytes exactly before using
// this dictionary. Different encoder output stays representable verbatim.
const NARROW_TAIL: [u8; 8] = [0x0e, 0x09, 0x3e, 0x52, 0x83, 0x40, 0x00, 0x01];
const FULL_TAIL: [u8; 8] = [0xe0, 0x93, 0xe5, 0x28, 0x34, 0x00, 0x00, 0x04];

fn units(min_payload: usize) -> Option<usize> {
    match min_payload {
        20 | 40 | 80 => Some(min_payload / 20),
        _ => None,
    }
}

fn silence_tail(unit_len: usize) -> &'static [u8] {
    if unit_len < 30 {
        &NARROW_TAIL
    } else {
        &FULL_TAIL
    }
}

/// The first byte is the original length of each equal LC3 unit. An optional
/// literal suffix replaces the dictionary tail. Prefix zeroes and repeated
/// channel/time units are implicit. Every compact record is shorter than the
/// shortest possible plain primary in its declared format.
pub(crate) fn compact(encoded: &[u8], min_payload: usize, output: &mut [u8]) -> Option<usize> {
    let count = units(min_payload)?;
    if !(min_payload..=MAX_PACKET).contains(&encoded.len()) || !encoded.len().is_multiple_of(count)
    {
        return None;
    }
    let unit_len = encoded.len() / count;
    let unit = &encoded[..unit_len];
    if !encoded
        .chunks_exact(unit_len)
        .skip(1)
        .all(|next| next == unit)
    {
        return None;
    }
    let first = unit
        .iter()
        .position(|&value| value != 0)
        .unwrap_or(unit_len - 1);
    let suffix = &unit[first..];
    let literal = if suffix == silence_tail(unit_len) {
        &[][..]
    } else {
        suffix
    };
    let size = 1 + literal.len();
    if size >= min_payload {
        return None;
    }
    let record = output.get_mut(..size)?;
    record[0] = u8::try_from(unit_len).ok()?;
    record[1..].copy_from_slice(literal);
    Some(size)
}

pub(crate) fn expand(record: &[u8], min_payload: usize, output: &mut [u8]) -> Option<usize> {
    let count = units(min_payload)?;
    let (&unit_len, literal) = record.split_first()?;
    let unit_len = usize::from(unit_len);
    let size = count * unit_len;
    if record.len() >= min_payload || !(min_payload..=MAX_PACKET).contains(&size) {
        return None;
    }
    let suffix = if literal.is_empty() {
        silence_tail(unit_len)
    } else {
        literal
    };
    let start = unit_len.checked_sub(suffix.len())?;
    for unit in output.get_mut(..size)?.chunks_exact_mut(unit_len) {
        unit[..start].fill(0);
        unit[start..].copy_from_slice(suffix);
    }
    Some(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digital_silence_roundtrips_native_bytes_and_preserves_the_audio_tail() {
        use super::super::{Rate, MAX_RATE, MIN_RATE};
        let mut live_widths = std::collections::BTreeSet::new();
        for bitrate in (MIN_RATE..=MAX_RATE).step_by(1000) {
            let rate = Rate {
                bitrate,
                ..Rate::default()
            };
            for protection in 0..=100 {
                let plan = rate.primary_encoding(protection);
                let channels = plan.format.channels().unwrap();
                live_widths.insert((channels, plan.bitrate() / 800 / channels));
            }
        }
        for (channels, slots) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
            let minimum = channels * slots * 20;
            for bytes_per_slot in (20 * channels)..=MAX_PACKET / slots {
                let mut encoder = crate::lc3::Encoder::new().unwrap();
                let mut input = [0i16; 960];
                let mut encoded = [0u8; MAX_PACKET];
                let mut restored = [0u8; MAX_PACKET];
                let mut packed = [0u8; MAX_PACKET];
                let original = &mut encoded[..bytes_per_slot * slots];
                for turn in 0..8 {
                    for (frame, pair) in input.chunks_exact_mut(2).enumerate() {
                        let voice = if turn == 1 {
                            ((frame as f32 * 0.13).sin() * 10_000.0) as i16
                        } else {
                            0
                        };
                        pair.copy_from_slice(&[voice, voice / 2]);
                    }
                    for frame in original.chunks_exact_mut(bytes_per_slot) {
                        assert!(encoder.encode(channels, &input, frame));
                    }
                    let bytes = compact(original, minimum, &mut packed);
                    let wire = bytes.map_or(&original[..], |size| &packed[..size]);
                    if wire.len() < minimum {
                        assert_eq!(expand(wire, minimum, &mut restored), Some(original.len()));
                        assert_eq!(&restored[..original.len()], original);
                    } else {
                        assert_eq!(wire, original);
                    }
                    if !bytes_per_slot.is_multiple_of(channels) {
                        // Native stereo splits an odd slot into unequal-length units.
                        assert_eq!(bytes, None);
                    } else if (turn == 0 || turn == 7)
                        && (live_widths.contains(&(channels, bytes_per_slot / channels))
                            || [20, 26, 30, 40, 60, 100].contains(&(bytes_per_slot / channels)))
                    {
                        assert_eq!(
                            bytes,
                            Some(1),
                            "{channels} channels, {slots} slots, {bytes_per_slot} bytes"
                        );
                    } else if turn == 2 {
                        assert_ne!(
                            bytes,
                            Some(1),
                            "the first silent PCM still carries prior audio"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn literal_suffixes_and_repeated_units_have_strict_bounds() {
        let mut raw = [0u8; 80];
        raw[38..40].copy_from_slice(&[4, 6]);
        raw[78..80].copy_from_slice(&[4, 6]);
        let mut packed = [0u8; MAX_PACKET];
        assert_eq!(compact(&raw, 40, &mut packed), Some(3));
        assert_eq!(&packed[..3], &[40, 4, 6]);
        let mut out = [0xffu8; MAX_PACKET];
        assert_eq!(expand(&packed[..3], 40, &mut out), Some(80));
        assert_eq!(out[..80], raw);
        raw[44] = 1;
        assert_eq!(compact(&raw, 40, &mut packed), None);
        assert_eq!(expand(&[19], 40, &mut out), None);
        assert_eq!(expand(&[121], 40, &mut out), None);
        assert_eq!(expand(&[40], 40, &mut out[..79]), None);
        assert_eq!(expand(&[], 20, &mut out), None);
        assert_eq!(expand(&[40], 60, &mut out), None);
        assert_eq!(expand(&[20; 39], 40, &mut out), None);
        assert_eq!(expand(&[40; 40], 40, &mut out), None);
    }
}
