//! Independent FLAC frames for 10 ms of stereo 48 kHz PCM16. Each transport
//! unit starts at frame zero, with no file metadata or shared history.
//! This bounded subset uses independent or left/side stereo, constant,
//! verbatim and fixed predictor subframes with one Rice partition.

const FRAMES: usize = 480;
const SAMPLES: usize = FRAMES * 2;
const RAW_BYTES: usize = SAMPLES * 2;
const HEADER: usize = 8;
type Channel = [i32; FRAMES];

fn crc16(bytes: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in bytes {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc & 0x8000 != 0 { 0x8005 } else { 0 };
        }
    }
    crc
}

fn header(side: bool) -> [u8; HEADER] {
    // Fixed-block sync, explicit 16-bit block length, 48 kHz, channel
    // assignment, 16-bit depth, frame zero, block length minus one, CRC8.
    let mut bytes = [
        0xff,
        0xf8,
        0x7a,
        if side { 0x88 } else { 0x18 },
        0,
        1,
        0xdf,
        0,
    ];
    let mut crc = 0u8;
    for &b in &bytes[..7] {
        crc ^= b;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc & 128 != 0 { 7 } else { 0 };
        }
    }
    bytes[7] = crc;
    bytes
}

#[derive(Clone, Copy)]
enum Mode {
    Constant,
    Verbatim,
    Fixed { order: usize, rice: usize },
}

struct Plan {
    mode: Mode,
    bits: usize,
}

fn predict(s: &Channel, i: usize, order: usize) -> i32 {
    // Samples are validated at 16 or 17 bits before entering the history.
    match order {
        0 => 0,
        1 => s[i - 1],
        2 => 2 * s[i - 1] - s[i - 2],
        3 => 3 * (s[i - 1] - s[i - 2]) + s[i - 3],
        4 => 4 * (s[i - 1] + s[i - 3]) - 6 * s[i - 2] - s[i - 4],
        _ => unreachable!(),
    }
}

fn residual(s: &Channel, i: usize, order: usize) -> u32 {
    let e = s[i] - predict(s, i, order);
    ((e << 1) ^ (e >> 31)) as u32
}

fn plan(samples: &Channel, width: usize) -> Plan {
    if samples.iter().all(|&v| v == samples[0]) {
        return Plan {
            mode: Mode::Constant,
            bits: 8 + width,
        };
    }
    let mut best = Plan {
        mode: Mode::Verbatim,
        bits: 8 + FRAMES * width,
    };
    let mut folded = [0u32; FRAMES];
    for order in 0..=4 {
        let mut total = 0u32;
        for i in order..FRAMES {
            folded[i] = residual(samples, i, order);
            total += folded[i];
        }
        // Evaluate the actual cost around the mean folded error, including
        // warmup samples, the residual header and unary stop bits.
        let count = FRAMES - order;
        let center = (total / count as u32).checked_ilog2().unwrap_or(0).min(14) as usize;
        for rice in center.saturating_sub(1)..=(center + 1).min(14) {
            let unary: u32 = folded[order..].iter().map(|x| x >> rice).sum();
            let bits = 8 + width * order + 10 + count * (1 + rice) + unary as usize;
            if bits < best.bits {
                best = Plan {
                    mode: Mode::Fixed { order, rice },
                    bits,
                };
            }
        }
    }
    best
}

struct Writer<'a> {
    bytes: &'a mut [u8],
    bit: usize,
}

impl Writer<'_> {
    // The exact bit count is checked before writing either subframe.
    fn put(&mut self, value: u32, mut count: usize) {
        while count > 0 {
            let room = 8 - self.bit % 8;
            let n = room.min(count);
            count -= n;
            let mask = (1u32 << n) - 1;
            self.bytes[self.bit / 8] |= (((value >> count) & mask) << (room - n)) as u8;
            self.bit += n;
        }
    }

    fn channel(&mut self, samples: &Channel, width: usize, mode: Mode) {
        match mode {
            Mode::Constant => {
                self.put(0, 8);
                self.put(samples[0] as u32, width);
            }
            Mode::Verbatim => {
                self.put(2, 8);
                for &v in samples {
                    self.put(v as u32, width);
                }
            }
            Mode::Fixed { order, rice } => {
                self.put(16 + 2 * order as u32, 8);
                for &v in &samples[..order] {
                    self.put(v as u32, width);
                }
                // Method 0, partition order 0 and a four-bit Rice parameter.
                self.put(rice as u32, 10);
                for i in order..FRAMES {
                    let folded = residual(samples, i, order);
                    self.bit += (folded >> rice) as usize;
                    self.put(1, 1);
                    self.put(folded, rice);
                }
            }
        }
    }
}

