/* A packed struct cannot provide a volatile bit-field's naturally aligned
 * declared storage unit. The backend must reject the access instead of
 * emitting a misaligned or narrower effectful memory operation. */
struct __attribute__((packed)) Sample {
    char prefix;
    volatile unsigned int bits:3;
    int payload;
};
extern struct Sample *m12_device_pointer;
int m12_unsupported_indirect(void) { return m12_device_pointer->bits; }
