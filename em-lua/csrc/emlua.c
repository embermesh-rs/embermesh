/*
** The C side of an app: starts a state with the allowed libraries, runs the app's main chunk and
** then its input and timer handlers, one at a time, until it ends. See emlua.h.
*/
#include <stdarg.h>
#include <string.h>

#include "lua.h"
#include "lauxlib.h"
#include "lualib.h"

/* VM instructions in one unit of fuel. */
#define FUEL_UNIT	1000
/* Source text the parser gets at once; the stop flag is read in between. */
#define CHUNK		1024
/* The longest module name, with ".lua" and the end mark. */
#define NAME_MAX_LEN	64

/* --- ending an app ------------------------------------------------------------------------------ */

void emlua_abort (struct emlua_ctx *ctx, int why) {
  ctx->why = why;
  emlua_longjmp(*(emlua_jmp_buf *)ctx->abort, 1);
}

/* The stop flag is read before every instruction (luaG_traceexec), which this hook being set
** switches on. The hook itself only counts fuel. */
static void count (lua_State *L, lua_Debug *ar) {
  struct emlua_ctx *ctx = emlua_ctx_of(L);
  (void)ar;
  if (ctx->metered) {
    if (ctx->fuel == 0) emlua_abort(ctx, EMLUA_STOPPED);
    ctx->fuel--;
  }
}

static int at_panic (lua_State *L) {
  emlua_abort(emlua_ctx_of(L), EMLUA_PANIC);
}

/* --- small parts -------------------------------------------------------------------------------- */

static void *rt_of (lua_State *L) { return emlua_ctx_of(L)->rt; }

unsigned emlua_seed (lua_State *L) { return emlua_rt_seed(rt_of(L)); }

void emlua_write (lua_State *L, const char *s, size_t len) {
  while (len > 0) {
    size_t n;
    emlua_poll(L);
    n = emlua_rt_log(rt_of(L), s, len);
    s += n;
    len -= n;
  }
  emlua_poll(L);
}

const void *emlua_pointer (lua_State *L, const void *p) {
  return (const void *)(uintptr_t)emlua_rt_offset(rt_of(L), p);
}

#if defined(EMLUA_MALLOC)

/* For the fuzzer only: each allocation by itself, so that AddressSanitizer sees an access past its
** end, which inside one block would hit another object unnoticed. A list keeps them, because a
** state is given up and not closed. */
struct chunk { struct chunk *next, **at; size_t size; };
static __thread struct chunk *chunks;
static __thread size_t taken;
#define TAKEN_MAX	((size_t)256 * 1024)

static void put (struct chunk *c) {
  c->next = chunks;
  c->at = &chunks;
  if (chunks != NULL) chunks->at = &c->next;
  chunks = c;
  taken += c->size;
}

static void take (struct chunk *c) {
  *c->at = c->next;
  if (c->next != NULL) c->next->at = c->at;
  taken -= c->size;
}

static void free_all (void) {
  while (chunks != NULL) {
    struct chunk *c = chunks;
    take(c);
    free(c);
  }
}

static void *alloc (void *ud, void *ptr, size_t osize, size_t nsize) {
  struct chunk *old = (ptr == NULL) ? NULL : (struct chunk *)ptr - 1;
  struct chunk *c = NULL;
  size_t osz = (old == NULL) ? 0 : old->size;
  (void)ud; (void)osize;
  if (nsize != 0) {
    if (nsize > TAKEN_MAX || taken - osz + nsize > TAKEN_MAX) return NULL;
    c = (struct chunk *)malloc(sizeof(struct chunk) + nsize);
    if (c == NULL) return NULL;
    c->size = nsize;
    if (old != NULL) memcpy(c + 1, ptr, (osz < nsize) ? osz : nsize);
    put(c);
  }
  if (old != NULL) { take(old); free(old); }
  return (c == NULL) ? NULL : c + 1;
}

#else

