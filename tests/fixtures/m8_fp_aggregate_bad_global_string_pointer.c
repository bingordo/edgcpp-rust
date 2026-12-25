/* A global aggregate image with a bounded string-literal pointer has an
 * exact native literal relocation that the CFG materializes with its exact
 * byte image and addend.
 */
struct FpGlobalStr { char *p; float f; };

struct FpGlobalStr m8_fp_bad_global_string = { "literal", 1.5f };

long m8_fp_bad_global_string_pointer(void) {
    return m8_fp_bad_global_string.p != 0 ? 1 : 0;
}
