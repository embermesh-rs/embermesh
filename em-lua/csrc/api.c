/*
** The functions an app reaches the firmware with: `ui`, `store`, `assets`, `node`, `contacts`,
** `channels`, `messages`, `send`, `location` and `sound`. Each writes its arguments into the mailbox, asks the firmware
** and turns the reply into its results.
**
** Nothing here decides whether an app may do something: the firmware does, for every call. Nothing
** the app passes in is called or indexed before the call has ended, only read raw.
*/
#include <string.h>

#include "lua.h"
#include "lauxlib.h"

#include "value.h"

/* A function of an app. */
struct op {
  const char *name;	/* "module.function" */
  lua_CFunction f;	/* its first upvalue is this struct */
  uint16_t op;		/* em-appkit/src/call.rs has the same numbers */
  uint8_t args;		/* for `plain`: values in the request */
  uint8_t results;	/* 1: the reply; more: the reply is an array of so many */
};

static const struct op *op_of (lua_State *L) {
  return (const struct op *)lua_touserdata(L, lua_upvalueindex(1));
}

static void *rt_of (lua_State *L) { return emlua_ctx_of(L)->rt; }

/* --- a call --------------------------------------------------------------------------------------- */

#define STATUS_OK		0
#define STATUS_DENIED		1
#define STATUS_BAD_ARGUMENT	2
#define STATUS_TOO_BIG		4
#define STATUS_UNSUPPORTED	9

/* The results of a call that did not work: an error for what the app did wrong, else nil and why. */
static int refused (lua_State *L, int status) {
  static const char *const words[] = {  /* from 3 on */
    "not found", "too big", "full", "busy", "no card", "off", "unsupported", "failed", "text", "wait"
  };
  lua_settop(L, 0);  /* a failed encoder leaves values behind */
  if (status == STATUS_DENIED)
    return luaL_error(L, "the app has no permission for '%s'", op_of(L)->name);
  if (status == STATUS_BAD_ARGUMENT)
    return luaL_error(L, "bad argument to '%s'", op_of(L)->name);
  if (status < 3 || (size_t)status - 3 >= sizeof(words) / sizeof(words[0]))
    return luaL_error(L, "bad answer");
  lua_pushnil(L);
  lua_pushstring(L, words[status - 3]);
  return 2;
}

/* The request and the reply of a call. */
struct call { struct emlua_out out; struct emlua_in in; };

/* Whether there is a firmware to ask. */
static int begin (lua_State *L, struct call *c) {
  c->out.len = 0;
  c->in.left = 0;
  return emlua_rt_mailbox(rt_of(L), &c->out.at, &c->in.at);
}

/* Hands the request over and waits; the status. */
static int ask (lua_State *L, struct call *c) {
  int status = emlua_rt_call(rt_of(L), op_of(L)->op, c->out.len, &c->in.left);
  if (status == EMLUA_CALL_STOPPED) emlua_abort(emlua_ctx_of(L), EMLUA_STOPPED);
  emlua_poll(L);
  if (c->in.left > EMLUA_REPLY_MAX) c->in.left = EMLUA_REPLY_MAX;
  return status;
}

/* The results of a call that worked. */
static int results (lua_State *L, struct call *c) {
  int n = op_of(L)->results;
  int depth = (n > 1);
  int i;
  if (n > 1 && !emlua_take_array(&c->in, (size_t)n)) return luaL_error(L, "bad answer");
  for (i = 0; i < n; i++)
    if (!emlua_take(L, &c->in, depth)) return luaL_error(L, "bad answer");
  if (c->in.left != 0) return luaL_error(L, "bad answer");
  return n;
}

/* Most functions: the arguments go as they are, and the reply comes back. */
static int plain (lua_State *L) {
  const struct op *op = op_of(L);
  struct call c;
  int i, status;
  const char *e;
  lua_settop(L, op->args);  /* what is left out is nil */
  if (!begin(L, &c)) return refused(L, STATUS_UNSUPPORTED);
  e = emlua_put_array(&c.out, op->args);
  for (i = 1; e == NULL && i <= op->args; i++) {
    e = emlua_put(L, &c.out, i, 1);
    if (e != NULL && e != emlua_too_big) {
      lua_settop(L, op->args);
      return luaL_argerror(L, i, e);
    }
  }
  if (e != NULL) return refused(L, STATUS_TOO_BIG);
  status = ask(L, &c);
  return (status == STATUS_OK) ? results(L, &c) : refused(L, status);
}

