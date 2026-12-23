# Local patches to littlefs2 0.8.1

crates.io `littlefs2` 0.8.1 (SHA-256
`162d215700412b0173e3c8cfde130176fb799beccdd3d8db7cee57be3fb72ada`), copied unchanged except for
the changes below, all in `src/fs.rs`, and a note at the end of `README.md`. `Cargo.lock`,
`netlify.toml`, `.gitignore`, `.github` and `.cargo_vcs_info.json` were dropped. The embermesh
workspace, fw-nrf and fw-esp use it through `[patch.crates-io]`.

## 1. `Config::disk_version`

Upstream pins disk version 2.0 and refuses a volume of version 2.1, which Zephyr writes. `Config`
has a new field `disk_version` (default 2.0, as upstream) that is passed to littlefs.

## 2. `ReadDir` skips entries it cannot represent

**Why.** The names on a volume are untrusted: another firmware, or anyone with access to the flash,
can have written them. littlefs itself allows every byte in a name, and up to 255 of them. Upstream
turns the raw name into a `PathBuf` without a check and joins it to the path of the directory:

- a name that does not fit 255 bytes together with that path panics (253 to 255 bytes in `/x`);
- a name that is not ASCII breaks the safety condition of `PathBuf::from_buffer_unchecked` and
  reaches `str::from_utf8_unchecked`;
- a stored name of 256 bytes or more has no terminator, and `strlen` reads past the buffer;
- a name with a `/` gives a path outside the directory, which a caller may then remove;
- an entry that is neither a file nor a directory reaches the `unreachable!()` in `metadata`.

**Change.** The new function `is_listable` checks the raw entry, and `ReadDir::next` goes on to the
next one while it refuses. Every entry that upstream lists soundly is listed as before, `.` and `..`
included. `remove_dir_all` and `remove_dir_all_where` use `ReadDir`: a skipped entry stays, and
removing its directory then fails because it is not empty.

Tests: `em-app/src/storage/hostile_names.rs`. Not reported upstream yet.
