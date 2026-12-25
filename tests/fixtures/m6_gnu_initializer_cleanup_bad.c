/* Negative: cleanup automatic inside a statement-expression initializer must
 * fail closed because the CFG backend cannot schedule its cleanup handler. */
static void release(int *value) { *value = 0; }
long bad_initializer(long x) {
    long y = ({ int guarded __attribute__((cleanup(release))) = (int)x;
               guarded + 1; });
    return y;
}
