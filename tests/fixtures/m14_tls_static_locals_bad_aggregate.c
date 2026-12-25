/* Function-local static aggregate initializer lacks a checked data image. */
int m14_bad_static_array(void) {
    static int values[2] = {1, 2};
    return values[0] + values[1];
}
