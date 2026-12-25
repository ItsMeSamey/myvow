//! Stereo 48 kHz, ten milliseconds per source. Each authenticated datagram
//! carries at most 960 sample bytes, even on the lossless route.
use super::{PrimaryFormat, FRAME_SAMPLES, HEADER, LONG_NEXT, REPAIR, SEQUENCE_MASK};
use std::time::{Duration, Instant};

pub(crate) const MAX_SOURCE: usize = FRAME_SAMPLES * 2;
pub(crate) const CHUNK: usize = FRAME_SAMPLES;

pub(super) fn is_ldac(data: &[u8]) -> bool {
    matches!(data.len(), 991 | 1321) && data[0] <= 3
}

pub(super) fn encode(format: PrimaryFormat, pcm: &[i16], out: &mut [u8]) -> usize {
    if pcm.len() != FRAME_SAMPLES || !format.is_linear() {
        return 0;
    }
    if format == PrimaryFormat::Flac {
        if let Some(len) = super::flac::encode(pcm, out) {
            // A full datagram implies another fragment follows. Use the
            // uncompressed two-datagram representation at that boundary.
            if len != CHUNK {
                return len;
            }
        }
    }
    if out.len() < MAX_SOURCE {
        return 0;
    }
    for (sample, chunk) in pcm.iter().zip(out.chunks_exact_mut(2)) {
        chunk.copy_from_slice(&sample.to_le_bytes());
    }
    MAX_SOURCE
}

pub(super) fn decode(format: PrimaryFormat, data: &[u8], pcm: &mut [i16]) -> bool {
    if pcm.len() != FRAME_SAMPLES || !format.is_linear() {
        return false;
    }
    if data.len() == MAX_SOURCE {
        for (sample, chunk) in pcm.iter_mut().zip(data.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(*chunk);
        }
        return true;
    }
    format == PrimaryFormat::Flac
        && data.len() != CHUNK
        && data.starts_with(&[0xff, 0xf8])
        && super::flac::decode(data, pcm)
}

pub(crate) fn fragment(record: &[u8]) -> bool {
    let Some((header, payload)) = record.split_first_chunk::<HEADER>() else {
        return false;
    };
    let word = u32::from_le_bytes(*header);
    (payload.len() == CHUNK || word & LONG_NEXT != 0)
        && PrimaryFormat::from_header(word).is_some_and(PrimaryFormat::is_linear)
}

// LONG_NEXT identifies the second part of a linear-format source. Never
// combine fragments from different bindings, sequences or signal states.
struct Half {
    word: u32,
    generation: u64,
    at: Instant,
    data: [u8; CHUNK],
    len: usize,
}

#[derive(Default)]
pub(crate) struct Fragments([Option<Half>; 12]);