/* --- handlers ------------------------------------------------------------------------------------- */

/* Registry keys: the page's handlers by item number, and those of the dialog, of new messages and of
** the answer to `send.ask`. The entries always exist (false for none), so that a handler can be
** kept without new memory, after the firmware has agreed. */
static const char keys[4] = {0};
#define PAGE		(&keys[0])
#define DIALOG		(&keys[1])
#define MESSAGES	(&keys[2])
#define ANSWER		(&keys[3])

/* Item numbers with a meaning of their own; the page's items are numbered from 1. */
#define ITEM_BACK	254
#define ITEM_DIALOG	255

/* Keeps the value at the top of the stack, and takes it off. */
static void keep (lua_State *L, const char *key) {
  if (lua_isnil(L, -1)) {
    lua_pop(L, 1);
    lua_pushboolean(L, 0);
  }
  lua_rawsetp(L, LUA_REGISTRYINDEX, key);
}

static void forget (lua_State *L, const char *key) {
  lua_pushboolean(L, 0);
  lua_rawsetp(L, LUA_REGISTRYINDEX, key);
}

void emlua_forget_page (lua_State *L) {
  forget(L, PAGE);
  forget(L, DIALOG);
}

int emlua_push_handler (lua_State *L, int kind, const struct emlua_next *n) {
  static const char *const answers[] = {"sent", "failed", "cancelled", "timeout"};
  switch (kind) {
    case EMLUA_NEXT_UI:
      if (n->a == ITEM_DIALOG) {
        lua_rawgetp(L, LUA_REGISTRYINDEX, DIALOG);
        forget(L, DIALOG);  /* it is gone from the screen */
      }
      else if (lua_rawgetp(L, LUA_REGISTRYINDEX, PAGE) == LUA_TTABLE)
        lua_rawgeti(L, -1, n->a);
      if (n->b == 0) return 0;
      lua_pushinteger(L, n->b);
      return 1;
    case EMLUA_NEXT_ANSWER:
      lua_rawgetp(L, LUA_REGISTRYINDEX, ANSWER);
      forget(L, ANSWER);
      lua_pushstring(L, answers[(n->a >= 0 && n->a <= 3) ? n->a : 1]);
      return 1;
    default:
      lua_rawgetp(L, LUA_REGISTRYINDEX, MESSAGES);
      return 0;
  }
}

/* --- functions that take a table or a handler ------------------------------------------------------- */

/* The only argument must be a table. */
static void check_table (lua_State *L) {
  luaL_checktype(L, 1, LUA_TTABLE);
  lua_settop(L, 1);
}

/* Pushes field `name` of the table at `i`, read raw; its type. */
static int field (lua_State *L, int i, const char *name) {
  lua_pushstring(L, name);
  return lua_rawget(L, i);
}

/* Pushes a field of the argument that is a function or nil; whether it is one. */
static int handler_field (lua_State *L, const char *name) {
  int type = field(L, 1, name);
  if (type != LUA_TFUNCTION && type != LUA_TNIL)
    luaL_error(L, "'%s' must be a function", name);
  return type == LUA_TFUNCTION;
}

/* Adds a field of the argument, behind which only a handler is on the stack, to the request: NULL, or
** `emlua_too_big`. */
static const char *put_field (lua_State *L, struct call *c, const char *name) {
  const char *e;
  field(L, 1, name);
  e = emlua_put(L, &c->out, lua_gettop(L), 1);
  lua_settop(L, 2);  /* the argument and its handler */
  if (e != NULL && e != emlua_too_big) luaL_error(L, "'%s': %s", name, e);
  return e;
}

/* ui.label(t) and so on: notes in the table what it is. */
static int ui_item (lua_State *L) {
  check_table(L);
  lua_pushliteral(L, "kind");
  lua_pushstring(L, op_of(L)->name + 3);  /* without "ui." */
  lua_rawset(L, 1);
  return 1;
}

