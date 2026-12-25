/* M8: C aggregate initialization shapes and aggregate value semantics.
 * Exercises constant/partial/designated local and global initializers,
 * struct/union copy initialization, side-effectful initializer ordering,
 * aggregate assignment values, conditional/comma aggregate values, calls
 * passing/returning small and two-register C aggregates, local pointer
 * initializers, and complete-object padding/union overlap copying.
 */
struct M8APair { int a; long b; };
struct M8ASmall { int x; int y; };
struct M8ANested { struct M8APair p; unsigned short v[3]; long tail; };
struct M8APtr { int tag; int *ptr; };
struct M8APtrArray { int n; int *arr[2]; };
struct M8AFnHolder { int tag; long (*fn)(long); };
union M8AOverlap {
    long whole;
    unsigned char bytes[8];
    struct { int lo; int hi; } parts;
};
struct M8ABits { unsigned a : 3; unsigned b : 5; int *ptr; };

static long m8a_calls;
static long m8a_tick(long v) {
    m8a_calls += 1;
    return v + m8a_calls * 10;
}
int m8a_g1 = 21;
int m8a_g2 = 43;
int m8a_arr[3] = { 5, 7, 11 };
static long m8a_double(long x) { return x * 2 + 3; }

struct M8APair m8a_make_pair(long n) {
    struct M8APair p = { (int)(n - 1), n + 2 };
    return p;
}
struct M8ASmall m8a_make_small(int n) {
    struct M8ASmall s = { n, n + 3 };
    return s;
}
long m8a_sum_pair(struct M8APair p) { return (long)p.a * 3 + p.b * 5; }
long m8a_sum_small(struct M8ASmall s) { return (long)s.x * 7 + s.y * 11; }

struct M8ANested m8a_nested_static = {
    .p = { .b = 45, .a = 2 }, .v = { [2] = 3, [0] = 7 }, .tail = 12
};
struct M8APair m8a_pair_static = { .b = 127, .a = -11 };
unsigned short m8a_vector_static[5] = { [3] = 31, [0] = 7 };
union M8AOverlap m8a_union_static = { .parts = { -7, 19 } };
int *m8a_ptr_static[2] = { &m8a_g1, &m8a_arr[1] };

long m8a_constant_initializers(void) {
    struct M8APair p = { -5, 37 };
    struct M8APair partial = { 11 };
    struct M8APair designated = { .b = 49, .a = 6 };
    struct M8APair copy = designated;
    unsigned short a[5] = { [4] = 13, [1] = 8 };
    struct M8ANested n = {
        .p = { .b = 45, .a = 2 }, .v = { [2] = 3, [0] = 7 }, .tail = 12
    };
    struct M8ANested from_static = m8a_nested_static;
    union M8AOverlap u = { .parts = { 5, 6 } };
    union M8AOverlap uv = u;
    return p.a + p.b + partial.a + partial.b + designated.a + designated.b +
           copy.a + copy.b + a[0] + a[1] + a[2] + a[3] + a[4] +
           n.p.a + n.p.b + n.v[0] + n.v[1] + n.v[2] + n.tail +
           from_static.p.b + from_static.tail + uv.parts.lo + uv.parts.hi +
           m8a_pair_static.a + m8a_pair_static.b +
           m8a_vector_static[0] + m8a_vector_static[3] +
           m8a_union_static.parts.lo + m8a_union_static.parts.hi +
           *m8a_ptr_static[0] + *m8a_ptr_static[1];
}

long m8a_copy_initializers(long n) {
    struct M8APair p = { .a = 7, .b = 19 };
    struct M8APair q = p;
    struct M8ASmall s = m8a_make_small((int)n);
    struct M8APair r = m8a_make_pair(n);
    struct M8ASmall t = s;
    struct M8APair u;
    u = m8a_make_pair(n + 3);
    struct M8ASmall v;
    v = m8a_make_small((int)n - 2);
    return q.a + q.b + s.x + s.y + r.a + r.b + t.x + t.y + u.a + u.b +
           v.x + v.y;
}

long m8a_assignment_values(long n) {
    struct M8APair a = { 1, 2 }, b = { 3, 4 }, c = { 5, 6 };
    a = b = c;
    long x = (a = b).b;
    struct M8APair d = (a = b, c);
    struct M8APair e = n ? (a = b) : (b = c);
    struct M8APair f = n ? m8a_make_pair(n) : m8a_make_pair(n + 1);
    struct M8ASmall g = n ? m8a_make_small((int)n) : m8a_make_small((int)n + 2);
    struct M8ASmall h = (g = m8a_make_small((int)n + 4));
    return a.a + a.b + b.a + b.b + c.a + c.b + x + d.a + d.b +
           e.a + e.b + f.a + f.b + g.x + g.y + h.x + h.y + n;
}

struct M8APair m8a_return_conditional(long n) {
    struct M8APair a = { 1, 2 }, b = { 3, 4 };
    return n ? a : b;
}
struct M8APair m8a_return_assignment(long n) {
    struct M8APair a = { 1, 2 }, b = { 3, 4 };
    a.a = (int)n;
    return (a = b);
}
struct M8APair m8a_return_comma(long n) {
    struct M8APair a = { 1, 2 }, b = { 3, 4 };
    a.a = (int)n;
    return (a = b, b);
}
struct M8APair m8a_return_call(long n) { return m8a_make_pair(n); }

