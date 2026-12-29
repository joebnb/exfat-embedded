# exfat-embedded

`exfat-embedded` is an allocation-free, `no_std` exFAT and FAT32 filesystem crate for
embedded systems. It is designed for ordinary removable media: a volume at LBA 0 or
an MBR or GPT partition table, 512–4096 byte sectors, and large exFAT clusters.

## Quick start

Bind the sector buffer and path workspace once. Both formats expose the same
methods. On a microcontroller, size the buffer for the device and keep the
workspace in the storage task or static memory.

```rust
use exfat_embedded::{AsyncBlockDevice, Error, FileSystem, Scratch, Workspace};

async fn example<D: AsyncBlockDevice>(
    device: &mut D,
    sector: &mut [u8],
    workspace: &mut Workspace,
) -> Result<(), Error<D::Error>> {
    let mut scratch = Scratch::new(sector);
    let mut fs = FileSystem::mount(device, &mut scratch).await?;
    let mut sd = fs.session(&mut scratch, workspace);

    sd.create_dir_all("/logs").await?;
    sd.append("/logs/status.txt", "ready\n").await?;

    let mut bytes = [0; 128];
    let text = sd.read_str("/logs/status.txt", &mut bytes).await?;
    let info = sd.metadata("/logs/status.txt").await?;
    assert_eq!(text.len() as u64, info.data_length);

    let mut file = sd.open("/logs/status.txt").await?;
    let mut header = [0; 5];
    file.read_exact(&mut header).await?;
    file.rewind();
    file.close().await?;
    Ok(())
}
```

### Path methods

| Call on `sd` | Behavior |
| --- | --- |
| `read(path, &mut buf)`, `read_str(path, &mut buf)` | Return a byte slice or UTF-8 string borrowing the buffer. A short buffer returns `BufferTooSmall { required }`. |
| `read_at(path, offset, &mut buf)` | Read a portion of a large file and return the byte count. |
| `write(path, data)` | Create or truncate, then write and flush. |
| `replace(path, data)` | Stage data separately and publish at an existing name. |
| `replace_atomic(path, data)` | Require atomic sector writes before staging. |
| `walk(path, &mut path_buf, visitor)` | Visit descendants with absolute UTF-8 paths. |
| `write_new(path, data)` | Fail with `AlreadyExists` on collision. |
| `append(path, data)` | Create if missing, append and flush. |
| `copy_new(src, dst, &mut buf)` | Copy in chunks without replacing a destination. |
| `exists(path)`, `metadata(path)` | Test existence or inspect a non-root entry. |
| `read_dir(path, visitor)` | Stream entries. Return false to stop. Use `entry.name()` with Display and `entry.name_utf16()` for exact units. |
| `create_dir_all(path)`, `is_dir_empty(path)` | Create parents or inspect a directory. |
| `rename(path, new_name)`, `remove(path)` | Rename within a parent or remove a file or empty directory. |
| `kind()`, `space()` | Detect format or query total, allocated and free bytes. |

Only `kind()` in this table is synchronous. The whole-file write helpers
accept strings, slices and byte arrays. They flush on success. A failed
write or copy may leave partial output. To publish a download, write a new
temporary file, close it, rename it to an unused name, then call `sd.flush()`.

### Reusable options and paths

```rust
use exfat_embedded::{OpenOptions, Walk};

let options = OpenOptions::new().write(true).create(true);
let mut file = sd.open_with("state.bin", options).await?;
file.write_all(b"OK").await?;
file.close().await?;

sd.walk("/", &mut path_buf, |path, entry| {
    if path == "/cache" { return Walk::Skip; }
    if !entry.is_directory && path.ends_with(".bin") {
        inspect(path, entry.data_length);
    }
    Walk::Continue
}).await?;
```

All streams are readable. The example overwrites the first two bytes and
preserves any remaining data. Add `truncate(true)` to discard existing
contents. `append(true)` implies write access and forces writes to EOF.
`create_new(true)` requires write access and overrides create and truncate.
Other append plus truncate combinations fail before I/O.

Paths are root-relative. Repeated slashes collapse. An empty path, dot
segments and invalid names are rejected. A trailing slash requires a
directory when resolving an existing entry. `create_dir_all("/")` succeeds
without I/O. Use `normalize_path(input, out)` for the canonical spelling
with one leading slash and no trailing slash except at root. This helper
does not resolve on-disk aliases or case.

