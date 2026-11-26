# Nextcloud setup and maintenance

Use a dedicated shared folder. Give readers permission to download, editors permission to create and move objects, and the maintenance account permission to lock and delete them.

Lode uses Nextcloud Login Flow v2 for browser login and the authenticated OCS user endpoint to resolve the DAV user ID. It prefers the OS credential vault when saving an app password. On Unix, if the vault is unavailable, Lode automatically saves the credential in a private `0600` JSON file in its per-user data directory. On Linux this is `${XDG_DATA_HOME:-$HOME/.local/share}/lode/credentials/`. The file contains a plaintext app password and takes precedence until the next login saved in the vault. `lode logout` erases the file and clears the vault entry when the vault is accessible. Revoke the app password in Nextcloud to invalidate it there.

HTTPS certificate verification uses the OS trust roots. Install an internal CA in the OS trust store if your server uses one.

For CI, pass `--non-interactive --credentials-stdin` and pipe a JSON object from your CI secret provider. The fields are `server`, `loginName`, `appPassword`, and optionally `uid`. `--trust-store` records your approval of the configured instance and folder for this workspace. Review those values before enabling it. Automatic credential forwarding across redirects is disabled.

[Nextcloud Login Flow v2](https://docs.nextcloud.com/server/stable/developer_manual/client_apis/LoginFlow/index.html) · [Nextcloud WebDAV API](https://docs.nextcloud.com/server/stable/developer_manual/client_apis/WebDAV/basic.html)

## Identify a folder by file ID

Nextcloud assigns each folder a file ID that is unique within the server. To identify an existing path-based store, run `lode folder-id` from the project. If your account sees the intended share at a different path, run `lode --directory 'Shared/Game Assets (2)' folder-id` instead. Add the printed ID as a string under `storage` in `lode.ncl`, for example `file_id = "12345"`. Keep the original `directory` field so remote GC can match older path-based revisions. Switching to a file ID creates a new local store cache and requires approving the new store identity.

For a new project with a known folder ID, use `lode init nextcloud --server cloud.example.org --remote-file-id 12345`. Each account resolves the ID to its own visible path, including after a rename. If the server does not support DAV search, pass `--directory` with the path shown in Files. Lode verifies the ID at that path before using it. If a folder is deleted and recreated, look up its new ID before changing the configuration. [Nextcloud WebDAV search](https://docs.nextcloud.com/server/stable/developer_manual/client_apis/WebDAV/search.html)

## Enroll existing Nextcloud files

With a project already initialized, run `lode enroll` to record the files in the configured Nextcloud folder. Lode streams each original through the client, publishes verified objects, and updates `lode.lock`. It preserves relative paths and skips the store’s top-level `objects/` directory. Run `lode sync` to materialize the files, then commit `lode.ncl` and `lode.lock` so other checkouts can sync them.

The destination defaults to the project’s sole managed root. Use `--into` to select a destination under a managed root, and supply a relative Nextcloud subfolder to limit the source.

```sh
lode enroll 'Legacy Packs' --into assets/legacy
lode sync
```

Enrollment requires permission to read the source and publish to the store. It stops if a source changes during enrollment or a destination already has different content recorded in `lode.lock`. An interrupted enrollment can be rerun to reuse published objects.

## Remote garbage collection

By default, Lode retains remote objects indefinitely. Remote GC previews each explicit retention scope and saves a JSON report under the per-workspace state directory. Use `--report PATH` to write a new report to a specific location. `--json` prints the same plan.

```sh
lode gc --remote --git-ref refs/heads/main --root ../export/lode.lock
lode gc --remote --git-ref refs/heads/main --root ../export/lode.lock --execute --maintenance
```

- Repeat `--git-ref` for each Git history you want to retain. Lode scans every reachable commit and rejects shallow histories or invalid root snapshots. It always also includes the current checkout.
- Repeat `--root` for exported lockfiles, each paired with a sibling `lode.ncl` identifying the same store. Export roots for other clones, unpublished commits, Jujutsu bookmarks or hidden history, recovery points, and any other projects sharing the store. All supplied roots must resolve and all retained files must verify byte for byte.
- `--maintenance` means contributors have suspended uploads and ref publication, all roots are accounted for, and an independent backup has been verified. Back up the full object directory and corresponding VCS history. Restore both and reauthenticate as needed.
- The default grace period protects objects modified in the past 24 hours. Use `--grace-hours` to set a different threshold. Young descriptors also protect their chunks. GC skips staging and unknown resources. Deletion processes orphan descriptors before orphan chunks. Nextcloud trash or version retention can delay quota reclamation.

Destructive DAV GC acquires an exclusive finite lock on the store’s coordination resource and probes for actual exclusion. Before the sweep, it also tests that the server rejects a wrong store token on a disposable object. Each deletion acquires an exclusive lock on the object and carries both lock tokens as DAV `If` conditions, plus an HTTP `If-Match` precondition. Lode also uses the store lock during `add` and `enroll` when the server supports it. Use a Nextcloud deployment with real token-owned locks. A server can advertise DAV locking or return successful responses without enforcing it.

A failed connection or rejected lock stops the current sweep. Lode tries again for a bounded period, obtains a fresh lock, rereads retention roots, and repeats the mark and inventory scan before it can delete again. A disconnected request may have completed on the server. The next sweep treats the current inventory as authoritative and limits deletion to previously identified candidates that remain unreferenced. Both `lode add` and `lode enroll` advance a store publication marker before they can create new lockfile references. If the marker changes during an interruption, GC stops and requires a fresh invocation after collecting the new retention roots. If the recovery period ends, check the retention scope and rerun after connectivity returns.

Conditional requests fence stale tokens when the server evaluates the request. An operation the server admitted before expiry may still be in flight. Coordinated maintenance also covers that interval and publication outside Lode. When the backend demonstrably lacks enforced locks, execution requires `--allow-unlocked` in addition to `--maintenance`. This mode relies on independent coordination for the entire sweep. A denied lock, a busy lock, a malformed lease, or an interrupted request stops the sweep or triggers fresh acquisition.

[WebDAV locking and conditional requests](https://www.rfc-editor.org/rfc/rfc4918.html) · [Nextcloud Files Lock](https://github.com/nextcloud/files_lock)