pub(crate) fn encode(pcm: &[i16], out: &mut [u8]) -> Option<usize> {
    if pcm.len() != SAMPLES {
        return None;
    }
    let mut left = [0; FRAMES];
    let mut right = [0; FRAMES];
    let mut side = [0; FRAMES];
    for (i, pair) in pcm.chunks_exact(2).enumerate() {
        left[i] = i32::from(pair[0]);
        right[i] = i32::from(pair[1]);
        side[i] = left[i] - right[i];
    }
    let first = plan(&left, 16);
    let stereo = plan(&right, 16);
    let difference = plan(&side, 17);
    let decorrelate = difference.bits < stereo.bits;
    let (channel, width, second) = if decorrelate {
        (&side, 17, difference)
    } else {
        (&right, 16, stereo)
    };
    let end = HEADER + (first.bits + second.bits).div_ceil(8);
    let size = end + 2;
    if size >= RAW_BYTES || size > out.len() {
        return None;
    }
    out[..HEADER].copy_from_slice(&header(decorrelate));
    out[HEADER..end].fill(0);
    let mut writer = Writer {
        bytes: &mut out[HEADER..end],
        bit: 0,
    };
    writer.channel(&left, 16, first.mode);
    writer.channel(channel, width, second.mode);
    debug_assert_eq!(writer.bit, first.bits + second.bits);
    let sum = crc16(&out[..end]);
    out[end..size].copy_from_slice(&sum.to_be_bytes());
    Some(size)
}

struct Reader<'a> {
    bytes: &'a [u8],
    bit: usize,
}

impl Reader<'_> {
    fn get(&mut self, mut count: usize) -> Option<u32> {
        let mut value = 0;
        while count > 0 {
            let byte = *self.bytes.get(self.bit / 8)?;
            let available = 8 - self.bit % 8;
            let n = count.min(available);
            let part = u32::from(byte >> (available - n)) & ((1 << n) - 1);
            value = (value << n) | part;
            self.bit += n;
            count -= n;
        }
        Some(value)
    }

    fn signed(&mut self, width: usize) -> Option<i32> {
        let shift = 32 - width;
        Some(((self.get(width)? << shift) as i32) >> shift)
    }

    fn channel(&mut self, output: &mut Channel, width: usize) -> Option<()> {
        let kind = self.get(8)?;
        let order = match kind {
            0 => {
                output.fill(self.signed(width)?);
                return Some(());
            }
            2 => {
                for value in output {
                    *value = self.signed(width)?;
                }
                return Some(());
            }
            16 | 18 | 20 | 22 | 24 => ((kind - 16) / 2) as usize,
            _ => return None,
        };
        for value in &mut output[..order] {
            *value = self.signed(width)?;
        }
        let rice = self.get(10)?;
        if rice > 14 {
            return None;
        }
        let limit = 1 << (width - 1);
        for i in order..FRAMES {
            // At most 15,352 bits in a whole frame, so shifting the unary
            // quotient by at most 14 cannot overflow even on malformed input.
            let mut quotient = 0u32;
            while self.get(1)? == 0 {
                quotient += 1;
            }
            let folded = (quotient << rice) | self.get(rice as usize)?;
            let error = (folded >> 1) as i32 ^ -((folded & 1) as i32);
            let sample = predict(output, i, order) + error;
            if !(-limit..limit).contains(&sample) {
                return None;
            }
            output[i] = sample;
        }
        Some(())
    }
}

