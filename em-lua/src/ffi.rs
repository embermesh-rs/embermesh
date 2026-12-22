//! The boundary to C (`csrc/emlua.h`), and all `unsafe` of the crate.
//!
//! Lua raises errors with `longjmp`. No Rust frame is ever jumped over: C calls back into Rust
//! only through the `emlua_*` functions below, which return a status and call nothing in C, and
//! Rust calls C only in [`run`], which returns after every kind of end (the jumps stay between the
//! C frames above it).

use core::ffi::{CStr, c_char, c_int, c_void};
use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::slice;

use crate::heap::{CELL, Cells, Damaged};
use crate::host::{Event, REPLY_MAX, REQUEST_MAX, Reply, Stopped};
use crate::rt::{GfxErr, Next, Rt, phase_code};
use crate::vm::{StackLimits, StopFlag};
use crate::{gfx, num};

// --- memory ---------------------------------------------------------------------------------------

/// The cells of an app's heap. C uses the same memory between the calls, through pointers made
/// from `base`, so there is no reference to it while the app runs.
#[derive(Debug)]
pub struct Block<'b> {
    base: NonNull<u64>,
    cells: usize,
    _owner: PhantomData<&'b mut [u64]>,
}

impl<'b> Block<'b> {
    pub fn new(cells: &'b mut [u64]) -> Self {
        Self {
            cells: cells.len(),
            base: NonNull::from(cells).cast(),
            _owner: PhantomData,
        }
    }

    /// The bytes from the block's start to `p`; `None` when it is outside.
    fn offset(&self, p: *const u8) -> Option<usize> {
        let at = (p as usize).checked_sub(self.base.as_ptr() as usize)?;
        (at < self.cells * CELL).then_some(at)
    }

    /// The address of cell `i`, which must be one of the block's.
    fn cell(&self, i: usize) -> Result<*mut u64, Damaged> {
        if i >= self.cells {
            return Err(Damaged);
        }
        // SAFETY: just checked: inside the slice the block was made from.
        Ok(unsafe { self.base.as_ptr().add(i) })
    }
}

impl Cells for Block<'_> {
    fn len(&self) -> usize {
        self.cells
    }

    fn get(&self, i: usize) -> Result<u64, Damaged> {
        let p = self.cell(i)?;
        // SAFETY: `cell` checked the index, in release builds too; the memory is borrowed for `'b`,
        // was initialised by its owner, and any bytes are a `u64`. C does not run meanwhile.
        Ok(unsafe { p.read() })
    }

    fn set(&mut self, i: usize, v: u64) -> Result<(), Damaged> {
        let p = self.cell(i)?;
        // SAFETY: as in `get`, and borrowed mutably.
        unsafe { p.write(v) };
        Ok(())
    }

    fn copy(&mut self, from: usize, to: usize, n: usize) -> Result<(), Damaged> {
        let end = from.max(to).checked_add(n).ok_or(Damaged)?;
        if end > self.cells || from.abs_diff(to) < n {
            return Err(Damaged);
        }
        // SAFETY: just checked: both ranges lie inside the block and do not overlap. Else as in
        // `set`.
        unsafe {
            let base = self.base.as_ptr();
            ptr::copy_nonoverlapping(base.add(from), base.add(to), n);
        }
        Ok(())
    }
}

/// The same memory as bytes.
pub fn bytes_mut(cells: &mut [u64]) -> &mut [u8] {
    let len = size_of_val(cells);
    // SAFETY: the same memory for the same borrow; bytes have no alignment, and any bytes are
    // valid as `u8` and as `u64`.
    unsafe { slice::from_raw_parts_mut(cells.as_mut_ptr().cast(), len) }
}

/// The memory an app draws into: [`gfx::BYTES`] bytes, RGB565 in the panel's byte order.
#[derive(Debug)]
pub struct Picture(NonNull<u8>);

// SAFETY: it is the only way to its memory while the app runs (see `new`), so it may move to the
// app's thread like a `&mut [u8]`.
unsafe impl Send for Picture {}

impl Picture {
    /// The picture at `ptr`.
    ///
    /// # Safety
    ///
    /// From here until [`App::run`](crate::vm::App::run) has returned, or its thread was deleted,
    /// `ptr` points to [`gfx::BYTES`] initialised bytes, and nobody else reads or writes them, with
    /// one exception: during [`Host::present`](crate::host::Host::present) others may read them.
    pub unsafe fn new(ptr: NonNull<u8>) -> Self {
        Self(ptr)
    }

