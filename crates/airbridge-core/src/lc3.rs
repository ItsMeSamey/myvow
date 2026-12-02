//! Native LC3 encodes one 10 ms unit per channel at a time.
use std::{ffi::c_void, io, ptr};

mod mono;
#[cfg(test)]
mod tests;
pub(crate) use mono::MonoMix;

const FRAME_US: i32 = 10_000;
const PCM_HZ: i32 = 48_000;
const FRAMES: usize = 480;
const S16: i32 = 0;
pub(crate) const DELAY_FRAMES: usize = 120;

type ChangeRate = unsafe extern "C" fn(*mut c_void, i32);
type Setup = unsafe extern "C" fn(i32, i32, i32, *mut c_void) -> *mut c_void;
unsafe extern "C" {
    fn memcmp(left: *const c_void, right: *const c_void, size: usize) -> i32;
    fn vow_lc3_encoder_change_rate(state: *mut c_void, coded_hz: i32);
    fn vow_lc3_decoder_change_rate(state: *mut c_void, coded_hz: i32);
    fn vow_lc3_sync_stereo_noise(concealed: *const c_void, original: *mut c_void);
    fn vow_lc3_valid_lane(coded_hz: i32, input: *const c_void, nbytes: i32) -> i32;
    fn lc3_encoder_size(dt_us: i32, sr_pcm_hz: i32) -> u32;
    fn lc3_decoder_size(dt_us: i32, sr_pcm_hz: i32) -> u32;
    fn lc3_setup_encoder(dt_us: i32, sr_hz: i32, sr_pcm_hz: i32, mem: *mut c_void) -> *mut c_void;
    fn lc3_setup_decoder(dt_us: i32, sr_hz: i32, sr_pcm_hz: i32, mem: *mut c_void) -> *mut c_void;
    fn lc3_encode(
        state: *mut c_void,
        fmt: i32,
        pcm: *const c_void,
        stride: i32,
        nbytes: i32,
        out: *mut c_void,
    ) -> i32;
    fn lc3_decode(
        state: *mut c_void,
        input: *const c_void,
        nbytes: i32,
        fmt: i32,
        pcm: *mut c_void,
        stride: i32,
    ) -> i32;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Profile {
    channels: usize,
    coded_hz: i32,
}

impl Profile {
    fn for_payload(channels: usize, bytes: usize) -> Option<Self> {
        if !(1..=2).contains(&channels) || !(20 * channels..=400 * channels).contains(&bytes) {
            return None;
        }
        // Very small full-band LC3 frames can clip at modest source levels.
        let coded_hz = if bytes / channels < 30 {
            16_000
        } else {
            PCM_HZ
        };
        Some(Self { channels, coded_hz })
    }

    fn lane(self, bytes: usize, channel: usize) -> std::ops::Range<usize> {
        (bytes * channel / self.channels)..(bytes * (channel + 1) / self.channels)
    }
}

/// Checks whether every channel in one 10 ms unit would decode as original.
pub(crate) fn valid_original(channels: usize, bytes: &[u8]) -> bool {
    let Some(profile) = Profile::for_payload(channels, bytes.len()) else {
        return false;
    };
    (0..channels).all(|channel| {
        let lane = &bytes[profile.lane(bytes.len(), channel)];
        // SAFETY: the native parser reads this bounded lane into its own scratch.
        unsafe {
            vow_lc3_valid_lane(profile.coded_hz, lane.as_ptr().cast(), lane.len() as i32) != 0
        }
    })
}

// liblc3 uses caller-owned, pointer-aligned storage and returns its input address as the handle.
struct Contexts {
    lanes: [Box<[usize]>; 2],
    setup: Setup,
    change_rate: ChangeRate,
    profile: Option<Profile>,
}

fn copy_native_lane(source: &[usize], destination: &mut [usize]) {
    assert_eq!(source.len(), destination.len());
    // SAFETY: these equally sized allocations do not overlap. Copying the
    // representation preserves native padding without interpreting it in Rust.
    unsafe { ptr::copy_nonoverlapping(source.as_ptr(), destination.as_mut_ptr(), source.len()) };
}

impl Contexts {
    fn new(size: u32, setup: Setup, change_rate: ChangeRate) -> io::Result<Self> {
        if size == 0 {
            return Err(io::Error::other(
                "LC3 does not support the configured frame duration",
            ));
        }
        let words = (size as usize).div_ceil(size_of::<usize>());
        let buffer = || -> io::Result<Box<[usize]>> {
            let mut storage = Vec::new();
            storage.try_reserve_exact(words).map_err(io::Error::other)?;
            storage.resize(words, 0);
            Ok(storage.into_boxed_slice())
        };
        Ok(Self {
            lanes: [buffer()?, buffer()?],
            setup,
            change_rate,
            profile: None,
        })
    }

    fn prepare(&mut self, target: Profile) -> bool {
        if let Some(previous) = self.profile {
            if previous == target {
                return true;
            }
            if previous.channels == 1 && target.channels == 2 {
                // Both new stereo lanes follow the preceding mono audio. The pinned
                // native contexts store offsets and value fields, never interior pointers.
                let [left, right] = &mut self.lanes;
                copy_native_lane(left, right);
            }
            if previous.coded_hz != target.coded_hz {
                for lane in &mut self.lanes[..previous.channels.max(target.channels)] {
                    // SAFETY: every lane here is initialized (or just cloned), and both
                    // rates use the same 10 ms duration, 48 kHz PCM and allocation size.
                    unsafe { (self.change_rate)(lane.as_mut_ptr().cast(), target.coded_hz) };
                }
            }
            self.profile = Some(target);
            return true;
        }
        for lane in &mut self.lanes[..target.channels] {
            let memory = lane.as_mut_ptr().cast();
            // SAFETY: the matching codec size query at the PCM rate accounts for all
            // trailing buffers. The allocation remains aligned and exclusively owned.
            if unsafe { (self.setup)(FRAME_US, target.coded_hz, PCM_HZ, memory) } != memory {
                self.profile = None;
                return false;
            }
        }
        self.profile = Some(target);
        true
    }
}

pub(crate) struct Encoder {
    contexts: Contexts,
    mono: MonoMix,
}

impl Encoder {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: the native size query takes standard numeric configuration values.
        let size = unsafe { lc3_encoder_size(FRAME_US, PCM_HZ) };
        Ok(Self {
            contexts: Contexts::new(size, lc3_setup_encoder, vow_lc3_encoder_change_rate)?,
            mono: MonoMix::default(),
        })
    }

    pub(crate) fn reset(&mut self) {
        self.contexts.profile = None;
        self.mono = MonoMix::default();
    }

    /// Probe one zero step on a temporary copy, leaving all live history intact.
    /// Called only by the sender when it already has queued digital silence.
    pub(crate) fn fixed_zero_step(&self, channels: usize, encoded: &mut [u8]) -> bool {
        let Some(profile) = Profile::for_payload(channels, encoded.len()) else {
            return false;
        };
        if self.contexts.profile != Some(profile) || self.mono != MonoMix::default() {
            return false;
        }
        // liblc3 keeps offsets within each arena. One temporary aligned lane
        // suffices for both sides. Failure to allocate keeps normal encoding.
        let words = self.contexts.lanes[0].len();
        let mut scratch = Vec::<usize>::new();
        if scratch.try_reserve_exact(words).is_err() {
            return false;
        }
        let temporary = scratch.as_mut_ptr();
        let zero = [0_i16; FRAMES];
        for (channel, original) in self.contexts.lanes[..channels].iter().enumerate() {
            let range = profile.lane(encoded.len(), channel);
            let lane = &mut encoded[range];
            // SAFETY: the reserved aligned storage fits the entire source
            // arena including any native padding. The temporary context reads
            // only its own offsets and 480 input samples at stride one. Use C
            // object-representation comparison so Rust never interprets padding.
            unsafe {
                ptr::copy_nonoverlapping(original.as_ptr(), temporary, words);
                if lc3_encode(
                    temporary.cast(),
                    S16,
                    zero.as_ptr().cast(),
                    1,
                    lane.len() as i32,
                    lane.as_mut_ptr().cast(),
                ) != 0
                    || memcmp(
                        temporary.cast(),
                        original.as_ptr().cast(),
                        size_of_val(&**original),
                    ) != 0
                {
                    return false;
                }
            }
        }
        true
    }

    pub(crate) fn encode(&mut self, channels: usize, pcm: &[i16], encoded: &mut [u8]) -> bool {
        let Some(profile) = Profile::for_payload(channels, encoded.len()) else {
            return false;
        };
        if pcm.len() != 2 * FRAMES || !self.contexts.prepare(profile) {
            return false;
        }
        let mut mono = [0_i16; FRAMES];
        let input = if channels == 1 {
            self.mono.mix(pcm, &mut mono);
            &mono[..]
        } else {
            self.mono = MonoMix::default();
            pcm
        };
        for channel in 0..channels {
            let range = profile.lane(encoded.len(), channel);
            let output = &mut encoded[range];
            let state = self.contexts.lanes[channel].as_mut_ptr().cast();
            // SAFETY: the interleaved source has 480 samples per active lane.
            // Each exclusive output slice is exactly the length passed to C.
            let result = unsafe {
                lc3_encode(
                    state,
                    S16,
                    input[channel..].as_ptr().cast(),
                    channels as i32,
                    output.len() as i32,
                    output.as_mut_ptr().cast(),
                )
            };
            if result != 0 {
                self.reset();
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecodeResult {
    Original,
    /// One encoded stereo channel is original; the other underwent native concealment.
    PartialStereo,
    /// Native concealment advanced the decoder without an original source channel.
    Concealed,
    /// The native decoder could not be called with the supplied dimensions.
    Invalid,
}

pub(crate) struct Decoder {
    contexts: Contexts,
    coherent_units: u8,
    advanced_noise_lane: Option<usize>,
}

impl Decoder {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: the native size query takes standard numeric configuration values.
        let size = unsafe { lc3_decoder_size(FRAME_US, PCM_HZ) };
        Ok(Self {
            contexts: Contexts::new(size, lc3_setup_decoder, vow_lc3_decoder_change_rate)?,
            coherent_units: 0,
            advanced_noise_lane: None,
        })
    }

    pub(crate) fn reset(&mut self) {
        self.contexts.profile = None;
        self.coherent_units = 0;
        self.advanced_noise_lane = None;
    }

    /// Copies the complete predictive history into an already allocated decoder.
    pub(crate) fn copy_state_to(&self, destination: &mut Self) {
        for (source, target) in self
            .contexts
            .lanes
            .iter()
            .zip(&mut destination.contexts.lanes)
        {
            // Pinned liblc3 stores offsets relative to this lane's base address.
            copy_native_lane(source, target);
        }
        destination.contexts.profile = self.contexts.profile;
        destination.coherent_units = self.coherent_units;
        destination.advanced_noise_lane = self.advanced_noise_lane;
    }

    fn track_stereo_noise(&mut self, concealed: [bool; 2], pcm: &[i16]) {
        match concealed {
            [false, false] => {
                self.coherent_units = if coherent_stereo(pcm) {
                    (self.coherent_units + 1).min(2)
                } else {
                    0
                };
            }
            [true, false] => self.advanced_noise_lane = Some(0),
            [false, true] => self.advanced_noise_lane = Some(1),
            [true, true] => return,
        }
        if self.coherent_units < 2 {
            return;
        }
        if let Some(advanced) = self.advanced_noise_lane.take() {
            // Only one lane concealed earlier, so its random phase advanced.
            // A shared phase preserves correlated and opposite-phase programs.
            let source = self.contexts.lanes[advanced].as_ptr().cast();
            let destination = self.contexts.lanes[1 - advanced].as_mut_ptr().cast();
            // SAFETY: these are separate initialized native decoder states.
            unsafe { vow_lc3_sync_stereo_noise(source, destination) };
        }
    }

    pub(crate) fn decode(
        &mut self,
        channels: usize,
        encoded: Option<&[u8]>,
        pcm: &mut [i16],
    ) -> DecodeResult {
        if pcm.len() != 2 * FRAMES || !(1..=2).contains(&channels) {
            return DecodeResult::Invalid;
        }
        let profile = match encoded {
            Some(payload) => match Profile::for_payload(channels, payload.len()) {
                Some(profile) => profile,
                None => return DecodeResult::Invalid,
            },
            None => self
                .contexts
                .profile
                .filter(|p| p.channels == channels)
                .unwrap_or(Profile {
                    channels,
                    coded_hz: PCM_HZ,
                }),
        };
        let retire_right = channels == 1 && self.contexts.profile.is_some_and(|p| p.channels == 2);
        if !self.contexts.prepare(profile) {
            return DecodeResult::Invalid;
        }
        let mut concealed = [false; 2];
        let output_lanes = if retire_right { 2 } else { channels };
        for channel in 0..output_lanes {
            let (input, size) = encoded.map_or((ptr::null(), 0), |payload| {
                let input_lane = channel.min(channels - 1);
                let lane = &payload[profile.lane(payload.len(), input_lane)];
                (lane.as_ptr().cast(), lane.len() as i32)
            });
            // SAFETY: the exclusive output contains 480 samples at stride two
            // from either channel. Null input explicitly requests native PLC.
            let native = unsafe {
                lc3_decode(
                    self.contexts.lanes[channel].as_mut_ptr().cast(),
                    input,
                    size,
                    S16,
                    pcm[channel..].as_mut_ptr().cast(),
                    2,
                )
            };
            if native < 0 {
                self.reset();
                return DecodeResult::Invalid;
            }
            concealed[channel] = native != 0;
        }
        if channels == 2 {
            self.track_stereo_noise(concealed, pcm);
        } else {
            self.coherent_units = 0;
            self.advanced_noise_lane = None;
        }
        if retire_right {
            // The first samples still belong to the preceding stereo program.
            // Render that native overlap on the retiring lane, then blend into
            // the mono lane before its decoder state takes over both outputs.
            let span = DELAY_FRAMES as i32;
            for (offset, frame) in pcm.chunks_exact_mut(2).skip(DELAY_FRAMES).enumerate() {
                let mono = (offset + 1).min(DELAY_FRAMES) as i32;
                frame[1] = ((i32::from(frame[1]) * (span - mono) + i32::from(frame[0]) * mono)
                    / span) as i16;
            }
        } else if channels == 1 {
            for frame in pcm.chunks_exact_mut(2) {
                frame[1] = frame[0];
            }
        }
        if channels == 2 && concealed[0] != concealed[1] {
            DecodeResult::PartialStereo
        } else if concealed.contains(&true) {
            DecodeResult::Concealed
        } else {
            DecodeResult::Original
        }
    }
}

fn coherent_stereo(pcm: &[i16]) -> bool {
    let (mut left_energy, mut right_energy, mut cross) = (0_i64, 0_i64, 0_i64);
    for &[left, right] in pcm.as_chunks::<2>().0 {
        let (left, right) = (i64::from(left), i64::from(right));
        left_energy += left * left;
        right_energy += right * right;
        cross += left * right;
    }
    // Exclude quiet or hard-panned output. Require absolute correlation of
    // 0.99, allowing the same signal at different levels or reversed polarity.
    let minimum_energy = FRAMES as i64 * 64 * 64;
    left_energy >= minimum_energy
        && right_energy >= minimum_energy
        && i128::from(cross).pow(2) * 10_000
            >= i128::from(left_energy) * i128::from(right_energy) * 9_801
}
