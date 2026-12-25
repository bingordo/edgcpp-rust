/* Qualified volatile FP storage requires effectful memory semantics; neither
 * address formation nor compound updates may silently drop volatility. */
volatile double m14_fp_bad_volatile_storage;

double m14_fp_bad_volatile_read(void) {
    volatile double *p = &m14_fp_bad_volatile_storage;
    return *p;
}
