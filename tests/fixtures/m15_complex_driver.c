#include <complex.h>
#include <stdio.h>
#include <stdlib.h>
extern double complex m15_cadd(double complex, double complex);
extern double complex m15_csub(double complex, double complex);
extern double complex m15_cmul(double complex, double complex);
extern double complex m15_cdiv(double complex, double complex);
extern double complex m15_cneg(double complex);
extern double complex m15_cconj(double complex);
extern int m15_ceq(double complex, double complex);
extern int m15_cne(double complex, double complex);
extern double m15_creal(double complex);
extern double m15_cimag(double complex);
extern double complex m15_cfrom(double, double);
extern double complex m15_clocal(double, double);
extern double complex m15_cgetglobal(void);
extern double complex m15_cconst(void);
extern float complex m15_fadd(float complex, float complex);
extern float complex m15_fmul(float complex, float complex);
extern float complex m15_fconj(float complex);
extern int m15_feq(float complex, float complex);
extern float m15_freal(float complex);
extern float m15_fimag(float complex);
extern double complex m15_f2d(float complex);
extern float complex m15_d2f(double complex);
extern float complex m15_fromreal(float);
static int eqd(double complex a, double r, double i) {
    return creal(a) == r && cimag(a) == i;
}
static int eqf(float complex a, float r, float i) {
    return crealf(a) == r && cimagf(a) == i;
}
static void ck(int okay, const char *where) {
    if (!okay) { fprintf(stderr, "M15 complex mismatch: %s\n", where); exit(1); }
}
int main(void) {
    double complex a = 1.0 + 2.0 * I, b = 3.0 - 4.0 * I;
    float complex fa = 1.0f + 2.0f * I, fb = 3.0f - 4.0f * I;
    ck(eqd(m15_cadd(a, b), 4.0, -2.0), "double add");
    ck(eqd(m15_csub(a, b), -2.0, 6.0), "double subtract");
    ck(eqd(m15_cmul(a, b), 11.0, 2.0), "double multiply");
    ck(eqd(m15_cdiv(a, b), -0.2, 0.4), "double divide");
    ck(eqd(m15_cneg(a), -1.0, -2.0), "double negate");
    ck(eqd(m15_cconj(a), 1.0, -2.0), "double conjugate");
    ck(m15_ceq(a, a) == 1 && m15_ceq(a, b) == 0, "double equality");
    ck(m15_cne(a, b) == 1 && m15_cne(a, a) == 0, "double inequality");
    ck(m15_creal(a) == 1.0 && m15_cimag(a) == 2.0, "double real/imag");
    ck(eqd(m15_cfrom(7.0, 8.0), 7.0, 8.0), "double from real/imag");
    ck(eqd(m15_clocal(5.0, 6.0), 5.0, 6.0), "double local initializer");
    ck(eqd(m15_cgetglobal(), 1.5, 2.5), "double global");
    ck(eqd(m15_cconst(), 1.5, 2.5), "double constant");
    ck(eqf(m15_fadd(fa, fb), 4.0f, -2.0f), "float add");
    ck(eqf(m15_fmul(fa, fb), 11.0f, 2.0f), "float multiply");
    ck(eqf(m15_fconj(fa), 1.0f, -2.0f), "float conjugate");
    ck(m15_feq(fa, fa) == 1 && m15_feq(fa, fb) == 0, "float equality");
    ck(m15_freal(fa) == 1.0f && m15_fimag(fa) == 2.0f, "float real/imag");
    ck(eqd(m15_f2d(fa), 1.0, 2.0), "float to double");
    ck(eqf(m15_d2f(a), 1.0f, 2.0f), "double to float");
    ck(eqf(m15_fromreal(5.0f), 5.0f, 0.0f), "real to complex");
    printf("m15_complex ok\n");
    return 0;
}
