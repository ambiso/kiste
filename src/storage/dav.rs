use super::{
    EnrollmentFile, Interrupted, Kind, Lease, Listed, OBJECTS_DIRECTORY, OBJECTS_NAMESPACE, Object,
    Store,
};
use crate::{
    auth::{self, BasicCredentials, Credentials, HTTP_TIMEOUT},
    config::{url_path, valid_file_id},
    fsutil,
    model::{CHUNK_LIMIT, DESCRIPTOR_LIMIT, FILE_LIMIT, Hash, LOCK_LIMIT, portable},
    transfers::{ReadProgress, Upload, track_read},
};
use anyhow::{Context, Result, ensure};
use bytes::{Buf, Bytes};
use percent_encoding::percent_decode_str;
use reqwest::{
    Method, StatusCode, Url,
    blocking::{Body, Client, RequestBuilder, Response},
    header,
};
use roxmltree::{Document, Node};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Cursor, Read, Seek},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use uuid::Uuid;

const XML_LIMIT: usize = 32 * 1024 * 1024;
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const LEASE_REQUEST: &str = "Second-90";
const LEASE_MARGIN: Duration = Duration::from_secs(25);
const PROPERTIES: &str = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/>
<d:getlastmodified/><d:getetag/></d:prop></d:propfind>"#;
const SIZE_PROPERTIES: &str = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/>
</d:prop></d:propfind>"#;
const NEXTCLOUD_NS: &str = "http://owncloud.org/ns";
const FILE_ID_PROPERTIES: &str = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">
  <d:prop><d:resourcetype/><oc:fileid/></d:prop>
</d:propfind>"#;
const GUARD_FILE: &str = "kiste-maintenance-lock";
const PUBLICATION_STAMP: &str = "kiste-publication-stamp";
const GUARD_CONTENT: &[u8] = b"kiste store coordination v1\n";

pub struct Dav {
    client: Client,
    credentials: Option<BasicCredentials>,
    base: Url,
    file_id: Option<String>,
    collections: Mutex<BTreeSet<String>>,
    enrollment: Mutex<Option<StreamingClient>>,
    checksum_update: Mutex<Option<bool>>,
}

#[derive(Clone)]
struct StreamingClient {
    client: reqwest::Client,
    runtime: Arc<Runtime>,
}

struct StreamingBody {
    response: reqwest::Response,
    runtime: Arc<Runtime>,
    pending: Bytes,
}

impl Read for StreamingBody {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        while self.pending.is_empty() {
            let next = self
                .runtime
                .block_on(self.response.chunk())
                .map_err(|err| {
                    let reason = if err.is_timeout() {
                        format!(
                            "WebDAV sent no data for {} seconds",
                            BODY_IDLE_TIMEOUT.as_secs()
                        )
                    } else {
                        format!("WebDAV download interrupted ({})", err.without_url())
                    };
                    io::Error::other(Interrupted(reason))
                })?;
            let Some(bytes) = next else { return Ok(0) };
            self.pending = bytes;
        }
        let count = self.pending.len().min(buffer.len());
        self.pending.copy_to_slice(&mut buffer[..count]);
        Ok(count)
    }
}

struct DavLease<'a> {
    dav: &'a Dav,
    url: Url,
    token: String,
    state: Mutex<LeaseState>,
}

struct LeaseState {
    expires: Instant,
    released: bool,
    failed: bool,
}

#[derive(Debug)]
struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("WebDAV resource is locked by another operation; wait for it to finish or for its lease to expire")
    }
}

impl std::error::Error for Busy {}

pub fn is_busy(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Busy>().is_some()
}

impl Dav {
    pub fn nextcloud(
        client: Client,
        credentials: Credentials,
        directory: Option<&str>,
        file_id: Option<&str>,
        explicit_directory: bool,
    ) -> Result<Self> {
        let uid = credentials.uid.as_ref().context("missing DAV user ID")?;
        let dav_root = url_path(&credentials.server, ["remote.php", "dav", ""]);
        let files_root = url_path(&dav_root, ["files", uid]);
        let base = directory
            .map(|path| url_path(&files_root, path.split('/')))
            .unwrap_or_else(|| files_root.clone());
        let mut dav = Self::webdav(
            client,
            base,
            Some(BasicCredentials {
                username: credentials.login_name,
                password: credentials.app_password,
            }),
        );
        dav.file_id = file_id.map(str::to_owned);
        if let Some(file_id) = file_id
            && !explicit_directory
        {
            dav.base = dav.find_folder(&dav_root, &files_root, file_id)?;
        }
        dav.check_folder_id()?;
        Ok(dav)
    }

    pub fn webdav(client: Client, base: Url, credentials: Option<BasicCredentials>) -> Self {
        Self {
            client,
            credentials,
            base,
            file_id: None,
            collections: Mutex::new(BTreeSet::new()),
            enrollment: Mutex::new(None),
            checksum_update: Mutex::new(None),
        }
    }

    pub fn check_collection(&self) -> Result<()> {
        let entry = self
            .list_properties(&self.base, false, SIZE_PROPERTIES)?
            .and_then(|mut entries| entries.pop())
            .context("WebDAV storage collection is missing")?;
        ensure!(
            entry.collection,
            "WebDAV storage URL must point to a collection"
        );
        Ok(())
    }

    fn check_folder_id(&self) -> Result<()> {
        if let Some(file_id) = &self.file_id {
            ensure!(
                self.folder_id()? == *file_id,
                "Nextcloud folder at the selected path does not match file_id {file_id}"
            );
        }
        Ok(())
    }

    fn find_folder(&self, dav_root: &Url, files_root: &Url, id: &str) -> Result<Url> {
        let scope = files_root
            .path()
            .strip_prefix(dav_root.path().trim_end_matches('/'))
            .context("missing Nextcloud DAV search scope")?
            .replace('&', "&amp;");
        let body = format!(
            r#"<?xml version="1.0"?>
<d:searchrequest xmlns:d="DAV:" xmlns:oc="{NEXTCLOUD_NS}">
  <d:basicsearch>
    <d:select><d:prop><d:resourcetype/><oc:fileid/></d:prop></d:select>
    <d:from><d:scope><d:href>{scope}</d:href><d:depth>infinity</d:depth></d:scope></d:from>
    <d:where><d:eq><d:prop><oc:fileid/></d:prop><d:literal>{id}</d:literal></d:eq></d:where>
    <d:orderby/>
  </d:basicsearch>
</d:searchrequest>"#
        );
        let resources = Self::retry_read(None, || {
            let response = Self::send(
                self.request("SEARCH", dav_root)
                    .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                    .body(body.clone()),
                "find Nextcloud folder by file ID",
            )?;
            if response.status() != StatusCode::MULTI_STATUS {
                return Err(Self::failure(
                    "find Nextcloud folder by file ID",
                    response.status(),
                ));
            }
            parse_resources(dav_root, &Self::response_bytes(response, XML_LIMIT)?)
        })
        .context("Nextcloud folder lookup failed; use --directory with the known mount path")?;
        let root_path = href_segments(files_root)?;
        let mut matches = Vec::new();
        for (path, property) in resources {
            let relative = path
                .strip_prefix(root_path.as_slice())
                .filter(|relative| !relative.is_empty())
                .context("Nextcloud folder lookup escaped the account’s files root")?;
            ensure!(
                property.collection && property.file_id.as_deref() == Some(id),
                "Nextcloud file ID {id} did not identify a folder"
            );
            matches.push(url_path(files_root, relative));
        }
        ensure!(
            matches.len() <= 1,
            "Nextcloud folder with file ID {id} has multiple visible paths; select one with --directory"
        );
        matches.pop().with_context(|| {
            format!("Nextcloud folder with file ID {id} is not visible to this account; check sharing or use --directory with the known mount path")
        })
    }

