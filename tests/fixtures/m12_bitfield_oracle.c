/* Anonymous/zero-width bitfield layout barriers, struct/union bitfields and
 * representable volatile bitfield access. No headers: EDG must parse it
 * standalone, and the GCC driver duplicates these declarations independently. */
struct M12BitLayout {
    unsigned int first : 3;
    unsigned int : 0;
    unsigned int : 5;
    unsigned int named : 4;
    unsigned int : 0;
    volatile unsigned int live : 3;
    unsigned int tail : 2;
};
struct M12BitLayout m12_layout_global = {
    .first = 1, .named = 2, .live = 3, .tail = 1
};
struct M12BitLayout m12_layout_positional = { 2, 3, 4, 2 };
struct M12BitLayout m12_layout_partial = { .named = 9 };

struct M12PaddingCopy {
    unsigned int first : 3;
    unsigned int : 0;
    unsigned int : 5;
    unsigned int named : 4;
    unsigned int : 0;
    unsigned char tail;
};
struct M12PaddingCopy m12_copy_global;

union M12BitUnion {
    volatile unsigned int bits : 12;
    unsigned int raw;
};
union M12BitUnion m12_union_global = { .raw = 0xfedcba98u };

struct M12VolatileBits {
    unsigned int prefix : 20;
    volatile unsigned int live : 12;
};
struct M12VolatileBits m12_volatile_global;

struct M12WideVolatile {
    unsigned long long pad : 8;
    volatile unsigned long long value : 40;
};

unsigned long m12_bitfield_sizes(void)
{
    return (unsigned long)sizeof(struct M12BitLayout) * 10000ul +
           (unsigned long)_Alignof(struct M12BitLayout) * 1000ul +
           (unsigned long)sizeof(struct M12PaddingCopy) * 100ul +
           (unsigned long)sizeof(union M12BitUnion) * 10ul +
           (unsigned long)sizeof(struct M12WideVolatile);
}

unsigned m12_layout_access(struct M12BitLayout *p, unsigned x)
{
    unsigned before = p->first + p->named * 10u +
                      p->live * 100u + p->tail * 1000u;
    p->first = x & 7u;
    p->named = (x >> 3) & 15u;
    p->live = (x >> 7) & 7u;
    p->tail = (x >> 10) & 3u;
    return before + p->first + p->named * 10u +
           p->live * 100u + p->tail * 1000u;
}

unsigned m12_layout_global_ops(void)
{
    unsigned first = m12_layout_global.first;
    m12_layout_global.first = 6;
    m12_layout_global.named = 11;
    m12_layout_global.live = 5;
    m12_layout_global.tail = 2;
    return first + m12_layout_global.first * 10u +
           m12_layout_global.named * 100u +
           m12_layout_global.live * 1000u +
           m12_layout_global.tail * 10000u;
}

unsigned m12_padding_copy_ops(unsigned x)
{
    struct M12PaddingCopy src;
    struct M12PaddingCopy dst;
    src.first = x & 7u;
    src.named = (x >> 3) & 15u;
    src.tail = (unsigned char)((x >> 7) & 255u);
    dst = src;
    src.first = 0;
    src.named = 0;
    src.tail = 0;
    m12_copy_global = dst;
    return dst.first + dst.named * 10u + dst.tail * 100u;
}

unsigned m12_union_ops(union M12BitUnion *p, unsigned x)
{
    unsigned old = p->bits;
    p->bits = x & 0xfffu;
    return old + p->bits + p->raw;
}

unsigned m12_volatile_ops(struct M12VolatileBits *p, unsigned x)
{
    unsigned old = p->live;
    p->live = x;
    unsigned post = p->live++;
    unsigned pre = ++p->live;
    p->live += 3u;
    p->live -= 1u;
    return old + post * 10u + pre * 100u +
           p->live * 1000u + p->prefix;
}

unsigned long long m12_wide_volatile_ops(
    struct M12WideVolatile *p, unsigned long long x)
{
    unsigned long long old = p->value;
    p->value = x;
    return old + p->value;
}

unsigned m12_layout_global_read(void)
{
    return m12_layout_global.first + m12_layout_global.named * 10u +
           m12_layout_global.live * 100u + m12_layout_global.tail * 1000u +
           m12_layout_positional.first + m12_layout_positional.named * 10u +
           m12_layout_positional.live * 100u + m12_layout_positional.tail * 1000u +
           m12_layout_partial.first + m12_layout_partial.named * 10u +
           m12_layout_partial.live * 100u + m12_layout_partial.tail * 1000u;
}