/* Adds the item at index `it`, number `i`, to the request, and its handler to the table at
** `handlers`. What the texts and numbers may be is for the firmware to say. */
static const char *put_item (lua_State *L, struct emlua_out *o, int it, int handlers, int i) {
  static const struct { const char *name, *handler; } kinds[] = {
    {"label", NULL}, {"field", "on_enter"}, {"button", "on_click"}, {"list", "on_pick"}
  };
  static const char *const fields[] = {"id", "text", "style", "max", "items"};
  const char *e, *kind, *handler;
  size_t at, k, len, count = 1;
  if (!lua_istable(L, it) || field(L, it, "kind") != LUA_TSTRING)
    return "not made by a function of 'ui'";
  kind = lua_tolstring(L, -1, &len);
  /* With the length: the string may go on after a NUL. */
  for (k = 0; strlen(kinds[k].name) != len || memcmp(kinds[k].name, kind, len) != 0; )
    if (++k == sizeof(kinds) / sizeof(kinds[0])) return "not made by a function of 'ui'";
  handler = kinds[k].handler;
  if ((e = emlua_put_map(o, &at)) != NULL) return e;
  if ((e = emlua_put_key(o, "kind", 4)) != NULL) return e;
  if ((e = emlua_put(L, o, lua_gettop(L), 3)) != NULL) return e;
  lua_pop(L, 1);
  for (k = 0; k < sizeof(fields) / sizeof(fields[0]); k++) {
    if (field(L, it, fields[k]) != LUA_TNIL) {
      if ((e = emlua_put_key(o, fields[k], strlen(fields[k]))) != NULL) return e;
      /* Inside the arguments, the items and the item. */
      if ((e = emlua_put(L, o, lua_gettop(L), 3)) != NULL) return e;
      count++;
    }
    lua_pop(L, 1);
  }
  if (handler != NULL) {
    int type = field(L, it, handler);
    if (type == LUA_TFUNCTION) {
      lua_rawseti(L, handlers, i);
      if ((e = emlua_put_key(o, handler, strlen(handler))) != NULL) return e;
      if ((e = emlua_put_bool(o, 1)) != NULL) return e;
      count++;
    }
    else if (type != LUA_TNIL) return "its handler must be a function";
  }
  return emlua_end_map(o, at, count);
}

/* ui.page{items=, back=}. The request: the page's number, whether there is a `back`, the items. */
static int ui_page (lua_State *L) {
  struct call c;
  const char *e;
  lua_Unsigned n;
  int i, back, number, status;
  check_table(L);
  back = handler_field(L, "back");  /* index 2 */
  if (field(L, 1, "items") != LUA_TTABLE)  /* index 3 */
    return luaL_error(L, "'items' must be a table");
  if (!begin(L, &c)) return refused(L, STATUS_UNSUPPORTED);
  lua_newtable(L);  /* index 4: the handlers */
  if (back) {
    lua_pushvalue(L, 2);
    lua_rawseti(L, 4, ITEM_BACK);
  }
  n = lua_rawlen(L, 3);
  if (n >= ITEM_BACK) return refused(L, STATUS_TOO_BIG);
  number = emlua_rt_ui_next(rt_of(L));
  /* These always fit: they are the first. */
  emlua_put_array(&c.out, 3);
  emlua_put_integer(&c.out, number);
  emlua_put_bool(&c.out, back);
  emlua_put_array(&c.out, (size_t)n);
  for (i = 1; i <= (int)n; i++) {
    emlua_poll(L);
    lua_rawgeti(L, 3, i);
    e = put_item(L, &c.out, 5, 4, i);
    lua_settop(L, 4);
    if (e == emlua_too_big) return refused(L, STATUS_TOO_BIG);
    if (e != NULL) return luaL_error(L, "item %d: %s", i, e);
  }
  status = ask(L, &c);
  if (status != STATUS_OK) return refused(L, status);
  keep(L, PAGE);
  forget(L, DIALOG);
  emlua_rt_ui_shown(rt_of(L), number, 0);
  return results(L, &c);
}

/* ui.dialog{text=, buttons=, on_pick=}. The request: its number, the text, the buttons. */
static int ui_dialog (lua_State *L) {
  struct call c;
  int number, status;
  check_table(L);
  handler_field(L, "on_pick");  /* index 2 */
  if (!begin(L, &c)) return refused(L, STATUS_UNSUPPORTED);
  number = emlua_rt_ui_next(rt_of(L));
  emlua_put_array(&c.out, 3);
  emlua_put_integer(&c.out, number);
  if (put_field(L, &c, "text") != NULL || put_field(L, &c, "buttons") != NULL)
    return refused(L, STATUS_TOO_BIG);
  status = ask(L, &c);
  if (status != STATUS_OK) return refused(L, status);
  keep(L, DIALOG);
  emlua_rt_ui_shown(rt_of(L), number, 1);
  return results(L, &c);
}