#define free_all()	((void)0)

static void *alloc (void *ud, void *ptr, size_t osize, size_t nsize) {
  struct emlua_ctx *ctx = (struct emlua_ctx *)ud;
  int32_t damaged = 0;
  void *p = emlua_rt_alloc(ctx->rt, ptr, nsize, &damaged);
  (void)osize;
  if (__builtin_expect(damaged, 0)) emlua_abort(ctx, EMLUA_DAMAGED);
  return p;
}

#endif

/* --- printf ----------------------------------------------------------------------------------- */

int emlua_snprintf (char *buf, size_t size, const char *fmt, ...) {
  va_list ap;
  size_t n = 0;  /* characters written */
  va_start(ap, fmt);
  while (*fmt != '\0' && n + 1 < size) {
    char spec[16];
    size_t sl = 0;
    int longs = 0;
    char c;
    if (*fmt != '%') { buf[n++] = *fmt++; continue; }
    fmt++;
    if (*fmt == '%') { buf[n++] = *fmt++; continue; }
    for (;;) {  /* flags, width and precision, without the length modifiers */
      c = *fmt++;
      if (c == 'l') { longs++; continue; }
      if (c == '\0') goto done;
      if (sl < sizeof(spec)) spec[sl++] = c;
      if (c >= 'A' && c != 'l') break;  /* the conversion */
    }
    switch (c) {
      case 'd': case 'i': case 'c': {
        int64_t v = (longs >= 2) ? va_arg(ap, long long)
                  : (longs == 1) ? va_arg(ap, long) : va_arg(ap, int);
        n += emlua_fmt_int(buf + n, size - n, spec, sl, v);
        break;
      }
      case 'u': case 'o': case 'x': case 'X': {
        uint64_t v = (longs >= 2) ? va_arg(ap, unsigned long long)
                   : (longs == 1) ? va_arg(ap, unsigned long) : va_arg(ap, unsigned int);
        n += emlua_fmt_int(buf + n, size - n, spec, sl, (int64_t)v);
        break;
      }
      case 'p': {
        spec[sl - 1] = 'x';
        buf[n++] = '0';
        if (n + 1 < size) buf[n++] = 'x';
        n += emlua_fmt_int(buf + n, size - n, spec, sl,
                            (int64_t)(uintptr_t)va_arg(ap, void *));
        break;
      }
      case 's': {
        const char *s = va_arg(ap, const char *);
        n += emlua_fmt_str(buf + n, size - n, spec, sl, s, strlen(s));
        break;
      }
      default:
        n += emlua_fmt_num(buf + n, size - n, spec, sl, va_arg(ap, double));
        break;
    }
  }
 done:
  va_end(ap);
  buf[n] = '\0';
  return (int)n;
}

/* --- libc parts --------------------------------------------------------------------------------- */

const void *emlua_memchr (const void *s, int c, size_t n) {
  const unsigned char *p = (const unsigned char *)s;
  for (; n > 0; n--, p++)
    if (*p == (unsigned char)c) return p;
  return NULL;
}

/* A set of bytes, so that a long text costs the same whatever the length of `accept`. */
const char *emlua_strpbrk (const char *s, const char *accept) {
  uint32_t set[8] = {0};
  for (; *accept != '\0'; accept++)
    set[(unsigned char)*accept >> 5] |= (uint32_t)1 << (*accept & 31);
  for (; *s != '\0'; s++)
    if (set[(unsigned char)*s >> 5] >> (*s & 31) & 1) return s;
  return NULL;
}

double emlua_frexp (double x, int *e) {
  union { double d; uint64_t u; } v;
  int raw;
  v.d = x;
  raw = (int)(v.u >> 52) & 0x7ff;
  *e = 0;
  if (raw == 0x7ff || x == 0) return x;  /* inf, nan, zero */
  if (raw == 0) {  /* subnormal */
    v.d = x * 0x1p64;
    raw = ((int)(v.u >> 52) & 0x7ff) - 64;
  }
  *e = raw - 1022;
  v.u = (v.u & 0x800fffffffffffffULL) | 0x3fe0000000000000ULL;
  return v.d;
}

