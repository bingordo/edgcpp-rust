typedef unsigned short v8us __attribute__((vector_size(8)));
typedef unsigned int v4ui __attribute__((vector_size(16)));
v4ui m15_bad_cast_size(v8us a) { return (v4ui)a; }