`walk` uses a caller-owned byte buffer sized for the longest absolute path.
It visits descendants in depth-first disk order. Return `Walk::Skip` to
prune a directory or `Walk::Stop` to finish. The traversal reopens parents
on ascent, trading additional reads for bounded memory. Use `read_dir` for
a single level.

### Replacing an existing file

`sd.replace("settings.ini", data).await?` keeps the old allocation until
the new data is flushed and a single sector publishes the new stream.
A second flush precedes reclamation of the old clusters. This needs enough
free space for the new copy. Both replacement methods reject split exFAT
primary and stream headers with `AtomicReplaceUnsupported`. They never
fall back to truncating the original. Discard old detached file handles.

`replace_atomic` also requires the driver to explicitly guarantee that
single-sector writes are atomic across power loss and flush is durable.
`AsyncBlockDevice::atomic_sector_writes()` defaults to false. Leave it
disabled for media without that guarantee. The guarantee covers which
version the name references. Interrupted writes may orphan clusters, and
errors during cleanup can occur after the replacement is visible. Remount
after device errors and inspect the file before retrying.

### Streams

| Open method | Existing file | Missing file |
| --- | --- | --- |
| `open` | Read only | Error |
| `open_rw` | Read and update without truncation | Error |
| `create` | Truncate | Create |
| `create_new` | Error | Create |
| `open_append` | Writes always append | Create |

```rust
let mut log = sd.open_append("/logs/status.txt").await?;
log.write_all(b"started\n").await?;
log.write_all(b"done\n").await?;
log.close().await?;
```

An open stream borrows the session exclusively. Use `len()`, `is_empty()`,
`position()`, `remaining()`, `rewind()` and absolute `seek(offset)` without
awaiting. Data methods are asynchronous. `write` may stop at the previous
EOF, while `write_all` continues through EOF. Use `flush().await` to commit
and continue or `close().await` to commit and release the borrow. Drop alone
does not flush. Keep the detached `FileSystem` API below when a worker needs
several simultaneous cursors.

The default build has no external dependencies. Enable the `embedded-io`
feature for `embedded-io-async` 0.7 Read, Write and Seek implementations
on `OpenFile` when the device error implements Debug. The same feature gives
`BufReader` the Read and BufRead traits and `BufWriter` the Write trait.
Relative seeks use
`embedded_io_async::Seek::seek(&mut file, SeekFrom::End(-16)).await?`.
Offsets outside the current file are rejected.

## Optional capabilities

The default build keeps the async, allocation-free API and has no external
dependencies. Enable only the features your firmware uses. Each module has
a compiled example in its rustdoc. Run `cargo doc --all-features --no-deps`
to view them together.

| Feature | Public API | Working storage |
| --- | --- | --- |
| `blocking` | `blocking::BlockDevice`, `blocking::FileSystem`, synchronous sessions and streams | Same scratch and workspace |
| `cache` | `cache::CachedDevice`, `WritePolicy`, `Stats` | One or two caller-owned arrays of cache lines |
| `transaction` | `transaction::Transaction`, `Record`, `TxError` | Staged sectors, one header buffer and a dedicated log device |
| `vfs` | `vfs::Vfs`, `Namespace`, `MountError` | Borrowed backends and caller-supplied name storage |
| `embedded-io` | Async stream traits | Existing stream buffers |

### Synchronous devices

Implement `blocking::BlockDevice` for an ordinary synchronous sector driver.
These operations complete inline. Never put a driver that needs asynchronous
polling behind this interface. `blocking::Adapter` also makes a synchronous
device available to the async modules, blocking the calling task on each I/O.

```rust
use exfat_embedded::blocking::FileSystem;

let mut fs = FileSystem::mount(&mut device, &mut scratch)?;
let mut sd = fs.session(&mut scratch, &mut workspace);
sd.create_dir_all("settings")?;
sd.write("settings/mode", "normal")?;
sd.flush()?;
```

### Clock injection

Both mount types accept `fs.set_clock(board_now)`. The callback has type
`fn() -> Option<RtcTime>`. Return local calendar values in `date: (year,
month, day)` and `time: (hour, minute, second)`, plus `milliseconds` and
`utc_offset_minutes` (local minus UTC, or `None` for unknown). Capture a
coherent sample in the board driver. For an asynchronous RTC, use a
synchronously readable snapshot maintained by the application.

