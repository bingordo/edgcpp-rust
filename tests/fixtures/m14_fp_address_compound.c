/* Source-owned FP globals, TLS and function-local statics with
 * source-checked address formation and compound updates. */
double m14_fp_ac_global = 1.5;
float m14_fp_ac_float = 2.0f;
static double m14_fp_ac_file_static = 4.0;
_Thread_local double m14_fp_ac_tls = 8.25;
static _Thread_local double m14_fp_ac_file_tls = 1.25;
extern _Thread_local double m14_fp_ac_extern_tls;

double m14_fp_ac_addr_read(void) {
    double *p = &m14_fp_ac_global;
    return *p;
}
double m14_fp_ac_addr_write(double value) {
    double *p;
    p = &m14_fp_ac_global;
    *p = value;
    return m14_fp_ac_global;
}
double m14_fp_ac_addr_compound(double value) {
    double *p = &m14_fp_ac_global;
    *p += value;
    return m14_fp_ac_global;
}
double m14_fp_ac_addr_indexed(double value) {
    double *p = &m14_fp_ac_global;
    p[0] -= value;
    return m14_fp_ac_global;
}
double m14_fp_ac_direct_expr(double value) {
    return *(&m14_fp_ac_global) + *(&m14_fp_ac_tls) + value;
}
double m14_fp_ac_file_static_addr(double value) {
    double *p = &m14_fp_ac_file_static;
    *p *= value;
    return m14_fp_ac_file_static;
}
double m14_fp_ac_global_compound(double value) {
    m14_fp_ac_global += value;
    m14_fp_ac_global -= 0.25;
    m14_fp_ac_global *= 2.0;
    m14_fp_ac_global /= 4.0;
    return m14_fp_ac_global;
}
double m14_fp_ac_global_update(void) {
    double before = m14_fp_ac_global++;
    ++m14_fp_ac_global;
    double after_prefix = ++m14_fp_ac_global;
    m14_fp_ac_global--;
    return before + after_prefix + m14_fp_ac_global;
}
float m14_fp_ac_float_update(double value) {
    m14_fp_ac_float += value;
    m14_fp_ac_float *= 0.5;
    ++m14_fp_ac_float;
    return m14_fp_ac_float;
}
double m14_fp_ac_tls_addr(double value) {
    double *p = &m14_fp_ac_tls;
    *p += value;
    return *p;
}
double m14_fp_ac_tls_compound(double value) {
    m14_fp_ac_tls *= value;
    --m14_fp_ac_tls;
    return m14_fp_ac_tls;
}
double m14_fp_ac_extern_tls_addr(double value) {
    double *p = &m14_fp_ac_extern_tls;
    *p += value;
    return m14_fp_ac_extern_tls;
}
double m14_fp_ac_file_tls_compound(double value) {
    double *p = &m14_fp_ac_file_tls;
    *p *= value;
    return m14_fp_ac_file_tls;
}
double m14_fp_ac_static_local(double value) {
    static double storage = 3.0;
    double *p = &storage;
    *p += value;
    ++storage;
    return storage;
}
double m14_fp_ac_static_local_tls(double value) {
    static _Thread_local double storage = 5.0;
    double *p = &storage;
    *p -= value;
    storage++;
    return storage;
}