    fn request(&self, method: &str, url: &Url) -> RequestBuilder {
        let request = self.client.request(
            Method::from_bytes(method.as_bytes()).expect("static DAV method"),
            url.clone(),
        );
        match &self.credentials {
            Some(credentials) => {
                request.basic_auth(&credentials.username, Some(&credentials.password))
            }
            None => request,
        }
    }

    fn streaming_client(&self) -> Result<StreamingClient> {
        let mut enrollment = self
            .enrollment
            .lock()
            .expect("enrollment client lock poisoned");
        if let Some(client) = enrollment.as_ref() {
            return Ok(client.clone());
        }
        let client = StreamingClient {
            client: auth::enrollment_client(BODY_IDLE_TIMEOUT)?,
            runtime: Arc::new(
                RuntimeBuilder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()?,
            ),
        };
        *enrollment = Some(client.clone());
        Ok(client)
    }

    fn request_error(err: reqwest::Error, action: &str) -> anyhow::Error {
        let err = err.without_url();
        if err.is_timeout() || err.is_connect() || err.is_request() || err.is_body() {
            Interrupted(format!("{action}: WebDAV connection interrupted ({err})")).into()
        } else {
            anyhow::Error::from(err).context(action.to_owned())
        }
    }

    fn check_transient(
        status: StatusCode,
        headers: &header::HeaderMap,
        action: &str,
    ) -> Result<()> {
        if matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504) {
            if let Some(delay) = auth::retry_after(headers) {
                ensure!(
                    delay <= Duration::from_secs(30),
                    "{action}: HTTP {}; server requests a later retry",
                    status.as_u16()
                );
                thread::sleep(delay);
            }
            return Err(Interrupted(format!(
                "{action}: temporary WebDAV HTTP {}",
                status.as_u16()
            ))
            .into());
        }
        Ok(())
    }

    fn send(request: RequestBuilder, action: &str) -> Result<Response> {
        let response = request
            .send()
            .map_err(|err| Self::request_error(err, action))?;
        Self::check_transient(response.status(), response.headers(), action)?;
        Ok(response)
    }

    fn send_with_lock_retry(
        mut request: impl FnMut() -> Result<RequestBuilder>,
        action: &str,
    ) -> Result<Response> {
        // HTTP 423 explicitly rejected the request. Retry the same conditional operation.
        for delay in [1, 2, 4] {
            let response = Self::send(request()?, action)?;
            if response.status() != StatusCode::LOCKED {
                return Ok(response);
            }
            tracing::warn!(
                action,
                retry_in_seconds = delay,
                "waiting for a WebDAV resource lock"
            );
            thread::sleep(Duration::from_secs(delay));
        }
        Self::send(request()?, action)
    }

    fn response_bytes(response: Response, limit: usize) -> Result<Vec<u8>> {
        Self::read_response(response, limit, None)
    }

    fn read_response(
        response: Response,
        limit: usize,
        download: Option<&dyn ReadProgress>,
    ) -> Result<Vec<u8>> {
        let expected = response.content_length();
        let bytes = match download {
            Some(download) => {
                download.start_body(expected);
                fsutil::read_limited(track_read(response, download), limit)
            }
            None => fsutil::read_limited(response, limit),
        }
        .map_err(|err| {
            if err.downcast_ref::<std::io::Error>().is_some() {
                Interrupted("WebDAV response body was interrupted".into()).into()
            } else {
                err
            }
        })?;
        if expected.is_some_and(|size| size != bytes.len() as u64) {
            return Err(Interrupted("WebDAV response length changed in transit".into()).into());
        }
        Ok(bytes)
    }

    fn failure(action: &str, status: StatusCode) -> anyhow::Error {
        let advice = match status.as_u16() {
            401 => "check the storage credentials or use --credentials-stdin",
            403 => "check permissions for the shared folder",
            404 => "check the share mount and object path",
            409 => "check the destination collection",
            412 => "the resource or lock changed; start the operation again",
            423 => return anyhow::Error::new(Busy).context(action.to_owned()),
            507 => "free space or increase the server storage quota",
            301..=399 => "configure the canonical storage URL because redirects are disabled",
            _ => "check the WebDAV server configuration",
        };
        anyhow::anyhow!("{action}: HTTP {} ({advice})", status.as_u16())
    }

    fn retry_read<T>(
        download: Option<&dyn ReadProgress>,
        mut request: impl FnMut() -> Result<T>,
    ) -> Result<T> {
        for delay in [1, 2] {
            match request() {
                Err(err) if err.downcast_ref::<Interrupted>().is_some() || is_busy(&err) => {
                    if let Some(download) = download {
                        download.retrying();
                        tracing::warn!(error = %err, retry_in_seconds = delay, "retrying WebDAV read");
                    }
                    thread::sleep(Duration::from_secs(delay))
                }
                result => return result,
            }
        }
        request()
    }

    fn get_url(&self, url: &Url, limit: usize) -> Result<Option<Vec<u8>>> {
        self.read_url(url, limit, None)
    }

    fn read_url(
        &self,
        url: &Url,
        limit: usize,
        download: Option<&dyn ReadProgress>,
    ) -> Result<Option<Vec<u8>>> {
        Self::retry_read(download, || {
            let response = Self::send(
                self.request("GET", url)
                    .header(header::CACHE_CONTROL, "no-cache"),
                "read object",
            )?;
            match response.status() {
                StatusCode::OK => Ok(Some(Self::read_response(response, limit, download)?)),
                StatusCode::NOT_FOUND => Ok(None),
                status => Err(Self::failure("read object", status)),
            }
        })
    }

    fn mkcol(&self, parts: &[String]) -> Result<()> {
        for n in 1..=parts.len() {
            let url = url_path(&self.base, &parts[..n]);
            let mut collections = self
                .collections
                .lock()
                .expect("collection cache lock poisoned");
            if collections.contains(url.as_str()) {
                continue;
            }
            let response = Self::send_with_lock_retry(
                || Ok(self.request("MKCOL", &url)),
                "create object collection",
            )?;
            match response.status() {
                StatusCode::CREATED => {}
                StatusCode::METHOD_NOT_ALLOWED => {
                    ensure!(
                        self.list(&url, false)?
                            .is_some_and(|entries| entries[0].collection),
                        "MKCOL returned 405 and the path is not a readable collection"
                    );
                }
                status => return Err(Self::failure("create object collection", status)),
            }
            collections.insert(url.to_string());
        }
        Ok(())
    }

    fn ensure_guard_resource(&self) -> Result<Url> {
        let directory = [OBJECTS_DIRECTORY.to_owned(), OBJECTS_NAMESPACE.to_owned()];
        let guard = url_path(
            &self.base,
            [OBJECTS_DIRECTORY, OBJECTS_NAMESPACE, GUARD_FILE],
        );
        if self.get_url(&guard, 256)?.is_none() {
            self.mkcol(&directory)?;
            let res = Self::send(
                self.request("PUT", &guard)
                    .header(header::IF_NONE_MATCH, "*")
                    .body(GUARD_CONTENT),
                "create store lock resource",
            )?;
            match res.status() {
                StatusCode::CREATED
                | StatusCode::OK
                | StatusCode::NO_CONTENT
                | StatusCode::PRECONDITION_FAILED => {}
                status => return Err(Self::failure("create store lock resource", status)),
            }
        }
        ensure!(
            self.get_url(&guard, 256)?.as_deref() == Some(GUARD_CONTENT),
            "unexpected content in the store lock resource"
        );
        Ok(guard)
    }

    fn request_lock(&self, url: &Url, etag: &str) -> Result<(Response, Instant)> {
        let owner = format!("urn:uuid:{}", Uuid::new_v4());
        let lock_info = format!(
            r#"<d:lockinfo xmlns:d="DAV:"><d:lockscope><d:exclusive/></d:lockscope><d:locktype><d:write/></d:locktype><d:owner><d:href>{owner}</d:href></d:owner></d:lockinfo>"#
        );
        let request = self
            .request("LOCK", url)
            .header("Depth", "0")
            .header("Timeout", LEASE_REQUEST)
            .header(header::IF_MATCH, etag)
            .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
            .body(lock_info);
        let start = Instant::now();
        Ok((Self::send(request, "acquire exclusive WebDAV lock")?, start))
    }

    fn acquire<'a>(&'a self, url: Url, etag: &str, probe: bool) -> Result<Option<DavLease<'a>>> {
        let (res, start) = self.request_lock(&url, etag)?;
        match res.status() {
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED if probe => {
                return Ok(None);
            }
            StatusCode::OK => {}
            StatusCode::PRECONDITION_FAILED if !probe => {
                return Err(Interrupted(
                    "object changed before its WebDAV lock could be acquired".into(),
                )
                .into());
            }
            status => return Err(Self::failure("acquire exclusive WebDAV lock", status)),
        }
        let token = res
            .headers()
            .get("Lock-Token")
            .and_then(|token| token.to_str().ok())
            .and_then(parse_token);
        let lease = token.map(|token| DavLease {
            dav: self,
            url: url.clone(),
            token,
            state: Mutex::new(LeaseState {
                expires: start + Duration::from_secs(90),
                released: false,
                failed: false,
            }),
        });
        if probe {
            // Some DAV servers advertise LOCK and return success without enforcing exclusion.
            let (second, _) = self.request_lock(&url, "*")?;
            match second.status() {
                StatusCode::LOCKED => {}
                StatusCode::OK => {
                    if let Some(second_token) = second
                        .headers()
                        .get("Lock-Token")
                        .and_then(|t| t.to_str().ok())
                        .and_then(parse_token)
                    {
                        let _ = self.unlock(&url, &second_token);
                    }
                    return Ok(None);
                }
                status => return Err(Self::failure("check WebDAV lock exclusion", status)),
            }
        }
        let mut lease = lease.context("WebDAV LOCK returned no valid token")?;
        let expiry = lease.expiry(res, start)?;
        lease.state.get_mut().expect("lease lock poisoned").expires = expiry;
        lease.check()?;
        Ok(Some(lease))
    }

    fn unlock(&self, url: &Url, token: &str) -> Result<()> {
        let res = Self::send(
            self.request("UNLOCK", url)
                .header("Lock-Token", format!("<{token}>")),
            "release WebDAV lock",
        )?;
        match res.status() {
            StatusCode::NO_CONTENT | StatusCode::OK => Ok(()),
            status => Err(Self::failure("release WebDAV lock", status)),
        }
    }

    fn list(&self, url: &Url, children: bool) -> Result<Option<Vec<Property>>> {
        self.list_properties(url, children, PROPERTIES)
    }

    fn supports_checksum_update(&self) -> bool {
        let mut cached = self
            .checksum_update
            .lock()
            .expect("checksum capability lock");
        if let Some(supported) = *cached {
            return supported;
        }
        // OPTIONS is optional for reaching the fast path. A GET can still verify the object.
        let supported = match Self::send(
            self.request("OPTIONS", &self.base),
            "check WebDAV capabilities",
        ) {
            Ok(response) if response.status().is_success() => response
                .headers()
                .get_all("DAV")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(','))
                .any(|feature| feature.trim() == "nextcloud-checksum-update"),
            _ => false,
        };
        *cached = Some(supported);
        supported
    }

    fn list_properties(
        &self,
        url: &Url,
        children: bool,
        properties: &'static str,
    ) -> Result<Option<Vec<Property>>> {
        Self::retry_read(None, || {
            let response = Self::send(
                self.request("PROPFIND", url)
                    .header("Depth", if children { "1" } else { "0" })
                    .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                    .body(properties),
                "list WebDAV collection",
            )?;
            match response.status() {
                StatusCode::MULTI_STATUS => {
                    let bytes = Self::response_bytes(response, XML_LIMIT)?;
                    Ok(Some(parse_listing(url, &bytes, children)?))
                }
                StatusCode::NOT_FOUND => Ok(None),
                status => Err(Self::failure("list WebDAV collection", status)),
            }
        })
    }

    fn enrollment_base(&self, directory: Option<&str>) -> Result<Url> {
        let Some(directory) = directory else {
            return Ok(self.base.clone());
        };
        portable(directory).context("invalid WebDAV source directory")?;
        let parts = directory.split('/');
        ensure!(
            !parts.clone().next().is_some_and(is_object_directory),
            "objects is reserved for the Kiste store"
        );
        Ok(url_path(&self.base, parts))
    }

    fn locked_guard(&self) -> Result<Option<DavLease<'_>>> {
        self.check_folder_id()?;
        self.acquire(self.ensure_guard_resource()?, "*", true)
    }

    fn probe_delete_fence(&self, guard: &DavLease<'_>) -> Result<bool> {
        // Test the server's DELETE preconditions against a disposable resource. The
        // object token and ETag are valid, so only the invalid store token can reject it.
        let prefix = [
            OBJECTS_DIRECTORY.into(),
            OBJECTS_NAMESPACE.into(),
            "tmp".into(),
        ];
        self.mkcol(&prefix)?;
        let url = url_path(
            &self.base,
            [
                OBJECTS_DIRECTORY,
                OBJECTS_NAMESPACE,
                "tmp",
                &Uuid::new_v4().to_string(),
            ],
        );
        guard.check()?;
        let (guard_url, guard_token) = guard.condition().context("missing store lock token")?;
        let response = Self::send(
            self.request("PUT", &url)
                .header(header::IF_NONE_MATCH, "*")
                .header("If", format!("<{guard_url}> (<{guard_token}>)"))
                .body("kiste DAV fencing probe"),
            "create disposable DAV fencing probe",
        )?;
        if response.status() != StatusCode::CREATED {
            return Err(Self::failure(
                "create disposable DAV fencing probe",
                response.status(),
            ));
        }
        let probe = self
            .acquire(url.clone(), "*", false)?
            .context("fencing probe object lock unavailable")?;
        let properties = self
            .list(&url, false)?
            .context("fencing probe object disappeared")?;
        let etag = properties[0]
            .etag
            .as_deref()
            .context("fencing probe has no strong ETag")?;
        guard.check()?;
        probe.check()?;
        let (_, token) = probe
            .condition()
            .context("missing fencing probe lock token")?;
        let invalid = format!("opaquelocktoken:{}", Uuid::new_v4());
        let delete = |store_token: &str| {
            self.request("DELETE", &url)
                .header(header::IF_MATCH, etag)
                .header(
                    "If",
                    format!("<{guard_url}> (<{store_token}>) <{url}> (<{token}>)"),
                )
        };
        let check = Self::send(delete(&invalid), "test WebDAV deletion fencing")?;
        match check.status() {
            StatusCode::OK | StatusCode::NO_CONTENT => {
                probe.forget();
                return Ok(false);
            }
            StatusCode::PRECONDITION_FAILED | StatusCode::LOCKED => {}
            status => return Err(Self::failure("test WebDAV deletion fencing", status)),
        }
        guard.check()?;
        probe.check()?;
        let cleanup = Self::send(delete(guard_token), "remove DAV fencing probe")?;
        match cleanup.status() {
            StatusCode::OK | StatusCode::NO_CONTENT => probe.forget(),
            StatusCode::PRECONDITION_FAILED | StatusCode::LOCKED => {
                return Err(Interrupted(
                    "WebDAV rejected valid fencing probe conditions; reacquire the store lock"
                        .into(),
                )
                .into());
            }
            status => return Err(Self::failure("remove DAV fencing probe", status)),
        }
        Ok(true)
    }

    fn stage_move(
        &self,
        url: &Url,
        guard: Option<&dyn Lease>,
        progress: &Upload<'_>,
        timeout: Duration,
        body: impl Fn() -> Result<Body>,
        matches: impl Fn(&Url) -> Result<Option<bool>>,
    ) -> Result<bool> {
        let staging = url_path(
            &self.base,
            [
                OBJECTS_DIRECTORY,
                OBJECTS_NAMESPACE,
                "tmp",
                &Uuid::new_v4().to_string(),
            ],
        );
        let res = Self::send_with_lock_retry(
            || {
                if let Some(guard) = guard {
                    guard.check()?;
                }
                Ok(self
                    .request("PUT", &staging)
                    .timeout(timeout)
                    .header(header::IF_NONE_MATCH, "*")
                    .body(body()?))
            },
            "upload staged object",
        )?;
        match res.status() {
            StatusCode::CREATED | StatusCode::OK | StatusCode::NO_CONTENT => {}
            status => return Err(Self::failure("upload staged object", status)),
        }
        let result = (|| {
            progress.phase("Verifying");
            ensure!(
                matches(&staging)?.context("staged object disappeared")?,
                "staged object failed read-back verification"
            );
            progress.phase("Saving");
            let mut ready_to_send = false;
            let move_object = || {
                ready_to_send = false;
                let mut request = self
                    .request("MOVE", &staging)
                    .header("Destination", url.as_str())
                    .header("Overwrite", "F");
                if let Some(guard) = guard {
                    guard.check()?;
                    if let Some((resource, token)) = guard.condition() {
                        request = request.header("If", format!("<{resource}> (<{token}>)"));
                    }
                }
                ready_to_send = true;
                Ok(request)
            };
            match Self::send_with_lock_retry(move_object, "publish immutable object") {
                Ok(response) => match response.status() {
                    StatusCode::CREATED => Ok(true),
                    StatusCode::PRECONDITION_FAILED => {
                        if matches(url)?.is_some() {
                            Ok(false)
                        } else {
                            Err(Self::failure("publish immutable object", response.status()))
                        }
                    }
                    status => Err(Self::failure("publish immutable object", status)),
                },
                Err(err) if ready_to_send && err.downcast_ref::<Interrupted>().is_some() => {
                    match matches(url)? {
                        Some(same) => Ok(same),
                        None => Err(err),
                    }
                }
                Err(err) => Err(err),
            }
        })();
        // A uniquely named staging file can be left behind by a crash, never by design reused.
        // Leave it in place on an ambiguous failure in case MOVE is still being processed.
        if matches!(result, Ok(false)) {
            let _ = Self::send(self.request("DELETE", &staging), "clean up staged object");
        }
        result
    }

    fn prepare_publication(&self, object: Object) -> Result<Url> {
        let parts = object.segments();
        self.mkcol(&parts[..4])?;
        self.mkcol(&[
            OBJECTS_DIRECTORY.into(),
            OBJECTS_NAMESPACE.into(),
            "tmp".into(),
        ])?;
        Ok(url_path(&self.base, parts))
    }

    fn open_whole_url(&self, url: &Url) -> Result<Option<StreamingBody>> {
        let StreamingClient { client, runtime } = self.streaming_client()?;
        Self::retry_read(None, || {
            let mut request = client
                .get(url.clone())
                .header(header::CACHE_CONTROL, "no-cache");
            if let Some(credentials) = &self.credentials {
                request = request.basic_auth(&credentials.username, Some(&credentials.password));
            }
            let action = "read whole file";
            let response = runtime
                .block_on(async { request.send().await })
                .map_err(|err| Self::request_error(err, action))?;
            Self::check_transient(response.status(), response.headers(), action)?;
            match response.status() {
                StatusCode::OK => Ok(Some(StreamingBody {
                    response,
                    runtime: runtime.clone(),
                    pending: Bytes::new(),
                })),
                StatusCode::NOT_FOUND => Ok(None),
                status => Err(Self::failure(action, status)),
            }
        })
    }
}

