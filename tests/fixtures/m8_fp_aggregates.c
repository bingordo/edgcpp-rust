/* M8 follow-up: standard float/double aggregate initialization and values.
 * Whole-object copies, conditionals, comma values and chained assignments
 * preserve complete object bytes (including padding and union overlap).
 * Scalar floating-point expressions remain outside this CFG subset.
 */
struct FpPair { float f; double d; };
struct FpPadded { float f; int before; double d; unsigned char tail[3]; };
struct FpNested { struct FpPair p; double v[3]; float f; };
struct FpPtr { int *p; float f; double d; };
struct FpDesignated {
    int *p;
    double d;
    float f;
    struct FpPair inner;
};
struct FpBits { unsigned a : 3; int *p; double d; float f; };
union FpUnion {
    double d;
    long l;
    unsigned char b[8];
    struct { float lo; float hi; } halves;
};

int fp_gi = 17;
int fp_garr[4] = { 5, 7, 11, 13 };

struct FpPair fp_global_pair = { -3.25f, 9.5 };
struct FpPadded fp_global_padded = {
    1.25f, 0x12345678, -9.75, { 1, 2, 3 }
};
struct FpNested fp_global_nested = {
    .p = { .d = -11.625, .f = 2.0f },
    .v = { [2] = 7.5, [0] = -1.25 },
    .f = 0.0f
};
float fp_global_farr[4] = { 1.5f, -0.0f, 0.0f, -7.25f };
double fp_global_darr[3] = { [2] = 3.5, [0] = -2.5 };
union FpUnion fp_global_union = { .d = -4.75 };
struct FpPtr fp_global_ptr = { .p = &fp_gi, .f = 5.5f, .d = -6.5 };

static long fp_calls;
static long fp_tick(long v) {
    fp_calls += 1;
    return v + fp_calls * 10;
}

static unsigned long fp_hash(unsigned long h, unsigned char *p, int n) {
    for (int i = 0; i < n; i++) {
        h = h * 131UL + (unsigned long)p[i];
    }
    return h;
}

/* Constant local initializers: nested arrays/structs/unions, designators,
 * partial initialization, bitfields and pointer leaves. */
unsigned long fp_local_constants(void) {
    struct FpPair pair = { -1.5f, 2.25 };
    struct FpPair partial = { 3.75f };
    struct FpNested nested = {
        .p = { .d = 5.125, .f = -6.5f },
        .v = { [2] = 8.5, [0] = -3.25 },
        .f = 9.25f
    };
    struct FpPadded padded = {
        .f = 1.0f, .before = 0x55667788,
        .d = -2.5, .tail = { 4, 5, 6 }
    };
    float farr[4] = { [2] = 7.5f, [0] = -0.0f, [3] = 3.0f };
    double darr[3] = { [1] = -4.5, [2] = 6.25 };
    union FpUnion u = { .d = -8.75 };
    struct FpPtr ptr = { .p = &fp_gi, .f = 2.5f, .d = -1.25 };
    struct FpDesignated des = {
        .inner.d = -7.5, .inner.f = 4.25f,
        .d = 1.5, .f = -2.0f, .p = &fp_garr[2]
    };
    struct FpBits bits = {
        .a = 5, .p = &fp_garr[0], .d = 3.5, .f = -4.5f
    };
    unsigned long h = 0x1234UL;
    h = fp_hash(h, (unsigned char *)&pair.f, (int)sizeof pair.f);
    h = fp_hash(h, (unsigned char *)&pair.d, (int)sizeof pair.d);
    h = fp_hash(h, (unsigned char *)&partial.f, (int)sizeof partial.f);
    h = fp_hash(h, (unsigned char *)&partial.d, (int)sizeof partial.d);
    h = fp_hash(h, (unsigned char *)&nested.p.f, (int)sizeof nested.p.f);
    h = fp_hash(h, (unsigned char *)&nested.p.d, (int)sizeof nested.p.d);
    h = fp_hash(h, (unsigned char *)nested.v, (int)sizeof nested.v);
    h = fp_hash(h, (unsigned char *)&nested.f, (int)sizeof nested.f);
    h = fp_hash(h, (unsigned char *)&padded.f, (int)sizeof padded.f);
    h = fp_hash(h, (unsigned char *)&padded.before, (int)sizeof padded.before);
    h = fp_hash(h, (unsigned char *)&padded.d, (int)sizeof padded.d);
    h = fp_hash(h, (unsigned char *)padded.tail, (int)sizeof padded.tail);
    h = fp_hash(h, (unsigned char *)farr, (int)sizeof farr);
    h = fp_hash(h, (unsigned char *)darr, (int)sizeof darr);
    h = fp_hash(h, (unsigned char *)&u, (int)sizeof u);
    h = fp_hash(h, (unsigned char *)&ptr.f, (int)sizeof ptr.f);
    h = fp_hash(h, (unsigned char *)&ptr.d, (int)sizeof ptr.d);
    h += (unsigned long)*ptr.p;
    h = fp_hash(h, (unsigned char *)&des.f, (int)sizeof des.f);
    h = fp_hash(h, (unsigned char *)&des.d, (int)sizeof des.d);
    h = fp_hash(h, (unsigned char *)&des.inner.f, (int)sizeof des.inner.f);
    h = fp_hash(h, (unsigned char *)&des.inner.d, (int)sizeof des.inner.d);
    h += (unsigned long)*des.p;
    h = fp_hash(h, (unsigned char *)&bits.f, (int)sizeof bits.f);
    h = fp_hash(h, (unsigned char *)&bits.d, (int)sizeof bits.d);
    h += (unsigned long)bits.a + (unsigned long)*bits.p;
    return h;
}

