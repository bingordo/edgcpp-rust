/* Compound update of an uninitialized automatic FP local is undefined and
 * must fail closed before object emission. */
double m14_fp_bad_uninit_update(double x) {
    double local;
    local += x;
    return local;
}
