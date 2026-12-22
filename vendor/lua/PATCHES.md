# Lua 5.4.9, patched for untrusted apps

`src/` holds the core, the auxiliary library and the base, string, table, math, utf8 and coroutine
libraries of Lua 5.4.9, unchanged except for the lines marked `EmberMesh`. The io, os, debug and
package libraries, `linit.c`, `ldump.c`, `lundump.c` and the programs are left out. `doc/` holds the
licence text. The crate `em-lua` builds it, with `EMLUA` defined.

"Polls" below means `emlua_poll`: it reads the app's stop flag and, when it is set, leaves the
interpreter with a `longjmp` to `emlua_run`. That is no Lua error, and the state is never used again,
so a poll may stand anywhere, also in the middle of a collection. The rule for where one is needed:
every loop that can take longer than about one pass over the app's memory.

| File | Change |
| --- | --- |
| `luaconf.h` | includes `emlua_conf.h` at the end |
| `ldebug.c` | `luaG_traceexec` polls: before every instruction, since a count hook is always set |
| `ldo.c` | calls, C function calls and coroutine resumes also check the real C stack pointer, not only the count of C calls; C function calls and `__call` chains poll; a precompiled chunk is an error |
| `lstate.c` | "C stack overflow" under a soft limit, an error without a message handler under a hard one; the context is put in the state's extra space before anything else runs |
| `lfunc.c` | only userdata can be to-be-closed (the auxiliary library's buffers): no `__close` of a script |
| `lgc.c` | the collector polls: each step, each object marked, each ephemeron and weak table, each object swept; a large step size cannot overflow in 32 bits (not reported upstream) |
| `ltable.c` | putting entries into a resized table polls; objects are hashed by their distance from the table, and C functions and light userdata by their distance from a function of the program, so the order of `pairs` tells nothing of where the block or the program lies |
| `lvm.c` | `__index` and `__newindex` chains poll, and so does the comparison of strings after each embedded zero |
| `llex.c` | each token polls |
| `lcode.c` | the last pass over a function's code polls |
| `lparser.c` | each pending goto polls, when a label solves it and when a block ends; looking a name up in the functions around it checks the C stack |
| `lapi.c` | no `lua_dump`; the argument of `collectgarbage("step")` cannot overflow in 32 bits (not reported upstream) |
| `lobject.c` | the exponent of a hexadecimal number cannot overflow an `int` (found by the fuzzer; not reported upstream) |
| `lstrlib.c` | `match`, its repetitions, bracket classes and `%b`, `lmemfind`, `string.rep`, `string.format`, the pack formats and the `%1` of a replacement poll; `match` checks the C stack; `%p` shows no address; no `string.dump`; a position past the end and the length of a packed string are compared before they are cast to `size_t` (in 32 bits, `("abc"):byte(1 << 32)` read before the string; not reported upstream) |
| `ltablib.c` | insert, remove, move, concat, unpack and sort poll; sort checks the C stack |
| `lutf8lib.c` | `len`, `offset` and `char` poll |
| `lbaselib.c` | `print` and `warn` poll; no `load`, `loadfile`, `dofile`; `setmetatable` refuses a metatable with `__gc` |
| `lmathlib.c` | `min` and `max` poll; the random seed (which `math.randomseed` returns) comes from the host, not from the clock and an address |
| `lauxlib.c` | `luaL_tolstring` shows no address: an object's place in the app's block, or "builtin"; the search for a function's name polls; a string buffer that gets no memory collects garbage and tries again; no file functions, no `malloc` allocator, no `luaL_newstate` |

`em-lua/csrc/emlua_conf.h` replaces what Lua takes from a hosted C library: numbers to text and back
(Rust, `em-lua/src/num.rs`), `ctype.h`, the locale, seeds, output, and the error jumps.
`em-lua/csrc/setjmp.S` is the setjmp and longjmp for the ESP32-S3; it says why the toolchain's do not
work there.

## Taking a newer Lua

1. Put the new sources in, without the files left out above, and apply every change in the table; no
   file may differ from upstream in a line that is not marked `EmberMesh`. Update `../VENDOR.md`.
2. Look at every loop and every recursion that is new or changed: a loop that a script can make longer
   than about one pass over its memory needs a poll, and a function that calls itself needs
   `emlua_stack_low`.
3. Look at every cast of a `lua_Integer` or `lua_Unsigned` to `size_t`, `int` or `l_mem` that is new
   or changed: the check must come before the cast, which cuts the number on a 32-bit chip.
4. Run the tests of `em-lua` in 64 and in 32 bits, above all `tests/hostile.rs` and `tests/stack.rs`,
   and compare the stack figures that the latter prints with the limits the firmware sets.
5. Run the fuzzer (`em-lua/fuzz/run.sh`) in both modes and both widths, half an hour each at least.
