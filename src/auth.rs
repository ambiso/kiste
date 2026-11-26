use crate::{
    config::{Storage, normalize_server, url_path},
    fsutil,
    model::Hash,
    transfers::suspend_display,
};
use anyhow::{Result, bail, ensure};
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    header, redirect,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, IsTerminal, Write},
    path::Path,
    thread,
    time::{Duration, Instant},
};
use url::Url;

#[cfg(unix)]
mod credential_file;

const LOGIN_LIMIT: usize = 64 * 1024;
const NEXTCLOUD_SERVICE: &str = "kiste-nextcloud";
const WEBDAV_SERVICE: &str = "kiste-webdav";
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const USER_AGENT: &str = concat!("kiste/", env!("CARGO_PKG_VERSION"));

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Credentials {
    pub server: Url,
    pub login_name: String,
    pub app_password: String,
    #[serde(default)]
    pub uid: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BasicCredentials {
    pub username: String,
    pub password: String,
}

impl BasicCredentials {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let credentials: Self = serde_json::from_slice(bytes)
            .map_err(|_| anyhow::anyhow!("invalid WebDAV credentials JSON"))?;
        ensure!(
            !credentials.username.is_empty()
                && !credentials.username.contains(':')
                && !credentials.username.chars().any(char::is_control)
                && !credentials.password.is_empty(),
            "invalid WebDAV credentials"
        );
        Ok(credentials)
    }

    pub fn from_stdin() -> Result<Self> {
        Self::decode(&fsutil::read_limited(io::stdin().lock(), LOGIN_LIMIT)?)
    }

    pub fn stored(url: &Url) -> Result<Option<Self>> {
        load_secret(WEBDAV_SERVICE, &webdav_account(url))?
            .map(|bytes| Self::decode(&bytes))
            .transpose()
    }

    pub fn save(&self, url: &Url) -> Result<()> {
        save_secret(
            WEBDAV_SERVICE,
            &webdav_account(url),
            &serde_json::to_string(self)?,
        )
    }

    pub fn logout(url: &Url) -> Result<()> {
        forget_secret(WEBDAV_SERVICE, &webdav_account(url))
    }
}

pub fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(USER_AGENT)
        .redirect(redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(HTTP_TIMEOUT)
        .build()?)
}

pub fn enrollment_client(idle_timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(idle_timeout)
        .build()?)
}

pub fn json<T: DeserializeOwned>(res: Response, context: &str) -> Result<T> {
    serde_json::from_slice(&fsutil::read_limited(res, LOGIN_LIMIT)?)
        .map_err(|_| anyhow::anyhow!("invalid {context} response"))
}

pub fn retry_after(headers: &header::HeaderMap) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?;
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    httpdate::parse_http_date(value)
        .ok()?
        .duration_since(std::time::SystemTime::now())
        .ok()
}

fn valid_login_endpoint(server: &Url, endpoint: &Url, action: &str) -> bool {
    let root = server.path().trim_end_matches('/');
    let path = endpoint.path();
    let plain = format!("{root}/login/v2/{action}");
    let index = format!("{root}/index.php/login/v2/{action}");
    endpoint.origin() == server.origin()
        && endpoint.username().is_empty()
        && endpoint.password().is_none()
        && endpoint.query().is_none()
        && endpoint.fragment().is_none()
        && if action == "poll" {
            path == plain || path == index
        } else {
            path.starts_with(&plain) || path.starts_with(&index)
        }
}

impl Credentials {
    fn validate(&mut self, expected: &Url, allow_http: bool) -> Result<()> {
        normalize_server(&mut self.server, allow_http)?;
        ensure!(
            self.server == *expected,
            "credential server differs from the trusted Nextcloud server"
        );
        ensure!(
            !self.login_name.is_empty()
                && !self.login_name.contains(':')
                && !self.login_name.chars().any(char::is_control)
                && !self.app_password.is_empty(),
            "invalid Nextcloud credentials"
        );
        if let Some(uid) = &self.uid {
            ensure!(
                !uid.is_empty()
                    && uid != "."
                    && uid != ".."
                    && !uid.contains(['/', '\\'])
                    && !uid.chars().any(char::is_control),
                "invalid DAV user ID"
            );
        }
        Ok(())
    }

