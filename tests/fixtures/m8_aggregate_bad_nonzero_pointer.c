/* Negative fixture: no local aggregate pointer may silently adopt nonzero
 * integer address bits as a pointer constant. Must fail closed. */
struct M8BadPointer { int tag; int *ptr; };
long m8_bad_nonzero_pointer(void) {
    struct M8BadPointer value = { 3, (int *)5 };
    return value.tag + *value.ptr;
}
