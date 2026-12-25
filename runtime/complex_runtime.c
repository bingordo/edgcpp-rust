/* Optional reference runtime for EDG's lowered C99 complex helper ABI.
 *
 * EDG lowers `_Complex float`/`_Complex double` to a struct containing
 * `_Vals[2]` and rewrites arithmetic/comparison/conversion operations into
 * calls to the `__c99_complex_*` and `__c99_*_to_c*` helpers below.  The
 * struct layout and SysV ABI match the lowered representation used by the
 * Cranelift reference backend.  This is a small, portable implementation for
 * differential tests, not a claim of the full EDG libC.a runtime.
 */
typedef struct _Complex_float {
  float _Vals[2];
} _Complex_float;

typedef struct _Complex_double {
  double _Vals[2];
} _Complex_double;

#define DEFINE_COMPLEX_OPS(SUFFIX, CTYPE, FTYPE)                              \
  CTYPE __c99_complex_##SUFFIX##_add(CTYPE a, CTYPE b) {                      \
    CTYPE r;                                                                  \
    r._Vals[0] = a._Vals[0] + b._Vals[0];                                     \
    r._Vals[1] = a._Vals[1] + b._Vals[1];                                     \
    return r;                                                                 \
  }                                                                           \
  CTYPE __c99_complex_##SUFFIX##_subtract(CTYPE a, CTYPE b) {                 \
    CTYPE r;                                                                  \
    r._Vals[0] = a._Vals[0] - b._Vals[0];                                     \
    r._Vals[1] = a._Vals[1] - b._Vals[1];                                     \
    return r;                                                                 \
  }                                                                           \
  CTYPE __c99_complex_##SUFFIX##_multiply(CTYPE a, CTYPE b) {                 \
    CTYPE r;                                                                  \
    r._Vals[0] = a._Vals[0] * b._Vals[0] - a._Vals[1] * b._Vals[1];           \
    r._Vals[1] = a._Vals[0] * b._Vals[1] + a._Vals[1] * b._Vals[0];           \
    return r;                                                                 \
  }                                                                           \
  CTYPE __c99_complex_##SUFFIX##_divide(CTYPE a, CTYPE b) {                   \
    CTYPE r;                                                                  \
    FTYPE denom = b._Vals[0] * b._Vals[0] + b._Vals[1] * b._Vals[1];          \
    r._Vals[0] = (a._Vals[0] * b._Vals[0] + a._Vals[1] * b._Vals[1]) / denom; \
    r._Vals[1] = (a._Vals[1] * b._Vals[0] - a._Vals[0] * b._Vals[1]) / denom; \
    return r;                                                                 \
  }                                                                           \
  CTYPE __c99_complex_##SUFFIX##_negate(CTYPE a) {                            \
    CTYPE r;                                                                  \
    r._Vals[0] = -a._Vals[0];                                                 \
    r._Vals[1] = -a._Vals[1];                                                 \
    return r;                                                                 \
  }                                                                           \
  CTYPE __c99_complex_##SUFFIX##_conj(CTYPE a) {                              \
    CTYPE r;                                                                  \
    r._Vals[0] = a._Vals[0];                                                  \
    r._Vals[1] = -a._Vals[1];                                                 \
    return r;                                                                 \
  }                                                                           \
  int __c99_complex_##SUFFIX##_eq(CTYPE a, CTYPE b) {                         \
    return a._Vals[0] == b._Vals[0] && a._Vals[1] == b._Vals[1];              \
  }                                                                           \
  int __c99_complex_##SUFFIX##_ne(CTYPE a, CTYPE b) {                         \
    return a._Vals[0] != b._Vals[0] || a._Vals[1] != b._Vals[1];              \
  }

DEFINE_COMPLEX_OPS(float, _Complex_float, float)
DEFINE_COMPLEX_OPS(double, _Complex_double, double)

_Complex_float __c99_float_to_cfloat(float x) {
  _Complex_float r = {{x, 0.0f}};
  return r;
}

_Complex_double __c99_double_to_cdouble(double x) {
  _Complex_double r = {{x, 0.0}};
  return r;
}

_Complex_double __c99_cfloat_to_cdouble(_Complex_float a) {
  _Complex_double r = {{(double)a._Vals[0], (double)a._Vals[1]}};
  return r;
}

_Complex_float __c99_cdouble_to_cfloat(_Complex_double a) {
  _Complex_float r = {{(float)a._Vals[0], (float)a._Vals[1]}};
  return r;
}

float __c99_cfloat_to_float(_Complex_float a) {
  return a._Vals[0];
}

double __c99_cdouble_to_double(_Complex_double a) {
  return a._Vals[0];
}
