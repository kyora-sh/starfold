// Preloaded into Wine by wine-moved.sh: takes 0x140000000, the address a 64-bit exe asks
// for unless its linker is told another, so that Wine has to move it.
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>

__attribute__((constructor)) static void take(void) {
	void *base = (void *)0x140000000;
	if (mmap(base, 1 << 28, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | MAP_FIXED_NOREPLACE, -1, 0) != base) {
		perror("base-taken");
		abort();
	}
}
