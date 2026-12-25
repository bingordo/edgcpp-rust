/* Negative fixture: simd static-image lowering must reject routine
 * relocations rather than silently emitting zero bytes. */
typedef int v4si __attribute__((vector_size(16)));
v4si m15_bad_routine_vector = { 1, 2, 3, 4 };
typedef unsigned long m15_bad_routine_word;
union M15BadRoutineWord {
    m15_bad_routine_word slot;
    unsigned char bytes[sizeof(m15_bad_routine_word)];
};
__attribute__((noinline)) int m15_bad_routine_target(void) { return 7; }
union M15BadRoutineWord m15_bad_routine_pointer = {
    (m15_bad_routine_word)&m15_bad_routine_target
};
