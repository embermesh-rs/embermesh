/* Minimal freestanding <inttypes.h>: littlefs only needs the types and the
   PRI macros of its (disabled) debug output. */
#ifndef S4_SHIM_INTTYPES_H
#define S4_SHIM_INTTYPES_H
#include <stdint.h>
#define PRIu8 "u"
#define PRIu16 "u"
#define PRIu32 "lu"
#define PRId32 "ld"
#define PRIx32 "lx"
#endif
