/* M14: function-local static array storage with an exact constant image.
 * The bridge exports the initk_static image, so the CFG lowers it with
 * the same runtime behavior as GCC (including persistent mutation).
 */
int m14_static_array_sum(void) {
    static int values[2] = {1, 2};
    return values[0] + values[1];
}

int m14_static_array_mutate(void) {
    static int values[2] = {1, 2};
    values[0] += 10;
    return values[0] + values[1];
}
