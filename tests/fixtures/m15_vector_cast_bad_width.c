typedef unsigned short v4us __attribute__((vector_size(8)));
typedef unsigned int v2ui __attribute__((vector_size(8)));
v2ui m15_bad_cast_width(v4us a) { return (v2ui)a; }