/* --- log and require ---------------------------------------------------------------------------- */

static int l_log (lua_State *L) {
  size_t len;
  const char *s;
  luaL_checkany(L, 1);
  s = luaL_tolstring(L, 1, &len);
  emlua_write(L, s, len);
  emlua_write(L, "\n", 1);
  return 0;
}

struct source { const char *text; size_t left; };

static const char *read_source (lua_State *L, void *ud, size_t *size) {
  struct source *src = (struct source *)ud;
  const char *part = src->text;
  emlua_poll(L);
  *size = (src->left < CHUNK) ? src->left : CHUNK;
  src->text += *size;
  src->left -= *size;
  return (*size == 0) ? NULL : part;
}

/* Pushes the chunk of `file`, which must be one of the app's sources, or raises an error. */
static int load_file (lua_State *L, const char *file) {
  struct source src;
  if (!emlua_rt_source(rt_of(L), file, strlen(file), &src.text, &src.left)) return 0;
  lua_pushfstring(L, "=%s", file);
  if (lua_load(L, read_source, &src, lua_tostring(L, -1), "t") != LUA_OK)
    lua_error(L);
  lua_remove(L, -2);  /* the chunk's name */
  return 1;
}

static const char loading = 0;  /* its address marks a module that is being loaded */

/* require(name): runs the app's source `name`.lua ('.' is '/') once and returns its value.
** Upvalue 1 is the table of loaded modules. */
static int l_require (lua_State *L) {
  size_t len, i;
  char file[NAME_MAX_LEN];
  const char *name = luaL_checklstring(L, 1, &len);
  lua_settop(L, 1);
  lua_pushvalue(L, 1);
  switch (lua_rawget(L, lua_upvalueindex(1))) {
    case LUA_TNIL: break;
    case LUA_TLIGHTUSERDATA:
      return luaL_error(L, "module '%s' requires itself", name);
    default: return 1;
  }
  lua_pop(L, 1);
  if (len + 5 > sizeof(file) || strlen(name) != len)
    return luaL_error(L, "module not found: bad name");
  for (i = 0; i < len; i++) file[i] = (name[i] == '.') ? '/' : name[i];
  memcpy(file + len, ".lua", 5);
  if (!load_file(L, file))
    return luaL_error(L, "module '%s' not found", name);
  lua_pushvalue(L, 1);
  lua_pushlightuserdata(L, (void *)&loading);
  lua_rawset(L, lua_upvalueindex(1));
  lua_pushvalue(L, 1);  /* the chunk's argument */
  if (lua_pcall(L, 1, 1, 0) != LUA_OK) {
    lua_pushvalue(L, 1);
    lua_pushnil(L);
    lua_rawset(L, lua_upvalueindex(1));  /* it may be tried again */
    return lua_error(L);
  }
  if (lua_isnil(L, -1)) {
    lua_pop(L, 1);
    lua_pushboolean(L, 1);
  }
  lua_pushvalue(L, 1);
  lua_pushvalue(L, -2);
  lua_rawset(L, lua_upvalueindex(1));
  return 1;
}

/* --- input and timers ----------------------------------------------------------------------------- */

/* Registry keys: the input handler, and the table of timer handlers by id. */
static const char input_key = 0;
static const char timers_key = 0;

static int input_on (lua_State *L) {
  int on = !lua_isnoneornil(L, 1);
  if (on) luaL_checktype(L, 1, LUA_TFUNCTION);
  lua_settop(L, 1);
  lua_rawsetp(L, LUA_REGISTRYINDEX, &input_key);
  emlua_rt_listen(rt_of(L), on);
  return 0;
}

