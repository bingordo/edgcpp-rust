// C++ guard-based function-local static initialization stays fail-closed.
double m14_fp_guard_seed(double x) {
    return x + 1.0;
}
double m14_fp_guard_static(double x) {
    static double storage = m14_fp_guard_seed(2.0);
    storage += x;
    return storage;
}
