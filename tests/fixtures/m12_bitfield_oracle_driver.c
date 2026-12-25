#include <stdio.h>
#include <string.h>

struct M12BitLayout {
    unsigned int first : 3;
    unsigned int : 0;
    unsigned int : 5;
    unsigned int named : 4;
    unsigned int : 0;
    volatile unsigned int live : 3;
    unsigned int tail : 2;
};
struct M12PaddingCopy {
    unsigned int first : 3;
    unsigned int : 0;
    unsigned int : 5;
    unsigned int named : 4;
    unsigned int : 0;
    unsigned char tail;
};
union M12BitUnion {
    volatile unsigned int bits : 12;
    unsigned int raw;
};
struct M12VolatileBits {
    unsigned int prefix : 20;
    volatile unsigned int live : 12;
};
struct M12WideVolatile {
    unsigned long long pad : 8;
    volatile unsigned long long value : 40;
};

extern struct M12BitLayout m12_layout_global;
extern struct M12BitLayout m12_layout_positional;
extern struct M12BitLayout m12_layout_partial;
extern struct M12PaddingCopy m12_copy_global;
extern union M12BitUnion m12_union_global;
extern struct M12VolatileBits m12_volatile_global;

unsigned long m12_bitfield_sizes(void);
unsigned m12_layout_access(struct M12BitLayout *, unsigned);
unsigned m12_layout_global_ops(void);
unsigned m12_layout_global_read(void);
unsigned m12_padding_copy_ops(unsigned);
unsigned m12_union_ops(union M12BitUnion *, unsigned);
unsigned m12_volatile_ops(struct M12VolatileBits *, unsigned);
unsigned long long m12_wide_volatile_ops(struct M12WideVolatile *, unsigned long long);

static void dump(const char *name, const void *p, unsigned long n)
{
    const unsigned char *b = (const unsigned char *)p;
    printf("%s:", name);
    for (unsigned long i = 0; i < n; i++) printf("%02x", b[i]);
    putchar('\n');
}

int main(void)
{
    printf("sizes=%lu gcc=%zu\n", m12_bitfield_sizes(),
           sizeof(struct M12BitLayout) * 10000ul +
           _Alignof(struct M12BitLayout) * 1000ul +
           sizeof(struct M12PaddingCopy) * 100ul +
           sizeof(union M12BitUnion) * 10ul +
           sizeof(struct M12WideVolatile));
    dump("layout_global", &m12_layout_global, sizeof m12_layout_global);
    dump("layout_positional", &m12_layout_positional, sizeof m12_layout_positional);
    dump("layout_partial", &m12_layout_partial, sizeof m12_layout_partial);
    dump("union_global", &m12_union_global, sizeof m12_union_global);

    struct M12BitLayout local = {0};
    unsigned access_first = m12_layout_access(&local, 0x6b5u);
    unsigned access_second = m12_layout_access(&local, 0x2d3u);
    printf("access=%u %u\n", access_first, access_second);
    dump("layout_local", &local, sizeof local);
    unsigned global_ops = m12_layout_global_ops();
    unsigned global_read = m12_layout_global_read();
    printf("global_ops=%u read=%u\n", global_ops, global_read);
    unsigned copy_result = m12_padding_copy_ops(0x9d5u);
    unsigned copy_global = m12_copy_global.first +
        m12_copy_global.named * 10u + m12_copy_global.tail * 100u;
    printf("copy=%u global=%u\n", copy_result, copy_global);

    union M12BitUnion u;
    u.raw = 0x12345678u;
    unsigned union_first = m12_union_ops(&u, 0xabcu);
    unsigned union_second = m12_union_ops(&u, 0x321u);
    printf("union=%u %u %08x\n", union_first, union_second, u.raw);

    struct M12VolatileBits v;
    memset(&v, 0, sizeof v);
    v.prefix = 0xabcdeu;
    unsigned volatile_first = m12_volatile_ops(&v, 0x345u);
    unsigned volatile_second = m12_volatile_ops(&v, 0x7ffu);
    printf("volatile=%u %u %x\n", volatile_first, volatile_second,
           v.prefix * 0x10000u + v.live);
    unsigned vglobal_result = m12_volatile_ops(&m12_volatile_global, 9u);
    printf("vglobal=%u %x\n", vglobal_result, m12_volatile_global.live);

    struct M12WideVolatile w;
    memset(&w, 0, sizeof w);
    w.pad = 0x5au;
    unsigned long long wide_first =
        m12_wide_volatile_ops(&w, 0x123456789aULL);
    unsigned long long wide_second =
        m12_wide_volatile_ops(&w, 0xfedcba9876ULL);
    printf("wide=%llu %llu\n", wide_first, wide_second);
    dump("wide_bytes", &w, sizeof w);
    return 0;
}
