#include <stdio.h>
#include <stdlib.h>
typedef int v4si __attribute__((vector_size(16)));
typedef float v4sf __attribute__((vector_size(16)));
typedef double v2df __attribute__((vector_size(16)));
extern v4si m15_vadd(v4si, v4si);
extern v4si m15_vsub(v4si, v4si);
extern v4si m15_vmul(v4si, v4si);
extern v4si m15_vand(v4si, v4si);
extern v4si m15_vor(v4si, v4si);
extern v4si m15_vxor(v4si, v4si);
extern v4si m15_vshl(v4si, v4si);
extern v4si m15_vshr(v4si, v4si);
extern v4si m15_vneg(v4si);
extern v4si m15_vnot(v4si);
extern v4si m15_vadds(v4si);
extern v4si m15_vshifts(v4si);
extern v4si m15_vfill(int);
extern int m15_vsub1(v4si, int);
extern v4si m15_vcmp(v4si, v4si);
extern v4si m15_vcmpgt(v4si, v4si);
extern v4si m15_vcmpu(v4si, v4si);
extern v4si m15_vcmpf(v4sf, v4sf);
extern v4si m15_vcmplt(v4sf, v4sf);
extern v4sf m15_vfadd(v4sf, v4sf);
extern v2df m15_vdadd(v2df, v2df);
extern v4si m15_vlocal(int);
extern v4si m15_vconst(void);
extern v4si m15_vgetglobal(void);
extern void m15_vsetglobal(v4si);
static int eq4(v4si a, int x0, int x1, int x2, int x3) {
    return a[0] == x0 && a[1] == x1 && a[2] == x2 && a[3] == x3;
}
static void ck(int okay, const char *where) {
    if (!okay) { fprintf(stderr, "M15 vector mismatch: %s\n", where); exit(1); }
}
int main(void) {
    v4si a = {1, 2, 3, 4}, b = {10, 20, 30, 40};
    v4si c = {2, 2, 4, 3};
    v4sf fa = {1.0f, 2.0f, 3.0f, 4.0f}, fb = {1.0f, 3.0f, 3.0f, 2.0f};
    v2df da = {1.0, 2.0}, db = {3.0, 4.0};
    ck(eq4(m15_vadd(a, b), 11, 22, 33, 44), "add");
    ck(eq4(m15_vsub(b, a), 9, 18, 27, 36), "subtract");
    ck(eq4(m15_vmul(a, b), 10, 40, 90, 160), "multiply");
    ck(eq4(m15_vand(a, b), 0, 0, 2, 0), "and");
    ck(eq4(m15_vor(a, b), 11, 22, 31, 44), "or");
    ck(eq4(m15_vxor(a, b), 11, 22, 29, 44), "xor");
    ck(eq4(m15_vshl(a, b), 1024, 2097152, -1073741824, 1024), "shift left");
    ck(eq4(m15_vshr(b, a), 5, 5, 3, 2), "shift right");
    ck(eq4(m15_vneg(a), -1, -2, -3, -4), "negate");
    ck(eq4(m15_vnot(a), -2, -3, -4, -5), "complement");
    ck(eq4(m15_vadds(a), 2, 3, 4, 5), "scalar add fill");
    ck(eq4(m15_vshifts(a), 2, 4, 6, 8), "scalar shift fill");
    ck(eq4(m15_vfill(9), 9, 9, 9, 9), "fill");
    ck(m15_vsub1(a, 2) == 3, "subscript");
    ck(eq4(m15_vcmp(a, b), 0, 0, 0, 0), "equal comparison");
    ck(eq4(m15_vcmpgt(a, c), 0, 0, 0, -1), "signed greater comparison");
    ck(eq4(m15_vcmpu(a, c), -1, 0, -1, -1), "not-equal comparison");
    ck(eq4(m15_vcmpf(fa, fb), -1, 0, -1, 0), "float equal comparison");
    ck(eq4(m15_vcmplt(fa, fb), 0, -1, 0, 0), "float less comparison");
    v4sf fc = m15_vfadd(fa, fb);
    ck(fc[0] == 2.0f && fc[1] == 5.0f && fc[2] == 6.0f && fc[3] == 6.0f, "float add");
    v2df dc = m15_vdadd(da, db);
    ck(dc[0] == 4.0 && dc[1] == 6.0, "double add");
    ck(eq4(m15_vlocal(5), 5, 6, 7, 8), "local initializer");
    ck(eq4(m15_vconst(), 1, 2, 3, 4), "constant");
    ck(eq4(m15_vgetglobal(), 5, 6, 7, 8), "global read");
    m15_vsetglobal(a);
    ck(eq4(m15_vgetglobal(), 1, 2, 3, 4), "global write");
    printf("m15_vector ok\n");
    return 0;
}
