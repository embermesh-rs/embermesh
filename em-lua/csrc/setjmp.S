/*
 * setjmp and longjmp for the windowed Xtensa ABI, for Lua errors on the esp-hal runtime.
 *
 * The toolchain's newlib has both, but neither works here:
 *  - its setjmp flushes the register windows with `syscall`, which xtensa-lx-rt does not handle
 *    (it ends in the panicking exception handler);
 *  - its longjmp reads WINDOWBASE and writes WINDOWSTART from it with interrupts on. A thread
 *    switch between the two can bring the thread back in another window, and WINDOWSTART is then
 *    wrong (ESP-IDF replaces the ROM's longjmp for the same reason).
 *
 * Here both sections run with interrupts up to level 3 masked, the level the runtime spills its
 * own windows at. Buffer (17 words); C is the function that called setjmp, B is C's caller:
 *   0..3   C's a0-a3
 *   4..11  C's a4-a7 (and a8-a11), as far as its call8 or call12 needs them
 *   12..15 B's a0-a3
 *   16     the return address into C
 */
        .text
        .align  4
        .global emlua_setjmp
        .type   emlua_setjmp, @function
emlua_setjmp:
        entry   a1, 16
        rsil    a3, 3
        /* Touch every window but this one: the overflow handlers write the live ones out. */
        and     a12, a12, a12
        rotw    3
        and     a12, a12, a12
        rotw    3
        and     a12, a12, a12
        rotw    3
        and     a12, a12, a12
        rotw    3
        and     a12, a12, a12
        rotw    4
        wsr.ps  a3
        rsync
        addi    a4, a1, -16             /* C's a0-a3 */
        l32i    a5, a4, 0
        l32i    a6, a4, 4
        s32i    a5, a2, 0
        s32i    a6, a2, 4
        l32i    a5, a4, 8
        l32i    a6, a4, 12
        s32i    a5, a2, 8
        s32i    a6, a2, 12
        l32i    a4, a1, 0               /* B's a0-a3 */
        l32i    a7, a1, 4
        s32i    a4, a2, 48
        s32i    a7, a2, 52
        l32i    a5, a1, 8
        l32i    a6, a1, 12
        s32i    a5, a2, 56
        s32i    a6, a2, 60
        s32i    a0, a2, 64
        extui   a3, a0, 30, 2           /* the call that came here: call4, call8 or call12 */
        slli    a3, a3, 4
        sub     a4, a7, a3              /* C's a4.. lie at [B's sp - 16 * n, B's sp - 16) */
        addi    a7, a7, -16
        addi    a3, a2, 16
1:      bgeu    a4, a7, 2f
        l32i    a5, a4, 0
        l32i    a6, a4, 4
        s32i    a5, a3, 0
        s32i    a6, a3, 4
        addi    a4, a4, 8
        addi    a3, a3, 8
        j       1b
2:      movi    a2, 0
        retw
        .size   emlua_setjmp, . - emlua_setjmp

        .align  4
        .global emlua_longjmp
        .type   emlua_longjmp, @function
emlua_longjmp:
        entry   a1, 16
        rsil    a6, 3
        /* Only this window stays live: retw then loads C's from the stack. */
        rsr.windowbase a5
        movi    a4, 1
        ssl     a5
        sll     a4, a4
        wsr.windowstart a4
        rsync
        wsr.ps  a6
        rsync
        movi    a4, 0
        wsr.lcount a4                   /* no hardware loop carries over */
        l32i    a0, a2, 64
        addi    a4, a1, -16
        l32i    a5, a2, 0
        l32i    a6, a2, 4
        s32i    a5, a4, 0
        s32i    a6, a4, 4
        l32i    a5, a2, 8
        l32i    a6, a2, 12
        s32i    a5, a4, 8
        s32i    a6, a4, 12
        l32i    a4, a2, 4               /* C's sp */
        addi    a4, a4, -16
        l32i    a5, a2, 48
        l32i    a7, a2, 52              /* B's sp */
        s32i    a5, a4, 0
        s32i    a7, a4, 4
        l32i    a5, a2, 56
        l32i    a6, a2, 60
        s32i    a5, a4, 8
        s32i    a6, a4, 12
        extui   a5, a0, 30, 2
        slli    a5, a5, 4
        sub     a4, a7, a5
        addi    a7, a7, -16
        addi    a2, a2, 16
1:      bgeu    a4, a7, 2f
        l32i    a5, a2, 0
        l32i    a6, a2, 4
        s32i    a5, a4, 0
        s32i    a6, a4, 4
        addi    a4, a4, 8
        addi    a2, a2, 8
        j       1b
2:      mov     a2, a3
        movi    a4, 1
        moveqz  a2, a4, a3
        retw
        .size   emlua_longjmp, . - emlua_longjmp
