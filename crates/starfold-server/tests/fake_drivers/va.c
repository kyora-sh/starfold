// a libva with one H.264 encoder that codes a picture as its packed headers, the number it
// keeps it under and one byte taken from its luma, and a decoder that looks it up again.
// besides the faults of fault.h, it can code a grey picture or the one before instead (grey,
// stale), refuse a rate change (rate), or be another driver, which hangs when it is asked for
// more than its name or shut down (other@0).
#include "fault.h"

enum { OK = 0, FAILED = 1, IDS = 4096, CODED = 21, SEQUENCE = 22, PACKED_DATA = 26, MISC = 27, SLICE_DATA = 5, KEPT = 8, SURFACE = 100, OTHER };

typedef struct { int kind; uint32_t value; } Attrib;
typedef struct {
    uint32_t id, format[12], buf;
    uint16_t width, height;
    uint32_t data_size, planes, pitches[3], offsets[3];
    int32_t palette, entry_bytes;
    int8_t order[4];
    uint32_t reserved[4];
} Image;
typedef struct { uint32_t size, bit_offset, status, reserved; void *buf, *next; uint32_t pad[4]; } Segment;

static struct { int used, kind; size_t size; uint8_t *data; } objects[IDS];
static uint32_t width, height, input, rate, rendered[64];
static int count;
static struct { size_t size; uint8_t *data; } kept[KEPT];
static int coding;
static uint8_t out[1 << 16];
static Segment segment;

static uint32_t add(int kind, size_t size, const void *data) {
    for (uint32_t i = 1; i < IDS; i++) {
        if (objects[i].used) continue;
        objects[i].used = 1;
        objects[i].kind = kind;
        objects[i].size = size;
        objects[i].data = calloc(1, size + 1);
        if (data) memcpy(objects[i].data, data, size);
        return i;
    }
    return 0xffffffff;
}

static int drop(uint32_t id) {
    free(objects[id].data);
    objects[id].used = 0;
    return OK;
}

static void only_named(void) { if (faulty("other")) hang(); }