long m8a_return_values(long n) {
    struct M8APair a = m8a_return_conditional(n);
    struct M8APair b = m8a_return_assignment(n);
    struct M8APair c = m8a_return_comma(n);
    struct M8APair d = m8a_return_call(n);
    struct M8ASmall e = m8a_make_small((int)n);
    struct M8ASmall f = e.x ? e : m8a_make_small((int)n + 1);
    return a.a + a.b + b.a + b.b + c.a + c.b + d.a + d.b +
           e.x + e.y + f.x + f.y;
}

long m8a_aggregate_arguments(long n) {
    struct M8APair a = { 1, 2 }, b = { 3, 4 };
    struct M8ASmall s = { 5, 6 }, t = { 7, 8 };
    struct M8APair c = n ? (a = b) : b;
    struct M8ASmall u = n ? (s = t) : s;
    return m8a_sum_pair(c) + m8a_sum_pair((a = b)) +
           m8a_sum_small(u) + m8a_sum_small((s = t)) +
           m8a_sum_pair(n ? m8a_make_pair(n) : m8a_make_pair(n + 3)) + n;
}

long m8a_source_order(long n) {
    m8a_calls = 0;
    struct M8APair a = { 1, 2 }, b = { 3, 4 }, c = { 5, 6 };
    struct M8APair d = n ? (m8a_calls += 1, a) : (m8a_calls += 100, b);
    long first = m8a_calls;
    m8a_calls = 0;
    struct M8APair e = (m8a_tick(1), (a = b), m8a_tick(2), c);
    long second = m8a_calls;
    m8a_calls = 0;
    struct M8APair f = (m8a_calls += 7, n ? (a = c) : (c = b),
                        m8a_calls += 3, b);
    long third = m8a_calls;
    struct M8APair g = {
        .b = m8a_tick(n + 3), .a = (int)n
    };
    struct M8ANested h = {
        .p = { .a = (int)n, .b = m8a_tick(n + 1) },
        .v = { [2] = (unsigned short)(n + 3), [0] = (unsigned short)n },
        .tail = m8a_tick(n + 2)
    };
    return first + second * 10 + third * 100 + g.a + g.b +
           h.p.a + h.p.b + h.v[0] + h.v[2] + h.tail +
           d.a + d.b + e.a + e.b + f.a + f.b + a.a + a.b +
           b.a + b.b + c.a + c.b + m8a_calls * 1000;
}

long m8a_union_overlap(long n) {
    union M8AOverlap u, v, w;
    u.whole = 0x0102030405060708L;
    v = u;
    w = n ? u : v;
    v.parts.lo = -12345;
    v.parts.hi = 67890;
    union M8AOverlap z = (u = v, w = v, u);
    union M8AOverlap q = n ? (u = v) : (v = w);
    long sum = 0;
    unsigned char *p = (unsigned char *)&z;
    for (int i = 0; i < (int)sizeof z; i++) sum = sum * 3 + p[i];
    p = (unsigned char *)&q;
    for (int i = 0; i < (int)sizeof q; i++) sum = sum * 5 + p[i];
    return sum + z.parts.lo + z.parts.hi + q.whole + w.bytes[0];
}

long m8a_padding_copy(long n) {
    struct M8APair a, b, c;
    unsigned char *p = (unsigned char *)&a;
    for (int i = 0; i < (int)sizeof a; i++) p[i] = (unsigned char)(i * 7 + 19);
    a.a = (int)n;
    a.b = n + 1;
    b = a;
    p = (unsigned char *)&b;
    long sum = 0;
    for (int i = 0; i < (int)sizeof b; i++) sum = sum * 3 + p[i];
    c = n ? (a = b) : (b = a);
    p = (unsigned char *)&c;
    for (int i = 0; i < (int)sizeof c; i++) sum = sum * 5 + p[i];
    struct M8APair d = n ? a : b;
    p = (unsigned char *)&d;
    for (int i = 0; i < (int)sizeof d; i++) sum = sum * 7 + p[i];
    return sum;
}

long m8a_pointer_initializers(long n) {
    struct M8APtr q = { .ptr = &m8a_g2, .tag = (int)n };
    struct M8APtr *pq = &q;
    struct M8APtrArray pa = {
        (int)n, { &m8a_g1, &m8a_arr[1] }
    };
    struct M8AFnHolder fh = { (int)n, m8a_double };
    int *p[4] = { [2] = &m8a_arr[2], [0] = &m8a_g1, [1] = &m8a_g2 };
    struct M8ABits bits = { 5, 17, &m8a_arr[0] };
    return pq->tag + *pq->ptr + pa.n + *pa.arr[0] + *pa.arr[1] +
           fh.tag + fh.fn(n) + *p[0] + *p[1] + *p[2] +
           bits.a + bits.b + *bits.ptr;
}
