/* Function-local static aggregate images are still rejected by the CFG
 * global image path; this fixture keeps that boundary fail-closed.
 */
struct FpStatic { float f; double d; int n; };

long m8_fp_bad_static_local(void) {
    static struct FpStatic s = { 1.5f, -2.5, 7 };
    return s.n;
}
