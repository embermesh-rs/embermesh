/*
** Local configuration of Lua, included at the end of luaconf.h when EMLUA is defined.
** It takes every hosted-libc call out of the Lua core: nothing here allocates, locks, uses the
** locale or touches newlib's _reent, so the app's thread can be deleted at any instruction.
**
** Macros with an `L` in their body are only used where the Lua source has one in scope.
*/
#ifndef emlua_conf_h
#define emlua_conf_h

#include <ctype.h>
#include <setjmp.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

#include "emlua.h"

/* Numbers to text and back: Rust, over core::fmt and core::str::parse. */
#undef l_sprintf
#define l_sprintf(s,sz,f,i)	emlua_snprintf(s,sz,f,i)
#undef lua_number2str
#define lua_number2str(s,sz,n)	emlua_snprintf((s),(sz),LUA_NUMBER_FMT,(double)(n))
#undef lua_str2number
#define lua_str2number(s,p)	((lua_Number)emlua_strtod((s),(p)))
#undef lua_strx2number		/* Lua brings its own */
#undef lua_number2strx		/* Lua brings its own */
#undef lua_pointer2str
#define lua_pointer2str(b,sz,p)	emlua_snprintf((b),(sz),"%p",(p))
#undef lua_getlocaledecpoint
#define lua_getlocaledecpoint()	('.')

/* The C locale only. */
#define strcoll	strcmp

/* Not in the ROM or in Rust's compiler-builtins, where the rest of the C library comes from. */
#include <math.h>
#undef memchr
#undef strpbrk
#define memchr(s,c,n)	((void *)emlua_memchr((s), (c), (n)))
#define strpbrk(s,a)	((char *)emlua_strpbrk((s), (a)))
#define frexp(x,e)	emlua_frexp((x), (e))
#define frexpf(x,e)	((float)emlua_frexp((x), (e)))

/* ctype.h goes through the locale table of _reent: plain ASCII instead. */
#undef isalpha
#undef isalnum
#undef iscntrl
#undef isdigit
#undef isgraph
#undef islower
#undef ispunct
#undef isspace
#undef isupper
#undef isxdigit
#undef tolower
#undef toupper
static inline int emlua_in (int c, int lo, int hi) { return c >= lo && c <= hi; }
#define isdigit(c)	emlua_in((c), '0', '9')
#define islower(c)	emlua_in((c), 'a', 'z')
#define isupper(c)	emlua_in((c), 'A', 'Z')
#define isalpha(c)	emlua_in((c) | 32, 'a', 'z')
#define isalnum(c)	(isalpha(c) || isdigit(c))
#define iscntrl(c)	(emlua_in((c), 0, 31) || (c) == 127)
#define isgraph(c)	emlua_in((c), 33, 126)
#define ispunct(c)	(isgraph(c) && !isalnum(c))
#define isspace(c)	((c) == ' ' || emlua_in((c), 9, 13))
#define isxdigit(c)	(isdigit(c) || emlua_in((c) | 32, 'a', 'f'))
static inline int emlua_tolower (int c) { return isupper(c) ? c + 32 : c; }
static inline int emlua_toupper (int c) { return islower(c) ? c - 32 : c; }
#define tolower(c)	emlua_tolower(c)
#define toupper(c)	emlua_toupper(c)

/* Seeds: from the host, handed over with the app. No clock and no addresses. */
#define luai_makeseed(L)	emlua_seed(L)
#define l_randomizePivot()	emlua_seed(L)

/* print, and nothing for warnings and panics. */
#define lua_writestring(s,l)	emlua_write(L, (s), (l))
#define lua_writeline()		emlua_write(L, "\n", 1)
#define lua_writestringerror(s,p)	((void)(p))

/* Errors: our setjmp and longjmp (see setjmp.S). The panic function never returns, so the abort
** behind it is not reached; the assertions of a debug build use the C library's own. */
#undef abort
#define abort()			__builtin_trap()
#define luai_jmpbuf		emlua_jmp_buf
#define LUAI_THROW(L,c)		emlua_longjmp((c)->b, 1)
#define LUAI_TRY(L,c,a)		if (emlua_setjmp((c)->b) == 0) { a }

/* Smaller buffers on the C stack (default: 512 bytes). */
#undef LUAL_BUFFERSIZE
#define LUAL_BUFFERSIZE		256

#endif
