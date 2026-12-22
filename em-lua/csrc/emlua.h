/*
** The thin C layer between Rust and Lua.
**
** Lua raises errors with longjmp, which must never cross a Rust frame. So Rust never calls a Lua
** API function: it calls `emlua_run`, which returns when the app has ended. The functions Rust
** provides return a status, and the C code turns it into a Lua error.
**
** Included by every Lua source file (through emlua_conf.h).
*/
#ifndef emlua_h
#define emlua_h

#include <stddef.h>
#include <stdint.h>

struct lua_State;

/* --- error jumps (setjmp.S on the chip) --------------------------------------------------- */

#if defined(__XTENSA__)
typedef int32_t emlua_jmp_buf[17];
extern int emlua_setjmp (emlua_jmp_buf b) __attribute__((returns_twice));
extern void emlua_longjmp (emlua_jmp_buf b, int v) __attribute__((noreturn));
#else	/* a host build */
#include <setjmp.h>
#define emlua_jmp_buf	jmp_buf
#define emlua_setjmp	setjmp
#define emlua_longjmp	longjmp
#endif

/* --- the context of one state -------------------------------------------------------------- */

/* Same layout as `Ctx` in src/ffi.rs. */
struct emlua_ctx {
  const int32_t *stop;	/* nonzero: the app must end; set by another thread, atomically */
  char *soft;		/* C stack: below this a "C stack overflow" error ... */
  char *hard;		/* ... and below this one without a message handler */
  void *rt;		/* Rust's part */
  void *abort;		/* the emlua_jmp_buf of emlua_run, while it runs */
  int32_t why;		/* what emlua_run returns after an abort */
  uint32_t fuel;	/* thousands of VM instructions left, if metered */
  int32_t metered;
};

/* The context is the allocator's `ud` and lies in the extra space in front of every lua_State. */
#define emlua_ctx_of(L)	(*(struct emlua_ctx **)lua_getextraspace(L))

/* --- stopping ------------------------------------------------------------------------------- */

/* What `emlua_run` returns. */
#define EMLUA_FINISHED	0
#define EMLUA_STOPPED	1
#define EMLUA_NOMEM	2
#define EMLUA_ERROR	3	/* the text went to emlua_rt_error */
#define EMLUA_DAMAGED	4	/* the allocator found its block damaged */
#define EMLUA_PANIC	5	/* an error outside every protected call */

/*
** Leaves the state for good: jumps straight out to `emlua_run`, past every protected call,
** message handler, coroutine and to-be-closed variable. It is no Lua error, so nothing in Lua can
** see or catch it. The state is not consistent afterwards and must never be used again.
*/
extern void emlua_abort (struct emlua_ctx *ctx, int why) __attribute__((noreturn));

#define emlua_stopping(c)	__builtin_expect(__atomic_load_n((c)->stop, __ATOMIC_RELAXED) != 0, 0)
/* For every loop a script can make long. Allowed anywhere, also in the middle of a collection. */
#define emlua_poll(L)  \
	{ if (emlua_stopping(emlua_ctx_of(L))) emlua_abort(emlua_ctx_of(L), EMLUA_STOPPED); }
/* The same about once in 256 bytes, for loops over text with a cheap body. (Steps of two bytes
** see it as well: bit 0 is left out.) */
#define emlua_poll_at(L,p)	{ if (((uintptr_t)(p) & 0xfe) == 0) emlua_poll(L); }

/* --- the C stack ------------------------------------------------------------------------------ */

static inline char *emlua_sp (void) {
#if defined(__XTENSA__)
  char *sp;
  __asm__ volatile ("mov %0, a1" : "=r" (sp));
  return sp;
#else
  return (char *)__builtin_frame_address(0);
#endif
}
#define emlua_stack_low(L)	__builtin_expect(emlua_sp() < emlua_ctx_of(L)->soft, 0)
#define emlua_stack_out(L)	__builtin_expect(emlua_sp() < emlua_ctx_of(L)->hard, 0)

/* --- C, called from Rust -------------------------------------------------------------------- */

/* Runs an app in a new state until it ends. */
extern int emlua_run (struct emlua_ctx *ctx);

/* What an app finds in `API`: raised by one with every new function or permission. */
#define EMLUA_API	1

/* --- C, called from Lua ---------------------------------------------------------------------- */

/* The conversions Lua uses: d i u o x X c s p e E f F g G a A. */
extern int emlua_snprintf (char *buf, size_t size, const char *fmt, ...);

extern const void *emlua_memchr (const void *s, int c, size_t n);
extern const char *emlua_strpbrk (const char *s, const char *accept);
extern double emlua_frexp (double x, int *e);

extern unsigned emlua_seed (struct lua_State *L);
extern void emlua_write (struct lua_State *L, const char *s, size_t len);
/* What a script sees of an address: a number that names the object within the app's block, or NULL
** for anything outside it. */
extern const void *emlua_pointer (struct lua_State *L, const void *p);

struct emlua_next;
/* Sets up the modules that reach the firmware (api.c), and `API`. */
extern void emlua_open_api (struct lua_State *L);
/* For EMLUA_NEXT_UI, _NEWS and _ANSWER: pushes the handler, or something that is no function when
** there is none, and then its arguments. How many of those. */
extern int emlua_push_handler (struct lua_State *L, int kind, const struct emlua_next *n);
/* The page and the dialog are gone. */
extern void emlua_forget_page (struct lua_State *L);

