typedef unsigned char v16uc __attribute__((vector_size(16)));
typedef unsigned int v4ui __attribute__((vector_size(16)));
v4ui m15_bad_cast_implicit(v16uc a) {
    v4ui w;
    w = a;
    return w;
}