File and directory creation sample the clock. Content writes, truncation
and stream updates refresh modification time. Reads leave access time
alone. An invalid or unavailable sample uses the FAT epoch for creation
and leaves an existing modification time unchanged. FAT32 stores creation
fractions and two-second modification times without timezone information.
exFAT uses 10 ms creation and modification increments and 15-minute UTC
offsets. See the [Microsoft timestamp fields](https://learn.microsoft.com/en-us/windows/win32/fileio/exfat-specification#74-file-directory-entry).

### Sector cache

```rust
use exfat_embedded::cache::{CacheLine, CachedDevice, WritePolicy};

let mut l1 = [const { CacheLine::<512>::EMPTY }; 2];
let mut l2 = [const { CacheLine::<512>::EMPTY }; 8];
let cached = CachedDevice::new(&mut card, &mut l1, &mut l2, WritePolicy::Through)?;
```

Pass the resulting device to the usual async mount. Size each line for the
device sector size and put large arrays in caller-managed storage accessible
by the driver. The exclusive LRU levels promote L2 hits and demote displaced
L1 sectors. An empty L2 disables the second level. The cache processes
multi-sector requests line by line. Inspect `stats()` before enabling it for
sequential workloads.

`Through` forwards each write. `Back` coalesces changes until eviction or
flush and can reorder writes. It can lose changes on reset. Call
`fs.flush(&mut scratch).await?` before taking the device and use
`try_into_inner()` to reject pending writes. There is no implicit flush on
drop. Never retry dirty data against a newly inserted card.

### Recoverable multi-file transactions

Use an independent journal device or a dedicated, non-overlapping block
region supplied by the application. **Never pass a live filesystem or a
file inside the managed volume as the log.** Both devices must use the
same sector size and support durable flushes. The log driver must explicitly
guarantee atomic single-sector writes. Leave this feature unused on hardware
without that guarantee. The log format is private to this library.

Provision a new log with an all-zero first sector. Never clear an existing
log to bypass a recovery error. Give each volume a unique nonzero `u128`
ID, persisted independently of the journal and changed on reformat. Verify
card identity before supplying this ID. A constant shared by removable
cards of equal size cannot distinguish them.

```rust
use exfat_embedded::transaction::Transaction;

let tx = Transaction::begin(&mut data, &mut log, volume_id, records, header).await?;
tx.run(&mut scratch, &mut workspace, async |sd| {
    sd.write("config", "normal").await?;
    sd.write("revision", "2").await?;
    Ok(())
}).await?;
```

- Call `begin` before mounting on every startup. Recovery checks volume
  identity, geometry, sector addresses and CRCs before writing any data.
  Replaying a committed record is idempotent. Keep both devices exclusively
  owned and free of stale external caches.
- The closure sees its own staged changes. Propagate all operation errors
  with `?`. A closure error discards the group. The manual equivalent is
  to mount the transaction and consume that mount with `commit(scratch)`
  or `rollback()`. Ordinary flushes inside the group never publish it.
- Commit writes and flushes the log payload, publishes and flushes one
  atomic marker, applies and flushes data, then clears and flushes the
  marker. After an error or cancellation during commit, run `begin` again
  before any access. A valid marker makes the new version recoverable
  even if the caller did not receive a successful return.
- For k distinct changed sectors of N bytes, provide k `Record<N>` slots,
  one `[u8; N]` header and at least `1 + k + ceil(8*k/N)` journal sectors.
  The limit includes FATs, bitmaps, directory entries, FSInfo and zeroed
  cluster sectors. A new 128 KiB cluster alone may require 256 records at
  512 bytes per sector. Size recovery storage for the largest previous
  transaction. `TxError::Full` during staging aborts the group.
- This is a single-writer transaction on one volume. It does not provide
  cross-volume commits, access by other hosts during recovery, or TexFAT.
  Keep the log with the data device until recovery finishes. Replaying
  after another host has modified the volume is unsafe.

### Virtual paths

```rust
use exfat_embedded::vfs::{Namespace, Vfs};

let mut files = Namespace::new(("sd", &mut sd), ("flash", &mut flash))?;
files.write("/flash/mode", b"normal").await?;
files.append("/sd/events", b"boot\n").await?;
files.flush().await?;
```

A session implements `Vfs`. A namespace borrows two backends, which may
have different error types. Nest namespaces to group more volumes.
Mount names are case sensitive. Listing `/` returns the two mounts.
Removal and renaming of mount points are rejected. Rename takes a single
new component within the original directory. A namespace flush attempts
both backends and returns the first failure.

## Installation and migration from 0.1

See [crates.io](https://crates.io/crates/exfat-embedded) for published
versions and the [source repository](https://github.com/joebnb/exfat-embedded)
for development builds. Add the following dependency to your application's
Cargo.toml to use the 0.2 API.

```toml
[dependencies]
exfat-embedded = "0.2.0"
```

When migrating, check code that relies on `File::len()` or `read()` for
preallocated exFAT files. These now include the logical zero-filled tail.
Use `valid_len()` and `read_initialized()` for the initialized prefix.
Mounting now detects FAT32 as well as exFAT. Use `FileSystem::mount_as`
to require a particular format. Update exhaustive matches on `Error` for
the additional variants.

## Motivation

exFAT is often the practical format for modern SD cards, but an embedded
device cannot assume that an on-card directory cluster fits in RAM. A card
formatted by a desktop OS may use 128 KiB or larger clusters; filesystem
implementations that materialise a directory or cache a complete cluster can
therefore fail on a microcontroller despite the card being perfectly valid.

`exfat-embedded` exists to make that failure mode unnecessary. It reads and writes
bounded sector runs, streams directory entry sets across sector and cluster
boundaries, and requires every temporary buffer to be supplied by the caller.
The result is suitable for a long-lived embedded worker that needs to browse
an SD card while continuously appending a CSV log, without an allocator, a
hidden cluster cache, or a filesystem borrow held by the file handle.

This crate intentionally solves only the filesystem layer. It is not an SD
transport crate: SPI-mode SD, SDIO 1-bit/4-bit, USB mass storage, flash-backed
test media, and host disk images can all be used by implementing `AsyncBlockDevice`.
In particular, SPI clock rate, SDIO bus width, card-detect wiring, and DMA
policy are board/transport concerns and do not belong in the public exFAT API.

The default sector API uses `AsyncBlockDevice`. The application
supplies a sector-sized `Scratch` buffer to each awaited operation, so the
crate never allocates or retains a directory cluster. This makes it suitable
for microcontrollers where an SD card may use 128 KiB clusters but internal
RAM is constrained.

The API provides MBR/GPT discovery (including GPT header and entry-array CRC
validation), boot-region validation, mounted geometry,
allocation-bitmap and UpCase-table discovery, and streaming directory
decoding. Path lookup and on-volume filename hashes use the exFAT UpCase table
(including its compressed identity ranges), not the host locale. The crate
also provides allocation-free `create_dir_all`, `create`, `open`, sequential
`read`/`write`, `append`, `truncate`, and `flush` operations.

`File` is a fixed-size detached handle: it never borrows `FileSystem`, so an
embedded worker can retain an active log file while passing its one sector
scratch buffer explicitly to every operation. It records the bounded exFAT
entry-set locators (19 slots for exFAT, 21 for VFAT), allowing stream metadata and its
checksum to be updated even when the entry set crosses sectors. The caller
must serialize access to a `FileSystem`; the crate intentionally has no hidden
cache or locking.

Creation can place a complete file/directory entry set across sector and
directory-cluster boundaries. Directory growth zeroes the new cluster before
publishing its bitmap/FAT and directory metadata updates.

## On-disk compatibility

This crate implements exFAT 1.x, as described in the
[Microsoft exFAT specification](https://learn.microsoft.com/en-us/windows/win32/fileio/exfat-specification).
FAT32 follows Microsoft's [FAT on-disk format, version 1.03](https://www.pcjs.org/documents/papers/microsoft/MS_FAT_OVERVIEW_103-2000-12-06.pdf).
FAT12 and FAT16 are outside the scope of this crate.

### exFAT

- Mount checks the boot region checksum, extended signatures, 1 MiB minimum
  volume size, FAT capacity, exact cluster count and active bitmap coverage.
  Backup recovery uses the main sector's ActiveFat bit. Only `0xFFFFFFFF`
  terminates a FAT chain (§§3–4).
- The UpCase decoder streams compressed and literal mappings across sectors,
  verifies the mandatory ASCII mappings and checks the table checksum (§7.2).
  Invalid tables leave ASCII paths usable. Non-ASCII operations that need
  case folding return `UpcaseTableCorrupt`.
- Both exFAT formatters require 512-byte sectors and create one MBR partition at
  LBA 1. They use a compressed table with identity mappings outside ASCII.
  For example, `é` and `É` remain distinct on these volumes. PercentInUse
  is marked unavailable. Use `free_space_bytes` for bitmap-based accounting.
- Dual-FAT volumes use the active FAT and bitmap. The implementation does
  not provide TexFAT transaction support.

- File length is DataLength. Reads beyond ValidDataLength up to EOF
  return zeros. Older versions rounded DataLength up to a full cluster.
  Check existing firmware files against their expected byte counts and
  hashes before use. Recopy affected files from the original source.

### FAT32

- The FAT32 BPB must describe at least 65,525 data clusters. Cluster size is
  limited to 32 KiB. The maximum regular file is 4 GiB minus one byte.
  Formatting requires 512-byte sectors and creates an MBR partition at
  LBA 1 with two FATs, backup boot sectors and FSInfo. Quick format clears
  both FATs and leaves unallocated file data on the device.
- Reads mask the high four FAT bits. Writes preserve those bits and follow
  BPB mirroring or the selected active FAT. Allocation uses the FAT, never
  the advisory FSInfo count. Call `flush` before removing the medium.
- Long filenames use checksummed VFAT slots with up to 255 UTF-16 units.
  The decoder also accepts 8.3 names. Legacy OEM short names outside ASCII
  use a byte-to-code-point fallback. Locale-specific DOS code pages and
  full Unicode case folding are not implemented.
- Mount discovers a volume at LBA 0, the first supported primary MBR
  partition, or the first GPT Microsoft Basic Data partition.
  It does not enumerate multiple mounted volumes or repair damaged media.
  Neither filesystem guarantees atomic mutation across power loss.

## Selecting a filesystem

`FileSystem::mount` and `mount_recoverable` detect both formats without
writing to the card. Use `mount_as` to require a particular type.
`Volume::mount` remains the exFAT-only metadata API. A borrowed device
works with the same interface as an owned device.

```rust
use exfat_embedded::{AsyncBlockDevice, Error, FileSystem, FileSystemType, Scratch};

async fn identify<D: AsyncBlockDevice>(
    card: &mut D, buf: &mut [u8],
) -> Result<FileSystemType, Error<D::Error>> {
    let mut scratch = Scratch::new(buf);
    let fs = FileSystem::mount(card, &mut scratch).await?;
    Ok(fs.kind())
}
```

Only after the user has explicitly confirmed an erase, call
`quick_format(&mut card, &mut scratch, kind, report).await?` with
`FileSystemType::ExFat` or `FileSystemType::Fat32`. The callback receives
completed and total sector writes. Never format automatically on a mount
error. The original exFAT-specific format functions remain available.

The flasher binds `AsyncBlockDevice` to `sdmmc-async` over the shared
`esp-hal` 1.3.0 SPI bus. The filesystem has no HAL or executor dependency.
Use `set_short_aliases(false)` for path policies that depend on a file's
displayed name. Close detached handles before renaming, replacing or
removing their entries. New entries use 1980-01-01 when no clock is available.

## Detached file operations

- `create` truncates an existing file. Use `create_new` when overwriting is
  unacceptable. It returns `AlreadyExists` for an existing file or directory.
  Both reject a trailing slash. Use `create_dir_all` for directories.
- `exists` returns false only for a path that could not be found. Device
  errors and invalid metadata propagate to the caller. The root exists.
- `file.valid_len()` and `read_initialized` limit log previews to initialized
  bytes, including older exFAT recordings with cluster-rounded lengths.
  Ordinary `len()` and `read` include the logical zero-filled tail. FAT32
  has no separate initialized length. Both APIs also work on `OpenFile`.
- `seek(&mut file, offset)` sets the absolute cursor through EOF without
  storage I/O. `read_exact` checks the remaining length before reading.
  A short file returns `EndOfFile` without moving the cursor. Device errors
  can leave a partially read buffer.
- `write` overwrites initialized bytes and may return a short count.
  `append` grows the file at EOF regardless of the cursor. `truncate`
  only shortens it. Call `flush` before releasing the block device.
- Multi-cluster appends check that sufficient space is available before
  allocating. Truncation publishes the shorter length before releasing
  the tail. An interrupted metadata update across sectors or a failed
  release can still require filesystem repair. Discard affected handles
  and remount after device errors.

## RAM contract

Every filesystem operation accepts `&mut Scratch`. Its byte slice must be at
least the device sector size (512, 1024, 2048, or 4096 bytes). No operation
allocates or stores a whole cluster or directory. File growth clears new
clusters before recording allocation metadata, then writes file data, updates
the directory stream extension/checksum, and flushes through the block device.

Long-lived embedded owners should additionally keep one `Workspace` in static
memory and use `*_with_workspace` methods (`open_with_workspace`,
`lookup_with_workspace`, `exists_with_workspace`, `create_with_workspace`,
`create_new_with_workspace`, and
`create_dir_all_with_workspace`). It owns the bounded UTF-16 conversion,
directory entry-set decoder, and free-entry locator buffers. This prevents
path operations from placing those fixed arrays in an async task frame; it is
reusable, has no allocator dependency, and must be serialized with the
filesystem just like `Scratch`.

## Multi-sector transfers

Provide scratch space for several sectors to batch aligned file reads,
writes and cluster clearing. The library checks physical adjacency across
FAT links and stops at a fragment or the end of initialized data. Drivers
can override `read_sectors` and `write_sectors` with native block commands.
Single-sector drivers retain the default loops. The scratch capacity bounds
each request, so choose it to match the transport and latency budget.

## Transport independence

`exfat-embedded` intentionally includes no SD, SPI, DMA, or GPIO driver. Those
concerns sit below `AsyncBlockDevice`: a host image, SDMMC host, USB mass-storage
bridge, SPI SD transport, or fixture can all implement the same trait.
Transport clock rate, bus width, and separate MOSI/MISO versus a shared
three-wire data line are configured by that transport crate, never by exFAT.

## Host tests

The repository's default Cargo target is the ESP32-S3. Run the crate's host
fixture tests explicitly on macOS with:

```sh
cargo +stable test -p exfat-embedded --target aarch64-apple-darwin
cargo +stable test -p exfat-embedded --all-features --target aarch64-apple-darwin
```

The fixtures cover unpartitioned, MBR and GPT mounting, system-entry discovery, bitmap
positions, cross-cluster UTF-16 entry sets, remount/readback, checksum
rejection, and block-device error propagation.

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

## Buffered recording and interrupted logs

For a recording with a known upper bound, pass an absolute byte length to
`preallocate`. This allocates clusters up front and grows logical EOF on
both formats. It preserves the cursor and existing bytes. Smaller requests
are no-ops. Contiguous allocation is best effort. The reservation does not
limit later growth. Use an update stream because append mode always writes
after logical EOF.

```rust
let mut file = sd.create_new("capture.csv").await?;
file.preallocate(64 * 1024).await?;
let mut writer = file.buffered_writer(buffer)?;
writer.write_all(b"time,value\n").await?;
writer.write_all(b"1,42\n").await?;
writer.finish().await?;
file.truncate(file.position()).await?;
file.close().await?;
```

Supply a nonempty caller-owned buffer, ideally a sector multiple. Periodic
`writer.flush().await?` writes pending bytes and flushes the device.
Dropping the adapter loses pending bytes. After an I/O failure discard the
handle and remount before inspecting the file. Finish the writer before
recording offsets or committing a dependent index.

exFAT keeps the initialized prefix in ValidDataLength. FAT32 has a single
length and all reserved bytes read as zeros until overwritten. Detached
users can call `fs.preallocate` and `fs.write_in_place` with their scratch
buffer. A detached in-place write stops at EOF.

For LF-delimited records only, inspect the last complete record before
choosing whether to discard a torn tail.

```rust
let mut file = sd.open_rw("capture.csv").await?;
let complete = file.complete_lines_len(buffer).await?;
if complete != 0 && complete < file.len() {
    file.recover_lines(buffer).await?;
}
```

Inspection scans initialized bytes once without moving the cursor. Recovery
rescans, truncates to the last LF, seeks to that offset and flushes. **With
no LF, recovery empties the file.** Apply only to logs where LF terminates
every record. The operation cannot detect a damaged but terminated row,
repair allocation metadata, or guarantee atomicity across power failure.

For sequential reading, `file.buffered_reader(buffer)?.read_line(line).await?`
includes CR/LF in the returned byte count. Keep the reader across calls to
reuse prefetched data. A final unterminated line is returned once before EOF.
Oversized lines are consumed and report the required byte count.

For text files, reuse one reader and two caller-owned slices.

```rust
let mut file = sd.open("settings.ini").await?;
let mut reader = file.buffered_reader(cache)?;
while let Some(text) = reader.read_line_str(line).await? {
    if let Some((key, value)) = text.split_once('=') {
        apply_setting(key.trim(), value.trim());
    }
}
```

`read_line_str` strips LF or CRLF and returns `Some("")` for a blank line.
Allow room for the terminator. Invalid UTF-8 consumes the affected line and
returns `InvalidUtf8`. For binary records use `read_until(delimiter, out)`,
which includes the delimiter in the count. For direct access to cached bytes,
call `fill_buf().await?` and then `consume(n)`. Cancelling a refill restores
the file position. Cancelling an operation that already consumed several
buffers or began writing can leave partial progress.
