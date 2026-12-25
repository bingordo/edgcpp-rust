/* Fixed 128-bit GNU vector storage, arithmetic, comparisons, fill and
 * subscript operations. */
typedef int v4si __attribute__((vector_size(16)));
typedef float v4sf __attribute__((vector_size(16)));
typedef double v2df __attribute__((vector_size(16)));
v4si m15_vadd(v4si a, v4si b) { return a + b; }
v4si m15_vsub(v4si a, v4si b) { return a - b; }
v4si m15_vmul(v4si a, v4si b) { return a * b; }
v4si m15_vand(v4si a, v4si b) { return a & b; }
v4si m15_vor(v4si a, v4si b) { return a | b; }
v4si m15_vxor(v4si a, v4si b) { return a ^ b; }
v4si m15_vshl(v4si a, v4si b) { return a << b; }
v4si m15_vshr(v4si a, v4si b) { return a >> b; }
v4si m15_vneg(v4si a) { return -a; }
v4si m15_vnot(v4si a) { return ~a; }
v4si m15_vadds(v4si a) { return a + 1; }
v4si m15_vshifts(v4si a) { return a << 1; }
v4si m15_vfill(int x) { return (v4si){x, x, x, x}; }
int m15_vsub1(v4si a, int i) { return a[i]; }
v4si m15_vcmp(v4si a, v4si b) { return a == b; }
v4si m15_vcmpgt(v4si a, v4si b) { return a > b; }
v4si m15_vcmpu(v4si a, v4si b) { return a != b; }
v4si m15_vcmpf(v4sf a, v4sf b) { return a == b; }
v4si m15_vcmplt(v4sf a, v4sf b) { return a < b; }
v4sf m15_vfadd(v4sf a, v4sf b) { return a + b; }
v2df m15_vdadd(v2df a, v2df b) { return a + b; }
v4si m15_vlocal(int x) { v4si a = {x, x + 1, x + 2, x + 3}; return a; }
v4si m15_vconst(void) { return (v4si){1, 2, 3, 4}; }
v4si m15_vglobal = {5, 6, 7, 8};
v4si m15_vgetglobal(void) { return m15_vglobal; }
void m15_vsetglobal(v4si a) { m15_vglobal = a; }