impl DavLease<'_> {
    fn forget(&self) {
        self.state.lock().expect("lease lock poisoned").released = true;
    }

    fn expiry(&self, response: Response, started: Instant) -> Result<Instant> {
        let response_token = response
            .headers()
            .get("Lock-Token")
            .and_then(|t| t.to_str().ok())
            .and_then(parse_token);
        ensure!(
            response_token
                .as_ref()
                .is_none_or(|token| token == &self.token),
            "WebDAV returned a different lock token"
        );
        let bytes = Dav::response_bytes(response, 64 * 1024)?;
        let xml = parse_xml(&bytes)?;
        let duration = xml
            .descendants()
            .filter(|n| n.has_tag_name(("DAV:", "activelock")))
            .find_map(|active| {
                let token = child(child(active, "locktoken")?, "href")?.text()?.trim();
                if token != self.token
                    || child(child(active, "lockscope")?, "exclusive").is_none()
                    || child(child(active, "locktype")?, "write").is_none()
                {
                    return None;
                }
                let timeout = child(active, "timeout")?.text()?.trim();
                let (prefix, seconds) = timeout.split_once('-')?;
                if !prefix.eq_ignore_ascii_case("second") {
                    return None;
                }
                Some(Duration::from_secs(seconds.parse::<u64>().ok()?.min(90)))
            })
            .context(
                "WebDAV did not grant a finite exclusive write lease with the requested token",
            )?;
        ensure!(
            duration > LEASE_MARGIN,
            "WebDAV lock timeout is too short for a bounded request"
        );
        Ok(started + duration)
    }

    fn refresh(&self, state: &mut LeaseState) -> Result<()> {
        let now = Instant::now();
        if state.released || now >= state.expires {
            return Err(Interrupted(
                "WebDAV lease expired; rerun the operation to acquire a fresh lease".into(),
            )
            .into());
        }
        if state.expires - now <= LEASE_MARGIN + HTTP_TIMEOUT {
            let req = self
                .dav
                .request("LOCK", &self.url)
                .header("If", format!("(<{}>)", self.token))
                .header("Timeout", LEASE_REQUEST);
            let response = Dav::send(req, "refresh WebDAV lock")?;
            match response.status().as_u16() {
                200 => state.expires = self.expiry(response, now)?,
                404 | 412 | 423 => {
                    return Err(Interrupted("WebDAV lease was lost during renewal".into()).into());
                }
                status => {
                    return Err(Dav::failure(
                        "refresh WebDAV lock",
                        StatusCode::from_u16(status)?,
                    ));
                }
            }
            if state.expires.saturating_duration_since(Instant::now()) <= LEASE_MARGIN {
                return Err(Interrupted(
                    "WebDAV lease renewal did not leave enough time for the next request".into(),
                )
                .into());
            }
        }
        Ok(())
    }
}