static int start_timer (lua_State *L, int repeat) {
  lua_Integer ms = luaL_checkinteger(L, 1);
  uint32_t id;
  luaL_argcheck(L, ms >= repeat, 1, repeat ? "must be at least 1" : "must not be negative");
  luaL_checktype(L, 2, LUA_TFUNCTION);
  lua_settop(L, 2);
  lua_rawgetp(L, LUA_REGISTRYINDEX, &timers_key);
  id = emlua_rt_timer_next(rt_of(L));
  if (id == 0) return luaL_error(L, "too many timers");
  lua_insert(L, 2);
  lua_rawseti(L, 2, (lua_Integer)id);  /* may run out of memory, so before the timer starts */
  emlua_rt_timer_start(rt_of(L), (uint64_t)ms, repeat);
  lua_pushinteger(L, (lua_Integer)id);
  return 1;
}

static int timer_after (lua_State *L) { return start_timer(L, 0); }
static int timer_every (lua_State *L) { return start_timer(L, 1); }

static int timer_cancel (lua_State *L) {
  lua_Integer id = luaL_checkinteger(L, 1);
  int was = id > 0 && id <= (lua_Integer)UINT32_MAX &&
            emlua_rt_timer_cancel(rt_of(L), (uint32_t)id);
  if (was) {
    lua_rawgetp(L, LUA_REGISTRYINDEX, &timers_key);
    lua_pushnil(L);
    lua_rawseti(L, -2, id);
  }
  lua_pushboolean(L, was);
  return 1;
}

static int timer_now (lua_State *L) {
  lua_pushinteger(L, (lua_Integer)emlua_rt_now(rt_of(L)));
  return 1;
}

/* --- drawing ---------------------------------------------------------------------------------------- */

static int drawn (lua_State *L, int status) {
  switch (status) {
    case EMLUA_GFX_SHORT: return luaL_error(L, "sprite data too short");
    case EMLUA_GFX_DENIED: return luaL_error(L, "the app has no 'fullscreen' permission");
    case EMLUA_GFX_NONE: return luaL_error(L, "there is no screen to draw on");
    case EMLUA_GFX_SCREEN: return luaL_error(L, "the screen did not take the picture");
    default: return 0;
  }
}

static int arg (lua_State *L, int i) {
  /* Out-of-range numbers are clipped by the drawing code, never wrapped onto the screen. That
  ** code adds without overflow, and a host can add the size of a text to one of these. */
  const int most = 1 << 30;
  lua_Integer v = luaL_checkinteger(L, i);
  return (v < -most) ? -most : (v > most) ? most : (int)v;
}

static int color (lua_State *L, int i) {
  return (int)(luaL_checkinteger(L, i) & 0xffff);
}

static int gfx_clear (lua_State *L) {
  return drawn(L, emlua_rt_gfx_rect(rt_of(L), 0, 0, 320, 240, color(L, 1)));
}

static int gfx_rect (lua_State *L) {
  return drawn(L, emlua_rt_gfx_rect(rt_of(L), arg(L, 1), arg(L, 2), arg(L, 3), arg(L, 4),
                                    color(L, 5)));
}

static int gfx_blit (lua_State *L) {
  size_t len;
  const char *px = luaL_checklstring(L, 5, &len);
  int key = lua_isnoneornil(L, 6) ? -1 : color(L, 6);
  return drawn(L, emlua_rt_gfx_blit(rt_of(L), arg(L, 1), arg(L, 2), arg(L, 3), arg(L, 4),
                                    px, len, key));
}

static int gfx_text (lua_State *L) {
  size_t len;
  const char *s = luaL_checklstring(L, 3, &len);
  return drawn(L, emlua_rt_gfx_text(rt_of(L), arg(L, 1), arg(L, 2), s, len, color(L, 4)));
}