static void fp_fill(void *p, int n, int seed) {
    unsigned char *b = (unsigned char *)p;
    for (int i = 0; i < n; i++) {
        b[i] = (unsigned char)(i * 7 + seed);
    }
}

/* Complete-object copies, overlap/union bytes, chained assignments,
 * conditional/comma aggregate values (including padding preservation). */
unsigned long fp_copy_values(long n) {
    struct FpPair a, b, c;
    union FpUnion u, v, w;
    struct FpNested na, nb;
    struct FpPadded pa;
    fp_fill(&a, (int)sizeof a, 3);
    fp_fill(&b, (int)sizeof b, 17);
    fp_fill(&c, (int)sizeof c, 41);
    fp_fill(&u, (int)sizeof u, 53);
    fp_fill(&v, (int)sizeof v, 67);
    fp_fill(&na, (int)sizeof na, 79);
    fp_fill(&nb, (int)sizeof nb, 97);
    fp_fill(&pa, (int)sizeof pa, 113);

    struct FpPair d = n ? a : b;
    struct FpPair e = (a = b, c);
    struct FpPair f = (b = c);
    struct FpPair g = n ? (a = b) : (b = c);
    a = b = c;
    struct FpPair h0;
    h0 = n ? a : b;

    union FpUnion uz = n ? u : v;
    union FpUnion uq = (u = v, w = u, v);
    w = u;
    u = v;

    struct FpNested nz = n ? na : nb;
    na = nb;
    struct FpPadded pz = pa;

    unsigned long h = 0x5678UL;
    h = fp_hash(h, (unsigned char *)&d, (int)sizeof d);
    h = fp_hash(h, (unsigned char *)&e, (int)sizeof e);
    h = fp_hash(h, (unsigned char *)&f, (int)sizeof f);
    h = fp_hash(h, (unsigned char *)&g, (int)sizeof g);
    h = fp_hash(h, (unsigned char *)&a, (int)sizeof a);
    h = fp_hash(h, (unsigned char *)&b, (int)sizeof b);
    h = fp_hash(h, (unsigned char *)&c, (int)sizeof c);
    h = fp_hash(h, (unsigned char *)&h0, (int)sizeof h0);
    h = fp_hash(h, (unsigned char *)&uz, (int)sizeof uz);
    h = fp_hash(h, (unsigned char *)&uq, (int)sizeof uq);
    h = fp_hash(h, (unsigned char *)&w, (int)sizeof w);
    h = fp_hash(h, (unsigned char *)&u, (int)sizeof u);
    h = fp_hash(h, (unsigned char *)&v, (int)sizeof v);
    h = fp_hash(h, (unsigned char *)&nz, (int)sizeof nz);
    h = fp_hash(h, (unsigned char *)&na, (int)sizeof na);
    h = fp_hash(h, (unsigned char *)&pz, (int)sizeof pz);
    return h;
}