    pub(crate) fn pixels(&self) -> &[u8] {
        // SAFETY: the promise made to `new`; the borrow of `self` keeps writers away.
        unsafe { slice::from_raw_parts(self.0.as_ptr(), gfx::BYTES) }
    }

    pub(crate) fn pixels_mut(&mut self) -> &mut [u8] {
        // SAFETY: the promise made to `new`; `self` is borrowed mutably, and `Host::present`, which
        // lets others read, borrows it meanwhile.
        unsafe { slice::from_raw_parts_mut(self.0.as_ptr(), gfx::BYTES) }
    }
}

/// Where the app and the firmware put the request and the reply of a [`Host::call`]: one piece of
/// memory, the request at its start and the reply after it.
///
/// It is an address, not a borrow: on the app's side there is never a reference to this memory, as
/// the firmware writes to it while the app waits. The C code reads and writes it before and after a
/// call.
///
/// [`Host::call`]: crate::host::Host::call
#[derive(Debug)]
pub struct Mailbox(NonNull<u8>);

// SAFETY: it only holds an address. Its memory is used in turns (see `new`), so it may move to the
// app's thread.
unsafe impl Send for Mailbox {}

impl Mailbox {
    /// The size of its memory, bytes.
    pub const BYTES: usize = REQUEST_MAX + REPLY_MAX;

    /// The mailbox at `ptr`.
    ///
    /// # Safety
    ///
    /// From here until [`App::run`](crate::vm::App::run) has returned, or its thread was deleted,
    /// `ptr` points to [`Mailbox::BYTES`] initialised bytes. Others use them only between the start
    /// of a [`Host::call`](crate::host::Host::call) and its answer, or its [`Stopped`], and keep no
    /// reference to them at any other time.
    ///
    /// [`Stopped`]: crate::host::Stopped
    pub unsafe fn new(ptr: NonNull<u8>) -> Self {
        Self(ptr)
    }

    /// The request, `len` bytes or [`REQUEST_MAX`] if that is less, and the room for the reply, for
    /// whoever answers a call.
    ///
    /// # Safety
    ///
    /// `ptr` is that of a mailbox whose memory exists for `'a`. A call is open, and for as long as
    /// the results are used it is not answered and nobody else uses the memory.
    pub unsafe fn sides<'a>(ptr: NonNull<u8>, len: usize) -> (&'a [u8], &'a mut [u8]) {
        // SAFETY: the caller's. The two parts lie in the memory's `BYTES` and do not overlap.
        unsafe {
            (
                slice::from_raw_parts(ptr.as_ptr(), len.min(REQUEST_MAX)),
                slice::from_raw_parts_mut(ptr.as_ptr().add(REQUEST_MAX), REPLY_MAX),
            )
        }
    }

    fn request(&self) -> *mut u8 {
        self.0.as_ptr()
    }

    fn reply(&self) -> *const u8 {
        // SAFETY: the promise made to `new`: inside its memory.
        unsafe { self.0.as_ptr().add(REQUEST_MAX) }
    }
}

/// For tests that never read or write it.
#[cfg(test)]
pub fn mailbox_without_memory() -> Mailbox {
    Mailbox(NonNull::dangling())
}

// --- calling C ------------------------------------------------------------------------------------

/// `struct emlua_ctx`.
#[repr(C)]
struct Ctx {
    stop: *const i32,
    soft: *mut c_char,
    hard: *mut c_char,
    rt: *mut c_void,
    abort: *mut c_void,
    why: i32,
    fuel: u32,
    metered: i32,
}

unsafe extern "C" {
    fn emlua_run(ctx: *mut Ctx) -> c_int;
}

/// How `emlua_run` returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Finished,
    Stopped,
    NoMemory,
    /// Its text is in `Rt::error`.
    Error,
    Damaged,
    Panic,
}

