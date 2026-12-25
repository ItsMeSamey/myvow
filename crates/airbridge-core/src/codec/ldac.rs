//! LDAC HQ at 48 kHz. Four 480-frame transport slots carry fifteen
//! 128-frame LDAC blocks. The initial 96 zero frames cover the difference
//! between a transport slot and complete blocks without resampling.
use std::{ffi::c_void, ptr::NonNull};

const BLOCK: usize = 128 * 2;
const SLOT: usize = 480 * 2;
const CARRY: usize = 96 * 2;
const BYTES: usize = 330;

unsafe extern "C" {
    fn vow_ldac_encoder() -> *mut c_void;
    fn vow_ldac_destroy_encoder(h: *mut c_void);
    fn vow_ldac_encode(h: *mut c_void, pcm: *const i16, out: *mut u8) -> i32;
    fn vow_ldac_decoder() -> *mut c_void;
    fn vow_ldac_destroy_decoder(h: *mut c_void);
    fn vow_ldac_decode(h: *mut c_void, data: *const u8, pcm: *mut i16) -> i32;
}

struct State {
    handle: NonNull<c_void>,
    destroy: unsafe extern "C" fn(*mut c_void),
    phase: u8,
    tail: [i16; CARRY],
}

// Each handle owns its history and is accessed only via a unique borrow.
// Shared native lookup tables are initialized once and then read-only.
unsafe impl Send for State {}

impl Drop for State {
    fn drop(&mut self) {
        // SAFETY: the corresponding constructor allocated this unique handle.
        unsafe { (self.destroy)(self.handle.as_ptr()) };
    }
}

impl State {
    fn new(
        create: unsafe extern "C" fn() -> *mut c_void,
        destroy: unsafe extern "C" fn(*mut c_void),
    ) -> Option<Box<Self>> {
        // SAFETY: both native constructors are argument-free and return null on failure.
        let handle = NonNull::new(unsafe { create() })?;
        Some(Box::new(Self {
            handle,
            destroy,
            phase: 0,
            tail: [0; CARRY],
        }))
    }
}

#[derive(Default)]
pub(crate) struct Encoder(Option<Box<State>>);

impl Encoder {
    pub(crate) fn encode(&mut self, pcm: &[i16], out: &mut [u8]) -> Option<usize> {
        if pcm.len() != SLOT {
            return None;
        }
        if self.0.is_none() {
            self.0 = State::new(vow_ldac_encoder, vow_ldac_destroy_encoder);
        }
        let state = self.0.as_mut()?;
        let carry = CARRY - usize::from(state.phase) * 64;
        let count = (carry + SLOT) / BLOCK;
        let len = 1 + BYTES * count;
        let out = out.get_mut(..len)?;
        out[0] = state.phase;
        let mut input = [0i16; SLOT + CARRY];
        input[..carry].copy_from_slice(&state.tail[..carry]);
        input[carry..carry + SLOT].copy_from_slice(pcm);
        for (samples, frame) in input
            .chunks_exact(BLOCK)
            .zip(out[1..].chunks_exact_mut(BYTES))
        {
            // SAFETY: the adapter reads 128 stereo frames and writes exactly 330 bytes.
            if unsafe {
                vow_ldac_encode(state.handle.as_ptr(), samples.as_ptr(), frame.as_mut_ptr())
            } != 1
            {
                self.0 = None;
                return None;
            }
        }
        let tail = &input[count * BLOCK..carry + SLOT];
        state.tail[..tail.len()].copy_from_slice(tail);
        state.phase = (state.phase + 1) % 4;
        Some(len)
    }
}

#[derive(Default)]
pub(crate) struct Decoder(Option<Box<State>>);

impl Decoder {
    pub(crate) fn decode(&mut self, data: &[u8], pcm: &mut [i16]) -> bool {
        let Some((&phase, data)) = data.split_first() else {
            return false;
        };
        if phase >= 4
            || data.len() != if phase == 3 { 3 * BYTES } else { 4 * BYTES }
            || pcm.len() != SLOT
        {
            return false;
        }
        if self.0.as_ref().is_none_or(|s| s.phase != phase) {
            // A missing block invalidates overlap and any previous tail.
            self.0 = State::new(vow_ldac_decoder, vow_ldac_destroy_decoder);
        }
        let Some(state) = self.0.as_mut() else {
            return false;
        };
        let prefix = usize::from(phase) * 64;
        let mut output = [0i16; SLOT + CARRY];
        output[..prefix].copy_from_slice(&state.tail[..prefix]);
        for (frame, samples) in data
            .chunks_exact(BYTES)
            .zip(output[prefix..].chunks_exact_mut(BLOCK))
        {
            // SAFETY: fixed-size slices match the checked 48 kHz stereo decoder.
            if unsafe {
                vow_ldac_decode(state.handle.as_ptr(), frame.as_ptr(), samples.as_mut_ptr())
            } != 1
            {
                self.0 = None;
                return false;
            }
        }
        pcm.copy_from_slice(&output[..SLOT]);
        state.tail.copy_from_slice(&output[SLOT..]);
        state.phase = (phase + 1) % 4;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hq_round_trip_preserves_stereo_cadence_and_delay() {
        let (mut encoder, mut decoder) = (Encoder::default(), Decoder::default());
        let mut packet = [0; 1920];
        let mut pcm = [0; SLOT];
        let mut input = Vec::new();
        let mut output = Vec::new();
        for i in 0..40 {
            let samples: [i16; SLOT] = std::array::from_fn(|j| {
                let t = (i * 480 + j / 2) as f64;
                let hz = if j % 2 == 0 { 441.0 } else { 883.0 };
                (15000.0 * (t * std::f64::consts::TAU * hz / 48000.0).sin()) as i16
            });
            let n = encoder.encode(&samples, &mut packet).unwrap();
            assert_eq!(n, if i % 4 == 3 { 991 } else { 1321 });
            assert_eq!(packet[0], (i % 4) as u8);
            assert!(packet[1..n].chunks_exact(330).all(|frame| frame[0] == 0xaa));
            assert!(decoder.decode(&packet[..n], &mut pcm));
            input.extend(samples);
            output.extend(pcm);
        }
        let mse = input
            .iter()
            .zip(&output[224 * 2..])
            .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
            .sum::<f64>()
            / output.len() as f64;
        assert!(mse.sqrt() < 120.0, "RMS error {}", mse.sqrt());
    }

    #[test]
    fn bad_packets_and_a_lost_slot_do_not_poison_following_silence() {
        let (mut encoder, mut decoder) = (Encoder::default(), Decoder::default());
        let mut data = [0; 1920];
        let mut pcm = [1; SLOT];
        assert!(!decoder.decode(&data[..1321], &mut pcm));
        assert!(!decoder.decode(&data[..1], &mut pcm));
        assert!(encoder.encode(&pcm, &mut data[..1]).is_none());
        for i in 0..8 {
            let n = encoder.encode(&[0; SLOT], &mut data).unwrap();
            if i == 2 {
                continue;
            }
            if i == 4 {
                let mut corrupt = data;
                corrupt[2] = 255;
                assert!(!decoder.decode(&corrupt[..n], &mut pcm));
            }
            assert!(decoder.decode(&data[..n], &mut pcm));
            assert_eq!(pcm, [0; SLOT]);
        }
    }
}
