#ifndef JANUS_LIB_H
#define JANUS_LIB_H

#ifdef _WIN32
    #define JANUS_API __declspec(dllimport)
#else
    #define JANUS_API
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* Static version string, e.g. "Janus Engine v0.3.0". */
JANUS_API const char* janus_version_string(void);

/* Last error of the calling thread; "" after a successful call. */
JANUS_API const char* janus_last_error(void);

/* Compress a file into a .jan archive. If input_path is a directory it is packed
   into one bundle archive. log_path may be NULL; thread_count is 0 (default) or 1..16.
   Returns 1 on success, 0 on failure. */
JANUS_API int janus_compress_file(const char* input_path, const char* output_path,
                                  const char* log_path, int thread_count);

/* Decompress a .jan archive. Directory bundles are restored as a directory at
   output_path (must not exist or be empty). Returns 1 on success, 0 on failure. */
JANUS_API int janus_decompress_file(const char* input_path, const char* output_path,
                                    const char* log_path);

#ifdef __cplusplus
}
#endif

#endif
