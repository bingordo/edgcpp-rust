struct mixed_image {
    int count;
    float scale;
    double offset;
    float samples[4];
    double zeros[2];
};
struct mixed_image float_image = {42, 1.5f, -2.25, {0.0f, -0.0f, 3.125f, -7.5f}, {0.0, -0.0}};
