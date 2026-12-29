#include <stdio.h>
struct M14FpStatic { float f; double d; int n; };
typedef struct { const char *p; unsigned long n; } M14Slice;
typedef struct { unsigned line; unsigned col; M14Slice file; } M14Loc;
long m14_fp_static_local(void);
const M14Loc *m14_empty_caller_location(void);
int main(void) {
    printf("%ld\n", m14_fp_static_local());
    printf("%ld\n", m14_fp_static_local());
    const M14Loc *first = m14_empty_caller_location();
    const M14Loc *second = m14_empty_caller_location();
    printf("%u %u %lu '%s'\n", first->line, first->col, first->file.n, first->file.p);
    printf("%d\n", first == second);
    return 0;
}