impl Fragments {
    pub(crate) fn assemble<'a>(
        &mut self,
        record: &'a [u8],
        generation: u64,
        now: Instant,
        output: &'a mut [u8; HEADER + MAX_SOURCE],
    ) -> Option<&'a [u8]> {
        let (header, bytes) = record.split_first_chunk::<HEADER>()?;
        let word = u32::from_le_bytes(*header);
        let format = PrimaryFormat::from_header(word)?;
        if !format.is_linear()
            || word & REPAIR != 0
            || !(1..=CHUNK).contains(&bytes.len())
            || ((word & LONG_NEXT == 0 || format == PrimaryFormat::Pcm16) && bytes.len() != CHUNK)
        {
            return None;
        }
        let index = (word as usize & SEQUENCE_MASK as usize) % self.0.len();
        let slot = &mut self.0[index];
        if let Some(half) = slot.take().filter(|half| {
            half.word ^ word == LONG_NEXT
                && half.generation == generation
                && now.saturating_duration_since(half.at) <= Duration::from_millis(120)
        }) {
            output[..HEADER].copy_from_slice(&(word & !LONG_NEXT).to_le_bytes());
            let (first, second) = if word & LONG_NEXT == 0 {
                (bytes, &half.data[..half.len])
            } else {
                (&half.data[..half.len], bytes)
            };
            output[HEADER..HEADER + CHUNK].copy_from_slice(first);
            let end = HEADER + CHUNK + second.len();
            output[HEADER + CHUNK..end].copy_from_slice(second);
            Some(&output[..end])
        } else {
            let mut data = [0; CHUNK];
            data[..bytes.len()].copy_from_slice(bytes);
            *slot = Some(Half {
                word,
                generation,
                at: now,
                data,
                len: bytes.len(),
            });
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::typed_header;

    #[test]
    fn lossless_stereo_reassembles_out_of_order_and_rejects_stale_halves() {
        let input: [i16; FRAME_SAMPLES] = std::array::from_fn(|n| (n * 15737) as i16);
        let mut data = [0; MAX_SOURCE];
        encode(PrimaryFormat::Pcm16, &input, &mut data);
        let half = |n: usize| {
            let mut packet = [0; HEADER + CHUNK];
            packet[..HEADER].copy_from_slice(&typed_header(
                11,
                true,
                n as u8 + 1,
                PrimaryFormat::Pcm16,
                false,
            ));
            packet[HEADER..].copy_from_slice(&data[n * CHUNK..][..CHUNK]);
            packet
        };
        let (a, b) = (half(0), half(1));
        let mut out = [0; HEADER + MAX_SOURCE];
        let mut fragments = Fragments::default();
        let t = Instant::now();
        assert!(fragments.assemble(&a, 1, t, &mut out).is_none());
        assert!(fragments.assemble(&b, 2, t, &mut out).is_none());
        let t = t + Duration::from_secs(1);
        assert!(fragments.assemble(&a, 2, t, &mut out).is_none());
        let t = t + Duration::from_secs(1);
        assert!(fragments.assemble(&b, 2, t, &mut out).is_none());
        let record = fragments.assemble(&a, 2, t, &mut out).unwrap();
        let mut decoded = [0; FRAME_SAMPLES];
        decode(PrimaryFormat::Pcm16, &record[HEADER..], &mut decoded);
        assert_eq!(input, decoded);
    }

    #[test]
    fn flac_round_trips_and_uses_raw_for_high_entropy_sources() {
        let mut bytes = [0; MAX_SOURCE];
        let mut pcm = [0; FRAME_SAMPLES];
        let mut decoded = [1; FRAME_SAMPLES];
        let short = encode(PrimaryFormat::Flac, &pcm, &mut bytes);
        assert!(short < CHUNK && bytes.starts_with(&[0xff, 0xf8]));
        assert!(decode(PrimaryFormat::Flac, &bytes[..short], &mut decoded));
        assert_eq!(decoded, pcm);
        let mut random = 123u32;
        for sample in &mut pcm {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            *sample = (random >> 16) as i16;
        }
        let n = encode(PrimaryFormat::Flac, &pcm, &mut bytes);
        assert_eq!(n, MAX_SOURCE);
        assert!(decode(PrimaryFormat::Flac, &bytes[..n], &mut decoded));
        assert_eq!(decoded, pcm);
    }

    #[test]
    fn compressed_frame_equal_to_one_fragment_uses_raw_stereo() {
        let mut seed = 11u32;
        let pcm: [i16; FRAME_SAMPLES] = std::array::from_fn(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (((seed as i32 >> 16) * 83) >> 15) as i16
        });
        let mut data = [0; MAX_SOURCE];
        assert_eq!(super::super::flac::encode(&pcm, &mut data), Some(CHUNK));
        assert_eq!(encode(PrimaryFormat::Flac, &pcm, &mut data), MAX_SOURCE);
        let mut decoded = [0; FRAME_SAMPLES];
        assert!(decode(PrimaryFormat::Flac, &data, &mut decoded));
        assert_eq!(decoded, pcm);
    }

    #[test]
    fn variable_second_half_works_in_both_orders_and_preserves_exact_size() {
        for tail in [1, 31, 361, 959, 960] {
            let mut first = vec![5; HEADER + CHUNK];
            first[..HEADER].copy_from_slice(&typed_header(88, true, 1, PrimaryFormat::Flac, false));
            let mut second = vec![7; HEADER + tail];
            second[..HEADER].copy_from_slice(&typed_header(
                88,
                true,
                2,
                PrimaryFormat::Flac,
                false,
            ));
            assert!(fragment(&first) && fragment(&second));
            assert!(!fragment(&first[..HEADER + CHUNK - 1]));
            for (a, b) in [(&first, &second), (&second, &first)] {
                let mut fragments = Fragments::default();
                let mut out = [0; HEADER + MAX_SOURCE];
                let now = Instant::now();
                assert!(fragments.assemble(a, 9, now, &mut out).is_none());
                let full = fragments.assemble(b, 9, now, &mut out).unwrap();
                assert_eq!(&full[..HEADER + CHUNK], first.as_slice());
                assert_eq!(&full[HEADER + CHUNK..], &second[HEADER..]);
            }
        }
        assert!(!fragment(&[]));
        assert!(is_ldac(&[3; 991]) && is_ldac(&[0; 1321]));
        assert!(!is_ldac(&[4; 991]) && !is_ldac(&[0xff; 1321]) && !is_ldac(&[]));
    }
}