/* --- Rust, called from C (src/ffi.rs; none of these can raise or unwind) --------------------- */

extern double emlua_strtod (const char *s, char **end);
/* `spec` is one conversion without its '%', length modifiers taken out: "+08.3f". */
extern int emlua_fmt_int (char *buf, size_t size, const char *spec, size_t speclen, int64_t v);
extern int emlua_fmt_num (char *buf, size_t size, const char *spec, size_t speclen, double v);
extern int emlua_fmt_str (char *buf, size_t size, const char *spec, size_t speclen,
                          const char *s, size_t len);

/* Lua's allocator; `*damaged` is set when the block is no longer what the allocator wrote. */
extern void *emlua_rt_alloc (void *rt, void *ptr, size_t nsize, int32_t *damaged);
extern uint32_t emlua_rt_seed (void *rt);
/* Bytes from the start of the app's heap to `p`, or 0 when it is not in there. */
extern uint32_t emlua_rt_offset (const void *rt, const void *p);
/* Logs the start of the text; the bytes taken, at least 1. */
extern size_t emlua_rt_log (void *rt, const char *s, size_t len);
/* The text the app ended with. */
extern void emlua_rt_error (void *rt, const char *s, size_t len);
/* The source of `file` ("util.lua"): 1, or 0 when the app has none. */
extern int emlua_rt_source (const void *rt, const char *file, size_t len,
                            const char **text, size_t *textlen);

/* The id the next timer gets, or 0 when all are in use. */
extern uint32_t emlua_rt_timer_next (const void *rt);
/* Starts it. */
extern uint32_t emlua_rt_timer_start (void *rt, uint64_t ms, int repeat);
/* 1: it was there. */
extern int emlua_rt_timer_cancel (void *rt, uint32_t id);
extern uint64_t emlua_rt_now (const void *rt);
/* Whether the app has an input handler. */
extern void emlua_rt_listen (void *rt, int on);

/* What the app does next. */
#define EMLUA_NEXT_END		0	/* nothing is left that could call it */
#define EMLUA_NEXT_STOP		1
#define EMLUA_NEXT_TIMER	2	/* a = id, b = 1: it does not fire again */
#define EMLUA_NEXT_KEY		3	/* a = byte */
#define EMLUA_NEXT_BALL		4	/* a, b = steps */
#define EMLUA_NEXT_CLICK	5
#define EMLUA_NEXT_TOUCH	6	/* a, b = place, c = 0 down, 1 move, 2 up */
#define EMLUA_NEXT_UI		7	/* a = item, b = row or button, or 0 */
#define EMLUA_NEXT_NEWS		8
#define EMLUA_NEXT_ANSWER	9	/* a = 0 sent, 1 failed, 2 cancelled, 3 no answer in time */
struct emlua_next { int32_t a, b, c; };
extern int emlua_rt_next (void *rt, struct emlua_next *n);
/* Now code of the app runs: main, or a handler. */
extern void emlua_rt_callback (void *rt);

/* Drawing: 0 or more, or one of these. Coordinates are clipped. */
#define EMLUA_GFX_NONE		(-1)	/* the session has no picture */
#define EMLUA_GFX_SHORT		(-2)	/* the data is shorter than w * h pixels */
#define EMLUA_GFX_DENIED	(-3)	/* the app has no `fullscreen` permission */
#define EMLUA_GFX_SCREEN	(-4)	/* the screen did not take the picture */
#define EMLUA_GFX_STOPPED	(-5)
extern int emlua_rt_gfx_rect (void *rt, int x, int y, int w, int h, int color);
/* `key` < 0: no transparent colour. */
extern int emlua_rt_gfx_blit (void *rt, int x, int y, int w, int h,
                              const char *px, size_t len, int key);
extern int emlua_rt_gfx_text (void *rt, int x, int y, const char *s, size_t len, int color);
/* Sends the changed regions (or everything) and returns, when nobody reads the picture any more,
** the number of pixels sent. */
extern int emlua_rt_gfx_present (void *rt, int full);

/* Asking the firmware. The caller writes the request into the mailbox, hands it over with
** `emlua_rt_call` and reads the reply there afterwards. In between, and after EMLUA_CALL_STOPPED,
** the mailbox is not the app's. */
#define EMLUA_REQUEST_MAX	8192	/* host.rs has the same numbers */
#define EMLUA_REPLY_MAX		16448
/* Where the two are: 1, or 0 when the session has no mailbox. */
extern int emlua_rt_mailbox (const void *rt, uint8_t **request, const uint8_t **reply);
#define EMLUA_CALL_STOPPED	(-1)
/* Returns, when it is answered, the status (0: it worked) and the reply's length, or
** EMLUA_CALL_STOPPED. */
extern int emlua_rt_call (void *rt, uint16_t op, size_t len, size_t *replylen);

/* The number for the next page or dialog, 1 to 255. */
extern int emlua_rt_ui_next (void *rt);
/* The firmware shows the page, or the dialog, with this number. */
extern void emlua_rt_ui_shown (void *rt, int number, int dialog);
/* Whether the app wants to hear of new messages. */
extern void emlua_rt_news (void *rt, int on);
/* The user is being asked to send a message: there will be an EMLUA_NEXT_ANSWER. */
extern void emlua_rt_asking (void *rt);

#endif