impl Lease for DavLease<'_> {
    fn check(&self) -> Result<()> {
        let mut state = self.state.lock().expect("lease lock poisoned");
        if state.failed {
            return Err(Interrupted("previous WebDAV lease check failed".into()).into());
        }
        let result = self.refresh(&mut state);
        state.failed = result.is_err();
        result
    }

    fn condition(&self) -> Option<(&Url, &str)> {
        Some((&self.url, &self.token))
    }

    fn release(&self) -> Result<()> {
        let mut state = self.state.lock().expect("lease lock poisoned");
        let unlock = !state.released && Instant::now() < state.expires;
        state.released = true;
        drop(state);
        if unlock {
            self.dav.unlock(&self.url, &self.token)?;
        }
        Ok(())
    }
}

impl Drop for DavLease<'_> {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

impl Store for Dav {
    fn get(&self, object: Object) -> Result<Option<Vec<u8>>> {
        let url = url_path(&self.base, object.segments());
        self.get_url(
            &url,
            match object.kind {
                Kind::File => DESCRIPTOR_LIMIT,
                Kind::Chunk => CHUNK_LIMIT + 1,
                Kind::Whole => anyhow::bail!("whole files must be streamed"),
            },
        )
    }

    fn download_chunk(&self, hash: Hash, download: &dyn ReadProgress) -> Result<Option<Vec<u8>>> {
        let key = Object {
            kind: Kind::Chunk,
            hash,
        };
        self.read_url(
            &url_path(&self.base, key.segments()),
            CHUNK_LIMIT + 1,
            Some(download),
        )
    }

