/*
** Lua values to bytes and back; see value.h. No function here calls a metamethod or converts a
** value of the app's in place. Every length is compared with what is left before the bytes are
** touched.
*/
#include <string.h>

#include "lua.h"
#include "lauxlib.h"

#include "value.h"

enum { NIL, NO, YES, INTEGER, STRING, ARRAY, MAP };

/* Places set aside at once in a new table. A count in a reply is only a claim: beyond this, the
** table grows with the values that are really there. */
#define PLACES	32

/* --- writing ------------------------------------------------------------------------------------ */

const char emlua_too_big[] = "too big";

static const char *put (struct emlua_out *o, const void *p, size_t n) {
  if (n > EMLUA_REQUEST_MAX - o->len) return emlua_too_big;
  memcpy(o->at + o->len, p, n);
  o->len += n;
  return NULL;
}

/* A tag and a count or length of 2 bytes. */
static const char *put_head (struct emlua_out *o, int tag, size_t n) {
  uint8_t b[3];
  if (n > 0xffff) return emlua_too_big;
  b[0] = (uint8_t)tag;
  b[1] = (uint8_t)n;
  b[2] = (uint8_t)(n >> 8);
  return put(o, b, sizeof(b));
}

static const char *put_tag (struct emlua_out *o, int tag) {
  uint8_t b = (uint8_t)tag;
  return put(o, &b, 1);
}

const char *emlua_put_array (struct emlua_out *o, size_t count) {
  return put_head(o, ARRAY, count);
}

const char *emlua_put_map (struct emlua_out *o, size_t *at) {
  uint8_t b[2] = {MAP, 0};
  *at = o->len + 1;
  return put(o, b, sizeof(b));
}

const char *emlua_put_key (struct emlua_out *o, const char *key, size_t len) {
  uint8_t n = (uint8_t)len;
  const char *e;
  if (len > 0xff) return emlua_too_big;
  e = put(o, &n, 1);
  return (e != NULL) ? e : put(o, key, len);
}

const char *emlua_end_map (struct emlua_out *o, size_t at, size_t count) {
  if (count > 0xff || at >= o->len) return emlua_too_big;
  o->at[at] = (uint8_t)count;
  return NULL;
}

const char *emlua_put_bool (struct emlua_out *o, int b) { return put_tag(o, b ? YES : NO); }

const char *emlua_put_integer (struct emlua_out *o, lua_Integer n) {
  uint8_t b[9];
  int i;
  b[0] = INTEGER;
  for (i = 0; i < 8; i++) b[i + 1] = (uint8_t)((uint64_t)n >> (8 * i));
  return put(o, b, sizeof(b));
}

/*
** Looks at every key of the table at `i`: `*count` is how many there are, `*map` whether they are
** strings. The walk is at most one pass over the table's memory between two polls.
*/
static const char *look (lua_State *L, int i, size_t *count, int *map) {
  lua_Unsigned len = lua_rawlen(L, i);
  size_t n = 0, strings = 0;
  lua_pushnil(L);
  while (lua_next(L, i)) {
    emlua_poll(L);
    lua_pop(L, 1);  /* the value */
    if (++n > EMLUA_REQUEST_MAX) return emlua_too_big;  /* each takes a byte at least */
    if (lua_type(L, -1) == LUA_TSTRING) strings++;
    else if (!lua_isinteger(L, -1) || (lua_Unsigned)lua_tointeger(L, -1) - 1 >= len)
      return "a table must be a list or have names as keys";
  }
  if (strings != 0 && strings != n) return "a table must not be both a list and have names";
  if (strings == 0 && n != len) return "a list must not have holes";
  *count = n;
  *map = (strings != 0);
  return NULL;
}

static const char *put_table (lua_State *L, struct emlua_out *o, int i, int depth) {
  const char *e;
  size_t count, k, at;
  int map;
  if (depth >= EMLUA_DEPTH_MAX) return "too many tables inside each other";
  luaL_checkstack(L, 4, "too many values");  /* a key, its value and a copy of the key */
  if ((e = look(L, i, &count, &map)) != NULL) return e;
  if (!map) {
    e = emlua_put_array(o, count);
    for (k = 1; e == NULL && k <= count; k++) {
      emlua_poll(L);
      lua_rawgeti(L, i, (lua_Integer)k);
      e = emlua_put(L, o, lua_gettop(L), depth + 1);
      lua_pop(L, 1);
    }
    return e;
  }
  if ((e = emlua_put_map(o, &at)) != NULL) return e;
  /* Counted again: when memory runs out, a collection can take entries out of a weak table. */
  count = 0;
  lua_pushnil(L);
  while (lua_next(L, i)) {
    size_t len;
    const char *key;
    emlua_poll(L);
    lua_pushvalue(L, -2);  /* lua_next must find the key as it was */
    key = lua_tolstring(L, -1, &len);
    if ((e = emlua_put_key(o, key, len)) != NULL) return e;
    lua_pop(L, 1);
    if ((e = emlua_put(L, o, lua_gettop(L), depth + 1)) != NULL) return e;
    lua_pop(L, 1);
    count++;
  }
  return emlua_end_map(o, at, count);
}

