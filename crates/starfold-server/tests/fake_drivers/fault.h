// what goes wrong in a fake driver. FAKE_DRIVER=<fault>@<n> makes it hang, abort or segv on the
// n-th picture a process codes, hang while it initializes (init@0) or when it is unloaded
// (exit@0); va.c has more. FAKE_DRIVER_IN limits that to processes with this on their command
// line, FAKE_DRIVER_ON to devices with this in their name. It writes its process id to
// FAKE_DRIVER_HUNG before it hangs, and is noisy on stdout, as drivers are.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// the device a call is about, as the server names it.
static char device[256];
static int pictures;

static int faulty(const char *fault) {
    const char *mode = getenv("FAKE_DRIVER"), *in = getenv("FAKE_DRIVER_IN");
    size_t n = strlen(fault);
    if (!mode || strncmp(mode, fault, n) || mode[n] != '@' || atoi(mode + n + 1) != pictures) return 0;
    const char *on = getenv("FAKE_DRIVER_ON");
    if (on && !strstr(device, on)) return 0;
    if (!in) return 1;
    char line[4096] = {0};
    FILE *f = fopen("/proc/self/cmdline", "r");
    size_t len = f ? fread(line, 1, sizeof line - 1, f) : 0;
    if (f) fclose(f);
    for (size_t i = 0; i < len; i++) if (!line[i]) line[i] = ' ';
    return strstr(line, in) != NULL;
}

static void hang(void) {
    const char *mark = getenv("FAKE_DRIVER_HUNG");
    FILE *f = mark ? fopen(mark, "w") : NULL;
    if (f) { fprintf(f, "%d\n", getpid()); fclose(f); }
    for (;;) pause();
}

static void say(const char *line) { if (write(1, line, strlen(line)) < 0) abort(); }

static void wait_for_the_gpu(void) {
    say("a picture\n");
    if (faulty("hang")) hang();
    if (faulty("abort")) abort();
    if (faulty("segv")) *(volatile int *)8 = 0;
    pictures++;
}

__attribute__((destructor)) static void unloaded(void) {
    pictures = 0;
    if (faulty("exit")) hang();
}