    fn object_size(&self, object: Object) -> Result<Option<u64>> {
        let url = url_path(&self.base, object.segments());
        let Some(entry) = self
            .list_properties(&url, false, SIZE_PROPERTIES)?
            .and_then(|mut entries| entries.pop())
        else {
            return Ok(None);
        };
        ensure!(
            !entry.collection,
            "stored object {} is a DAV collection",
            object.hash
        );
        Ok(Some(entry.size.with_context(|| {
            format!("missing length for stored object {}", object.hash)
        })?))
    }

    fn sha256(&self, object: Object, guard: Option<&dyn Lease>) -> Result<Option<Hash>> {
        if !self.supports_checksum_update() {
            return Ok(None);
        }
        let url = url_path(&self.base, object.segments());
        let mut request = self
            .request("PATCH", &url)
            .header("X-Recalculate-Hash", "sha256");
        if let Some(guard) = guard {
            guard.check()?;
            if let Some((resource, token)) = guard.condition() {
                request = request.header("If", format!("<{resource}> (<{token}>)"));
            }
        }
        let action = "calculate WebDAV SHA-256";
        let response = match Self::send(request, action) {
            Ok(response) => response,
            Err(error) if error.is::<Interrupted>() => return Ok(None),
            Err(error) => return Err(error),
        };
        match response.status() {
            StatusCode::NO_CONTENT => {
                let Some(value) = response.headers().get("OC-Checksum") else {
                    return Ok(None);
                };
                let (algorithm, digest) = value
                    .to_str()?
                    .split_once(':')
                    .context("malformed WebDAV checksum")?;
                if algorithm.eq_ignore_ascii_case("sha256") {
                    return Hash::parse(digest).map(Some);
                }
                Ok(None)
            }
            StatusCode::FORBIDDEN
            | StatusCode::NOT_FOUND
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::NOT_IMPLEMENTED => Ok(None),
            status => Err(Self::failure(action, status)),
        }
    }

