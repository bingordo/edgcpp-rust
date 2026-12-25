/* Extended floating leaves have no standard binary32/64 exact image proof
 * and must not be guessed from object size.
 */
struct FpExtended { long double x; int n; };

long m8_fp_bad_extended_leaf(void) {
    struct FpExtended s = { 1.5L, 2 };
    return s.n;
}