    pub fn from_stdin(server: &Url, allow_http: bool, client: &Client) -> Result<Self> {
        let bytes = fsutil::read_limited(io::stdin().lock(), LOGIN_LIMIT)?;
        let mut creds: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid credentials JSON on stdin"))?;
        creds.validate(server, allow_http)?;
        creds.resolve_uid(client, allow_http)?;
        Ok(creds)
    }

    fn resolve_uid(&mut self, client: &Client, allow_http: bool) -> Result<()> {
        if self.uid.is_none() {
            #[derive(Deserialize)]
            struct CurrentUser {
                ocs: Ocs,
            }
            #[derive(Deserialize)]
            struct Ocs {
                data: User,
            }
            #[derive(Deserialize)]
            struct User {
                id: String,
            }
            let mut url = url_path(&self.server, ["ocs", "v2.php", "cloud", "user"]);
            url.set_query(Some("format=json"));
            let res = client
                .get(url)
                .header("OCS-APIRequest", "true")
                .basic_auth(&self.login_name, Some(&self.app_password))
                .send()
                .map_err(|e| e.without_url())?;
            ensure!(
                res.status() == StatusCode::OK,
                "Nextcloud user lookup returned HTTP {}; check the app password and account",
                res.status().as_u16()
            );
            self.uid = Some(
                json::<CurrentUser>(res, "Nextcloud user lookup")?
                    .ocs
                    .data
                    .id,
            );
        }
        self.validate(&self.server.clone(), allow_http)
    }
}

fn account(server: &Url) -> String {
    Hash::bytes(server.as_str().as_bytes()).to_string()
}

fn webdav_account(url: &Url) -> String {
    format!("webdav-{}", account(url))
}

#[cfg(unix)]
fn vault_unavailable(error: &keyring::Error) -> bool {
    matches!(
        error,
        keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_)
    )
}

fn decode_stored(bytes: &[u8], server: &Url, allow_http: bool) -> Result<Credentials> {
    let mut creds: Credentials = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("invalid saved Nextcloud credentials"))?;
    creds.validate(server, allow_http)?;
    ensure!(
        creds.uid.is_some(),
        "replace the incomplete saved credential with kiste login"
    );
    Ok(creds)
}

pub fn stored(server: &Url, allow_http: bool) -> Result<Option<Credentials>> {
    load_secret(NEXTCLOUD_SERVICE, &account(server))?
        .map(|bytes| decode_stored(&bytes, server, allow_http))
        .transpose()
}

fn load_secret(service: &str, account: &str) -> Result<Option<Vec<u8>>> {
    // A fallback file can contain a newer login than an inaccessible vault entry.
    #[cfg(unix)]
    if let Some(bytes) = credential_file::load(account)? {
        return Ok(Some(bytes));
    }
    match keyring::Entry::new(service, account).and_then(|entry| entry.get_password()) {
        Ok(value) => Ok(Some(value.into_bytes())),
        Err(keyring::Error::NoEntry) => Ok(None),
        #[cfg(unix)]
        Err(error) if vault_unavailable(&error) => Ok(None),
        Err(_) => {
            bail!("cannot read the system credential vault; use kiste login or --credentials-stdin")
        }
    }
}

fn save(creds: &Credentials) -> Result<()> {
    save_secret(
        NEXTCLOUD_SERVICE,
        &account(&creds.server),
        &serde_json::to_string(creds)?,
    )
}

fn save_secret(service: &str, account: &str, encoded: &str) -> Result<()> {
    ensure!(
        encoded.len() <= LOGIN_LIMIT,
        "saved credentials are too large"
    );
    match keyring::Entry::new(service, account).and_then(|entry| entry.set_password(encoded)) {
        Ok(()) => {
            #[cfg(unix)]
            credential_file::remove(account)?;
            Ok(())
        }
        #[cfg(unix)]
        Err(error) if vault_unavailable(&error) => {
            credential_file::save(account, encoded.as_bytes())
        }
        Err(_) => bail!(
            "cannot save to the system credential vault; unlock it or use --credentials-stdin"
        ),
    }
}

pub fn logout(server: &Url) -> Result<()> {
    forget_secret(NEXTCLOUD_SERVICE, &account(server))
}

