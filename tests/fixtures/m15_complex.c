/* C99 complex storage, arithmetic, comparisons, conversions and helpers.
 * EDG lowers complex values to a struct with _Vals[2] and calls the
 * __c99_complex_* runtime helpers. */
#include <complex.h>
double complex m15_cadd(double complex a, double complex b) { return a + b; }
double complex m15_csub(double complex a, double complex b) { return a - b; }
double complex m15_cmul(double complex a, double complex b) { return a * b; }
double complex m15_cdiv(double complex a, double complex b) { return a / b; }
double complex m15_cneg(double complex a) { return -a; }
double complex m15_cconj(double complex a) { return ~a; }
int m15_ceq(double complex a, double complex b) { return a == b; }
int m15_cne(double complex a, double complex b) { return a != b; }
double m15_creal(double complex a) { return __real__ a; }
double m15_cimag(double complex a) { return __imag__ a; }
double complex m15_cfrom(double r, double i) { return r + i * I; }
double complex m15_clocal(double r, double i) { double complex z = r + i * I; return z; }
double complex m15_cglobal = 1.5 + 2.5 * I;
double complex m15_cgetglobal(void) { return m15_cglobal; }
double complex m15_cconst(void) { return 1.5 + 2.5 * I; }
float complex m15_fadd(float complex a, float complex b) { return a + b; }
float complex m15_fmul(float complex a, float complex b) { return a * b; }
float complex m15_fconj(float complex a) { return ~a; }
int m15_feq(float complex a, float complex b) { return a == b; }
float m15_freal(float complex a) { return __real__ a; }
float m15_fimag(float complex a) { return __imag__ a; }
double complex m15_f2d(float complex a) { return (double complex)a; }
float complex m15_d2f(double complex a) { return (float complex)a; }
float complex m15_fromreal(float x) { return x; }