/// Runs the app to its end.
pub fn run(rt: &mut Rt<'_>, stack: StackLimits, stop: &StopFlag, fuel: Option<u32>) -> Outcome {
    let mut ctx = Ctx {
        stop: stop.as_ptr(),
        soft: ptr::without_provenance_mut(stack.soft),
        hard: ptr::without_provenance_mut(stack.hard),
        rt: ptr::from_mut(rt).cast(),
        abort: ptr::null_mut(),
        why: 0,
        fuel: fuel.unwrap_or(0),
        metered: fuel.is_some().into(),
    };
    // SAFETY: `ctx` and what it points to live until C returns, and C keeps none of it afterwards.
    // `rt` is not touched here meanwhile: only the callbacks below use it, one at a time, on this
    // thread. `stop` is an `AtomicI32`, which C reads atomically. The two stack limits are only
    // compared.
    match unsafe { emlua_run(&raw mut ctx) } {
        0 => Outcome::Finished,
        1 => Outcome::Stopped,
        2 => Outcome::NoMemory,
        3 => Outcome::Error,
        4 => Outcome::Damaged,
        _ => Outcome::Panic,
    }
}

// --- called from C --------------------------------------------------------------------------------

/// The app's side, for one call.
///
/// # Safety
///
/// `p` is `Ctx::rt` of a running [`run`], on its thread, and no other reference made by this
/// function is in use.
unsafe fn rt<'a>(p: *mut c_void) -> &'a mut Rt<'a> {
    // SAFETY: `run` made the pointer from a `&mut Rt` that it does not use while C runs. The
    // caller's promise makes this the only reference. The lifetime is cut to the call: no callback
    // stores a borrow in it.
    unsafe { &mut *p.cast::<Rt<'a>>() }
}

