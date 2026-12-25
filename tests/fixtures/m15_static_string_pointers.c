/* Positive simd-path fixture: complete aggregate image with bounded
 * string-literal pointer relocations alongside native vector storage. */
typedef unsigned long m15_literal_word;
const char *m15_literal_array[4] = {
    "pointer-offset",
    "pointer-offset" + 7,
    "pointer-offset" + 15,
    "" + 1
};
typedef int v4si __attribute__((vector_size(16)));
v4si m15_literal_vector = { 1, 2, 3, 4 };
