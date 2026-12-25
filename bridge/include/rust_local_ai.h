/* The C ABI of rust_local_ai_bridge. Methods and errors: bridge/README.md. */
#ifndef RUST_LOCAL_AI_H
#define RUST_LOCAL_AI_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Compare with the value your binding was written for before calling. */
#define ULA_ABI_VERSION 1
uint32_t ula_abi_version(void);

enum {
  ULA_DONE = 0,  /* json: the result. Last event. */
  ULA_ERROR = 1, /* json: {"code", "message", "reason"?}. Last event. */
  ULA_CHUNK = 2  /* json: a string, the next piece of streamed text. */
};

/* Called on another thread, one event at a time and in order. The callback
 * owns json and must release it with ula_string_free. */
typedef void (*ula_callback)(void *context, int32_t kind, char *json);

/* Starts a JSON request and returns immediately. An invalid request is
 * reported through the callback too, possibly before ula_call returns. */
void ula_call(const char *request, ula_callback callback, void *context);

void ula_string_free(char *value);

#ifdef __cplusplus
}
#endif
#endif
