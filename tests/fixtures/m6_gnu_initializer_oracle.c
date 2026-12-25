long se_init_flow(long x) {
    long y = ({
        long t = x;
        if (t > 0) t *= 2; else t -= 3;
        long u = 0;
        for (long i = 0; i < 4; i++) {
            if (i == 2) continue;
            u += t - i;
        }
        u;
    });
    return y;
}
long se_init_nested(long x) {
    long y = x;
    long z = ({ long a = ({ long b = y + 1; b * 2; }); y += a; a + y; });
    return z * 100 + y;
}
long se_init_switch(long x) {
    long y = ({ long r = x; switch (r) { case 1: r = 10; break; case 2: r = 20; break; default: r = 30; } r; });
    return y;
}
long se_init_goto(long x) {
    long y = ({ long z = x; if (z) goto done; z = 7; done: z; });
    return y;
}
long se_init_short(long x) {
    long calls = 0;
    long y = x && ({ calls += 7; x > 2; });
    long z = x ? ({ calls += 2; y + 1; }) : ({ calls += 4; y + 3; });
    return y * 100 + z * 10 + calls;
}
long se_for_increment(long n) {
    long i = 0, total = 0, calls = 0;
    for (; i < n; ({ calls += 1; i += ({ long step = (i == 1) ? 2 : 1; step; }); })) {
        total += i;
    }
    return total * 1000 + calls * 10 + i;
}
long se_for_init(long x) {
    long sum = 0;
    for (long i = ({ long a = x; a * 2; }); i > 0; i -= ({ long d = 1; d; })) {
        sum += i;
    }
    return sum;
}
long se_init_return(long x) {
    if (x) {
        long y = ({ if (x > 4) return 99; x + 1; });
        return y;
    }
    return 0;
}
long se_multi_decl(long x) {
    long first = ({ x += 2; x; }),
         second = ({ first += 3; first; });
    return first * 10 + second;
}
long se_init_shadow(long x) {
    long y = ({ long x = 7; x + 1; });
    return x * 100 + y;
}
