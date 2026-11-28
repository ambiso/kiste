use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const ROOT: &str = "/remote.php/dav/files/owner/Shared%20assets";
const GENERIC_ROOT: &str = "/team/project%20assets";
const GUARD: &str = "kiste-maintenance-lock";
const STAMP: &str = "kiste-publication-stamp";
const LAST_MODIFIED: &str = "Wed, 21 Oct 2015 07:28:00 GMT";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Locking {
    Real,
    Unsupported,
    Fake,
    Unfenced,
    Forbidden,
}

struct Resource {
    data: Option<Vec<u8>>,
    etag: usize,
    token: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferProbe {
    StagedPut,
    ChunkGet,
}

struct ServerState {
    nodes: BTreeMap<String, Resource>,
    root: &'static str,
    sequence: usize,
    locking: Locking,
    drop_delete_response: bool,
    reject_delete_once: bool,
    corrupt_listing: bool,
    reject_chunk_get: bool,
    reject_whole_get: bool,
    checksum_updates: bool,
    checksum_requests: Vec<String>,
    truncate_get: Option<(String, usize)>,
    hold_first: Option<TransferProbe>,
    overlapping_transfers: bool,
    reject_move_once: bool,
    locked_move_source: Option<String>,
    rewrite_after_get: Option<(String, Vec<u8>)>,
    expired_request: Option<(PathBuf, Vec<u8>)>,
    intervening_add: bool,
    lock_count: usize,
    refresh_count: usize,
    successful_deletes: Vec<String>,
    guarded_deletes: usize,
}

struct Request {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct Server {
    url: String,
    state: Arc<Mutex<ServerState>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

type Response = (u16, Vec<(&'static str, String)>, Vec<u8>);

fn status(code: u16) -> Response {
    (code, Vec::new(), Vec::new())
}

fn send_response(mut stream: TcpStream, (code, headers, body): Response, truncate: bool) {
    let mut response = format!(
        "HTTP/1.1 {code} Mock\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    let _ = stream.write_all(response.as_bytes());
    let body = if truncate {
        &body[..body.len() / 2]
    } else {
        &body
    };
    let _ = stream.write_all(body);
}

fn request(socket: &mut TcpStream) -> Request {
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap().to_owned();
    let path = parts.next().unwrap().to_owned();
    let mut headers = BTreeMap::new();
    loop {
        line.clear();
        socket.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        let (key, value) = line.split_once(':').unwrap();
        headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
    }
    let length = headers
        .get("content-length")
        .map_or(0, |len| len.parse::<usize>().unwrap());
    let mut body = vec![0; length];
    socket.read_exact(&mut body).unwrap();
    Request {
        method,
        path,
        headers,
        body,
    }
}

impl ServerState {
    fn insert(&mut self, path: &str, data: Option<Vec<u8>>) {
        self.sequence += 1;
        self.nodes.insert(
            path.to_owned(),
            Resource {
                data,
                etag: self.sequence,
                token: None,
            },
        );
    }

    fn etag(&self, path: &str) -> String {
        format!("\"{}\"", self.nodes[path].etag)
    }

    fn lock_response(&self, token: &str) -> Response {
        let body = format!(
            "<d:prop xmlns:d=\"DAV:\"><d:lockdiscovery><d:activelock><d:lockscope><d:exclusive/></d:lockscope><d:locktype><d:write/></d:locktype><d:timeout>Second-35</d:timeout><d:locktoken><d:href>{token}</d:href></d:locktoken></d:activelock></d:lockdiscovery></d:prop>"
        );
        (
            200,
            vec![("Lock-Token", format!("<{token}>"))],
            body.into_bytes(),
        )
    }

    fn list(&self, request: &Request) -> Response {
        let mut body =
            String::from("<d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">");
        let target = &request.path;
        let depth_one = request.headers.get("depth").is_some_and(|v| v == "1");
        for (path, node) in &self.nodes {
            if path != target
                && !(depth_one
                    && path
                        .strip_prefix(target)
                        .and_then(|s| s.strip_prefix('/'))
                        .is_some_and(|s| !s.contains('/')))
            {
                continue;
            }
            let (kind, length) = match &node.data {
                Some(data) => (
                    "",
                    format!("<d:getcontentlength>{}</d:getcontentlength>", data.len()),
                ),
                None => ("<d:collection/>", String::new()),
            };
            let etag = self.etag(path);
            let etag = if self.root == GENERIC_ROOT {
                etag.trim_matches('"')
            } else {
                &etag
            };
            let id = node.etag;
            body.push_str(&format!("<d:response><d:href>{path}</d:href><d:propstat><d:prop><d:resourcetype>{kind}</d:resourcetype>{length}<d:getlastmodified>{LAST_MODIFIED}</d:getlastmodified><d:getetag>{etag}</d:getetag><oc:fileid>{id}</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"));
        }
        if self.corrupt_listing && depth_one {
            body.push_str("<d:response><d:href>/different-root</d:href><d:status>HTTP/1.1 403 Forbidden</d:status></d:response>");
        }
        body.push_str("</d:multistatus>");
        (207, Vec::new(), body.into_bytes())
    }

    fn search(&self, request: &Request) -> Response {
        assert_eq!(request.path, "/remote.php/dav/");
        let xml = std::str::from_utf8(&request.body).unwrap();
        let query = roxmltree::Document::parse(xml).unwrap();
        let field = |name| {
            query
                .descendants()
                .find(|node| node.has_tag_name(("DAV:", name)))
                .unwrap()
                .text()
                .unwrap()
        };
        assert_eq!(field("href"), "/files/owner");
        let id = field("literal").parse::<usize>().unwrap();
        let mut body =
            String::from("<d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">");
        for (path, node) in &self.nodes {
            if node.etag == id {
                body.push_str(&format!("<d:response><d:href>{path}/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><oc:fileid>{id}</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"));
            }
        }
        body.push_str("</d:multistatus>");
        (207, Vec::new(), body.into_bytes())
    }

    fn respond(&mut self, request: Request) -> Option<Response> {
        let target = &request.path;
        let root = self.root;
        let get = |header: &str| {
            request
                .headers
                .get(header)
                .map(String::as_str)
                .unwrap_or_default()
        };
        let exists = self.nodes.contains_key(target);
        if root == GENERIC_ROOT && get("authorization") != "Basic b3duZXI6Zml4dHVyZS1vbmx5" {
            return Some(status(401));
        }
        let response = match request.method.as_str() {
            "OPTIONS" if self.checksum_updates => (
                200,
                vec![("DAV", "1, 2, nextcloud-checksum-update".into())],
                Vec::new(),
            ),
            "OPTIONS" => status(405),
            "PATCH" if self.checksum_updates => {
                assert_eq!(get("x-recalculate-hash"), "sha256");
                let guard = &self.nodes[&format!("{root}/objects/kiste-v1/{GUARD}")];
                assert!(get("if").contains(guard.token.as_ref().unwrap()));
                self.checksum_requests.push(target.clone());
                if let Some(data) = self.nodes.get(target).and_then(|node| node.data.as_ref()) {
                    let checksum = hex::encode(Sha256::digest(data));
                    (
                        204,
                        vec![("OC-Checksum", format!("SHA256:{checksum}"))],
                        Vec::new(),
                    )
                } else {
                    status(404)
                }
            }
            "GET" if self.reject_chunk_get && target.contains("/objects/kiste-v1/chunks/") => {
                status(403)
            }
            "GET" if self.reject_whole_get && target.contains("/objects/kiste-v1/whole/") => {
                status(403)
            }
            "GET" => {
                if let Some(data) = self.nodes.get(target).and_then(|node| node.data.clone()) {
                    let etag = self.etag(target);
                    if !get("if-match").is_empty() && get("if-match") != etag {
                        return Some(status(412));
                    }
                    if self
                        .rewrite_after_get
                        .as_ref()
                        .is_some_and(|(path, _)| path == target)
                    {
                        assert_eq!(get("if-match"), etag);
                        let (_, bytes) = self.rewrite_after_get.take().unwrap();
                        self.insert(target, Some(bytes));
                    }
                    (200, vec![("ETag", etag)], data)
                } else {
                    status(404)
                }
            }
            "PROPFIND" if exists => self.list(&request),
            "PROPFIND" => status(404),
            "SEARCH" => self.search(&request),
            "MKCOL" if exists => status(405),
            "MKCOL" => {
                self.insert(target, None);
                status(201)
            }
            "PUT" if target.ends_with(STAMP) => {
                if matches!(self.locking, Locking::Real | Locking::Unfenced) {
                    let guard = &self.nodes[&format!("{root}/objects/kiste-v1/{GUARD}")];
                    assert!(get("if").contains(guard.token.as_ref().unwrap()));
                }
                self.insert(target, Some(request.body));
                status(if exists { 204 } else { 201 })
            }
            "PUT" if exists => status(412),
            "PUT" => {
                assert_eq!(get("if-none-match"), "*");
                self.insert(target, Some(request.body));
                status(201)
            }
            "MOVE" => {
                assert_eq!(get("overwrite"), "F");
                if matches!(self.locking, Locking::Real | Locking::Unfenced) {
                    let guard = &self.nodes[&format!("{root}/objects/kiste-v1/{GUARD}")];
                    assert!(get("if").contains(guard.token.as_ref().unwrap()));
                }
                if std::mem::take(&mut self.reject_move_once) {
                    self.locked_move_source = Some(target.clone());
                    return Some(status(423));
                }
                if let Some(source) = self.locked_move_source.take() {
                    assert_eq!(target, &source, "reuse the verified staging resource");
                }
                let destination = url::Url::parse(get("destination")).unwrap();
                if self.nodes.contains_key(destination.path()) {
                    status(412)
                } else {
                    let entry = self.nodes.remove(target).unwrap();
                    self.nodes.insert(destination.path().to_owned(), entry);
                    status(201)
                }
            }
            "LOCK" => {
                self.lock_count += 1;
                match self.locking {
                    Locking::Unsupported => status(405),
                    Locking::Fake => status(200),
                    Locking::Forbidden => status(403),
                    Locking::Real | Locking::Unfenced if !exists => status(412),
                    Locking::Real | Locking::Unfenced => {
                        let node = &self.nodes[target];
                        if let Some(token) = &node.token {
                            if request.body.is_empty() && get("if") == format!("(<{token}>)") {
                                self.refresh_count += 1;
                                self.lock_response(token)
                            } else {
                                status(423)
                            }
                        } else if get("if-match") == "*" || get("if-match") == self.etag(target) {
                            self.sequence += 1;
                            let token = format!("opaquelocktoken:fixture-{}", self.sequence);
                            let node = self.nodes.get_mut(target).unwrap();
                            node.token = Some(token.clone());
                            node.etag = self.sequence;
                            self.lock_response(&token)
                        } else {
                            status(412)
                        }
                    }
                }
            }
            "UNLOCK" if exists => {
                let node = self.nodes.get_mut(target).unwrap();
                if node
                    .token
                    .as_ref()
                    .is_some_and(|token| get("lock-token") == format!("<{token}>"))
                {
                    node.token = None;
                    status(204)
                } else {
                    status(412)
                }
            }
            "UNLOCK" => status(404),
            "DELETE"
                if target.contains("/objects/kiste-v1/tmp/")
                    && get("if-match").is_empty()
                    && self
                        .nodes
                        .get(target)
                        .is_some_and(|node| node.token.is_none()) =>
            {
                // A publisher can clean up its own unused staging resource.
                self.nodes.remove(target);
                status(204)
            }
            "DELETE" if exists => {
                assert_eq!(get("if-match"), self.etag(target));
                if target.contains("/objects/kiste-v1/tmp/") {
                    if self.locking == Locking::Real {
                        let guard = &self.nodes[&format!("{root}/objects/kiste-v1/{GUARD}")];
                        let candidate = &self.nodes[target];
                        assert!(get("if").contains(candidate.token.as_ref().unwrap()));
                        if !get("if").contains(guard.token.as_ref().unwrap()) {
                            return Some(status(412));
                        }
                    }
                    self.nodes.remove(target);
                    return Some(status(204));
                }
                if self.locking == Locking::Real {
                    let guard = &self.nodes[&format!("{root}/objects/kiste-v1/{GUARD}")];
                    let candidate = &self.nodes[target];
                    assert!(get("if").contains(guard.token.as_ref().unwrap()));
                    assert!(get("if").contains(candidate.token.as_ref().unwrap()));
                    if let Some((new_root, bytes)) = self.expired_request.take() {
                        for node in self.nodes.values_mut() {
                            node.token = None;
                        }
                        fs::write(new_root, bytes).unwrap();
                        return Some(status(412));
                    }
                    if self.intervening_add {
                        self.intervening_add = false;
                        for node in self.nodes.values_mut() {
                            node.token = None;
                        }
                        let stamp = uuid::Uuid::new_v4().to_string().into_bytes();
                        self.insert(&format!("{root}/objects/kiste-v1/{STAMP}"), Some(stamp));
                        return Some(status(412));
                    }
                    if std::mem::take(&mut self.reject_delete_once) {
                        return Some(status(423));
                    }
                    self.guarded_deletes += 1;
                }
                self.nodes.remove(target);
                self.successful_deletes.push(target.clone());
                if self.drop_delete_response {
                    self.drop_delete_response = false;
                    return None;
                }
                status(204)
            }
            "DELETE" => status(404),
            _ => panic!("unexpected request: {} {target}", request.method),
        };
        Some(response)
    }
}

impl Server {
    fn new(locking: Locking, root: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut initial = ServerState {
            nodes: BTreeMap::new(),
            root,
            sequence: 0,
            locking,
            drop_delete_response: false,
            reject_delete_once: false,
            corrupt_listing: false,
            reject_chunk_get: false,
            reject_whole_get: false,
            checksum_updates: false,
            checksum_requests: Vec::new(),
            truncate_get: None,
            hold_first: None,
            overlapping_transfers: false,
            reject_move_once: false,
            locked_move_source: None,
            rewrite_after_get: None,
            expired_request: None,
            intervening_add: false,
            lock_count: 0,
            refresh_count: 0,
            successful_deletes: Vec::new(),
            guarded_deletes: 0,
        };
        initial.insert(root, None);
        let state = Arc::new(Mutex::new(initial));
        let stop = Arc::new(AtomicBool::new(false));
        let server_state = state.clone();
        let server_stop = stop.clone();
        let thread = thread::spawn(move || {
            let mut pending: Option<(TcpStream, Response, Instant, TransferProbe)> = None;
            while !server_stop.load(Ordering::Relaxed) {
                if pending
                    .as_ref()
                    .is_some_and(|(_, _, since, _)| since.elapsed() > Duration::from_secs(3))
                {
                    let (stream, response, _, _) = pending.take().unwrap();
                    send_response(stream, response, false);
                }
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(err) => panic!("{err}"),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let request = request(&mut stream);
                let mut state = server_state.lock().unwrap();
                let truncate = request.method == "GET"
                    && state
                        .truncate_get
                        .as_mut()
                        .is_some_and(|(path, remaining)| {
                            if *path == request.path && *remaining != 0 {
                                *remaining -= 1;
                                true
                            } else {
                                false
                            }
                        });
                let probe = match request.method.as_str() {
                    "PUT" if request.path.contains("/objects/kiste-v1/tmp/") => {
                        Some(TransferProbe::StagedPut)
                    }
                    "GET" if request.path.contains("/objects/kiste-v1/chunks/") => {
                        Some(TransferProbe::ChunkGet)
                    }
                    _ => None,
                };
                let hold = probe.filter(|probe| state.hold_first == Some(*probe));
                if hold.is_some() {
                    state.hold_first = None;
                }
                let response = state.respond(request);
                let overlap = pending
                    .as_ref()
                    .is_some_and(|(_, _, _, held)| probe == Some(*held));
                state.overlapping_transfers |= overlap;
                drop(state);
                if overlap {
                    let (stream, response, _, _) = pending.take().unwrap();
                    send_response(stream, response, false);
                }
                if let Some(response) = response {
                    if let Some(hold) = hold {
                        pending = Some((stream, response, Instant::now(), hold));
                    } else {
                        send_response(stream, response, truncate);
                    }
                }
            }
        });
        Self {
            url,
            state,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    history: PathBuf,
    state: PathBuf,
    server: Server,
    webdav: bool,
}

impl Fixture {
    fn new(mode: Locking) -> Self {
        Self::initialize(mode, false)
    }

    fn initialize(mode: Locking, webdav: bool) -> Self {
        let server = Server::new(mode, if webdav { GENERIC_ROOT } else { ROOT });
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let history = tmp.path().join("history");
        let state = tmp.path().join("state");
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::create_dir(&history).unwrap();
        let fixture = Self {
            _tmp: tmp,
            root,
            history,
            state,
            server,
            webdav,
        };
        if webdav {
            fixture.ok(&[
                "init",
                "webdav",
                "--url",
                &format!("{}{GENERIC_ROOT}/", fixture.server.url),
            ]);
        } else {
            fixture.ok(&[
                "init",
                "nextcloud",
                "--server",
                &fixture.server.url,
                "--remote-directory",
                "Shared assets",
            ]);
        }
        fixture
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kiste"));
        cmd.current_dir(&self.root)
            .env("XDG_CACHE_HOME", self.state.join("cache"))
            .env("XDG_DATA_HOME", self.state.join("data"))
            .env("LOCALAPPDATA", &self.state)
            .env("APPDATA", &self.state)
            .args(["--allow-local-http", "--non-interactive", "--trust-store"]);
        cmd
    }

    fn start(&self, args: &[&str]) -> Child {
        let mut child = self
            .command()
            .arg("--credentials-stdin")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let credentials = if self.webdav {
            serde_json::json!({"username": "owner", "password": "fixture-only"})
        } else {
            serde_json::json!({
                "server": self.server.url, "loginName": "owner", "appPassword": "fixture-only", "uid": "owner",
            })
        };
        // Local commands can exit without reading stdin.
        let _ = serde_json::to_writer(child.stdin.take().unwrap(), &credentials);
        child
    }

    fn kiste(&self, args: &[&str]) -> Output {
        self.start(args).wait_with_output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Output {
        let output = self.kiste(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn add_and_remove_orphan(&self) {
        fs::write(self.root.join("assets/live"), b"shared and historical").unwrap();
        self.ok(&["add", "--to-remote", "assets/live"]);
        fs::copy(self.root.join("kiste.ncl"), self.history.join("kiste.ncl")).unwrap();
        fs::copy(
            self.root.join("kiste.lock"),
            self.history.join("kiste.lock"),
        )
        .unwrap();
        fs::write(self.root.join("assets/orphan"), b"gone from history").unwrap();
        self.ok(&["add", "--to-remote", "assets/orphan"]);
        fs::copy(self.root.join("kiste.lock"), self.history.join("both.lock")).unwrap();
        self.ok(&["rm", "assets/live", "assets/orphan"]);
    }

    fn gc(&self, extra: &[&str]) -> Output {
        let lock = self.history.join(Path::new("kiste.lock"));
        let mut args = vec![
            "gc",
            "--remote",
            "--root",
            lock.to_str().unwrap(),
            "--execute",
            "--maintenance",
        ];
        args.extend_from_slice(extra);
        self.kiste(&args)
    }
}

#[test]
fn abandoned_delete_response_reacquires_locks_and_replans() {
    let fixture = Fixture::new(Locking::Real);
    fixture.add_and_remove_orphan();
    let other_namespace = format!("{ROOT}/objects/v1");
    let other_object = format!("{other_namespace}/chunks/00/{}", "0".repeat(62));
    {
        let mut server = fixture.server.state.lock().unwrap();
        server.insert(&other_namespace, None);
        server.insert(&format!("{other_namespace}/chunks"), None);
        server.insert(&format!("{other_namespace}/chunks/00"), None);
        server.insert(&other_object, Some(b"another store's object".to_vec()));
        server.drop_delete_response = true;
    }
    let result = fixture.gc(&[]);
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{error}");
    assert!(error.contains("fresh lock and mark phase"), "{error}");
    let state = fixture.server.state.lock().unwrap();
    assert!(state.nodes.contains_key(&other_object));
    assert_eq!(state.successful_deletes.len(), 2);
    assert!(state.successful_deletes[0].contains("/objects/kiste-v1/files/"));
    assert!(state.successful_deletes[1].contains("/objects/kiste-v1/chunks/"));
    assert_eq!(state.guarded_deletes, 2);
    assert!(state.refresh_count > 0);
    assert!(state.nodes.values().all(|node| node.token.is_none()));
    assert_eq!(
        state
            .nodes
            .iter()
            .filter(|(key, node)| key.contains("/objects/kiste-v1/files/") && node.data.is_some())
            .count(),
        1
    );
    assert_eq!(
        state
            .nodes
            .iter()
            .filter(|(key, node)| key.contains("/objects/kiste-v1/chunks/") && node.data.is_some())
            .count(),
        1
    );
}

#[test]
fn gc_retries_a_busy_delete_with_both_server_locks() {
    let fixture = Fixture::new(Locking::Real);
    fixture.add_and_remove_orphan();
    fixture.server.state.lock().unwrap().reject_delete_once = true;

    let result = fixture.gc(&[]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    assert!(
        stderr.contains("waiting for a WebDAV resource lock"),
        "{stderr}"
    );
    assert!(!stderr.contains("fresh lock and mark phase"), "{stderr}");

    let state = fixture.server.state.lock().unwrap();
    assert_eq!(state.successful_deletes.len(), 2);
    assert_eq!(state.guarded_deletes, 2);
    assert!(state.nodes.values().all(|node| node.token.is_none()));
}

#[test]
fn unsupported_and_fake_locks_require_the_override() {
    for mode in [Locking::Unsupported, Locking::Fake, Locking::Unfenced] {
        let fixture = Fixture::new(mode);
        fixture.add_and_remove_orphan();
        let result = fixture.gc(&[]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("--allow-unlocked"));
        assert!(
            fixture
                .server
                .state
                .lock()
                .unwrap()
                .successful_deletes
                .is_empty()
        );
        let result = fixture.gc(&["--allow-unlocked"]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let state = fixture.server.state.lock().unwrap();
        assert_eq!(state.successful_deletes.len(), 2);
        assert_eq!(state.guarded_deletes, 0);
        assert!(state.lock_count >= 4);
    }
}

#[test]
fn lock_permission_errors_and_incomplete_listings_fail_closed() {
    let fixture = Fixture::new(Locking::Real);
    fixture.add_and_remove_orphan();
    fixture.server.state.lock().unwrap().locking = Locking::Forbidden;
    let result = fixture.gc(&["--allow-unlocked"]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("HTTP 403"));
    {
        let mut state = fixture.server.state.lock().unwrap();
        assert!(state.successful_deletes.is_empty());
        state.locking = Locking::Real;
        state.corrupt_listing = true;
    }
    let result = fixture.gc(&[]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("failed resource"));
    assert!(
        fixture
            .server
            .state
            .lock()
            .unwrap()
            .successful_deletes
            .is_empty()
    );
}

#[test]
fn rejected_stale_delete_rechecks_roots_published_during_disconnection() {
    let fixture = Fixture::new(Locking::Real);
    fixture.add_and_remove_orphan();
    let newly_retained = fs::read(fixture.history.join("both.lock")).unwrap();
    fixture.server.state.lock().unwrap().expired_request =
        Some((fixture.history.join("kiste.lock"), newly_retained));
    let result = fixture.gc(&[]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    assert!(
        stderr.contains("WebDAV rejected an expired lock"),
        "{stderr}"
    );
    let state = fixture.server.state.lock().unwrap();
    assert!(state.expired_request.is_none());
    assert!(state.successful_deletes.is_empty());
    assert!(state.nodes.values().all(|node| node.token.is_none()));
}

#[test]
fn intervening_publication_requires_a_fresh_retention_scope() {
    let fixture = Fixture::new(Locking::Real);
    fixture.add_and_remove_orphan();
    fixture.server.state.lock().unwrap().intervening_add = true;
    let result = fixture.gc(&[]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success(), "{stderr}");
    assert!(stderr.contains("refresh all retention roots"), "{stderr}");
    let state = fixture.server.state.lock().unwrap();
    assert!(!state.intervening_add);
    assert!(state.successful_deletes.is_empty());
    assert!(state.nodes.values().all(|node| node.token.is_none()));
}

#[test]
fn pinned_nextcloud_folder_rejects_other_mounts_and_retains_legacy_history() {
    let fixture = Fixture::new(Locking::Real);
    fixture.add_and_remove_orphan();
    let discovered = fixture.ok(&["folder-id"]);
    let id = std::str::from_utf8(&discovered.stdout).unwrap().trim();
    let config = fixture.root.join("kiste.ncl");
    let legacy = fs::read_to_string(&config).unwrap();
    let pinned = legacy.replace(
        "    directory =",
        &format!("    file_id = \"{id}\",\n    directory ="),
    );
    fs::write(&config, &pinned).unwrap();
    fixture.ok(&["verify", "--remote"]);
    fixture.ok(&["--directory", "Shared assets", "verify", "--remote"]);
    fixture
        .server
        .state
        .lock()
        .unwrap()
        .insert("/remote.php/dav/files/owner/Other", None);
    let wrong_mount = fixture.kiste(&["--directory", "Other", "verify", "--remote"]);
    assert!(!wrong_mount.status.success());
    assert!(String::from_utf8_lossy(&wrong_mount.stderr).contains("does not match file_id"));

    let output = fixture.gc(&[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let state = fixture.server.state.lock().unwrap();
    assert_eq!(state.successful_deletes.len(), 2);
    assert_eq!(state.guarded_deletes, 2);
}

#[cfg(target_os = "linux")]
#[test]
fn uses_and_removes_a_private_credential_file_without_a_vault() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new(Locking::Real);
    let directory = fixture.state.join("data/kiste/credentials");
    let server = format!("{}/", fixture.server.url);
    let path = directory.join(hex::encode(Sha256::digest(server.as_bytes())));
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let credential = serde_json::json!({
        "server": server, "loginName": "owner", "appPassword": "fixture-only", "uid": "owner",
    });
    fs::write(&path, serde_json::to_vec(&credential).unwrap()).unwrap();
    let run = |command| {
        fixture
            .command()
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null/no-bus")
            .arg(command)
            .output()
            .unwrap()
    };
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let exposed = run("folder-id");
    assert!(!exposed.status.success());
    assert!(
        String::from_utf8_lossy(&exposed.stderr).contains("expected a private credential file")
    );

    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let authenticated = run("folder-id");
    assert!(
        authenticated.status.success(),
        "{}",
        String::from_utf8_lossy(&authenticated.stderr)
    );
    assert_eq!(authenticated.stdout, b"1\n");
    assert!(run("logout").status.success());
    assert!(!path.exists());

    let logged_out = run("folder-id");
    assert!(!logged_out.status.success());
    assert!(String::from_utf8_lossy(&logged_out.stderr).contains("no Nextcloud credential"));
}

#[test]
fn enrolls_existing_nextcloud_files_and_syncs_from_published_objects() {
    let fixture = Fixture::new(Locking::Real);
    let folder = format!("{ROOT}/Legacy%20Packs");
    let archive = format!("{folder}/map%20pack.zip");
    let raw = b"PK\x03\x04fixture archive";
    {
        let mut server = fixture.server.state.lock().unwrap();
        server.insert(&folder, None);
        server.insert(&archive, Some(raw.to_vec()));
        server.insert(&format!("{ROOT}/empty.txt"), Some(Vec::new()));
    }
    fixture.ok(&["enroll"]);
    let lock = fs::read(fixture.root.join("kiste.lock")).unwrap();
    assert!(
        !fixture
            .root
            .join("assets/Legacy Packs/map pack.zip")
            .exists()
    );
    fixture.ok(&["enroll"]);
    assert_eq!(fs::read(fixture.root.join("kiste.lock")).unwrap(), lock);

    fixture.ok(&["enroll", "Legacy Packs", "--into", "assets/copy"]);
    {
        let mut server = fixture.server.state.lock().unwrap();
        assert_eq!(server.nodes[&archive].data.as_deref(), Some(raw.as_slice()));
        assert!(server.nodes.values().all(|node| node.token.is_none()));
        server.nodes.remove(&archive);
        server.nodes.remove(&format!("{ROOT}/empty.txt"));
    }
    fixture.ok(&["gc", "--local", "--execute"]);
    fixture.ok(&["sync"]);
    assert_eq!(
        fs::read(fixture.root.join("assets/Legacy Packs/map pack.zip")).unwrap(),
        raw
    );
    assert_eq!(
        fs::read(fixture.root.join("assets/copy/map pack.zip")).unwrap(),
        raw
    );
    assert!(
        fs::read(fixture.root.join("assets/empty.txt"))
            .unwrap()
            .is_empty()
    );
    assert!(!fixture.root.join("assets/objects").exists());
}

#[test]
fn generic_webdav_enrolls_publishes_and_collects_only_managed_objects() {
    let fixture = Fixture::initialize(Locking::Real, true);
    let source = format!("{GENERIC_ROOT}/original.txt");
    let original = b"original data in the collection";
    fixture
        .server
        .state
        .lock()
        .unwrap()
        .insert(&source, Some(original.to_vec()));
    fixture.ok(&["enroll"]);
    fixture.ok(&["sync"]);
    assert_eq!(
        fs::read(fixture.root.join("assets/original.txt")).unwrap(),
        original
    );

    let replacement = fixture.root.join("assets/replacement.txt");
    fs::write(&replacement, b"new managed data").unwrap();
    fixture.ok(&["add", "--to-remote", "assets/replacement.txt"]);
    fixture.ok(&["rm", "assets/original.txt"]);
    fixture.ok(&[
        "gc",
        "--remote",
        "--root",
        "kiste.lock",
        "--execute",
        "--maintenance",
    ]);
    {
        let server = fixture.server.state.lock().unwrap();
        assert_eq!(
            server.nodes[&source].data.as_deref(),
            Some(original.as_slice())
        );
        assert_eq!(server.guarded_deletes, 2);
    }
    fixture.ok(&["gc", "--local", "--execute"]);
    fs::remove_file(&replacement).unwrap();
    fixture.ok(&["sync", "--restore-missing"]);
    assert_eq!(fs::read(replacement).unwrap(), b"new managed data");
}

#[test]
fn whole_files_share_raw_webdav_objects_and_survive_gc_and_restore() {
    let fixture = Fixture::initialize(Locking::Real, true);
    let config = fixture.root.join("kiste.ncl");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        text.replacen(
            "version = 1,",
            "version = 1, whole_file_extensions = [\"png\"],",
            1,
        ),
    )
    .unwrap();
    let image = b"image bytes\x00\xff";
    let first = fixture.root.join("assets/first.PNG");
    let second = fixture.root.join("assets/second.png");
    fs::write(&first, image).unwrap();
    fs::write(&second, image).unwrap();
    fs::write(fixture.root.join("assets/notes"), b"chunked notes").unwrap();
    fixture.ok(&["add", "assets"]);
    let lock = fs::read_to_string(fixture.root.join("kiste.lock")).unwrap();
    assert!(lock.contains("\"version\": 2"));
    assert_eq!(lock.matches("whole:sha256:").count(), 2);
    let usage = fixture.ok(&["du", "--offline"]);
    assert!(String::from_utf8_lossy(&usage.stdout).contains("Unique raw objects"));
    fixture.ok(&["gc", "--local", "--execute"]);
    fixture.ok(&["push"]);
    let orphan = fixture.root.join("assets/orphan.png");
    fs::write(orphan, b"unreferenced whole object").unwrap();
    fixture.ok(&["add", "--to-remote", "assets/orphan.png"]);
    fixture.ok(&["rm", "assets/orphan.png"]);
    let whole_path = {
        let mut server = fixture.server.state.lock().unwrap();
        let path = server
            .nodes
            .iter()
            .find(|(path, resource)| {
                path.contains("/objects/kiste-v1/whole/")
                    && resource.data.as_deref() == Some(image.as_slice())
            })
            .unwrap()
            .0
            .clone();
        server.truncate_get = Some((path.clone(), 1));
        path
    };
    let preview = fixture.ok(&["gc", "--remote", "--root", "kiste.lock"]);
    assert!(
        String::from_utf8_lossy(&preview.stderr).contains("retrying interrupted whole-file read")
    );
    assert!(
        fixture
            .server
            .state
            .lock()
            .unwrap()
            .successful_deletes
            .is_empty()
    );
    fixture.ok(&[
        "gc",
        "--remote",
        "--root",
        "kiste.lock",
        "--execute",
        "--maintenance",
    ]);
    {
        let server = fixture.server.state.lock().unwrap();
        let blobs: Vec<_> = server
            .nodes
            .iter()
            .filter(|(name, _)| name.contains("/objects/kiste-v1/whole/"))
            .filter_map(|(_, resource)| resource.data.as_deref())
            .collect();
        assert_eq!(blobs, [image.as_slice()]);
        assert_eq!(server.guarded_deletes, 1);
    }
    fixture.ok(&["gc", "--local", "--execute"]);
    fs::remove_file(&first).unwrap();
    fs::remove_file(&second).unwrap();
    fixture.server.state.lock().unwrap().truncate_get = Some((whole_path.clone(), 1));
    let sync = fixture.ok(&["sync", "--restore-missing"]);
    assert!(String::from_utf8_lossy(&sync.stderr).contains("retrying interrupted whole-file read"));
    assert_eq!(fs::read(&first).unwrap(), image);
    assert_eq!(fs::read(&second).unwrap(), image);
    fixture.server.state.lock().unwrap().truncate_get = Some((whole_path, 1));
    let push = fixture.ok(&["push"]);
    assert!(String::from_utf8_lossy(&push.stderr).contains("retrying interrupted whole-file read"));
    fixture.ok(&["verify", "--remote"]);
    fixture.ok(&["du"]);
    fixture.ok(&["unprotect", "assets/first.PNG"]);
    fs::write(first, b"edited").unwrap();
    assert_eq!(fs::read(second).unwrap(), image);
}

#[test]
fn du_reports_unpublished_files_without_credentials() {
    let fixture = Fixture::new(Locking::Real);
    fs::write(fixture.root.join("assets/map"), b"unpublished").unwrap();
    fixture.ok(&["add", "assets/map"]);
    let output = fixture.command().arg("du").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, fixture.ok(&["du", "--offline"]).stdout);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Referenced files           11 B"));
}

#[test]
fn push_uses_server_checksums_and_can_skip_existing_verification() {
    let fixture = Fixture::new(Locking::Real);
    let config = fixture.root.join("kiste.ncl");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        text.replacen(
            "version = 1,",
            "version = 1, whole_file_extensions = [\"png\"],",
            1,
        ),
    )
    .unwrap();
    let raw = b"existing chunk";
    fs::write(fixture.root.join("assets/note"), raw).unwrap();
    fs::write(fixture.root.join("assets/map.png"), b"good image").unwrap();
    fixture.ok(&["add", "--to-remote", "assets"]);
    {
        let mut server = fixture.server.state.lock().unwrap();
        server.checksum_updates = true;
        server.reject_chunk_get = true;
        server.reject_whole_get = true;
    }

    fixture.ok(&["push"]);
    let chunk_path = {
        let mut server = fixture.server.state.lock().unwrap();
        assert_eq!(server.checksum_requests.len(), 2);
        let chunk = server
            .checksum_requests
            .iter()
            .find(|path| path.contains("/chunks/"))
            .unwrap()
            .clone();
        let whole = server
            .checksum_requests
            .iter()
            .find(|path| path.contains("/whole/"))
            .unwrap()
            .clone();
        server.insert(&whole, Some(b"evil image".to_vec()));
        chunk
    };
    let invalid = fixture.kiste(&["push"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("SHA-256 or size mismatch"));
    let before_skip = fixture.server.state.lock().unwrap().checksum_requests.len();

    fs::write(fixture.root.join("assets/new"), b"new object").unwrap();
    fixture.ok(&["add", "assets/new"]);
    fixture.ok(&["push", "--skip-verify-existing"]);
    {
        let mut server = fixture.server.state.lock().unwrap();
        assert_eq!(server.checksum_requests.len(), before_skip);
        let whole = server
            .checksum_requests
            .iter()
            .find(|path| path.contains("/whole/"))
            .unwrap()
            .clone();
        server.insert(&whole, Some(b"good image".to_vec()));

        // Another Kiste client can have stored the same raw chunk in a different encoding.
        let mut reencoded = vec![1];
        reencoded.extend(zstd::bulk::compress(raw, 3).unwrap());
        server.insert(&chunk_path, Some(reencoded));
        server.reject_chunk_get = false;
        server.truncate_get = Some((chunk_path.clone(), 1));
    }
    fixture.ok(&["push"]);
    {
        let mut server = fixture.server.state.lock().unwrap();
        assert_eq!(server.truncate_get, Some((chunk_path.clone(), 0)));
        server.nodes.remove(&chunk_path);
    }
    let missing = fixture.kiste(&["push", "--skip-verify-existing"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("missing remote chunk"));
}

#[test]
fn push_verifies_saved_files_in_parallel() {
    let fixture = Fixture::new(Locking::Real);
    fs::write(fixture.root.join("assets/a"), b"first asset").unwrap();
    fs::write(fixture.root.join("assets/b"), b"another asset").unwrap();
    fixture.ok(&["add", "--to-remote", "assets"]);
    let lockfile = fixture.root.join("kiste.lock");
    let pinned = fs::read(&lockfile).unwrap();
    fixture.server.state.lock().unwrap().hold_first = Some(TransferProbe::ChunkGet);

    fixture.ok(&["push", "--jobs", "2"]);

    let server = fixture.server.state.lock().unwrap();
    assert!(server.overlapping_transfers);
    assert!(server.nodes.values().all(|node| node.token.is_none()));
    assert_eq!(fs::read(lockfile).unwrap(), pinned);
}

#[test]
fn push_publishes_files_with_shared_chunks_in_parallel() {
    let fixture = Fixture::new(Locking::Real);
    let config = fixture.root.join("kiste.ncl");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        text.replace("\"1 MiB\"", "\"1 KiB\"")
            .replace("\"4 MiB\"", "\"1 KiB\"")
            .replace("\"16 MiB\"", "\"1 KiB\""),
    )
    .unwrap();
    let shared = vec![42; 1024];
    for (name, suffix) in [("a", b'a'), ("b", b'b')] {
        let mut data = shared.clone();
        data.push(suffix);
        fs::write(fixture.root.join("assets").join(name), data).unwrap();
    }
    fixture.ok(&["add", "assets"]);
    let lockfile = fixture.root.join("kiste.lock");
    let pinned = fs::read(&lockfile).unwrap();
    fixture.server.state.lock().unwrap().hold_first = Some(TransferProbe::StagedPut);

    fixture.ok(&["push", "--jobs", "2"]);
    fixture.ok(&["verify", "--remote"]);

    let server = fixture.server.state.lock().unwrap();
    assert!(server.overlapping_transfers);
    assert!(server.nodes.values().all(|node| node.token.is_none()));
    assert!(
        server.nodes.iter().all(|(path, node)| {
            node.data.is_none() || !path.contains("/objects/kiste-v1/tmp/")
        })
    );
    let chunks = server
        .nodes
        .iter()
        .filter(|(path, node)| path.contains("/objects/kiste-v1/chunks/") && node.data.is_some());
    assert_eq!(chunks.count(), 3);
    assert_eq!(fs::read(lockfile).unwrap(), pinned);
}

#[test]
fn push_retries_a_truncated_chunk_during_verification() {
    let fixture = Fixture::new(Locking::Real);
    fs::write(fixture.root.join("assets/map"), b"published asset").unwrap();
    fixture.ok(&["add", "--to-remote", "assets/map"]);
    let chunk = {
        let mut server = fixture.server.state.lock().unwrap();
        let path = server
            .nodes
            .iter()
            .find(|(path, node)| path.contains("/objects/kiste-v1/chunks/") && node.data.is_some())
            .unwrap()
            .0
            .clone();
        server.truncate_get = Some((path.clone(), 1));
        path
    };

    fixture.ok(&["push"]);

    let server = fixture.server.state.lock().unwrap();
    assert_eq!(server.truncate_get, Some((chunk, 0)));
    assert!(server.nodes.values().all(|node| node.token.is_none()));
}

#[cfg(unix)]
#[test]
fn ctrl_c_during_push_releases_the_store_lock() {
    let fixture = Fixture::new(Locking::Real);
    fs::write(fixture.root.join("assets/map"), b"recorded asset").unwrap();
    fixture.ok(&["add", "--to-remote", "assets"]);
    let lockfile = fixture.root.join("kiste.lock");
    let pinned = fs::read(&lockfile).unwrap();
    fixture.server.state.lock().unwrap().hold_first = Some(TransferProbe::ChunkGet);
    let child = fixture.start(&["push"]);

    let deadline = Instant::now() + Duration::from_secs(5);
    while fixture.server.state.lock().unwrap().hold_first.is_some() {
        assert!(
            Instant::now() < deadline,
            "push never started reading chunks"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        Command::new("sh")
            .args(["-c", "kill -INT \"$1\"", "kill", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("push interrupted"));
    assert_eq!(fs::read(lockfile).unwrap(), pinned);
    assert!(
        fixture
            .server
            .state
            .lock()
            .unwrap()
            .nodes
            .values()
            .all(|node| node.token.is_none())
    );
    fixture.ok(&["push"]);
}

#[test]
fn push_retries_a_locked_move_using_the_same_staging_object() {
    let fixture = Fixture::new(Locking::Real);
    let path = fixture.root.join("assets/map");
    fs::write(&path, b"original data").unwrap();
    fixture.ok(&["add", "assets/map"]);
    fixture.server.state.lock().unwrap().reject_move_once = true;
    fixture.ok(&["push"]);
    let server = fixture.server.state.lock().unwrap();
    assert!(!server.reject_move_once);
    assert!(server.locked_move_source.is_none());
    assert!(
        server
            .nodes
            .iter()
            .all(|(path, node)| node.data.is_none() || !path.contains("/objects/kiste-v1/tmp/"))
    );
    drop(server);
    fixture.ok(&["verify", "--remote"]);
}

#[test]
fn add_is_local_and_push_uses_locked_bytes_after_cache_pruning() {
    let fixture = Fixture::new(Locking::Real);
    let published = fixture.root.join("assets/published");
    fs::write(&published, b"published earlier").unwrap();
    fixture.ok(&["add", "--to-remote", "assets/published"]);
    let (sequence, locks) = {
        let server = fixture.server.state.lock().unwrap();
        (server.sequence, server.lock_count)
    };

    let pending = fixture.root.join("assets/pending");
    fs::write(&pending, b"locked bytes").unwrap();
    let added = fixture
        .command()
        .args(["add", "assets/pending"])
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let pinned = fs::read(fixture.root.join("kiste.lock")).unwrap();
    {
        let server = fixture.server.state.lock().unwrap();
        assert_eq!((server.sequence, server.lock_count), (sequence, locks));
    }

    fs::write(&pending, b"later local edit").unwrap();
    fixture.ok(&["gc", "--local", "--execute"]);
    let report = fixture.kiste(&["du", "--offline"]);
    assert!(
        !report.status.success(),
        "the published file should be pruned"
    );
    let report = String::from_utf8(fixture.ok(&["du"]).stdout).unwrap();
    assert_eq!(
        report,
        "Referenced files           29 B\nUnique raw chunks          29 B (0.0%)\nStored chunks              31 B (+6.9%)\n"
    );
    fixture.ok(&["push"]);
    assert_eq!(fs::read(fixture.root.join("kiste.lock")).unwrap(), pinned);
    assert_eq!(fs::read(&pending).unwrap(), b"later local edit");
    fixture.ok(&["gc", "--local", "--execute"]);
    assert!(!fixture.kiste(&["du", "--offline"]).status.success());
    fs::remove_file(&pending).unwrap();
    fixture.ok(&["sync", "--restore-missing"]);
    assert_eq!(fs::read(pending).unwrap(), b"locked bytes");
}

#[test]
fn du_reads_webdav_sizes_without_downloading_chunks() {
    let fixture = Fixture::new(Locking::Real);
    fs::write(fixture.root.join("assets/world"), [b'a'; 128]).unwrap();
    fixture.ok(&["add", "--to-remote", "assets"]);
    let mut server = fixture.server.state.lock().unwrap();
    server.reject_chunk_get = true;
    let (path, size) = server
        .nodes
        .iter()
        .filter(|(path, _)| path.contains("/objects/kiste-v1/chunks/"))
        .find_map(|(path, resource)| {
            resource
                .data
                .as_ref()
                .map(|data| (path.clone(), data.len()))
        })
        .unwrap();
    drop(server);
    fixture.ok(&["gc", "--local", "--execute"]);
    let output = fixture.ok(&["du"]);
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(report.contains("128 B (0.0%)"));
    assert!(report.contains(&format!("{size} B (-")));
    fixture.server.state.lock().unwrap().nodes.remove(&path);
    let output = fixture.kiste(&["du"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing stored chunk"));
}

#[test]
fn enrollment_refuses_changes_to_the_source_or_conflicts_with_the_lockfile() {
    let fixture = Fixture::new(Locking::Real);
    let file = format!("{ROOT}/map.zip");
    let lockfile = fixture.root.join("kiste.lock");
    let empty_lock = fs::read(&lockfile).unwrap();
    {
        let mut server = fixture.server.state.lock().unwrap();
        server.insert(&file, Some(b"original map".to_vec()));
        server.rewrite_after_get = Some((file.clone(), b"revised map".to_vec()));
    }
    let output = fixture.kiste(&["enroll"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("source directory changed"));
    assert_eq!(fs::read(&lockfile).unwrap(), empty_lock);

    fixture.ok(&["enroll"]);
    let enrolled_lock = fs::read(&lockfile).unwrap();
    fixture
        .server
        .state
        .lock()
        .unwrap()
        .insert(&file, Some(b"different map".to_vec()));
    let output = fixture.kiste(&["enroll"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("already recorded with different content")
    );
    assert_eq!(fs::read(&lockfile).unwrap(), enrolled_lock);
    assert!(!fixture.root.join("assets/map.zip").exists());
}

#[test]
fn enrollment_can_be_rerun_after_a_disconnected_download() {
    let fixture = Fixture::new(Locking::Real);
    let lockfile = fixture.root.join("kiste.lock");
    let original_lock = fs::read(&lockfile).unwrap();
    let sources = [
        (format!("{ROOT}/a.zip"), b"first archive"),
        (format!("{ROOT}/b.zip"), b"other archive"),
    ];
    {
        let mut server = fixture.server.state.lock().unwrap();
        for (path, bytes) in &sources {
            server.insert(path, Some(bytes.to_vec()));
        }
        server.truncate_get = Some((sources[1].0.clone(), 3));
    }

    let output = fixture.kiste(&["enroll", "--jobs", "1"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("read enrollment source \"b.zip\""));
    assert_eq!(fs::read(&lockfile).unwrap(), original_lock);
    let published: BTreeMap<_, _> = fixture
        .server
        .state
        .lock()
        .unwrap()
        .nodes
        .iter()
        .filter(|(path, node)| path.contains("/objects/kiste-v1/files/") && node.data.is_some())
        .map(|(path, node)| (path.clone(), node.etag))
        .collect();
    assert_eq!(published.len(), 1);

    fixture.ok(&["enroll"]);
    {
        let server = fixture.server.state.lock().unwrap();
        for (path, etag) in published {
            assert_eq!(server.nodes[&path].etag, etag);
        }
        for (path, bytes) in &sources {
            assert_eq!(server.nodes[path].data.as_deref(), Some(bytes.as_slice()));
        }
        assert!(server.nodes.values().all(|node| node.token.is_none()));
    }
    fixture.ok(&["gc", "--local", "--execute"]);
    fixture.ok(&["sync"]);
    for (path, bytes) in sources {
        let name = path.rsplit('/').next().unwrap();
        assert_eq!(
            fs::read(fixture.root.join("assets").join(name)).unwrap(),
            bytes
        );
    }
}

#[test]
fn enrollment_saves_independent_files_in_parallel_under_the_store_lock() {
    let fixture = Fixture::new(Locking::Real);
    let originals: [(&str, &[u8]); 3] = [
        ("a.zip", b"first archive"),
        ("b.zip", b"another archive"),
        ("c.zip", b"first archive"),
    ];
    {
        let mut server = fixture.server.state.lock().unwrap();
        for (path, bytes) in originals {
            server.insert(&format!("{ROOT}/{path}"), Some(bytes.to_vec()));
        }
        server.hold_first = Some(TransferProbe::StagedPut);
    }

    fixture.ok(&["enroll", "--jobs", "2"]);
    {
        let server = fixture.server.state.lock().unwrap();
        assert!(server.overlapping_transfers);
        assert!(server.refresh_count > 0);
        assert!(server.nodes.values().all(|node| node.token.is_none()));
        for (path, bytes) in originals {
            assert_eq!(
                server.nodes[&format!("{ROOT}/{path}")].data.as_deref(),
                Some(bytes)
            );
        }
    }
    fixture.ok(&["gc", "--local", "--execute"]);
    fixture.ok(&["sync"]);
    for (path, bytes) in originals {
        assert_eq!(
            fs::read(fixture.root.join("assets").join(path)).unwrap(),
            bytes
        );
    }
}

#[test]
fn enrollment_retries_a_truncated_body_before_recording_the_file() {
    let fixture = Fixture::new(Locking::Real);
    let path = format!("{ROOT}/terrain.zip");
    let bytes = b"terrain archive";
    {
        let mut server = fixture.server.state.lock().unwrap();
        server.insert(&path, Some(bytes.to_vec()));
        server.truncate_get = Some((path.clone(), 1));
    }
    fixture.ok(&["enroll"]);
    assert_eq!(
        fixture.server.state.lock().unwrap().truncate_get,
        Some((path, 0))
    );
    fixture.ok(&["gc", "--local", "--execute"]);
    fixture.ok(&["sync"]);
    assert_eq!(
        fs::read(fixture.root.join("assets/terrain.zip")).unwrap(),
        bytes
    );
}
