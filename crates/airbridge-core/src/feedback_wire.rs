#[cfg(any(feature = "audio-latency", test))]
use crate::quality;

pub(crate) const METRIC_BYTES: usize = 4;
pub(crate) const RECEIPT_BYTES: usize = 32;
pub(crate) const SHORT_BYTES: usize = METRIC_BYTES + 1 + 8;
pub(crate) const SAMPLE_BYTES: usize = SHORT_BYTES + RECEIPT_BYTES;

#[cfg_attr(not(any(feature = "audio-latency", test)), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Timing {
    Unavailable,
    Keep(u64),
    Withdraw(u64),
    Sample(u64, [u8; RECEIPT_BYTES]),
}

impl Timing {
    pub(crate) fn encode(self, metrics: [u8; METRIC_BYTES], out: &mut [u8; SAMPLE_BYTES]) -> &[u8] {
        let (disposition, generation, sample) = match self {
            Self::Unavailable => (0, 0, None),
            Self::Keep(generation) => (1, generation, None),
            Self::Withdraw(generation) => (2, generation, None),
            Self::Sample(generation, receipt) => (3, generation, Some(receipt)),
        };
        out[..METRIC_BYTES].copy_from_slice(&metrics);
        out[METRIC_BYTES] = disposition;
        out[METRIC_BYTES + 1..SHORT_BYTES].copy_from_slice(&generation.to_le_bytes());
        if let Some(receipt) = sample {
            out[SHORT_BYTES..].copy_from_slice(&receipt);
            out
        } else {
            &out[..SHORT_BYTES]
        }
    }

    #[cfg(any(feature = "audio-latency", test))]
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let header = bytes.get(..SHORT_BYTES)?;
        let generation = u64::from_le_bytes(header[METRIC_BYTES + 1..].try_into().unwrap());
        match (header[METRIC_BYTES], generation, bytes.len()) {
            (0, 0, SHORT_BYTES) => Some(Self::Unavailable),
            (1, 1.., SHORT_BYTES) => Some(Self::Keep(generation)),
            (2, 1.., SHORT_BYTES) => Some(Self::Withdraw(generation)),
            (3, 1.., SAMPLE_BYTES) => {
                Some(Self::Sample(generation, bytes[SHORT_BYTES..].try_into().ok()?))
            }
            _ => None,
        }
    }
}

#[cfg(any(feature = "audio-latency", test))]
pub(crate) fn valid_metrics(bytes: [u8; METRIC_BYTES]) -> bool {
    let [loss_lo, loss_hi, error_lo, error_hi] = bytes;
    let loss = u16::from_le_bytes([loss_lo, loss_hi]);
    let error = u16::from_le_bytes([error_lo, error_hi]);
    (loss <= 1000 || loss == quality::UNAVAILABLE)
        && (error <= 1000 || matches!(error, quality::UNAVAILABLE | quality::UNCHANGED))
}
