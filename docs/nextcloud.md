# Nextcloud setup and maintenance

Use a dedicated shared folder. Give readers permission to download, editors permission to create and move objects, and the maintenance account permission to lock and delete them. Each collaborator must map their own mount path to the same shared folder. You can supply a different mount spelling with `--directory "Shared/Game Assets"`.

Lode uses Nextcloud Login Flow v2 for browser login and the authenticated OCS user endpoint to resolve the DAV user ID. It stores an app password in Windows Credential Manager or Linux Secret Service. The app password represents the account, so a dedicated service account is useful for CI. `lode logout` erases the local credential. Revoke the app password in Nextcloud to invalidate it on the server. HTTPS certificate verification uses the OS trust roots. Install an internal CA in the OS trust store if your server uses one.

For CI, pass `--non-interactive --credentials-stdin` and pipe a JSON object from your CI secret provider. The fields are `server`, `loginName`, `appPassword`, and optionally `uid`. `--trust-store` records your approval of the configured instance and folder for this workspace. Review those values before enabling it. Automatic credential forwarding across redirects is disabled.

[Nextcloud Login Flow v2](https://docs.nextcloud.com/server/stable/developer_manual/client_apis/LoginFlow/index.html) · [Nextcloud WebDAV API](https://docs.nextcloud.com/server/stable/developer_manual/client_apis/WebDAV/basic.html)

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

Destructive DAV GC acquires an exclusive finite lock on the store’s coordination resource and probes for actual exclusion. Before the sweep, it also tests that the server rejects a wrong store token on a disposable object. Each deletion acquires an exclusive lock on the object and carries both lock tokens as DAV `If` conditions, plus an HTTP `If-Match` precondition. Lode also uses the store lock during `add` when the server supports it. Use a Nextcloud deployment with real token-owned locks. A server can advertise DAV locking or return successful responses without enforcing it.

A failed connection or rejected lock stops the current sweep. Lode tries again for a bounded period, obtains a fresh lock, rereads retention roots, and repeats the mark and inventory scan before it can delete again. A disconnected request may have completed on the server. The next sweep treats the current inventory as authoritative and limits deletion to previously identified candidates that remain unreferenced. Each `lode add` advances a store publication marker before it can create new lockfile references. If the marker changes during an interruption, GC stops and requires a fresh invocation after collecting the new retention roots. If the recovery period ends, check the retention scope and rerun after connectivity returns.

Conditional requests fence stale tokens when the server evaluates the request. An operation the server admitted before expiry may still be in flight. Coordinated maintenance also covers that interval and publication outside Lode. When the backend demonstrably lacks enforced locks, execution requires `--allow-unlocked` in addition to `--maintenance`. This mode relies on independent coordination for the entire sweep. A denied lock, a busy lock, a malformed lease, or an interrupted request stops the sweep or triggers fresh acquisition.

[WebDAV locking and conditional requests](https://www.rfc-editor.org/rfc/rfc4918.html) · [Nextcloud Files Lock](https://github.com/nextcloud/files_lock)
