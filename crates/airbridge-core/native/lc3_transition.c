// VOW uses the pinned liblc3 v1.1.3 state layout. The PCM rate and frame
// duration stay fixed when the encoded bandwidth changes. Upstream's setup
// would erase the still-playable overlap from the preceding frame.
#include "lc3.h"
#include "tables.h"
#include <math.h>
#include <string.h>

static enum lc3_srate coded_rate(int hz)
{
    switch (hz) {
    case 16000: return LC3_SRATE_16K;
    case 48000: return LC3_SRATE_48K;
    default: return LC3_NUM_SRATE;
    }
}

void vow_lc3_encoder_change_rate(struct lc3_encoder *encoder, int hz)
{
    enum lc3_srate rate = coded_rate(hz);
    if (rate == LC3_NUM_SRATE || rate == encoder->sr)
        return;

    // The pitch analysis, attack detector, history and MDCT window all use
    // sr_pcm. Only the spectral bit-allocation estimate is rate-specific.
    encoder->sr = rate;
    encoder->spec = (lc3_spec_analysis_t){0};
}

void vow_lc3_decoder_change_rate(struct lc3_decoder *decoder, int hz)
{
    enum lc3_srate rate = coded_rate(hz);
    if (rate == LC3_NUM_SRATE || rate == decoder->sr)
        return;

    // xg holds the last decoded spectrum for packet loss concealment. Its
    // frequency bins have the same spacing at both rates because frame
    // duration is fixed. Forward MDCT scales coefficients by sqrt(Ncoded /
    // Npcm); convert the shared bins before a missing first frame can use them.
    int old_samples = lc3_ns(decoder->dt, decoder->sr);
    int new_samples = lc3_ns(decoder->dt, rate);
    int kept = lc3_ne(decoder->dt, rate < decoder->sr ? rate : decoder->sr);
    int pcm_samples = lc3_ns(decoder->dt, decoder->sr_pcm);
    float scale = sqrtf((float)new_samples / old_samples);
    float *spectrum = decoder->x + decoder->xg_off;
    for (int bin = 0; bin < kept; bin++)
        spectrum[bin] *= scale;
    memset(spectrum + kept, 0, (pcm_samples - kept) * sizeof(*spectrum));

    // Keep overlap, filter history and concealment decay on the PCM timeline.
    decoder->sr = rate;
}

void vow_lc3_sync_stereo_noise(const struct lc3_decoder *concealed,
                               struct lc3_decoder *original)
{
    // Keep each lane's own signal, overlap, attenuation and loss count.
    original->plc.seed = concealed->plc.seed;
}
