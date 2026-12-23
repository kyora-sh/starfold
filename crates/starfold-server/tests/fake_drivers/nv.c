// a libcuda and a libnvidia-encode (each a copy of this file) with one H.264 encoder on each of
// one or two GPUs, that codes a picture as its headers, its GPU's number and one byte taken from
// its luma. besides the faults of fault.h, it can refuse a picture (refuse), be another GPU than
// before, which hangs when it is asked for more than its name (other@0), or be gone (gone@0).
#include "fault.h"

enum { OK = 0, INVALID_PARAM = 8, WIDTH_MAX = 16, HEIGHT_MAX = 17, FORCE_IDR = 2, NV12 = 1 };

typedef struct { uint32_t a; uint16_t b, c; uint8_t d[8]; } Guid;
typedef struct { uint32_t version, which; } Caps;
typedef struct { uint32_t version, type; int *gpu; } Open;
typedef struct { uint32_t version; Guid codec, preset; uint32_t width, height; } Init;
typedef struct { uint32_t version, width, height, heap, format, reserved; void *buffer; } Input;
typedef struct { uint32_t version, size, heap, reserved; void *buffer; } Output;
typedef struct { uint32_t version, flags; void *buffer, *data; uint32_t pitch; } LockedInput;
typedef struct { uint32_t version, width, height, pitch, flags; } Picture;
typedef struct {
    uint32_t version, flags;
    void *buffer;
    uint32_t *slices, frame, status, count, size;
    uint64_t time, duration;
    void *data;
} LockedOutput;

static const Guid H264 = {0x6bc82762, 0x4e63, 0x4ca4, {0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf}};
static const Guid HIGH = {0xe7cbc309, 0x4f7a, 0x4b89, {0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10}};
static const uint8_t IDR[] = {0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0xda, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, 0, 0, 0, 1, 0x65, 0x88, 0x84};
static const uint8_t P[] = {0, 0, 0, 1, 0x41, 0x9a, 0x02};

static uint8_t *input, out[64];
static uint32_t width, height, size;
static int gpus[] = {0, 1}, gpu;

static void on(int i) { snprintf(device, sizeof device, "cuda:%d", gpu = i); }

__attribute__((constructor)) static void loaded(void) { on(0); }

int cuInit(unsigned flags) {
    say("a fake CUDA\n");
    if (faulty("init")) hang();
    return OK;
}
int cuDeviceGetCount(int *n) {
    const char *nodes = getenv("FAKE_NODES");
    *n = faulty("gone") ? 0 : nodes && strstr(nodes, "/two") ? 2 : 1;
    return OK;
}
int cuDeviceGet(int *d, int i) { *d = i; return OK; }
int cuDeviceGetName(char *name, int n, int d) {
    on(d);
    snprintf(name, n, faulty("other") ? "Another GPU" : "Fake GPU");
    return OK;
}
int cuDeviceGetPCIBusId(char *id, int n, int d) { snprintf(id, n, "0000:0%d:00.0", d + 1); return OK; }
int cuCtxCreate_v2(void **c, unsigned flags, int d) {
    if (faulty("other")) hang();
    *c = &gpus[d];
    return OK;
}
int cuCtxPopCurrent_v2(void **c) { *c = NULL; return OK; }
int cuCtxDestroy_v2(void *c) { return OK; }

static int open_session(Open *params, void **enc) {
    on(*params->gpu);
    *enc = &gpus[gpu];
    return OK;
}
static int one_codec(void *e, uint32_t *n) { *n = 1; return OK; }
static int codecs(void *e, Guid *g, uint32_t room, uint32_t *n) { *g = H264; *n = 1; return OK; }
static int one_of(void *e, Guid c, uint32_t *n) { *n = 1; return OK; }
static int profiles(void *e, Guid c, Guid *g, uint32_t room, uint32_t *n) { *g = HIGH; *n = 1; return OK; }
static int formats(void *e, Guid c, uint32_t *f, uint32_t room, uint32_t *n) { *f = NV12; *n = 1; return OK; }
static int caps(void *e, Guid c, Caps *which, int *v) {
    *v = which->which == WIDTH_MAX || which->which == HEIGHT_MAX ? 4096 : 0;
    return OK;
}
static int preset(void *e, Guid c, Guid p, uint32_t tuning, void *config) { return OK; }
static int initialize(void *e, Init *i) {
    width = i->width;
    height = i->height;
    return OK;
}
static int create_input(void *e, Input *i) {
    i->buffer = input = calloc((size_t)width * height, 2);
    return OK;
}
static int create_output(void *e, Output *o) { o->buffer = out; return OK; }
static int done(void *e, void *buffer) { return OK; }
static int destroy_input(void *e, void *buffer) { free(buffer); return OK; }
static int lock_input(void *e, LockedInput *l) {
    l->data = input;
    l->pitch = width;
    return OK;
}
static int encode(void *e, Picture *p) {
    if (p->width != width || p->height != height || faulty("refuse")) return INVALID_PARAM;
    int idr = p->flags & FORCE_IDR;
    size = idr ? sizeof IDR : sizeof P;
    memcpy(out, idr ? IDR : P, size);
    out[size++] = gpu | 0x80;
    out[size++] = input[0] | 0x80;
    return OK;
}
static int lock_output(void *e, LockedOutput *l) {
    wait_for_the_gpu();
    l->data = out;
    l->size = size;
    return OK;
}
static int reconfigure(void *e, void *params) { return OK; }
static int destroy(void *e) { return OK; }
static const char *last_error(void *e) { return "fake error"; }

int NvEncodeAPIGetMaxSupportedVersion(uint32_t *v) { *v = 12 << 4 | 1; return OK; }
int NvEncodeAPICreateInstance(struct { uint32_t version, reserved; void *f[318]; } *list) {
    void **f = list->f;
    f[1] = one_codec;
    f[2] = f[5] = one_of;
    f[3] = profiles;
    f[4] = codecs;
    f[6] = formats;
    f[7] = caps;
    f[11] = initialize;
    f[12] = create_input;
    f[13] = destroy_input;
    f[14] = create_output;
    f[15] = f[18] = f[20] = done;
    f[16] = encode;
    f[17] = lock_output;
    f[19] = lock_input;
    f[27] = destroy;
    f[29] = open_session;
    f[32] = reconfigure;
    f[37] = last_error;
    f[39] = preset;
    return OK;
}
