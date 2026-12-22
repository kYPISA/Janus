/* Pass UTF-8 paths. Use a new destination when restoring a directory. */
#include <stdio.h>
#include "janus_lib.h"

int main(int argc, char **argv) {
    if (argc != 4) {
        fprintf(stderr, "Usage: %s INPUT ARCHIVE OUTPUT\n", argv[0]);
        return 2;
    }
    puts(janus_version_string());
    if (!janus_compress_file(argv[1], argv[2], NULL, 2)) {
        fprintf(stderr, "Compression failed: %s\n", janus_last_error());
        return 1;
    }
    if (!janus_decompress_file(argv[2], argv[3], NULL)) {
        fprintf(stderr, "Extraction failed: %s\n", janus_last_error());
        return 1;
    }
    return 0;
}
