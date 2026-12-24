# Local patches to embedded-sdmmc 0.10.0

crates.io `embedded-sdmmc` 0.10.0 (SHA-256 `3fc3ac32...ca30`), copied unchanged except for the
changes below (the `.cargo-ok` and `.cargo_vcs_info.json` registry markers were dropped). The
embermesh workspace (em-sdstore and its tests) and fw-esp (the T-Deck card store) use it through
`[patch.crates-io]`.

**Why.** The FAT on a microSD card is untrusted input: anyone can hand the T-Deck a card. Upstream
trusts the cluster numbers it reads from the FAT and from directory entries. A crafted card made
`next_cluster` panic (`cluster > u32::MAX / 4`), made `cluster_to_block` compute `(c - 2) *
blocks_per_cluster` with a wrapping (or, in a debug build, panicking) subtraction and
multiplication, so a cluster number like `0xFFFF_0000` from a directory entry with
`cluster_hi = 0xFFFF` read some unrelated block, and a FAT chain that loops back on itself made
every directory walk spin forever. em-sdstore also checks the geometry before it mounts
(`em-sdstore/src/fat.rs`, `read_geom`), but the library must not depend on that.

The files changed are `src/fat/volume.rs`, `src/fat/bpb.rs` and `src/volume_mgr.rs` (each change
is marked `EmberMesh patch` in the source; the three files were run through `rustfmt`, which
changed nothing else).

## 1. Cluster numbers are range-checked (`src/fat/volume.rs`, `src/volume_mgr.rs`)

- New `FatVolume::is_data_cluster`: `2 <= c < cluster_count + 2`.
- `next_cluster` returns `Error::BadCluster` for an input cluster outside the volume (was a
  `panic!` above `u32::MAX / 4`, and a wrapped FAT offset below it) and for a link that points
  outside the volume. A FAT16 entry of 0 (free) is `Error::UnterminatedFatChain`, as FAT32
  already did (it was returned as cluster 0).
- `cluster_to_block` returns `Result<BlockIdx, Error<E>>`: `Error::BadCluster` for a cluster
  outside the volume or a block number past `u32` (computed in `u64`). Every caller uses `?`
  (`write_new_directory_entry`, `iterate_fat16`, `iterate_fat32`, `delete_directory_entry`,
  `alloc_cluster`, `make_dir`, and `VolumeManager::find_data_on_disk`).
- The free-cluster count is decremented and incremented with saturation (`alloc_cluster`,
  `truncate_cluster_chain`).

## 2. Chain walks are bounded (`src/fat/volume.rs`)

Every loop that follows a cluster chain (the directory walks in `write_new_directory_entry`,
`iterate_fat16`, `iterate_fat32` and `delete_directory_entry`, and `truncate_cluster_chain`)
counts its steps with the new `chain_step` and returns `Error::BadCluster` once it has walked more
clusters than the volume has: a chain that long must loop. The directory walks in `iterate_fat16`,
`iterate_fat32` and `delete_directory_entry` used to end quietly on any `next_cluster` error; a
link outside the volume (`Error::BadCluster`) is now returned instead, so a damaged directory is
reported rather than read as shorter than it is (the end of a chain still ends the walk).

## 3. The boot sector is checked (`src/fat/bpb.rs`, `src/fat/volume.rs`)

- `Bpb::create_from_bytes`: the sizes are summed with checked arithmetic (they wrapped), a
  blocks-per-cluster of 0 is refused (it divided by zero), and a cluster count above
  `0x0FFF_FFF5` (more than a FAT32 entry can number) is refused.
- `parse_volume` (FAT32): the FSInfo block must be inside the reserved area and not 0 (was an
  `unwrap` of an `Option` that is always `Some`, then used as is), and the root directory cluster
  must be inside the volume (`Error::FormatError` otherwise).
- An FSInfo sector field of `0xFFFF` means "no FSInfo" and is accepted: `Fat32Info::info_location`
  is an `Option`, the sector is not read (the free-cluster count and next-free hints stay unknown)
  and `update_info_sector` writes nothing. This matches `em-sdstore`'s own geometry reader, which
  ignores the field.

## 4. No cluster past the end of the volume (`src/fat/volume.rs`)

- `find_next_free_cluster` checked the end of the volume only between FAT blocks. The last FAT block
  mostly has entries past the last cluster, and they are 0, so on a full card one of them was
  handed out as a free cluster. Both inner loops now stop at the end too.
- `alloc_cluster` looks for the next free cluster after it has taken one. When it had taken the last
  one, that search failed, and with it the whole call, although the cluster was in the chain already.
  `next_free_cluster` is now `None` then, and the next allocation reports `NotEnoughSpace`.

## Tests

`em-sdstore/tests/fat_hostile.rs` mounts crafted images: a FAT32 root cluster of `0x4000_0000`,
directory entries with `cluster_hi = 0xFFFF`, a looped directory chain, a FAT link outside the
volume, and a boot sector with blocks-per-cluster 0. Each one ends in an error, never a panic or a
hang. It also fills a FAT16 and a FAT32 volume to the last cluster: every cluster can be used, and
no FAT entry past the end is touched.
