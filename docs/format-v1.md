# Kiste formats

## Configuration

`kiste.ncl` is an embedded Nickel expression that evaluates to a record. The binary includes the Nickel evaluator and standard library. Configs can use bindings, functions and contracts. Filesystem and package imports are disabled so the same tracked configuration is self-contained when scanned from Git history. Kiste validates exported fields and accepts at most 128 KiB of config source.

```nickel
{
  version = 1,
  roots = ["assets"],
  storage = {
    type = 'nextcloud,
    server = "https://cloud.example.org/nextcloud",
    file_id = "12345",
  },
  chunking = { min = "1 MiB", avg = "4 MiB", max = "16 MiB" },
  compression = 'zstd,
  whole_file_extensions = ["jpg", "jpeg", "png", "webp", "zip"],
}
```

Nextcloud storage requires `file_id` or `directory`. The `file_id` is Nextcloud’s numeric `oc:fileid` expressed as a decimal string. The server URL and file ID identify the store across account-specific mount paths. In a path-based configuration, `directory` is relative to the account’s Nextcloud Files root. When both fields are present, `directory` identifies path-based history for remote GC. `--directory` supplies an account-specific path, which Kiste verifies against `file_id` when configured. The optional `storage.id` remains a project-defined label that can distinguish otherwise identical store configurations.

Generic WebDAV uses `storage = { type = 'webdav, url = "https://dav.example.org/project-assets" }`. Set `url` to the full HTTPS URL of an existing collection. Kiste uses it as the base for all object paths. Credentials are provided separately through `--credentials-stdin` or `kiste login`. The server must support reading and listing collections and moving staged files into place. Remote GC uses the same lock and retention policy for either WebDAV backend.

`compression` accepts `'zstd` or `'none`. Chunk sizes accept integer bytes or a string using `B`, `KiB`, or `MiB`. FastCDC v2020 permits a minimum of 64 B to 1 MiB, average of 256 B to 4 MiB, and maximum of 1 KiB to 16 MiB, with min ≤ avg ≤ max.

`whole_file_extensions` defaults to an empty list. Extensions contain ASCII letters and digits without the leading dot. Matching is case-insensitive. The setting selects the representation when recording a file with `add` or `enroll`. Existing pins keep their representation until recorded again.

For a local filesystem store, set `storage = { type = 'local, directory = "/absolute/path" }` or use `kiste init local PATH`. Create the directory before initializing. Use a separate directory from the project. Local storage shares the object format and coordinates writers and maintenance through an OS file lock. Use it on filesystems that provide reliable file locking.

## Lockfile

`kiste.lock` is strict UTF-8 JSON with a top-level `version` of 1 or 2 and a `tree` record. Nested records are directories. A chunked file is pinned by its original SHA-256 as `sha256:<64 lowercase hex digits>`. A whole file uses `whole:sha256:<64 lowercase hex digits>:<decimal byte length>` and requires version 2. A version 2 lockfile can include both forms. Kiste writes version 1 when every pin uses chunks. The writer orders keys by UTF-8 bytes, uses two-space indentation and emits LF with a final newline. Empty directories are omitted. The parser rejects duplicate keys, conflicting spellings, reserved paths and incomplete VCS merges. The lockfile is limited to 32 MiB.

Components are limited to 255 UTF-8 bytes and 255 UTF-16 code units. The implementation rejects control characters, path separators, Windows device names, trailing dots or spaces, and sibling names that collide after Unicode NFKC normalization, full uppercase mapping, and normalization again. This conservatively rejects some valid pairs. Managed paths have a 48-component and 4,096-byte limit and must be regular files or directories. Kiste refuses symlinks and Windows reparse points. Case-only renames can require moving the old spelling aside before syncing.

## Object storage

The store holds `objects/kiste-v1/files/ab/cd…` and `objects/kiste-v1/chunks/ab/cd…`, where the first two digest characters select a shard and the remaining 62 form the filename. `objects/kiste-v1/tmp/` is used for unique staging uploads. `objects/kiste-v1/kiste-maintenance-lock` is the WebDAV coordination resource. The adjacent `kiste-publication-stamp` file records the latest publication attempt as a UUID.

Each file descriptor is UTF-8 JSON with `version: 1`, the original byte `size`, and an ordered `chunks` array. Each entry contains `sha256` in lowercase hexadecimal and the decoded `size`. A descriptor is keyed by the original file’s SHA-256. Empty files have zero chunks. Limits are 16 MiB per descriptor, 180,000 chunks, 16 MiB per decoded chunk, and a 16 TiB upper bound on declared file length. A file must satisfy all limits.

Whole-file objects live at `objects/kiste-v1/whole/ab/cd…` with the same SHA-256 sharding. Each object contains the original bytes and has no descriptor, encoding byte, or compression frame. Kiste streams the bytes and checks the length and digest against the pin. Garbage collection retains the representation referenced by each retention root.

The chunk’s first byte selects the encoding.

| Byte | Payload |
| --- | --- |
| 0 | Original bytes |
| 1 | zstd-compressed bytes with a maximum 16 MiB decoder window |

Hashing and descriptor lengths always use decoded bytes. The writer uses zstd level 3 only when the frame is smaller than the raw chunk. A decoder rejects unknown encoding bytes and verifies decoded lengths and SHA-256. File materialization verifies the whole-file digest. If dictionary compression is added later, a new encoding can identify immutable dictionaries by digest so that older objects retain their original decoding dependencies.

Chunk boundaries use the `fastcdc` 4.0.1 streaming v2020 implementation with default normalization and the crate’s unseeded gear table. Policy changes apply when publishing a new object. Existing descriptors and chunk representations are immutable and can be reused across policies.

## Local state

Kiste uses per-user platform directories for state and cache. It namespaces the workspace baseline by the canonical project path and storage configuration. The baseline records last materialized hashes. An atomic journal records the intended workspace or lockfile change before applying it so that an interrupted operation can distinguish Kiste’s completed changes from later edits. Cache files are atomically installed and verified before use. Whole-file objects can share storage with working copies. A local add marks the cached representation for retention by local GC. Verified publication clears that mark.
