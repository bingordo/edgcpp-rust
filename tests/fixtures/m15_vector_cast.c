/* Explicit GNU vector representation casts preserve all bits when the total
 * byte size matches, even when the lane interpretation changes. */
typedef unsigned char v16uc __attribute__((vector_size(16)));
typedef unsigned int v4ui __attribute__((vector_size(16)));
typedef signed char v16sc __attribute__((vector_size(16)));
typedef int v4si __attribute__((vector_size(16)));
v4ui m15_vcast_u8_4ui(v16uc a) { return (v4ui)a; }
v16uc m15_vcast_4ui_u8(v4ui a) { return (v16uc)a; }
v4si m15_vcast_s8_4si(v16sc a) { return (v4si)a; }
v16sc m15_vcast_4si_s8(v4si a) { return (v16sc)a; }