    fn object_sizes(&self, kind: Kind, hashes: &[Hash]) -> Result<BTreeMap<Hash, u64>> {
        let mut shards = BTreeMap::<String, BTreeMap<String, Hash>>::new();
        for &hash in hashes {
            let name = hash.to_string();
            let (prefix, suffix) = name.split_at(2);
            shards
                .entry(prefix.to_owned())
                .or_default()
                .insert(suffix.to_owned(), hash);
        }

        let mut sizes = BTreeMap::new();
        for (prefix, wanted) in shards {
            let url = url_path(
                &self.base,
                [
                    OBJECTS_DIRECTORY,
                    OBJECTS_NAMESPACE,
                    kind.directory(),
                    &prefix,
                ],
            );
            let entries = self
                .list_properties(&url, true, SIZE_PROPERTIES)?
                .with_context(|| format!("missing {} shard {prefix}", kind.directory()))?;
            for entry in entries {
                if let Some(&hash) = wanted.get(&entry.name) {
                    ensure!(
                        !entry.collection,
                        "stored object {hash} is a DAV collection"
                    );
                    let size = entry
                        .size
                        .with_context(|| format!("missing length for stored object {hash}"))?;
                    sizes.insert(hash, size);
                }
            }
        }
        Ok(sizes)
    }

    fn open_whole(&self, hash: Hash) -> Result<Option<Box<dyn Read>>> {
        let object = Object {
            kind: Kind::Whole,
            hash,
        };
        Ok(self
            .open_whole_url(&url_path(&self.base, object.segments()))?
            .map(|body| Box::new(body) as Box<dyn Read>))
    }

    fn publish_whole(
        &self,
        hash: Hash,
        size: u64,
        source: &File,
        guard: Option<&dyn Lease>,
        progress: &Upload<'_>,
    ) -> Result<bool> {
        let url = self.prepare_publication(Object {
            kind: Kind::Whole,
            hash,
        })?;
        self.stage_move(
            &url,
            guard,
            progress,
            Duration::from_secs(1800),
            || {
                let mut file = source.try_clone()?;
                file.rewind()?;
                Ok(Body::sized(
                    progress.body("Uploading", file, size, size),
                    size,
                ))
            },
            |url| {
                let Some(body) = self.open_whole_url(url)? else {
                    return Ok(None);
                };
                let tick = || guard.map_or(Ok(()), Lease::check);
                crate::content::verify_whole_stream(body, io::sink(), hash, size, &tick)?;
                Ok(Some(true))
            },
        )
    }

    fn publish(
        &self,
        object: Object,
        bytes: &[u8],
        guard: Option<&dyn Lease>,
        progress: &Upload<'_>,
        raw_size: u64,
    ) -> Result<bool> {
        let url = self.prepare_publication(object)?;
        self.stage_move(
            &url,
            guard,
            progress,
            HTTP_TIMEOUT,
            || {
                if !progress.visible() {
                    return Ok(Body::from(bytes.to_vec()));
                }
                let phase = if raw_size == 0 { "Saving" } else { "Uploading" };
                let size = bytes.len() as u64;
                let reader = progress.body(phase, Cursor::new(bytes.to_vec()), size, raw_size);
                Ok(Body::sized(reader, size))
            },
            |url| {
                Ok(self
                    .get_url(url, DESCRIPTOR_LIMIT.max(CHUNK_LIMIT + 1))?
                    .map(|received| received == bytes))
            },
        )
    }

