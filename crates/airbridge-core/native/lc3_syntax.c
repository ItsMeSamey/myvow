// Compile the pinned implementation once here so validation and playback use
// the same private bitstream parser. Only playback enters native synthesis.
#include "../vendor/liblc3/src/lc3.c"
#include <stddef.h>

struct syntax_scratch {
    struct lc3_decoder decoder;
    // Upstream's LC3_DECODER_MEM_T extends the one-element x array this way.
    // decode() needs just one spectrum starting at xs_off, with no history.
    float spectrum_tail[LC3_MAX_NS - 1];
};

_Static_assert(offsetof(struct syntax_scratch, spectrum_tail) ==
               offsetof(struct lc3_decoder, x) + sizeof(float),
               "The decoder spectrum must be contiguous");

int vow_lc3_valid_lane(int coded_hz, const void *data, int nbytes)
{
    if (!data || (coded_hz != 16000 && coded_hz != 48000))
        return 0;

    enum lc3_srate sr = resolve_srate(coded_hz, false);
    if (nbytes < LC3_MIN_FRAME_BYTES || nbytes > lc3_max_frame_bytes(LC3_DT_10M, sr))
        return 0;

    struct syntax_scratch scratch = {
        .decoder = { .dt = LC3_DT_10M, .sr = sr, .sr_pcm = LC3_SRATE_48K },
    };
    struct side_data side;
    return decode(&scratch.decoder, data, nbytes, &side) == 0;
}