// libva-drm.so.2 is another copy of this file: the display carries the name over.
void *vaGetDisplayDRM(int fd) {
    char link[64];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, device, sizeof device - 1);
    device[n < 0 ? 0 : n] = 0;
    return fd < 0 ? NULL : device;
}
int vaInitialize(void *d, int *major, int *minor) {
    memmove(device, d, sizeof device);
    say("libva info: fake\n");
    if (faulty("init")) hang();
    *major = 1;
    *minor = 22;
    return OK;
}
int vaTerminate(void *d) { only_named(); return OK; }
const char *vaErrorStr(int s) { return "fake error"; }
const char *vaQueryVendorString(void *d) {
    return faulty("other") ? "Another driver" : "Mesa Gallium driver 1.0 for a fake (radeonsi, none, DRM 3.64)";
}
int vaMaxNumProfiles(void *d) { only_named(); return 1; }
int vaMaxNumEntrypoints(void *d) { only_named(); return 2; }
int vaQueryConfigProfiles(void *d, int *p, int *n) { *p = 7; *n = 1; return OK; }
int vaQueryConfigEntrypoints(void *d, int p, int *e, int *n) { e[0] = 6; e[1] = 1; *n = p == 7 ? 2 : 0; return OK; }
int vaGetConfigAttributes(void *d, int p, int e, Attrib *a, int n) {
    only_named();
    for (int i = 0; i < n; i++) {
        switch (a[i].kind) {
        case 0: a[i].value = 1; break;
        case 5: a[i].value = 2 | 16; break;
        case 10: a[i].value = 1 | 2 | 4; break;
        case 13: a[i].value = 1; break;
        case 18: case 19: a[i].value = 4096; break;
        default: a[i].value = 0x80000000;
        }
    }
    return OK;
}
int vaCreateConfig(void *d, int p, int e, Attrib *a, int n, uint32_t *id) {
    only_named();
    *id = add(OTHER, 0, NULL);
    return OK;
}
int vaDestroyConfig(void *d, uint32_t id) { return drop(id); }
int vaQuerySurfaceAttributes(void *d, uint32_t c, void *a, unsigned *n) { *n = 0; return FAILED; }
int vaCreateSurfaces(void *d, unsigned f, unsigned w, unsigned h, uint32_t *ids, unsigned n, void *a, unsigned na) {
    width = w;
    height = h;
    for (unsigned i = 0; i < n; i++) ids[i] = add(SURFACE, (size_t)w * h * 3 / 2, NULL);
    return OK;
}
int vaDestroySurfaces(void *d, uint32_t *ids, int n) {
    for (int i = 0; i < n; i++) drop(ids[i]);
    return OK;
}
int vaCreateContext(void *d, uint32_t c, int w, int h, int f, uint32_t *t, int n, uint32_t *id) {
    *id = add(OTHER, 0, NULL);
    return OK;
}
int vaDestroyContext(void *d, uint32_t id) { return drop(id); }
int vaCreateBuffer(void *d, uint32_t c, int kind, unsigned size, unsigned n, void *data, uint32_t *id) {
    *id = add(kind, kind == CODED ? 0 : (size_t)size * n, data);
    return OK;
}
int vaDestroyBuffer(void *d, uint32_t id) { return drop(id); }
int vaMapBuffer(void *d, uint32_t id, void **p) {
    *p = objects[id].kind == CODED ? (void *)&segment : objects[id].data;
    return OK;
}
int vaUnmapBuffer(void *d, uint32_t id) { return OK; }
int vaBeginPicture(void *d, uint32_t c, uint32_t surface) {
    input = surface;
    count = 0;
    return OK;
}
int vaRenderPicture(void *d, uint32_t c, uint32_t *ids, int n) {
    for (int i = 0; i < n && count < 64; i++) rendered[count++] = ids[i];
    return OK;
}
static void keep(int as, const uint8_t *data, size_t size) {
    kept[as].data = realloc(kept[as].data, kept[as].size = size);
    if (data) memcpy(kept[as].data, data, size);
    else memset(kept[as].data, 128, size);
}
static int code(void) {
    size_t n = 0;
    int as = pictures % KEPT;
    for (int i = 0; i < count; i++) {
        uint32_t id = rendered[i], *misc = (uint32_t *)objects[id].data;
        if (objects[id].kind == MISC && misc[0] == 1) {
            if (!rate) rate = misc[1];
            if (rate != misc[1] && faulty("rate")) return FAILED;
        }
        if (objects[id].kind != PACKED_DATA) continue;
        memcpy(out + n, objects[id].data, objects[id].size);
        n += objects[id].size;
    }
    if (faulty("stale")) as = (as + KEPT - 1) % KEPT;
    else keep(as, faulty("grey") ? NULL : objects[input].data, objects[input].size);
    out[n++] = as | 0x80;
    out[n++] = objects[input].data[0] | 0x80;
    segment = (Segment){.size = n, .buf = out};
    coding = 1;
    return OK;
}
int vaEndPicture(void *d, uint32_t c) {
    coding = 0;
    for (int i = 0; i < count; i++) {
        uint32_t id = rendered[i];
        if (objects[id].kind != SLICE_DATA) continue;
        int as = objects[id].data[objects[id].size - 2] & 0x7f;
        if (as >= KEPT || kept[as].size != objects[input].size) return FAILED;
        memcpy(objects[input].data, kept[as].data, kept[as].size);
        return OK;
    }
    return code();
}
int vaSyncSurface(void *d, uint32_t s) {
    if (!coding) return OK;
    wait_for_the_gpu();
    return OK;
}
int vaDeriveImage(void *d, uint32_t s, Image *image) {
    memset(image, 0, sizeof *image);
    image->id = add(OTHER, sizeof s, &s);
    memcpy(image->format, "NV12", 4);
    image->buf = s;
    image->width = width;
    image->height = height;
    image->data_size = objects[s].size;
    image->planes = 2;
    image->pitches[0] = image->pitches[1] = width;
    image->offsets[1] = width * height;
    return OK;
}
int vaCreateImage(void *d, void *f, int w, int h, Image *image) {
    uint32_t id = add(OTHER, (size_t)w * h * 3 / 2, NULL);
    vaDeriveImage(d, id, image);
    return OK;
}
int vaGetImage(void *d, uint32_t s, int x, int y, unsigned w, unsigned h, uint32_t image) {
    memcpy(objects[*(uint32_t *)objects[image].data].data, objects[s].data, objects[s].size);
    return OK;
}
int vaPutImage(void *d, uint32_t s, uint32_t i, int a, int b, unsigned c, unsigned e, int f, int g, unsigned h, unsigned j) {
    return FAILED;
}
int vaDestroyImage(void *d, uint32_t id) { return drop(id); }
