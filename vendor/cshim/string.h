/* Minimal freestanding <string.h> for compiling littlefs C for thumbv7em-none-eabihf
   (no libc on the machine). The functions are provided at link time by
   compiler-builtins (mem*), littlefs2's c-stubs (strcpy) and tinyrlibc (str*). */
#ifndef S4_SHIM_STRING_H
#define S4_SHIM_STRING_H
#include <stddef.h>
void *memcpy(void *dst, const void *src, size_t n);
void *memmove(void *dst, const void *src, size_t n);
void *memset(void *dst, int c, size_t n);
int memcmp(const void *a, const void *b, size_t n);
size_t strlen(const char *s);
char *strchr(const char *s, int c);
size_t strspn(const char *s, const char *accept);
size_t strcspn(const char *s, const char *reject);
char *strcpy(char *dst, const char *src);
#endif
