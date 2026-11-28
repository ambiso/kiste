# Nextcloud setup and maintenance

Use a dedicated shared folder. Give readers permission to download, editors permission to create and move objects, and the maintenance account permission to lock and delete them.

Kiste uses Nextcloud Login Flow v2 for browser login and the authenticated OCS user endpoint to resolve the DAV user ID. It prefers the OS credential vault when saving an app password. On Unix, if the vault is unavailable, Kiste automatically saves the credential in a private `0600` JSON file in its per-user data directory. On Linux this is `${XDG_DATA_HOME:-$HOME/.local/share}/kiste/credentials/`. The file contains a plaintext app password and takes precedence until the next login saved in the vault. `kiste logout` erases the file and clears the vault entry when the vault is accessible. Revoke the app password in Nextcloud to invalidate it there.

HTTPS certificate verification uses the OS trust roots. Install an internal CA in the OS trust store if your server uses one.

For CI, pass `--non-interactive --credentials-stdin` and pipe a JSON object from your CI secret provider. The fields are `server`, `loginName`, `appPassword`, and optionally `uid`. `--trust-store` records your approval of the configured instance and folder for this workspace. Review those values before enabling it. Automatic credential forwarding across redirects is disabled.

[Nextcloud Login Flow v2](https://docs.nextcloud.com/server/stable/developer_manual/client_apis/LoginFlow/index.html) · [Nextcloud WebDAV API](https://docs.nextcloud.com/server/stable/developer_manual/client_apis/WebDAV/basic.html)

## Identify a folder by file ID

Nextcloud assigns each folder a file ID that is unique within the server. To identify an existing path-based store, run `kiste folder-id` from the project. If your account sees the intended share at a different path, run `kiste --directory 'Shared/Game Assets (2)' folder-id` instead. Add the printed ID as a string under `storage` in `kiste.ncl`, for example `file_id = "12345"`. Keep the original `directory` field so remote GC can match older path-based revisions. Switching to a file ID creates a new local store cache and requires approving the new store identity.

For a new project with a known folder ID, use `kiste init nextcloud --server cloud.example.org --remote-file-id 12345`. Each account resolves the ID to its own visible path, including after a rename. If the server does not support DAV search, pass `--directory` with the path shown in Files. Kiste verifies the ID at that path before using it. If a folder is deleted and recreated, look up its new ID before changing the configuration. [Nextcloud WebDAV search](https://docs.nextcloud.com/server/stable/developer_manual/client_apis/WebDAV/search.html)

## Enroll existing Nextcloud files

With a project already initialized, run `kiste enroll` to record the files in the configured Nextcloud folder. Kiste streams each original through the client, publishes verified objects, and updates `kiste.lock`. It preserves relative paths and skips the store’s top-level `objects/` directory. Run `kiste sync` to materialize the files, then commit `kiste.ncl` and `kiste.lock` so other checkouts can sync them.

The destination defaults to the project’s sole managed root. Use `--into` to select a destination under a managed root, and supply a relative Nextcloud subfolder to limit the source.

```sh
kiste enroll 'Legacy Packs' --into assets/legacy
kiste sync
```

Enrollment requires permission to read the source and publish to the store. It stops if a source changes during enrollment or a destination already has different content recorded in `kiste.lock`. If a download disconnects or receives no data for 30 seconds, Kiste retries that file from the beginning up to twice. The lockfile is updated after all files have been published and the source listing has been checked again. Rerun the same command after an interruption. Kiste rereads the originals and reuses verified objects it already published. If you killed the process while it held a store lock, you may have to wait for the lease to expire.

## Remote garbage collection

`kiste gc --remote` runs on the client and sends WebDAV requests to the configured store. This section applies to both Nextcloud and generic WebDAV. GC considers Kiste objects under `objects/kiste-v1/`. Original files read during enrollment remain outside that sweep.

By default, Kiste retains remote objects indefinitely. Remote GC previews each explicit retention scope and saves a JSON report under the per-workspace state directory. Use `--report PATH` to write a new report to a specific location. `--json` prints the same plan.

```sh
kiste gc --remote --git-ref refs/heads/main --root ../export/kiste.lock
kiste gc --remote --git-ref refs/heads/main --root ../export/kiste.lock --execute --maintenance
```

- Repeat `--git-ref` for each Git history you want to retain. Kiste scans every reachable commit and rejects shallow histories or invalid root snapshots. It always also includes the current checkout.
- Repeat `--root` for exported lockfiles, each paired with a sibling `kiste.ncl` identifying the same store. Export roots for other clones, unpublished commits, Jujutsu bookmarks or hidden history, recovery points, and any other projects sharing the store. All supplied roots must resolve and all retained files must verify byte for byte.
- `--maintenance` means contributors have suspended uploads and ref publication, all roots are accounted for, and an independent backup has been verified. Back up the full object directory and corresponding VCS history. Restore both and reauthenticate as needed.
- The default grace period protects objects modified in the past 24 hours. Use `--grace-hours` to set a different threshold. Young descriptors also protect their chunks. GC skips staging and unknown resources. Deletion processes orphan descriptors before orphan chunks. Nextcloud trash or version retention can delay quota reclamation.

Destructive DAV GC acquires an exclusive finite lock on the store’s coordination resource and probes for actual exclusion. Before the sweep, it also tests that the server rejects a wrong store token on a disposable object. Each deletion acquires an exclusive lock on the object and carries both lock tokens as DAV `If` conditions, plus an HTTP `If-Match` precondition. Kiste also uses the store lock during `add` and `enroll` when the server supports it. Use a Nextcloud deployment with real token-owned locks. A server can advertise DAV locking or return successful responses without enforcing it.

Kiste can retry an interrupted whole-file read from the start of that file during verification while its lease remains valid. For a delete explicitly rejected with HTTP 423, Kiste can retry with the same conditions after checking both leases. If a lock is lost, a condition is rejected again, or a delete loses its connection, Kiste obtains a fresh lock, rereads retention roots, and repeats the mark and inventory scan before it can delete again. Recovery has a time budget that resets after a confirmed deletion. A disconnected request may have completed on the server. The next sweep treats the current inventory as authoritative and limits deletion to previously identified candidates that remain unreferenced. `kiste push`, `kiste add --to-remote`, and `kiste enroll` advance a store publication marker before publishing objects. If the marker changes during an interruption, GC stops and requires a fresh invocation after collecting the new retention roots. If the recovery period ends, check the retention scope and rerun after connectivity returns.

Conditional requests fence stale tokens when the server evaluates the request. An operation the server admitted before expiry may still be in flight. Coordinated maintenance also covers that interval and publication outside Kiste. When the backend demonstrably lacks enforced locks, execution requires `--allow-unlocked` in addition to `--maintenance`. This mode relies on independent coordination for the entire sweep. A denied lock, a busy lock, a malformed lease, or an interrupted request stops the sweep or triggers fresh acquisition.

[WebDAV locking and conditional requests](https://www.rfc-editor.org/rfc/rfc4918.html) · [Nextcloud Files Lock](https://github.com/nextcloud/files_lock)
