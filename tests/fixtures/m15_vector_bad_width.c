typedef int v8si __attribute__((vector_size(32)));
v8si m15_bad_v8(v8si a, v8si b) { return a + b; }
