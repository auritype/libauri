/* SPDX-License-Identifier: BSD-3-Clause
 * Compile & link golden test for auri.h (C11 / C++17).
 * Validates all AURI_STATIC_ASSERT layout checks and runtime ABI version symbols.
 */
#include <stdio.h>
#include <string.h>
#include "auri.h"

int main(void) {
    uint32_t abi = auri_abi_version();
    const char *ver = auri_library_version();
    if (abi != AURI_ABI_VERSION) {
        fprintf(stderr, "ABI mismatch: header=%u runtime=%u\n",
                (unsigned)AURI_ABI_VERSION, (unsigned)abi);
        return 1;
    }
    if (!ver || ver[0] == '\0') {
        fprintf(stderr, "auri_library_version() returned empty string\n");
        return 1;
    }
    printf("c_header_layout: OK (ABI=%u, libauri=%s)\n", (unsigned)abi, ver);
    return 0;
}
