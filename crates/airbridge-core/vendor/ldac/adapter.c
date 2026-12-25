#include <pthread.h>
#include <stdint.h>
#include "enc/ldaclib.c"
#include "dec/ldacdec.h"
#include "dec/huffCodes.h"

static pthread_once_t tables = PTHREAD_ONCE_INIT;
static void init_tables(void) {
    set_mdct_table_ldac(LDAC_1FSLNN);
    InitHuffmanCodebooks();
    InitMdct();
}

void vow_ldac_destroy_encoder(HANDLE_LDAC handle) {
    ldaclib_free_encode(handle);
    ldaclib_free_handle(handle);
}

HANDLE_LDAC vow_ldac_encoder(void) {
    pthread_once(&tables, init_tables);
    HANDLE_LDAC h = ldaclib_get_handle();
    if (!h) return NULL;
    int a,b,c,d,e,f,g;
    if (ldaclib_get_encode_setting(165,1,&a,&b,&c,&d,&e,&f,&g) ||
        ldaclib_set_config_info(h,1,2,327,0) ||
        ldaclib_set_encode_info(h,a,b,c,d,e,f,g) ||
        ldaclib_init_encode(h)) {
        vow_ldac_destroy_encoder(h);
        return NULL;
    }
    return h;
}

int vow_ldac_encode(HANDLE_LDAC h, const int16_t *pcm, uint8_t *out) {
    int16_t samples[2][128];
    for (int i=0; i<128; ++i) {
        samples[0][i] = pcm[i*2];
        samples[1][i] = pcm[i*2+1];
    }
    char *planes[] = {(char*)samples[0], (char*)samples[1]};
    int count, sr, channels, length, status;
    // Leave room for the bit packer's trailing word.
    uint8_t frame[512] = {0}, header[8] = {0};
    if (LDAC_FAILED(ldaclib_encode(h,planes,LDAC_SMPL_FMT_S16,frame,&count)) ||
        count != 327 || ldaclib_get_config_info(h,&sr,&channels,&length,&status) ||
        ldaclib_set_frame_header(h,header,sr,channels,length,status)) return 0;
    memcpy(out,header,3);
    memcpy(out+3,frame,327);
    return 1;
}

ldacdec_t *vow_ldac_decoder(void) {
    pthread_once(&tables,init_tables);
    ldacdec_t *h = calloc(1,sizeof(*h));
    if (h) ldacdecInit(h);
    return h;
}
void vow_ldac_destroy_decoder(ldacdec_t *h) { free(h); }
int vow_ldac_decode(ldacdec_t *h, const uint8_t *data, int16_t *pcm) {
    int consumed = 0;
    return !ldacDecode(h,(uint8_t*)data,pcm,&consumed) && consumed == 330;
}
