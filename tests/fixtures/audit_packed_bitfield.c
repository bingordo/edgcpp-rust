/* GCC x86-64 packed bitfields: 1 + 64 + 7 bits occupy nine bytes. */
struct __attribute__((packed)) packed_bits {
    unsigned char first : 1;
    unsigned long long value : 64;
    unsigned char last : 7;
};
struct packed_bits packed_image = {1, 0xFEDCBA9876543210ULL, 0x55};
