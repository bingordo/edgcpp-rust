typedef int *v2p __attribute__((vector_size(16)));
typedef unsigned int v4ui __attribute__((vector_size(16)));
v4ui m15_bad_cast_elem(v2p a) { return (v4ui)a; }
