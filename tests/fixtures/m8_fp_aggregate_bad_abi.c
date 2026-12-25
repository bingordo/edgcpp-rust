/* FP-containing aggregates require SysV SSE classification, which the
 * INTEGER-only CFG aggregate ABI does not implement. Must fail closed.
 */
struct FpAbi { float f; double d; };

struct FpAbi m8_fp_bad_id(struct FpAbi value) {
    return value;
}
