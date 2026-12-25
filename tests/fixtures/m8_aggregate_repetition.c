/* M8: GNU C array range-designator repetition initializers.
 * Constant repetition requires GNU extensions for both EDG and GCC.
 */
struct M8RPair { int a; long b; };
int m8r_global[6] = { [0 ... 2] = 7, [4 ... 5] = 9 };
struct M8RPair m8r_pairs[3] = {
    [0 ... 2] = { .a = 3, .b = 4 }
};
int *m8r_pointers[3] = {
    [0 ... 2] = &m8r_global[1]
};
int m8r_gap[7] = { [1 ... 2] = 5, [5 ... 6] = 11 };
int m8r_target = 37;

long m8r_constant_repetition(long n) {
    int a[6] = { [0 ... 2] = 7, [4 ... 5] = 9 };
    int b[6] = { [1 ... 3] = 11 };
    struct M8RPair p[3] = {
        [0 ... 2] = { .a = 3, .b = 12 }
    };
    int *ptrs[3] = { [0 ... 2] = &m8r_target };
    long sum = 0;
    for (int i = 0; i < 6; i++) sum += a[i] * 2 + b[i] * 3;
    for (int i = 0; i < 3; i++) {
        sum += p[i].a + p[i].b + *ptrs[i] + *m8r_pointers[i];
    }
    for (int i = 0; i < 7; i++) sum += m8r_gap[i];
    for (int i = 0; i < 6; i++) sum += m8r_global[i];
    for (int i = 0; i < 3; i++) sum += m8r_pairs[i].a + m8r_pairs[i].b;
    return sum + n;
}