    fn lock(&self) -> Result<Option<Box<dyn Lease + '_>>> {
        Ok(self
            .locked_guard()?
            .map(|lock| Box::new(lock) as Box<dyn Lease>))
    }

    fn lock_for_gc(&self) -> Result<Option<Box<dyn Lease + '_>>> {
        let Some(guard) = self.locked_guard()? else {
            return Ok(None);
        };
        if self.probe_delete_fence(&guard)? {
            Ok(Some(Box::new(guard)))
        } else {
            guard.release()?;
            Ok(None)
        }
    }

    fn begin_publish(&self, guard: Option<&dyn Lease>) -> Result<()> {
        // Persist the new stamp before using previously published objects for a new
        // lockfile. A recovered sweep must account for such additions even when
        // none of the referenced objects has a new modification time.
        let marker = url_path(
            &self.base,
            [OBJECTS_DIRECTORY, OBJECTS_NAMESPACE, PUBLICATION_STAMP],
        );
        let stamp = Uuid::new_v4();
        let mut request = self.request("PUT", &marker).body(stamp.to_string());
        if let Some(guard) = guard {
            guard.check()?;
            let (resource, token) = guard.condition().context("missing store lock token")?;
            request = request.header("If", format!("<{resource}> (<{token}>)"));
        }
        let response = Self::send(request, "record publication stamp")?;
        match response.status() {
            StatusCode::CREATED | StatusCode::OK | StatusCode::NO_CONTENT => {}
            status => return Err(Self::failure("record publication stamp", status)),
        }
        ensure!(
            self.publication_stamp()? == Some(stamp),
            "store publication stamp changed while publishing"
        );
        Ok(())
    }

    fn publication_stamp(&self) -> Result<Option<Uuid>> {
        let marker = url_path(
            &self.base,
            [OBJECTS_DIRECTORY, OBJECTS_NAMESPACE, PUBLICATION_STAMP],
        );
        self.get_url(&marker, 36)?
            .map(|data| {
                let text = std::str::from_utf8(&data)?;
                let stamp = Uuid::parse_str(text).context("invalid DAV publication stamp")?;
                ensure!(stamp.to_string() == text, "invalid DAV publication stamp");
                Ok(stamp)
            })
            .transpose()
    }

    fn folder_id(&self) -> Result<String> {
        let entry = self
            .list_properties(&self.base, false, FILE_ID_PROPERTIES)?
            .and_then(|mut entries| entries.pop())
            .context("Nextcloud folder is missing")?;
        ensure!(entry.collection, "expected a Nextcloud folder");
        entry
            .file_id
            .context("Nextcloud folder has no valid file ID")
    }

    fn enrollment_files(
        &self,
        directory: Option<&str>,
        tick: &dyn Fn() -> Result<()>,
    ) -> Result<BTreeMap<String, EnrollmentFile>> {
        let mut pending = vec![(self.enrollment_base(directory)?, String::new())];
        let mut files = BTreeMap::new();
        while let Some((url, prefix)) = pending.pop() {
            tick()?;
            let entries = self.list(&url, true)?.with_context(|| {
                format!("WebDAV enrollment collection is missing: {directory:?} {prefix:?}")
            })?;
            for item in entries {
                if directory.is_none() && prefix.is_empty() && is_object_directory(&item.name) {
                    continue;
                }
                let path = if prefix.is_empty() {
                    item.name
                } else {
                    format!("{prefix}/{}", item.name)
                };
                portable(&path)?;
                if item.collection {
                    pending.push((item.url, path));
                } else {
                    let size = item
                        .size
                        .with_context(|| format!("missing size for {path:?}"))?;
                    ensure!(
                        size <= FILE_LIMIT,
                        "source file {path:?} exceeds the v1 file size limit"
                    );
                    let etag = item
                        .etag
                        .with_context(|| format!("missing strong ETag for {path:?}"))?;
                    ensure!(
                        files.len() < LOCK_LIMIT / 64,
                        "enrollment exceeds the lockfile size limit"
                    );
                    files.insert(path, EnrollmentFile { size, etag });
                }
            }
        }
        Ok(files)
    }

    fn open_enrollment_file(
        &self,
        directory: Option<&str>,
        path: &str,
        file: &EnrollmentFile,
    ) -> Result<Box<dyn Read>> {
        portable(path)?;
        ensure!(
            directory.is_some() || !path.split('/').next().is_some_and(is_object_directory),
            "objects is reserved for the Kiste store"
        );
        let url = url_path(&self.enrollment_base(directory)?, path.split('/'));
        let StreamingClient { client, runtime } = self.streaming_client()?;
        let mut request = client
            .get(url)
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::IF_MATCH, &file.etag);
        if let Some(credentials) = &self.credentials {
            request = request.basic_auth(&credentials.username, Some(&credentials.password));
        }
        let action = "download enrollment source";
        let response = runtime
            .block_on(async { request.send().await })
            .map_err(|err| Self::request_error(err, action))?;
        Self::check_transient(response.status(), response.headers(), action)?;
        if response.status() != StatusCode::OK {
            return Err(Self::failure(
                "download enrollment source",
                response.status(),
            ));
        }
        ensure!(
            response
                .headers()
                .get(header::ETAG)
                .is_none_or(|etag| etag == file.etag.as_str()),
            "source file ETag changed during enrollment"
        );
        ensure!(
            response
                .content_length()
                .is_none_or(|size| size == file.size),
            "source file length changed during enrollment"
        );
        Ok(Box::new(StreamingBody {
            response,
            runtime,
            pending: Bytes::new(),
        }))
    }

    fn inventory(&self, tick: &dyn Fn() -> Result<()>) -> Result<Vec<Listed>> {
        let parts = self
            .list(&self.base, true)?
            .context("WebDAV storage collection is missing")?;
        let Some(objects) = collection(&parts, OBJECTS_DIRECTORY)? else {
            return Ok(Vec::new());
        };
        tick()?;
        let versions = self
            .list(&objects.url, true)?
            .context("objects collection disappeared")?;
        let Some(namespace) = collection(&versions, OBJECTS_NAMESPACE)? else {
            return Ok(Vec::new());
        };
        tick()?;
        let groups = self
            .list(&namespace.url, true)?
            .context("Kiste object namespace disappeared")?;
        let mut inventory = Vec::new();
        for kind in Kind::ALL {
            let Some(group) = collection(&groups, kind.directory())? else {
                continue;
            };
            tick()?;
            for shard in self
                .list(&group.url, true)?
                .context("object collection disappeared")?
            {
                if shard.name.len() != 2
                    || !shard
                        .name
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                {
                    continue;
                }
                ensure!(
                    shard.collection,
                    "canonical object shard is not a collection"
                );
                tick()?;
                for item in self
                    .list(&shard.url, true)?
                    .context("object shard disappeared")?
                {
                    if item.name.len() != 62 {
                        continue;
                    }
                    let Ok(hash) = Hash::parse(&format!("{}{}", shard.name, item.name)) else {
                        continue;
                    };
                    ensure!(!item.collection, "canonical object is a DAV collection");
                    inventory.push(Listed {
                        object: Object { kind, hash },
                        size: item
                            .size
                            .context("canonical object is missing content length")?,
                        modified: item
                            .modified
                            .context("canonical object is missing last-modified time")?,
                        etag: Some(
                            item.etag
                                .context("canonical object is missing a strong ETag")?,
                        ),
                    });
                }
            }
        }
        Ok(inventory)
    }

    fn delete(&self, item: &Listed, guard: Option<&dyn Lease>) -> Result<()> {
        let url = url_path(&self.base, item.object.segments());
        let listed_etag = item
            .etag
            .as_deref()
            .context("missing ETag for DAV deletion")?;
        let mut etag = listed_etag.to_string();
        let mut condition = None;
        let mut object_lease = None;
        if let Some(guard) = guard {
            guard.check()?;
            let (guard_url, guard_token) = guard.condition().context("missing store lock token")?;
            let lock = self
                .acquire(url.clone(), listed_etag, false)?
                .context("object lock unavailable")?;
            // Nextcloud changes an object's ETag when it locks the object. The LOCK itself
            // is conditional on the listed ETag. Read the new ETag while holding both locks.
            let current = self
                .list(&url, false)?
                .context("locked object disappeared")?;
            let current = current
                .first()
                .context("missing locked object properties")?;
            ensure!(
                !current.collection
                    && current.size == Some(item.size)
                    && current.modified == Some(item.modified),
                "locked object changed since listing"
            );
            etag = current
                .etag
                .clone()
                .context("locked object has no strong ETag")?;
            let (_, token) = lock.condition().context("missing object lock token")?;
            condition = Some(format!(
                "<{guard_url}> (<{guard_token}>) <{url}> (<{token}>)"
            ));
            object_lease = Some(lock);
        }
        let request = || {
            let mut req = self.request("DELETE", &url).header(header::IF_MATCH, &etag);
            if let Some(condition) = &condition {
                req = req.header("If", condition);
            }
            if let Some((guard, lock)) = guard.zip(object_lease.as_ref()) {
                guard.check()?;
                lock.check()?;
            }
            Ok(req)
        };
        let action = "delete unreferenced object";
        let res = if object_lease.is_some() {
            Self::send_with_lock_retry(request, action)?
        } else {
            Self::send(request()?, action)?
        };
        match res.status() {
            StatusCode::NO_CONTENT | StatusCode::OK => {
                if let Some(lock) = object_lease {
                    // The resource and its lock are removed by a successful DELETE.
                    lock.forget();
                }
                Ok(())
            }
            StatusCode::PRECONDITION_FAILED | StatusCode::LOCKED if guard.is_some() => {
                Err(Interrupted(format!(
                    "WebDAV rejected an expired lock or changed object; a fresh mark phase is required (HTTP {}, {:?} {})",
                    res.status().as_u16(),
                    item.object.kind,
                    item.object.hash
                ))
                .into())
            }
            status => Err(Self::failure("delete unreferenced object", status)),
        }
    }
}

fn is_object_directory(name: &str) -> bool {
    name.eq_ignore_ascii_case(OBJECTS_DIRECTORY)
}

fn parse_token(header: &str) -> Option<String> {
    let token = header.strip_prefix('<')?.strip_suffix('>')?;
    if token.len() > 512
        || !token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b":-._~".contains(&c))
    {
        return None;
    }
    Url::parse(token).ok()?;
    Some(token.to_owned())
}

