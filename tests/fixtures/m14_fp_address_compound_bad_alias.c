/* Reinterpreting FP storage through an integer pointer is not an authorized
 * FP data-pointer provenance proof. */
double m14_fp_bad_alias_storage;

double m14_fp_bad_alias_read(double x) {
    int *p = (int *)&m14_fp_bad_alias_storage;
    *p = 3;
    return m14_fp_bad_alias_storage + x;
}
