/*
** Lua values as bytes, for the calls of an app to the firmware (value.c; the Rust side of the same
** format is em-appkit/src/value.rs).
**
**   tag 0        nil
**   tag 1, 2     false, true
**   tag 3        integer: 8 bytes
**   tag 4        string: length (2), bytes
**   tag 5        array: count (2), values
**   tag 6        map: count (1), then for each entry: key length (1), key, value
**
** Numbers are little endian. An app chooses what is encoded, and nobody trusts the bytes that are
** decoded.
*/
#ifndef emlua_value_h
#define emlua_value_h

#include "lua.h"

/* The most arrays and maps inside each other; the array of a call's arguments counts. */
#define EMLUA_DEPTH_MAX	4

/* What has been written of a request: at most EMLUA_REQUEST_MAX bytes from `at`. */
struct emlua_out { uint8_t *at; size_t len; };
/* What is left to read of a reply. */
struct emlua_in { const uint8_t *at; size_t left; };

/*
** The emlua_put functions return NULL or what is wrong, a text for an error message; for a value
** that does not fit, that is `emlua_too_big`. They raise an error only when the Lua stack cannot
** grow. After a failure there may be values left on it.
*/
extern const char emlua_too_big[];
/* The start of an array of `count` values, which come next. */
extern const char *emlua_put_array (struct emlua_out *o, size_t count);
/* The start of a map. `*at` is the place of its count, for emlua_end_map, once it is known. */
extern const char *emlua_put_map (struct emlua_out *o, size_t *at);
extern const char *emlua_put_key (struct emlua_out *o, const char *key, size_t len);
extern const char *emlua_end_map (struct emlua_out *o, size_t at, size_t count);
extern const char *emlua_put_bool (struct emlua_out *o, int b);
extern const char *emlua_put_integer (struct emlua_out *o, lua_Integer n);
/*
** The Lua value at index `i` (not relative to the top), inside `depth` arrays and maps. Tables are
** read raw, so no code of the app runs meanwhile and none of them can change. A table with string
** keys is a map; one with the keys 1 to n is an array, and so is an empty one.
*/
extern const char *emlua_put (lua_State *L, struct emlua_out *o, int i, int depth);

/* The start of an array of exactly `count` values: 1, or 0 when that is not what comes next. */
extern int emlua_take_array (struct emlua_in *in, size_t count);
/*
** Pushes the next value, which lies inside `depth` arrays and maps: 1, or 0 when the bytes are not
** one, and then there may be parts of it on the stack. Can run out of memory.
*/
extern int emlua_take (lua_State *L, struct emlua_in *in, int depth);

#endif