fn parse_xml(bytes: &[u8]) -> Result<Document<'_>> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: false,
        nodes_limit: 1_500_000,
    };
    Ok(Document::parse_with_options(
        std::str::from_utf8(bytes)?,
        opts,
    )?)
}

fn child<'a, 'input>(node: Node<'a, 'input>, tag: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|node| node.has_tag_name(("DAV:", tag)))
}

fn status_code(status: &str) -> Result<u16> {
    let mut words = status.split_whitespace();
    ensure!(
        words
            .next()
            .is_some_and(|protocol| protocol.starts_with("HTTP/")),
        "invalid DAV multistatus status line"
    );
    Ok(words
        .next()
        .context("missing DAV multistatus code")?
        .parse()?)
}

fn href_segments(href: &Url) -> Result<Vec<String>> {
    let path = href
        .path()
        .strip_prefix('/')
        .context("invalid DAV href path")?
        .trim_end_matches('/');
    if path.is_empty() {
        return Ok(Vec::new());
    }
    path.split('/')
        .map(|part| {
            let part = percent_decode_str(part).decode_utf8()?.into_owned();
            ensure!(
                !part.is_empty()
                    && !matches!(part.as_str(), "." | "..")
                    && !part.contains(['/', '\\'])
                    && !part.chars().any(char::is_control),
                "invalid DAV href component"
            );
            Ok(part)
        })
        .collect()
}

fn strong_etag(value: &str) -> bool {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .is_some_and(|v| {
            v.bytes()
                .all(|c| (0x21..=0x7e).contains(&c) && !b"\",\\".contains(&c))
        })
}

fn listing_etag(value: &str) -> Option<String> {
    if strong_etag(value) {
        return Some(value.to_owned());
    }
    // Some servers send the opaque token in PROPFIND and quote it in HTTP headers.
    (!value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte)))
    .then(|| format!("\"{value}\""))
}

struct Property {
    url: Url,
    name: String,
    collection: bool,
    size: Option<u64>,
    modified: Option<SystemTime>,
    etag: Option<String>,
    file_id: Option<String>,
}

fn collection<'a>(entries: &'a [Property], name: &str) -> Result<Option<&'a Property>> {
    let found = entries.iter().find(|p| p.name == name);
    ensure!(
        found.is_none_or(|p| p.collection),
        "expected DAV collection {name}"
    );
    Ok(found)
}

fn parse_listing(url: &Url, bytes: &[u8], children: bool) -> Result<Vec<Property>> {
    let base = href_segments(url)?;
    let mut found_self = false;
    let mut entries = Vec::new();
    for (path, mut property) in parse_resources(url, bytes)? {
        ensure!(
            path.starts_with(&base)
                && (path.len() == base.len() || (children && path.len() == base.len() + 1)),
            "DAV response escaped requested listing depth"
        );
        if path.len() == base.len() {
            found_self = true;
            if children {
                ensure!(property.collection, "expected a DAV collection");
                continue;
            }
        }
        property.url = if children {
            url_path(url, [&property.name])
        } else {
            url.clone()
        };
        entries.push(property);
    }
    ensure!(
        found_self,
        "incomplete DAV listing: requested resource is missing"
    );
    Ok(entries)
}

fn parse_resources(url: &Url, bytes: &[u8]) -> Result<Vec<(Vec<String>, Property)>> {
    let xml = parse_xml(bytes)?;
    let root = xml.root_element();
    ensure!(
        root.has_tag_name(("DAV:", "multistatus")),
        "expected DAV multistatus"
    );
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for res in root.children().filter(Node::is_element) {
        ensure!(
            res.has_tag_name(("DAV:", "response")),
            "unexpected element in DAV multistatus"
        );
        if let Some(status) = child(res, "status") {
            ensure!(
                status_code(status.text().context("missing response status")?)? == 200,
                "DAV listing contains a failed resource"
            );
        }
        let href = child(res, "href")
            .and_then(|n| n.text())
            .context("DAV response has no href")?
            .trim();
        ensure!(
            href.starts_with('/') || href.starts_with("https://") || href.starts_with("http://"),
            "DAV href must be an absolute path or URL"
        );
        let href = url.join(href)?;
        ensure!(
            href.origin() == url.origin()
                && href.query().is_none()
                && href.fragment().is_none()
                && href.username().is_empty()
                && href.password().is_none(),
            "DAV multistatus href is outside the storage origin"
        );
        let path = href_segments(&href)?;
        ensure!(seen.insert(path.clone()), "duplicate href in DAV listing");
        let mut types = None;
        let mut size = None;
        let mut modified = None;
        let mut etag = None;
        let mut file_id = None;
        let mut props_seen = BTreeSet::new();
        for propstat in res
            .children()
            .filter(|node| node.has_tag_name(("DAV:", "propstat")))
        {
            let status = child(propstat, "status")
                .and_then(|n| n.text())
                .context("missing DAV property status")?;
            let status = status_code(status)?;
            ensure!(
                status == 200 || status == 404,
                "DAV listing contains inaccessible properties (HTTP {status})"
            );
            if status == 404 {
                continue;
            }
            let prop = child(propstat, "prop").context("missing DAV properties")?;
            for property in prop.children().filter(Node::is_element) {
                let tag = property.tag_name();
                if tag.namespace() == Some(NEXTCLOUD_NS) && tag.name() == "fileid" {
                    ensure!(props_seen.insert("oc:fileid"), "duplicate DAV file ID");
                    file_id = property
                        .text()
                        .map(str::trim)
                        .filter(|id| valid_file_id(id))
                        .map(str::to_owned);
                }
                if tag.namespace() != Some("DAV:") {
                    continue;
                }
                ensure!(
                    props_seen.insert(tag.name()),
                    "duplicate DAV listing property"
                );
                match tag.name() {
                    "resourcetype" => types = Some(child(property, "collection").is_some()),
                    "getcontentlength" => {
                        size = property.text().and_then(|s| s.trim().parse::<u64>().ok())
                    }
                    "getlastmodified" => {
                        modified = property
                            .text()
                            .and_then(|s| httpdate::parse_http_date(s.trim()).ok())
                    }
                    "getetag" => {
                        etag = property.text().map(str::trim).and_then(listing_etag);
                    }
                    _ => {}
                }
            }
        }
        let collection = types.context("DAV listing lacks a successful resourcetype property")?;
        ensure!(
            !path.is_empty() || collection,
            "DAV root resource is not a collection"
        );
        let name = path.last().cloned().unwrap_or_default();
        entries.push((
            path,
            Property {
                url: href,
                name,
                collection,
                size,
                modified,
                etag,
                file_id,
            },
        ));
    }
    Ok(entries)
}
