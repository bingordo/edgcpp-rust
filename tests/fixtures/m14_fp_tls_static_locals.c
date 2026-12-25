/* Source-owned ELF TLS and function-local static FP storage. */
_Thread_local double m14_fp_tls_zero;
_Thread_local double m14_fp_tls_init = 2.5;
static _Thread_local double m14_fp_tls_static = 1.5;
extern _Thread_local double m14_fp_gcc_tls;

double m14_fp_tls_read(double x) {
    return m14_fp_tls_zero + m14_fp_tls_init + m14_fp_tls_static +
           m14_fp_gcc_tls + x;
}
double m14_fp_tls_write(double value) {
    m14_fp_tls_init = value;
    return m14_fp_tls_init;
}
double m14_fp_tls_zero_write(double value) {
    m14_fp_tls_zero = value;
    return m14_fp_tls_zero;
}
double m14_fp_gcc_tls_write(double value) {
    m14_fp_gcc_tls = value;
    return m14_fp_gcc_tls;
}
double m14_fp_local_static(double x) {
    static double zero;
    static double init = 3.25;
    zero = zero + x;
    init = init + 1.0;
    return zero + init;
}
double m14_fp_local_tls(double x) {
    static _Thread_local double local_tls = 1.25;
    local_tls = local_tls + x;
    return local_tls;
}
