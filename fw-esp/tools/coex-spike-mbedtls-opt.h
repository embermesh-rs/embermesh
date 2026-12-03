/* coex-spike: force-included into every C file of the from-source MbedTLS build (--tls-min).
 * MbedTLS's CMake build is MinSizeRel, so GCC compiles it at -Os, and the cmake crate drops any
 * -O flag passed in CFLAGS. GCC at -Os keeps the small constant-time and bignum helpers out of
 * line: the likely reason the ECDHE/ECDSA handshake is slower than with the prebuilt library
 * (Espressif clang; the MbedTLS options of the two are the same for the bignum and ECP code). The
 * pragma switches the MbedTLS sources to the level in COEX_MBEDTLS_OPT. Other C code (littlefs)
 * sees the same CFLAGS but has no MBEDTLS_USER_CONFIG_FILE, so it is left alone. */
#if defined(MBEDTLS_USER_CONFIG_FILE) && defined(COEX_MBEDTLS_OPT)
/* `#pragma GCC optimize` does not expand macros: build the pragma text with _Pragma. */
#define COEX_MBEDTLS_PRAGMA(x) _Pragma(#x)
#define COEX_MBEDTLS_OPTIMIZE(level) COEX_MBEDTLS_PRAGMA(GCC optimize(#level))
#define COEX_MBEDTLS_OPTIMIZE_X(level) COEX_MBEDTLS_OPTIMIZE(level)
COEX_MBEDTLS_OPTIMIZE_X(COEX_MBEDTLS_OPT)
#endif