const char *emlua_put (lua_State *L, struct emlua_out *o, int i, int depth) {
  switch (lua_type(L, i)) {
    case LUA_TNONE: case LUA_TNIL: return put_tag(o, NIL);
    case LUA_TBOOLEAN: return emlua_put_bool(o, lua_toboolean(L, i));
    case LUA_TNUMBER: {
      int exact;
      lua_Integer n = lua_tointegerx(L, i, &exact);
      return exact ? emlua_put_integer(o, n) : "number has no integer representation";
    }
    case LUA_TSTRING: {
      size_t len;
      const char *s = lua_tolstring(L, i, &len);
      const char *e = put_head(o, STRING, len);
      return (e != NULL) ? e : put(o, s, len);
    }
    case LUA_TTABLE: return put_table(L, o, i, depth);
    default: return "only nil, booleans, integers, strings and tables can be passed on";
  }
}

/* --- reading ------------------------------------------------------------------------------------ */

/* The next `n` bytes, or NULL when there are not so many. */
static const uint8_t *take (struct emlua_in *in, size_t n) {
  const uint8_t *p = in->at;
  if (n > in->left) return NULL;
  in->at += n;
  in->left -= n;
  return p;
}

/* A length or count of 2 bytes, for which there must be a byte each. */
static int take_count (struct emlua_in *in, size_t *n) {
  const uint8_t *p = take(in, 2);
  if (p == NULL) return 0;
  *n = (size_t)p[0] | (size_t)p[1] << 8;
  return *n <= in->left;
}

int emlua_take_array (struct emlua_in *in, size_t count) {
  const uint8_t *tag = take(in, 1);
  size_t n;
  return tag != NULL && *tag == ARRAY && take_count(in, &n) && n == count;
}

static int take_table (lua_State *L, struct emlua_in *in, int depth, int map) {
  size_t count, k;
  if (depth >= EMLUA_DEPTH_MAX) return 0;
  if (map) {
    const uint8_t *p = take(in, 1);
    if (p == NULL || (size_t)*p * 2 > in->left) return 0;
    count = *p;
  }
  else if (!take_count(in, &count)) return 0;
  luaL_checkstack(L, 3, "too many values");  /* the table, a key and a value */
  k = (count < PLACES) ? count : PLACES;
  lua_createtable(L, map ? 0 : (int)k, map ? (int)k : 0);
  for (k = 1; k <= count; k++) {
    emlua_poll(L);
    if (map) {
      const uint8_t *n = take(in, 1);
      const uint8_t *key = (n == NULL) ? NULL : take(in, *n);
      if (key == NULL) return 0;
      lua_pushlstring(L, (const char *)key, *n);
      if (!emlua_take(L, in, depth + 1)) return 0;
      lua_rawset(L, -3);
    }
    else {
      if (!emlua_take(L, in, depth + 1)) return 0;
      lua_rawseti(L, -2, (lua_Integer)k);
    }
  }
  return 1;
}

int emlua_take (lua_State *L, struct emlua_in *in, int depth) {
  const uint8_t *p = take(in, 1);
  if (p == NULL) return 0;
  switch (*p) {
    case NIL: lua_pushnil(L); return 1;
    case NO: case YES: lua_pushboolean(L, *p == YES); return 1;
    case INTEGER: {
      uint64_t n = 0;
      int i;
      if ((p = take(in, 8)) == NULL) return 0;
      for (i = 0; i < 8; i++) n |= (uint64_t)p[i] << (8 * i);
      lua_pushinteger(L, (lua_Integer)n);
      return 1;
    }
    case STRING: {
      size_t len;
      if (!take_count(in, &len)) return 0;
      p = take(in, len);
      lua_pushlstring(L, (const char *)p, len);
      return 1;
    }
    case ARRAY: return take_table(L, in, depth, 0);
    case MAP: return take_table(L, in, depth, 1);
    default: return 0;
  }
}
