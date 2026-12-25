/* Offset/one-past address formation is not a valid scalar FP object address. */
double m14_fp_bad_offset_storage;

double m14_fp_bad_offset_read(void) {
    double *p = &m14_fp_bad_offset_storage + 1;
    return *p;
}