static int gfx_present (lua_State *L) {
  int n = emlua_rt_gfx_present(rt_of(L), lua_toboolean(L, 1));
  if (n == EMLUA_GFX_STOPPED) emlua_abort(emlua_ctx_of(L), EMLUA_STOPPED);
  emlua_poll(L);
  if (n < 0) return drawn(L, n);
  emlua_forget_page(L);  /* the picture has the screen now */
  lua_pushinteger(L, n);
  return 1;
}

/* --- the state ---------------------------------------------------------------------------------------- */

static const luaL_Reg input_funcs[] = {
  {"on", input_on},
  {NULL, NULL}
};

static const luaL_Reg timer_funcs[] = {
  {"after", timer_after},
  {"every", timer_every},
  {"cancel", timer_cancel},
  {"now", timer_now},
  {NULL, NULL}
};

static const luaL_Reg gfx_funcs[] = {
  {"clear", gfx_clear},
  {"rect", gfx_rect},
  {"blit", gfx_blit},
  {"text", gfx_text},
  {"present", gfx_present},
  {NULL, NULL}
};

static int open_input (lua_State *L) { luaL_newlib(L, input_funcs); return 1; }
static int open_timer (lua_State *L) { luaL_newlib(L, timer_funcs); return 1; }
static int open_gfx (lua_State *L) { luaL_newlib(L, gfx_funcs); return 1; }

/* No io, os, debug or package: their sources are not in the build. */
static const luaL_Reg libs[] = {
  {LUA_GNAME, luaopen_base},
  {LUA_COLIBNAME, luaopen_coroutine},
  {LUA_TABLIBNAME, luaopen_table},
  {LUA_STRLIBNAME, luaopen_string},
  {LUA_MATHLIBNAME, luaopen_math},
  {LUA_UTF8LIBNAME, luaopen_utf8},
  {"input", open_input},
  {"timer", open_timer},
  {"gfx", open_gfx},
  {NULL, NULL}
};

static int set_up (lua_State *L) {
  const luaL_Reg *l;
  for (l = libs; l->func != NULL; l++) {
    luaL_requiref(L, l->name, l->func, 1);
    lua_pop(L, 1);
  }
  emlua_open_api(L);
  lua_register(L, "log", l_log);
  lua_newtable(L);
  lua_pushliteral(L, "main");
  lua_pushlightuserdata(L, (void *)&loading);
  lua_rawset(L, -3);
  lua_pushcclosure(L, l_require, 1);
  lua_setglobal(L, "require");
  lua_newtable(L);
  lua_rawsetp(L, LUA_REGISTRYINDEX, &timers_key);
  return 0;
}

static int run_main (lua_State *L) {
  emlua_poll(L);
  emlua_rt_callback(rt_of(L));
  if (!load_file(L, "main.lua")) return luaL_error(L, "no main.lua");
  lua_call(L, 0, 0);
  return 0;
}

struct call { int kind; struct emlua_next n; };