fn forget_secret(service: &str, account: &str) -> Result<()> {
    #[cfg(unix)]
    credential_file::remove(account)?;
    match keyring::Entry::new(service, account).and_then(|entry| entry.delete_credential()) {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        #[cfg(unix)]
        Err(error) if vault_unavailable(&error) => Ok(()),
        Err(_) => bail!("could not remove the credential from the system vault"),
    }
}

pub fn trust(path: &Path, storage: &Storage, allow_prompt: bool, explicit: bool) -> Result<()> {
    let target = match storage {
        Storage::Nextcloud {
            server,
            directory,
            file_id,
            ..
        } => {
            let folder = match file_id {
                Some(id) => format!("with file ID {id}"),
                None => format!("{:?}", directory.as_deref().unwrap_or_default()),
            };
            format!("Nextcloud {server} and folder {folder}")
        }
        Storage::Webdav { url, .. } => format!("WebDAV collection {url}"),
        Storage::Local { .. } => bail!("store trust is available for network storage"),
    };
    let identity = storage.identity();
    if fsutil::check_path(path)?.is_some() {
        let recorded = fsutil::read(path, 128 * 1024)?;
        if recorded == identity.as_bytes() {
            return Ok(());
        }
    }
    if !explicit {
        ensure!(
            allow_prompt && io::stdin().is_terminal() && io::stderr().is_terminal(),
            "storage has not been trusted. Review kiste.ncl and pass --trust-store"
        );
        let mut answer = String::new();
        suspend_display(|| {
            eprint!("Trust {target} for this project? [y/N] ");
            io::stderr().flush()?;
            io::stdin().read_line(&mut answer)
        })?;
        ensure!(
            matches!(answer.trim(), "y" | "Y" | "yes" | "YES"),
            "storage trust declined"
        );
    }
    fsutil::atomic_write(path, identity.as_bytes(), true)
}

pub fn login(server: &Url, allow_http: bool, client: &Client) -> Result<Credentials> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "browser login requires a terminal; use --credentials-stdin for CI"
    );
    #[derive(Deserialize)]
    struct Flow {
        login: Url,
        poll: Poll,
    }
    #[derive(Deserialize)]
    struct Poll {
        endpoint: Url,
        token: String,
    }

    let endpoint = url_path(server, ["index.php", "login", "v2"]);
    let response = client.post(endpoint).send().map_err(|e| e.without_url())?;
    ensure!(
        response.status() == StatusCode::OK,
        "Nextcloud Login Flow v2 returned HTTP {}",
        response.status().as_u16()
    );
    let login: Flow = json(response, "Nextcloud login")?;
    ensure!(
        valid_login_endpoint(server, &login.login, "flow/")
            && valid_login_endpoint(server, &login.poll.endpoint, "poll"),
        "Nextcloud returned a login URL outside the trusted installation"
    );
    let opened_browser = open::that_detached(login.login.as_str()).is_ok();
    suspend_display(|| {
        if opened_browser {
            eprintln!("Approve Kiste in your browser. Press Ctrl+C to cancel.");
        } else {
            eprintln!(
                "Open this one-time Nextcloud browser login link: {}",
                login.login
            );
        }
    });
    let deadline = Instant::now() + Duration::from_secs(20 * 60);
    let mut interval = Duration::from_secs(1);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            remaining > interval,
            "Nextcloud login expired; run kiste login again"
        );
        thread::sleep(interval);
        let response = match client
            .post(login.poll.endpoint.clone())
            .form(&[("token", &login.poll.token)])
            .timeout(HTTP_TIMEOUT.min(deadline.saturating_duration_since(Instant::now())))
            .send()
        {
            Ok(response) => response,
            Err(err) if err.is_timeout() || err.is_connect() => {
                interval = Duration::from_secs(3);
                continue;
            }
            Err(err) => return Err(err.without_url().into()),
        };
        match response.status() {
            StatusCode::OK => {
                let mut creds: Credentials = json(response, "Nextcloud credentials")?;
                creds.validate(server, allow_http)?;
                creds.resolve_uid(client, allow_http)?;
                save(&creds)?;
                return Ok(creds);
            }
            StatusCode::NOT_FOUND => interval = Duration::from_secs(2),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                interval = retry_after(response.headers()).unwrap_or(Duration::from_secs(5));
            }
            status => bail!("Nextcloud login poll returned HTTP {}", status.as_u16()),
        }
    }
}