/* ui.close(): the app ends, as if nothing were left that could call it. */
static int ui_close (lua_State *L) {
  emlua_abort(emlua_ctx_of(L), EMLUA_FINISHED);
}

/* messages.on(fn or nil). The request: whether there is a function. */
static int messages_on (lua_State *L) {
  struct call c;
  int status, on = !lua_isnoneornil(L, 1);
  if (on) luaL_checktype(L, 1, LUA_TFUNCTION);
  lua_settop(L, 1);
  if (!begin(L, &c)) return refused(L, STATUS_UNSUPPORTED);
  emlua_put_array(&c.out, 1);
  emlua_put_bool(&c.out, on);
  status = ask(L, &c);
  if (status != STATUS_OK) return refused(L, status);
  keep(L, MESSAGES);
  emlua_rt_news(rt_of(L), on);
  return results(L, &c);
}

/* send.ask{chat=, text=, done=}. The request: the chat, the text. */
static int send_ask (lua_State *L) {
  struct call c;
  int status;
  check_table(L);
  handler_field(L, "done");  /* index 2 */
  if (!begin(L, &c)) return refused(L, STATUS_UNSUPPORTED);
  emlua_put_array(&c.out, 2);
  if (put_field(L, &c, "chat") != NULL || put_field(L, &c, "text") != NULL)
    return refused(L, STATUS_TOO_BIG);
  status = ask(L, &c);
  if (status != STATUS_OK) return refused(L, status);
  keep(L, ANSWER);
  emlua_rt_asking(rt_of(L));
  return results(L, &c);
}

/* --- the modules ------------------------------------------------------------------------------------ */

static const struct op ops[] = {
  {"ui.label", ui_item, 0, 0, 0},
  {"ui.field", ui_item, 0, 0, 0},
  {"ui.button", ui_item, 0, 0, 0},
  {"ui.list", ui_item, 0, 0, 0},
  {"ui.page", ui_page, 0x0101, 0, 1},
  {"ui.dialog", ui_dialog, 0x0102, 0, 1},
  {"ui.value", plain, 0x0103, 1, 1},
  {"ui.close", ui_close, 0, 0, 0},
  {"store.get", plain, 0x0201, 1, 1},
  {"store.set", plain, 0x0202, 2, 1},
  {"store.keys", plain, 0x0203, 0, 1},
  {"store.saved", plain, 0x0204, 0, 1},
  {"assets.read", plain, 0x0301, 3, 1},
  {"node.info", plain, 0x0401, 0, 1},
  {"contacts.list", plain, 0x0501, 1, 2},
  {"channels.list", plain, 0x0601, 0, 1},
  {"messages.list", plain, 0x0701, 2, 1},
  {"messages.since", plain, 0x0702, 1, 3},
  {"messages.on", messages_on, 0x0703, 0, 1},
  {"send.ask", send_ask, 0x0801, 0, 1},
  {"location.get", plain, 0x0901, 0, 1},
  {"sound.play", plain, 0x0A01, 1, 1},
  {"sound.stop", plain, 0x0A02, 0, 1},
};

/* Opens the module whose name is the argument. */
static int open_module (lua_State *L) {
  size_t len, i;
  const char *name = luaL_checklstring(L, 1, &len);
  lua_newtable(L);
  for (i = 0; i < sizeof(ops) / sizeof(ops[0]); i++) {
    if (strncmp(ops[i].name, name, len) == 0 && ops[i].name[len] == '.') {
      lua_pushlightuserdata(L, (void *)&ops[i]);
      lua_pushcclosure(L, ops[i].f, 1);
      lua_setfield(L, -2, ops[i].name + len + 1);
    }
  }
  return 1;
}

void emlua_open_api (lua_State *L) {
  static const char *const modules[] = {
    "ui", "store", "assets", "node", "contacts", "channels", "messages", "send",
    "location", "sound"
  };
  size_t i;
  for (i = 0; i < sizeof(modules) / sizeof(modules[0]); i++) {
    luaL_requiref(L, modules[i], open_module, 1);
    lua_pop(L, 1);
  }
  lua_pushinteger(L, EMLUA_API);
  lua_setglobal(L, "API");
  for (i = 0; i < sizeof(keys); i++) forget(L, &keys[i]);
}