/// The bytes at `p`.
///
/// # Safety
///
/// `p` is null or points to `len` readable bytes that stay unchanged while the result is used.
unsafe fn bytes<'a>(p: *const u8, len: usize) -> &'a [u8] {
    if p.is_null() {
        &[]
    } else {
        // SAFETY: the caller's.
        unsafe { slice::from_raw_parts(p, len) }
    }
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_alloc(
    p: *mut c_void,
    old: *mut c_void,
    size: usize,
    damaged: *mut i32,
) -> *mut c_void {
    // SAFETY: C passes its context's `rt`; no callback calls C, so no other one is active.
    let heap = &mut unsafe { rt(p) }.heap;
    let new = alloc(heap, old.cast(), size);
    // An index the heap gives out is inside the block; `cell` checks it all the same.
    match new.and_then(|i| i.map(|i| heap.cells().cell(i)).transpose()) {
        Ok(new) => new.map_or(ptr::null_mut(), |c| c.cast()),
        Err(Damaged) => {
            // SAFETY: a local variable of the C caller.
            unsafe { *damaged = 1 };
            ptr::null_mut()
        }
    }
}

/// Lua's allocation function: the new payload cell, or `None` for "freed" and "does not fit".
fn alloc(
    heap: &mut crate::heap::Heap<Block<'_>>,
    old: *const u8,
    size: usize,
) -> Result<Option<usize>, Damaged> {
    if old.is_null() {
        return if size == 0 {
            Ok(None)
        } else {
            heap.alloc(size)
        };
    }
    let at = heap.cells().offset(old).ok_or(Damaged)?;
    if at % CELL != 0 {
        return Err(Damaged);
    }
    if size == 0 {
        heap.free(at / CELL).map(|()| None)
    } else {
        heap.realloc(at / CELL, size)
    }
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_seed(p: *mut c_void) -> u32 {
    // SAFETY: as in `emlua_rt_alloc`.
    unsafe { rt(p) }.seed()
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_offset(p: *mut c_void, of: *const c_void) -> u32 {
    // SAFETY: as in `emlua_rt_alloc`.
    let heap = &unsafe { rt(p) }.heap;
    // The first cell is a header, so no object has the offset 0. A block is far below 4 GiB.
    heap.cells().offset(of.cast()).unwrap_or(0) as u32
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_log(p: *mut c_void, s: *const u8, len: usize) -> usize {
    // SAFETY: `rt` as in `emlua_rt_alloc`; `s` is a string of `len` bytes, unchanged during the call.
    let (rt, s) = unsafe { (rt(p), bytes(s, len)) };
    rt.log(s)
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_error(p: *mut c_void, s: *const u8, len: usize) {
    // SAFETY: as in `emlua_rt_log`.
    let (rt, s) = unsafe { (rt(p), bytes(s, len)) };
    rt.fail(s);
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_source(
    p: *mut c_void,
    file: *const u8,
    len: usize,
    text: *mut *const u8,
    text_len: *mut usize,
) -> c_int {
    // SAFETY: as in `emlua_rt_log`.
    let (rt, file) = unsafe { (rt(p), bytes(file, len)) };
    let Some(found) = rt.sources.find(file) else {
        return 0;
    };
    // SAFETY: two variables of the C caller. The text lies in the block's tail, which nothing
    // writes to while the app runs.
    unsafe {
        *text = found.as_ptr();
        *text_len = found.len();
    }
    1
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_timer_next(p: *mut c_void) -> u32 {
    // SAFETY: as in `emlua_rt_alloc`.
    unsafe { rt(p) }.timers.next_id().unwrap_or(0)
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_callback(p: *mut c_void) {
    // SAFETY: as in `emlua_rt_alloc`.
    unsafe { rt(p) }.host.callback_start();
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_timer_start(p: *mut c_void, ms: u64, repeat: c_int) -> u32 {
    // SAFETY: as in `emlua_rt_alloc`.
    let rt = unsafe { rt(p) };
    let now = rt.host.now_ms();
    rt.timers.start(now, ms, repeat != 0).unwrap_or(0)
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_timer_cancel(p: *mut c_void, id: u32) -> c_int {
    // SAFETY: as in `emlua_rt_alloc`.
    unsafe { rt(p) }.timers.cancel(id).into()
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_now(p: *mut c_void) -> u64 {
    // SAFETY: as in `emlua_rt_alloc`.
    unsafe { rt(p) }.host.now_ms()
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_listen(p: *mut c_void, on: c_int) {
    // SAFETY: as in `emlua_rt_alloc`.
    unsafe { rt(p) }.listens = on != 0;
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_next(p: *mut c_void, out: *mut [i32; 3]) -> c_int {
    // SAFETY: as in `emlua_rt_alloc`.
    let (kind, args) = match unsafe { rt(p) }.next() {
        Next::End => (0, [0; 3]),
        Next::Stop | Next::Event(Event::Redraw) => (1, [0; 3]),
        // Ids are at most `i32::MAX`.
        Next::Timer { id, last } => (2, [id as i32, last.into(), 0]),
        Next::Event(Event::Key(k)) => (3, [k.into(), 0, 0]),
        Next::Event(Event::Ball { dx, dy }) => (4, [dx.into(), dy.into(), 0]),
        Next::Event(Event::Click) => (5, [0; 3]),
        Next::Event(Event::Touch { x, y, phase }) => (6, [x.into(), y.into(), phase_code(phase)]),
        Next::Event(Event::Ui { item, arg, .. }) => (7, [item.into(), arg.into(), 0]),
        Next::Event(Event::News) => (8, [0; 3]),
        Next::Event(Event::Answer { code }) => (9, [code.into(), 0, 0]),
    };
    // SAFETY: a `struct emlua_next` (three `int32_t`) of the C caller.
    unsafe { *out = args };
    kind
}

fn status<T>(r: Result<T, GfxErr>, ok: impl FnOnce(T) -> c_int) -> c_int {
    match r {
        Ok(v) => ok(v),
        Err(GfxErr::NoPicture) => -1,
        Err(GfxErr::TooShort) => -2,
        Err(GfxErr::Denied) => -3,
        Err(GfxErr::Screen) => -4,
        Err(GfxErr::Stopped) => -5,
    }
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_gfx_rect(
    p: *mut c_void,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    color: c_int,
) -> c_int {
    // SAFETY: as in `emlua_rt_alloc`.
    status(unsafe { rt(p) }.rect(x, y, w, h, color as u16), |()| 0)
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_gfx_blit(
    p: *mut c_void,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    px: *const u8,
    len: usize,
    key: c_int,
) -> c_int {
    // SAFETY: as in `emlua_rt_log`.
    let (rt, px) = unsafe { (rt(p), bytes(px, len)) };
    status(rt.blit(x, y, w, h, px, u16::try_from(key).ok()), |()| 0)
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_gfx_text(
    p: *mut c_void,
    x: c_int,
    y: c_int,
    s: *const u8,
    len: usize,
    color: c_int,
) -> c_int {
    // SAFETY: as in `emlua_rt_log`.
    let (rt, s) = unsafe { (rt(p), bytes(s, len)) };
    status(rt.text(x, y, s, color as u16), |()| 0)
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_gfx_present(p: *mut c_void, full: c_int) -> c_int {
    // SAFETY: as in `emlua_rt_alloc`.
    let sent = unsafe { rt(p) }.present(full != 0);
    status(sent, |n| c_int::try_from(n).unwrap_or(c_int::MAX))
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_mailbox(
    p: *mut c_void,
    request: *mut *mut u8,
    reply: *mut *const u8,
) -> c_int {
    // SAFETY: as in `emlua_rt_alloc`.
    let Some(mailbox) = &unsafe { rt(p) }.mailbox else {
        return 0;
    };
    // SAFETY: two variables of the C caller.
    unsafe {
        *request = mailbox.request();
        *reply = mailbox.reply();
    }
    1
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_call(p: *mut c_void, op: u16, len: usize, reply_len: *mut usize) -> c_int {
    // SAFETY: as in `emlua_rt_alloc`.
    match unsafe { rt(p) }.call(op, len) {
        Ok(Reply { status, len }) => {
            // SAFETY: a variable of the C caller.
            unsafe { *reply_len = len };
            status.into()
        }
        Err(Stopped) => -1,
    }
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_ui_next(p: *mut c_void) -> c_int {
    // SAFETY: as in `emlua_rt_alloc`.
    unsafe { rt(p) }.pages.next_number().into()
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_ui_shown(p: *mut c_void, number: c_int, dialog: c_int) {
    // SAFETY: as in `emlua_rt_alloc`.
    let rt = unsafe { rt(p) };
    // C hands back what `emlua_rt_ui_next` gave it; 0 would be "no page".
    rt.page_shown(u8::try_from(number).unwrap_or(0), dialog != 0);
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_news(p: *mut c_void, on: c_int) {
    // SAFETY: as in `emlua_rt_alloc`.
    unsafe { rt(p) }.news = on != 0;
}

#[unsafe(no_mangle)]
extern "C" fn emlua_rt_asking(p: *mut c_void) {
    // SAFETY: as in `emlua_rt_alloc`.
    unsafe { rt(p) }.asking = true;
}

#[unsafe(no_mangle)]
extern "C" fn emlua_strtod(s: *const c_char, end: *mut *const c_char) -> f64 {
    // SAFETY: Lua passes a string with its end marked by a zero.
    let text = unsafe { CStr::from_ptr(s) }.to_bytes();
    let (v, n) = num::read(text);
    if !end.is_null() {
        // SAFETY: `end` is the caller's variable; `n` is at most the string's length.
        unsafe { *end = s.add(n) };
    }
    v
}

/// The output buffer and the conversion of an `emlua_fmt_*` call.
///
/// # Safety
///
/// `buf` points to `size` writable bytes and `spec` to `spec_len` readable ones, apart, for as
/// long as the results are used.
unsafe fn format_args<'a>(
    buf: *mut u8,
    size: usize,
    spec: *const u8,
    spec_len: usize,
) -> (&'a mut [u8], &'a [u8]) {
    // One byte stays for C's end mark.
    let room = size.saturating_sub(1);
    // SAFETY: the caller's. The buffer is cleared before there is a reference to it: C may never
    // have written to it.
    unsafe {
        buf.write_bytes(0, room);
        (slice::from_raw_parts_mut(buf, room), bytes(spec, spec_len))
    }
}

#[unsafe(no_mangle)]
extern "C" fn emlua_fmt_int(b: *mut u8, n: usize, s: *const u8, sl: usize, v: i64) -> c_int {
    // SAFETY: `emlua_snprintf` passes the rest of its buffer and its own copy of the conversion.
    let (buf, spec) = unsafe { format_args(b, n, s, sl) };
    num::int(buf, spec, v) as c_int
}

#[unsafe(no_mangle)]
extern "C" fn emlua_fmt_num(b: *mut u8, n: usize, s: *const u8, sl: usize, v: f64) -> c_int {
    // SAFETY: as in `emlua_fmt_int`.
    let (buf, spec) = unsafe { format_args(b, n, s, sl) };
    num::num(buf, spec, v) as c_int
}

#[unsafe(no_mangle)]
extern "C" fn emlua_fmt_str(
    b: *mut u8,
    n: usize,
    s: *const u8,
    sl: usize,
    text: *const u8,
    len: usize,
) -> c_int {
    // SAFETY: as in `emlua_fmt_int`; `text` is a C string of `len` bytes, not in the buffer.
    let ((buf, spec), text) = unsafe { (format_args(b, n, s, sl), bytes(text, len)) };
    num::text(buf, spec, text) as c_int
}
