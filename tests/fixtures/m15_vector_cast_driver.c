#include <stdio.h>
#include <stdlib.h>
#include <string.h>
typedef unsigned char v16uc __attribute__((vector_size(16)));
typedef unsigned int v4ui __attribute__((vector_size(16)));
typedef signed char v16sc __attribute__((vector_size(16)));
typedef int v4si __attribute__((vector_size(16)));
extern v4ui m15_vcast_u8_4ui(v16uc);
extern v16uc m15_vcast_4ui_u8(v4ui);
extern v4si m15_vcast_s8_4si(v16sc);
extern v16sc m15_vcast_4si_s8(v4si);
static void ck(int okay, const char *where) {
    if (!okay) { fprintf(stderr, "M15 vector cast mismatch: %s\n", where); exit(1); }
}
int main(void) {
    v16uc bytes = {0x00,0x80,0xff,0x7f,0x12,0x34,0x56,0x78,
                   0x9a,0xbc,0xde,0xf0,0x11,0x22,0x33,0x44};
    v4ui words = m15_vcast_u8_4ui(bytes);
    ck(words[0] == 0x7fff8000u && words[1] == 0x78563412u &&
       words[2] == 0xf0debc9au && words[3] == 0x44332211u,
       "u8x16 to u32x4 lane bit patterns");
    v16uc round = m15_vcast_4ui_u8(words);
    ck(memcmp(&bytes, &round, sizeof bytes) == 0, "u32x4 to u8x16 roundtrip");

    v4ui input = {0xdeadbeefu, 0x01020304u, 0x80000001u, 0xffffffffu};
    v16uc split = m15_vcast_4ui_u8(input);
    const unsigned char expected[16] = {0xef,0xbe,0xad,0xde,0x04,0x03,0x02,0x01,
                                        0x01,0x00,0x00,0x80,0xff,0xff,0xff,0xff};
    ck(memcmp(&split, expected, sizeof split) == 0, "u32x4 to u8x16 lane bit patterns");
    v4ui joined = m15_vcast_u8_4ui(split);
    ck(memcmp(&input, &joined, sizeof input) == 0, "u8x16 to u32x4 roundtrip");

    v16sc sbytes = {-127, -1, 0, 127, 1, 2, 3, 4, -8, -7, -6, -5, 100, -100, 55, -56};
    v4si swords = m15_vcast_s8_4si(sbytes);
    ck(memcmp(&sbytes, &swords, sizeof sbytes) == 0, "s8x16 to s32x4 bit patterns");
    v16sc sround = m15_vcast_4si_s8(swords);
    ck(memcmp(&sbytes, &sround, sizeof sbytes) == 0, "s32x4 to s8x16 roundtrip");

    printf("m15_vector_cast ok\n");
    return 0;
}
