#include <stdio.h>
extern long se_init_flow(long); extern long se_init_nested(long);
extern long se_init_switch(long); extern long se_init_goto(long);
extern long se_init_short(long); extern long se_for_increment(long);
extern long se_for_init(long); extern long se_init_return(long);
extern long se_multi_decl(long); extern long se_init_shadow(long);
int main(void) {
  long inputs[] = {-5, -1, 0, 1, 2, 3, 4, 7};
  for (unsigned i = 0; i < sizeof(inputs)/sizeof(inputs[0]); i++) {
    long x = inputs[i];
    printf("%ld %ld %ld %ld %ld %ld %ld %ld %ld %ld %ld\n",
      x, se_init_flow(x), se_init_nested(x), se_init_switch(x),
      se_init_goto(x), se_init_short(x), se_for_increment(x),
      se_for_init(x), se_init_return(x), se_multi_decl(x),
      se_init_shadow(x));
  }
  return 0;
}