/* Calls the handler of an event or a timer. */
static int deliver (lua_State *L) {
  static const char *const phases[] = {"down", "move", "up"};
  const struct call *c = (const struct call *)lua_touserdata(L, 1);
  int nargs = 0;
  if (c->kind >= EMLUA_NEXT_UI) {
    nargs = emlua_push_handler(L, c->kind, &c->n);
    if (!lua_isfunction(L, -1 - nargs)) return 0;
    emlua_rt_callback(rt_of(L));
    lua_call(L, nargs, 0);
    return 0;
  }
  if (c->kind == EMLUA_NEXT_TIMER) {
    lua_rawgetp(L, LUA_REGISTRYINDEX, &timers_key);
    lua_rawgeti(L, -1, (lua_Integer)(uint32_t)c->n.a);
    if (c->n.b) {  /* it does not fire again */
      lua_pushnil(L);
      lua_rawseti(L, -3, (lua_Integer)(uint32_t)c->n.a);
    }
  }
  else
    lua_rawgetp(L, LUA_REGISTRYINDEX, &input_key);
  if (!lua_isfunction(L, -1)) {
    if (c->kind == EMLUA_NEXT_TIMER)  /* else it would come again and again */
      emlua_rt_timer_cancel(rt_of(L), (uint32_t)c->n.a);
    return 0;
  }
  switch (c->kind) {
    case EMLUA_NEXT_KEY: {
      char key = (char)c->n.a;
      lua_pushliteral(L, "key");
      lua_pushlstring(L, &key, 1);
      nargs = 2;
      break;
    }
    case EMLUA_NEXT_BALL:
      lua_pushliteral(L, "ball");
      lua_pushinteger(L, c->n.a);
      lua_pushinteger(L, c->n.b);
      nargs = 3;
      break;
    case EMLUA_NEXT_CLICK:
      lua_pushliteral(L, "click");
      nargs = 1;
      break;
    case EMLUA_NEXT_TOUCH:
      lua_pushliteral(L, "touch");
      lua_pushinteger(L, c->n.a);
      lua_pushinteger(L, c->n.b);
      lua_pushstring(L, phases[(c->n.c >= 0 && c->n.c <= 2) ? c->n.c : 2]);
      nargs = 4;
      break;
    default: break;
  }
  emlua_rt_callback(rt_of(L));
  lua_call(L, nargs, 0);
  return 0;
}

/* The app ended with an error: hands its text to Rust. Nothing in here can raise one. */
static int failed (lua_State *L, struct emlua_ctx *ctx, int status) {
  if (status == LUA_ERRMEM) return EMLUA_NOMEM;
  if (lua_type(L, -1) == LUA_TSTRING) {  /* a number would be converted, in new memory */
    size_t len;
    const char *msg = lua_tolstring(L, -1, &len);
    emlua_rt_error(ctx->rt, msg, len);
  }
  else {
    char buf[64];
    int n;
    if (lua_isinteger(L, -1))
      n = emlua_snprintf(buf, sizeof(buf), LUA_INTEGER_FMT, lua_tointeger(L, -1));
    else if (lua_type(L, -1) == LUA_TNUMBER)
      n = emlua_snprintf(buf, sizeof(buf), LUA_NUMBER_FMT, lua_tonumber(L, -1));
    else
      n = emlua_snprintf(buf, sizeof(buf), "error object is a %s value", luaL_typename(L, -1));
    emlua_rt_error(ctx->rt, buf, (size_t)n);
  }
  return EMLUA_ERROR;
}

static int __attribute__((noinline)) run (struct emlua_ctx *ctx) {
  int status;
  lua_State *L = lua_newstate(alloc, ctx);
  if (L == NULL) return EMLUA_NOMEM;
  lua_atpanic(L, at_panic);
  lua_pushcfunction(L, set_up);
  status = lua_pcall(L, 0, 0, 0);
  if (status != LUA_OK) return failed(L, ctx, status);
  lua_sethook(L, count, LUA_MASKCOUNT, FUEL_UNIT);  /* coroutines inherit it */
  lua_pushcfunction(L, run_main);
  status = lua_pcall(L, 0, 0, 0);
  while (status == LUA_OK) {
    struct call c;
    c.kind = emlua_rt_next(ctx->rt, &c.n);
    if (c.kind == EMLUA_NEXT_END) return EMLUA_FINISHED;
    if (c.kind == EMLUA_NEXT_STOP) return EMLUA_STOPPED;
    emlua_poll(L);
    lua_pushcfunction(L, deliver);
    lua_pushlightuserdata(L, &c);
    status = lua_pcall(L, 1, 0, 0);
  }
  return failed(L, ctx, status);
}

int emlua_run (struct emlua_ctx *ctx) {
  emlua_jmp_buf b;
  int how;
  ctx->abort = &b;
  /* No lua_close: the whole block is given back at once, and there are no finalizers. */
  if (emlua_setjmp(b) == 0)
    how = run(ctx);
  else
    how = ctx->why;
  free_all();
  return how;
}