pub(crate) fn decode(data: &[u8], pcm: &mut [i16]) -> bool {
    if pcm.len() != SAMPLES || !(HEADER + 2..RAW_BYTES).contains(&data.len()) {
        return false;
    }
    let side = data[3] == 0x88;
    let end = data.len() - 2;
    if data[..HEADER] != header(side) || crc16(&data[..end]).to_be_bytes() != data[end..] {
        return false;
    }
    let mut bits = Reader {
        bytes: &data[HEADER..end],
        bit: 0,
    };
    let mut left = [0; FRAMES];
    let mut right = [0; FRAMES];
    if bits.channel(&mut left, 16).is_none()
        || bits.channel(&mut right, 16 + usize::from(side)).is_none()
    {
        return false;
    }
    let remaining = bits.bytes.len() * 8 - bits.bit;
    if remaining > 7 || bits.get(remaining) != Some(0) {
        return false;
    }
    if side {
        for (d, l) in right.iter_mut().zip(left.iter()) {
            *d = *l - *d;
            if i16::try_from(*d).is_err() {
                return false;
            }
        }
    }
    for (i, frame) in pcm.chunks_exact_mut(2).enumerate() {
        frame[0] = left[i] as i16;
        frame[1] = right[i] as i16;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> [[i16; SAMPLES]; 5] {
        let mut random = 0xa7f113u32;
        let mut rows = [[0; SAMPLES]; 5];
        for i in 0..FRAMES {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = (random >> 16) as i16;
            let ramp = i as i16 * 64 - 16384;
            let pair = 2 * i..2 * i + 2;
            rows[0][pair.clone()].copy_from_slice(&[i16::MIN, i16::MAX]);
            rows[1][pair.clone()].copy_from_slice(&[ramp, -ramp]);
            rows[2][pair.clone()].copy_from_slice(&[v, v]);
            rows[3][pair.clone()].copy_from_slice(&[v / 4, v / 4 + (i % 7) as i16]);
            rows[4][pair].copy_from_slice(&[ramp, v]);
        }
        rows
    }

    #[test]
    fn stereo_exact_with_dirty_output_buffers_and_tight_sizes() {
        for pcm in fixtures() {
            let mut encoded = [255; RAW_BYTES];
            let n = encode(&pcm, &mut encoded).unwrap();
            assert!(n < RAW_BYTES);
            let mut out = [-1; SAMPLES];
            assert!(decode(&encoded[..n], &mut out));
            assert_eq!(pcm, out);
            assert_eq!(encode(&pcm, &mut encoded[..n - 1]), None);
            assert_eq!(encode(&pcm, &mut encoded[..n]), Some(n));
        }
    }

    #[test]
    fn incompressible_input_selects_raw_without_clobbering_output() {
        let mut random = 11u32;
        let pcm: [i16; SAMPLES] = std::array::from_fn(|_| {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            (random >> 16) as i16
        });
        let mut out = [99; RAW_BYTES];
        assert_eq!(encode(&pcm, &mut out), None);
        assert_eq!(encode(&pcm[1..], &mut out), None);
        assert_eq!(out, [99; RAW_BYTES]);
    }

    #[test]
    fn corrupt_truncated_and_unsupported_subframes_leave_audio_untouched() {
        let mut encoded = [0; RAW_BYTES];
        let n = encode(&fixtures()[1], &mut encoded).unwrap();
        let mut out = [123; SAMPLES];
        for i in 0..n {
            assert!(!decode(&encoded[..i], &mut out));
        }
        encoded[HEADER] ^= 1;
        assert!(!decode(&encoded[..n], &mut out));
        // A valid checksum must not make malformed unary data acceptable.
        encoded[HEADER..n - 2].fill(0);
        encoded[HEADER] = 16;
        let crc = crc16(&encoded[..n - 2]);
        encoded[n - 2..n].copy_from_slice(&crc.to_be_bytes());
        assert!(!decode(&encoded[..n], &mut out));
        assert_eq!(out, [123; SAMPLES]);
    }

    #[test]
    #[ignore = "requires the reference flac command"]
    fn reference_decoder_recovers_exact_stereo() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        for pcm in fixtures() {
            let mut encoded = [0; RAW_BYTES];
            let n = encode(&pcm, &mut encoded).unwrap();
            // Add a single final STREAMINFO metadata block for the file reader.
            let mut file = b"fLaC\x80\x00\x00\x22".to_vec();
            file.extend_from_slice(&[1, 224, 1, 224, 0, 0, 0, 0, 0, 0]);
            let info = (48000u64 << 44) | (1 << 41) | (15 << 36) | FRAMES as u64;
            file.extend_from_slice(&info.to_be_bytes());
            file.extend_from_slice(&[0; 16]);
            file.extend_from_slice(&encoded[..n]);
            let mut child = Command::new("flac")
                .args([
                    "-d",
                    "-s",
                    "-c",
                    "--force-raw-format",
                    "--endian=little",
                    "--sign=signed",
                    "-",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&file).unwrap();
            let result = child.wait_with_output().unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(
                result.stdout,
                pcm.into_iter()
                    .flat_map(i16::to_le_bytes)
                    .collect::<Vec<_>>()
            );
        }
    }
}