/* Global constant FP aggregate images, padding, relocations and copies. */
unsigned long fp_global_state(void) {
    unsigned long h = 0x9abcUL;
    h = fp_hash(h, (unsigned char *)&fp_global_pair.f,
                (int)sizeof fp_global_pair.f);
    h = fp_hash(h, (unsigned char *)&fp_global_pair.d,
                (int)sizeof fp_global_pair.d);
    h = fp_hash(h, (unsigned char *)&fp_global_padded,
                (int)sizeof fp_global_padded);
    h = fp_hash(h, (unsigned char *)&fp_global_nested.p.f,
                (int)sizeof fp_global_nested.p.f);
    h = fp_hash(h, (unsigned char *)&fp_global_nested.p.d,
                (int)sizeof fp_global_nested.p.d);
    h = fp_hash(h, (unsigned char *)fp_global_nested.v,
                (int)sizeof fp_global_nested.v);
    h = fp_hash(h, (unsigned char *)&fp_global_nested.f,
                (int)sizeof fp_global_nested.f);
    h = fp_hash(h, (unsigned char *)fp_global_farr,
                (int)sizeof fp_global_farr);
    h = fp_hash(h, (unsigned char *)fp_global_darr,
                (int)sizeof fp_global_darr);
    h = fp_hash(h, (unsigned char *)&fp_global_union,
                (int)sizeof fp_global_union);
    h = fp_hash(h, (unsigned char *)&fp_global_ptr.f,
                (int)sizeof fp_global_ptr.f);
    h = fp_hash(h, (unsigned char *)&fp_global_ptr.d,
                (int)sizeof fp_global_ptr.d);
    h += (unsigned long)*fp_global_ptr.p;
    fp_global_pair = fp_global_nested.p;
    h = fp_hash(h, (unsigned char *)&fp_global_pair.f,
                (int)sizeof fp_global_pair.f);
    h = fp_hash(h, (unsigned char *)&fp_global_pair.d,
                (int)sizeof fp_global_pair.d);
    return h;
}

/* Evaluation order and laziness for FP-containing aggregate value uses. */
unsigned long fp_source_order(long n) {
    struct FpPair a, b, c;
    fp_fill(&a, (int)sizeof a, 11);
    fp_fill(&b, (int)sizeof b, 29);
    fp_fill(&c, (int)sizeof c, 47);
    fp_calls = 0;
    struct FpPair d = n ? (fp_calls += 1, a) : (fp_calls += 100, b);
    long first = fp_calls;
    fp_calls = 0;
    struct FpPair e = (fp_tick(1), (a = b), fp_tick(2), c);
    long second = fp_calls;
    fp_calls = 0;
    struct FpPair f = (fp_calls += 7, n ? (a = c) : (c = b),
                       fp_calls += 3, b);
    long third = fp_calls;
    unsigned long h = 0xdef0UL;
    h = fp_hash(h, (unsigned char *)&d, (int)sizeof d);
    h = fp_hash(h, (unsigned char *)&e, (int)sizeof e);
    h = fp_hash(h, (unsigned char *)&f, (int)sizeof f);
    h = fp_hash(h, (unsigned char *)&a, (int)sizeof a);
    h = fp_hash(h, (unsigned char *)&b, (int)sizeof b);
    h = fp_hash(h, (unsigned char *)&c, (int)sizeof c);
    unsigned long events = (unsigned long)(first + second * 10 +
                                           third * 100 + fp_calls * 1000);
    return h ^ (events << 1);
}
