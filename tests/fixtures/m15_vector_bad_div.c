typedef int v4si __attribute__((vector_size(16)));
v4si m15_bad_vdiv(v4si a, v4si b) { return a / b; }
