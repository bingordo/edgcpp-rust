struct literal_pointers {
    const char *inside;
    const char *one_past;
};
struct literal_pointers literal_pointer_offsets = {
    "pointer-offset" + 7,
    "pointer-offset" + 15
};
