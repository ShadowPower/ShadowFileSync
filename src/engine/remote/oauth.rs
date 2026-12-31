//! Desktop OAuth 2.0 authorization code flow with a loopback redirect and PKCE.
//! The client file is local configuration. Endpoints never come from a task.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest as _, Sha256};
use std::{net::TcpListener, sync::Arc, time::Instant};

const SCOPE: &str = "https://www.googleapis.com/auth/drive";
#[derive(Deserialize)]
struct ClientFile {
    installed: DesktopClient,
}
#[derive(Deserialize)]
struct DesktopClient {
    client_id: String,
    client_secret: String,
}
#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    scope: Option<String>,
}

pub(crate) struct Grant {
    client: DesktopClient,
    tokens: Tokens,
    issued: Instant,
    expires_at: SystemTime,
    account: String,
    store: Option<keyring::Entry>,
    pending_save: bool,
}
fn safe_ttl_secs(expires_in: u64) -> u64 {
    if expires_in > 90 {
        expires_in - 90
    } else {
        expires_in / 2
    }
}
fn compute_expires_at(now: SystemTime, expires_in: u64) -> SystemTime {
    now + Duration::from_secs(safe_ttl_secs(expires_in))
}
impl Grant {
    pub fn remember(mut self, persist: bool, address: &Address) -> Result<()> {
        if persist {
            // Drain any asynchronous `forget_persisted()` queued on KEYRING_QUEUE
            // so a prior clear cannot run after our save and wipe the new grant.
            super::flush_keyring_queue();
            let _guard = super::KEYRING_LOCK.lock_ok();
            let entry = self.client.entry(&self.account)?;
            save(&entry, &self.tokens)?;
            self.store = Some(entry);
        }
        // Discard the old manual token only once the grant is ready.
        SECRETS.lock_ok().remove(&address.key());
        self.cache();
        Ok(())
    }
    fn cache(self) {
        SECRETS.lock_ok().insert(
            format!("oauth:{}", self.account),
            Credential::Google(Arc::new(Mutex::new(self))),
        );
    }
    fn cache_if_absent(self) {
        SECRETS
            .lock_ok()
            .entry(format!("oauth:{}", self.account))
            .or_insert_with(|| Credential::Google(Arc::new(Mutex::new(self))));
    }
    fn persist_rotation(&mut self) -> Result<()> {
        if self.pending_save
            && let Some(entry) = &self.store
        {
            let _guard = super::KEYRING_LOCK.lock_ok();
            save(entry, &self.tokens)?;
            self.pending_save = false;
        }
        Ok(())
    }
    fn renew(
        &mut self,
        mut tokens: Tokens,
        issued: Instant,
        issued_wall: SystemTime,
    ) -> Result<()> {
        // A normal refresh returns only an access token. Never rewrite
        // the system store for it. On rotation retain the new grant even
        // if the keychain is temporarily locked, and retry saving first.
        if tokens.refresh_token.as_deref().is_none_or(str::is_empty) {
            tokens.refresh_token = self.tokens.refresh_token.take();
        } else if self.store.is_some() && tokens.refresh_token != self.tokens.refresh_token {
            self.pending_save = true;
        }
        let expires_at = compute_expires_at(issued_wall, tokens.expires_in);
        self.tokens = tokens;
        self.issued = issued;
        self.expires_at = expires_at;
        self.persist_rotation()
    }
    fn is_expired(&self) -> bool {
        self.tokens.access_token.is_empty()
            || self.issued.elapsed().as_secs() >= safe_ttl_secs(self.tokens.expires_in)
            || SystemTime::now() >= self.expires_at
    }
    pub(super) fn fresh_access_token(&self) -> Option<&str> {
        (!self.pending_save && !self.is_expired()).then_some(self.tokens.access_token.as_str())
    }
    #[cfg(test)]
    pub(super) fn dummy_for_test(access_token: &str) -> Self {
        let now = SystemTime::now();
        Self {
            client: DesktopClient {
                client_id: "test-client".into(),
                client_secret: "test-secret".into(),
            },
            tokens: Tokens {
                access_token: access_token.into(),
                refresh_token: None,
                expires_in: 3600,
                scope: None,
            },
            issued: Instant::now(),
            expires_at: compute_expires_at(now, 3600),
            account: "gdrive:test@example.com".into(),
            store: None,
            pending_save: false,
        }
    }
    pub(super) fn force_refresh(&mut self) -> Result<String> {
        self.persist_rotation()?;
        let refresh = self
            .tokens
            .refresh_token
            .as_deref()
            .filter(|s| !s.is_empty())
            .context("Google 授权已过期，请重新授权")?
            .to_owned();
        let issued = Instant::now();
        let issued_wall = SystemTime::now();
        let tokens = self
            .client
            .exchange(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)])?;
        self.renew(tokens, issued, issued_wall)?;
        Ok(self.tokens.access_token.clone())
    }
    pub(super) fn access(&mut self) -> Result<String> {
        self.persist_rotation()?;
        if self.is_expired() {
            return self.force_refresh();
        }
        Ok(self.tokens.access_token.clone())
    }
}

impl DesktopClient {
    fn load() -> Result<Self> {
        let path = std::env::var_os("SFS_GOOGLE_CLIENT_FILE")
            .context("请用 SFS_GOOGLE_CLIENT_FILE 指定 Google 桌面 OAuth 客户端 JSON 文件")?;
        Ok(
            serde_json::from_slice::<ClientFile>(&crate::safety::read_limited(
                Path::new(&path),
                65536,
            )?)
            .context("Google 桌面客户端配置无效")?
            .installed,
        )
    }
    fn entry(&self, account: &str) -> Result<keyring::Entry> {
        let label = format!(
            "ShadowFileSync.Google.{:x}",
            Sha256::digest(self.client_id.as_bytes())
        );
        keyring::Entry::new(&label, account).map_err(|_| anyhow::anyhow!("无法打开系统凭据库"))
    }

    fn exchange(&self, params: &[(&str, &str)]) -> Result<Tokens> {
        let http = ureq::Agent::config_builder()
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .timeout_global(Some(Duration::from_secs(30)))
            .max_redirects(0)
            .max_redirects_will_error(true)
            .build()
            .new_agent();
        let mut fields = vec![
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
        ];
        fields.extend_from_slice(params);
        let tokens: Tokens = http
            .post("https://oauth2.googleapis.com/token")
            .send_form(fields)
            .context("Google 授权失败，请检查桌面客户端配置并重新登录")?
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_json()?;
        ensure!(
            tokens
                .scope
                .as_ref()
                .is_none_or(|s| s.split_whitespace().any(|v| v == SCOPE)),
            "未获得 Drive 文件访问权限"
        );
        Ok(tokens)
    }
}

fn nonce() -> Result<String> {
    let mut data = [0; 32];
    getrandom::fill(&mut data)?;
    Ok(URL_SAFE_NO_PAD.encode(data))
}

fn is_oauth_callback_request(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    method == "GET" && (target.starts_with("/?") || target.starts_with("/callback?"))
}

#[derive(Debug)]
enum CallbackOutcome {
    Code(String),
    Denied,
    InvalidState,
}

fn parse_callback_outcome(request: &str, state: &str) -> CallbackOutcome {
    let Some(path) = request
        .strip_prefix("GET /?")
        .or_else(|| request.strip_prefix("GET /callback?"))
        .and_then(|s| s.split_once(' '))
        .map(|(p, _)| p)
    else {
        return CallbackOutcome::InvalidState;
    };
    let mut code = None;
    let mut valid = false;
    let mut denied = false;
    for (k, v) in url::form_urlencoded::parse(path.as_bytes()) {
        match k.as_ref() {
            "state" => {
                if valid || v != state {
                    return CallbackOutcome::InvalidState;
                }
                valid = true;
            }
            "code" => {
                if code.replace(v.into_owned()).is_some() {
                    return CallbackOutcome::InvalidState;
                }
            }
            "error" => denied = true,
            _ => (),
        }
    }
    if !valid {
        return CallbackOutcome::InvalidState;
    }
    if denied {
        return CallbackOutcome::Denied;
    }
    match code.filter(|v| !v.is_empty()) {
        Some(c) => CallbackOutcome::Code(c),
        None => CallbackOutcome::InvalidState,
    }
}

#[cfg(test)]
fn callback(request: &str, state: &str) -> Result<String> {
    match parse_callback_outcome(request, state) {
        CallbackOutcome::Code(c) => Ok(c),
        CallbackOutcome::Denied => bail!("Google 授权未获批准"),
        CallbackOutcome::InvalidState => bail!("无效的授权响应"),
    }
}

fn save(entry: &keyring::Entry, tokens: &Tokens) -> Result<()> {
    let refresh = tokens
        .refresh_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .context("授权未返回刷新令牌，请重新授权")?;
    entry
        .set_password(refresh)
        .map_err(|_| anyhow::anyhow!("系统凭据库无法保存授权，请解锁或取消保存选项"))
}
fn stored(entry: &keyring::Entry) -> Result<Option<String>> {
    match entry.get_password() {
        Ok(refresh) => Ok(Some(refresh)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => bail!("无法读取系统凭据库，请检查服务是否可用并解锁"),
    }
}

impl Address {
    pub(super) fn oauth_key(&self) -> String {
        format!("gdrive:{}", self.user.split(':').next().unwrap())
    }

    pub(super) fn restore_google(&self) -> Result<bool> {
        if self.protocol != Protocol::Drive || std::env::var_os("SFS_GOOGLE_CLIENT_FILE").is_none()
        {
            return Ok(false);
        }
        let client = DesktopClient::load()?;
        super::flush_keyring_queue();
        let (account, entry, refresh) = {
            let _guard = super::KEYRING_LOCK.lock_ok();
            let mut account = self.oauth_key();
            let mut entry = client.entry(&account)?;
            let mut refresh = stored(&entry)?;
            if refresh.is_none() && account != self.key() {
                // Older versions stored grants under the shared drive name.
                account = self.key();
                entry = client.entry(&account)?;
                refresh = stored(&entry)?;
            }
            (account, entry, refresh)
        };
        let Some(refresh) = refresh else {
            return Ok(false);
        };
        Grant {
            client,
            account,
            store: Some(entry),
            pending_save: false,
            issued: Instant::now(),
            expires_at: SystemTime::UNIX_EPOCH,
            tokens: Tokens {
                refresh_token: Some(refresh),
                access_token: String::new(),
                expires_in: 0,
                scope: None,
            },
        }
        .cache_if_absent();
        Ok(true)
    }
    pub(super) fn clear_google(&self) -> Result<()> {
        if self.protocol == Protocol::Drive && std::env::var_os("SFS_GOOGLE_CLIENT_FILE").is_some()
        {
            let client = DesktopClient::load()?;
            let mut accounts = vec![self.oauth_key()];
            if self.key() != accounts[0] {
                accounts.push(self.key());
            }
            for account in accounts {
                match client.entry(&account)?.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => (),
                    Err(_) => bail!("无法清除系统凭据库中的 Google 授权"),
                }
            }
        }
        Ok(())
    }

    pub fn google_login(&self, active: std::sync::Weak<()>) -> Result<Grant> {
        ensure!(self.protocol == Protocol::Drive, "请选择 Google Drive");
        let client = DesktopClient::load()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let redirect = format!("http://{}/", listener.local_addr()?);
        let state = nonce()?;
        let verifier = nonce()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = url::Url::parse("https://accounts.google.com/o/oauth2/v2/auth")?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", client.client_id.as_str()),
            ("redirect_uri", &redirect),
            ("response_type", "code"),
            ("scope", SCOPE),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("login_hint", self.user.split(':').next().unwrap()),
        ]);
        crate::safety::open_detached_clean(url.as_str())?;
        let start = Instant::now();
        let code = loop {
            ensure!(active.upgrade().is_some(), "授权已取消");
            ensure!(
                start.elapsed() < Duration::from_secs(180),
                "等待 Google 授权超时"
            );
            let mut stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
            let conn_deadline = Instant::now() + Duration::from_secs(3);
            let mut line = String::new();
            {
                let mut reader = std::io::BufReader::new(&stream).take(16384);
                // Ignore speculative preconnects, timed-out probes, or unrelated requests
                // such as /favicon.ico so they cannot abort a live OAuth login.
                // Enforce a total per-connection deadline so a slow-trickle local
                // socket cannot stall the accept loop past cancellation/timeout.
                let mut got_line = false;
                while Instant::now() < conn_deadline && active.upgrade().is_some() {
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            got_line = true;
                            break;
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
                if !got_line {
                    continue;
                }
                // Drain remaining request headers so closing the socket sends FIN
                // instead of TCP RST (which causes browsers to display ERR_CONNECTION_RESET).
                let mut header = String::new();
                while Instant::now() < conn_deadline && active.upgrade().is_some() {
                    header.clear();
                    match reader.read_line(&mut header) {
                        Ok(0) => break,
                        Ok(_) if header == "\r\n" || header == "\n" => break,
                        Ok(_) => continue,
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            }
            let reply = |stream: &mut std::net::TcpStream, response: &str| {
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            };
            if !is_oauth_callback_request(&line) {
                reply(
                    &mut stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nNot Found",
                );
                continue;
            }
            match parse_callback_outcome(&line, &state) {
                CallbackOutcome::Code(code) => {
                    reply(
                        &mut stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nReturn to ShadowFileSync.",
                    );
                    break code;
                }
                CallbackOutcome::Denied => {
                    reply(
                        &mut stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nAuthorization cancelled.",
                    );
                    bail!("Google 授权未获批准");
                }
                CallbackOutcome::InvalidState => {
                    // Reject stray/stale requests with mismatched state without
                    // aborting the active OAuth login session.
                    reply(
                        &mut stream,
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nInvalid OAuth callback.",
                    );
                    continue;
                }
            }
        };
        ensure!(active.upgrade().is_some(), "授权已取消");
        let issued = Instant::now();
        let issued_wall = SystemTime::now();
        let tokens = client.exchange(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("code_verifier", &verifier),
        ])?;
        let expires_at = compute_expires_at(issued_wall, tokens.expires_in);
        // Validate the authenticated email against the primary account (stripped
        // of any `:location`) so a renamed/stale shared-drive suffix never
        // discards a freshly acquired OAuth refresh token.
        let mut primary = self.clone();
        primary.user = self.user.split(':').next().unwrap().to_owned();
        drive::Drive::connect(
            &primary,
            tokens.access_token.clone(),
            Duration::from_secs(self.timeout.into()),
        )?;
        ensure!(active.upgrade().is_some(), "授权已取消");
        Ok(Grant {
            client,
            tokens,
            issued,
            expires_at,
            account: self.oauth_key(),
            store: None,
            pending_save: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn consent_covers_locations_but_typed_tokens_stay_local() {
        let addr = |name: &str| {
            Address::parse(&format!("gdrive:/fixture-scope@example.org{name}/")).unwrap()
        };
        let personal = addr("");
        let team = addr(":Research");
        let star = addr(":Pinned");
        let other = Address::parse("gdrive:/other-scope@example.org/").unwrap();
        personal.remember("manual".into());
        assert!(!star.cached());
        Grant {
            client: DesktopClient {
                client_id: "local-test".into(),
                client_secret: String::new(),
            },
            account: team.oauth_key(),
            tokens: Tokens {
                access_token: "oauth".into(),
                expires_in: 3600,
                refresh_token: None,
                scope: None,
            },
            issued: Instant::now(),
            expires_at: compute_expires_at(SystemTime::now(), 3600),
            store: None,
            pending_save: false,
        }
        .cache();
        assert_eq!(personal.password().unwrap(), "manual");
        assert_eq!(star.password().unwrap(), "oauth");
        assert_eq!(team.password().unwrap(), "oauth");
        assert!(!other.cached());
        let mut secrets = SECRETS.lock_ok();
        secrets.remove(&personal.key());
        secrets.remove(&format!("oauth:{}", team.oauth_key()));
    }

    #[test]
    fn only_refresh_tokens_enter_the_system_store() {
        let entry =
            keyring::Entry::new_with_credential(Box::new(keyring::mock::MockCredential::default()));
        let mut tokens = Tokens {
            access_token: "short".into(),
            refresh_token: None,
            expires_in: 60,
            scope: None,
        };
        assert!(save(&entry, &tokens).is_err());
        assert_eq!(stored(&entry).unwrap(), None);
        tokens.refresh_token = Some("long".into());
        save(&entry, &tokens).unwrap();
        assert_eq!(stored(&entry).unwrap().as_deref(), Some("long"));
        entry.delete_credential().unwrap();
        assert_eq!(stored(&entry).unwrap(), None);
    }
    #[test]
    fn renewal_only_persists_changes_and_retries_a_locked_store() {
        let tokens = |refresh: Option<&str>| Tokens {
            access_token: "temporary".into(),
            refresh_token: refresh.map(str::to_owned),
            expires_in: 3600,
            scope: None,
        };
        let entry =
            keyring::Entry::new_with_credential(Box::new(keyring::mock::MockCredential::default()));
        save(&entry, &tokens(Some("first"))).unwrap();
        let mut grant = Grant {
            client: DesktopClient {
                client_id: "fixture".into(),
                client_secret: String::new(),
            },
            account: "test@example.org".into(),
            issued: Instant::now(),
            expires_at: compute_expires_at(SystemTime::now(), 3600),
            tokens: tokens(Some("first")),
            store: Some(entry),
            pending_save: false,
        };
        let mock: &keyring::mock::MockCredential = grant
            .store
            .as_ref()
            .unwrap()
            .get_credential()
            .downcast_ref()
            .unwrap();
        mock.set_error(keyring::Error::Invalid("mock".into(), "locked".into()));
        for unchanged in [None, Some(""), Some("first")] {
            grant
                .renew(tokens(unchanged), Instant::now(), SystemTime::now())
                .unwrap();
            assert_eq!(grant.tokens.refresh_token.as_deref(), Some("first"));
        }
        assert!(
            grant
                .renew(tokens(Some("second")), Instant::now(), SystemTime::now())
                .is_err()
        );
        assert_eq!(grant.tokens.refresh_token.as_deref(), Some("second"));
        assert!(grant.pending_save);
        assert_eq!(grant.access().unwrap(), "temporary");
        assert!(!grant.pending_save);
        assert_eq!(
            stored(grant.store.as_ref().unwrap()).unwrap().as_deref(),
            Some("second")
        );
    }
    #[test]
    fn only_matching_oauth_callback_returns_code() {
        assert_eq!(
            callback("GET /?code=a%2Bb&state=match HTTP/1.1", "match").unwrap(),
            "a+b"
        );
        assert_eq!(
            callback("GET /callback?code=a%2Bb&state=match HTTP/1.1", "match").unwrap(),
            "a+b"
        );
        assert!(is_oauth_callback_request(
            "GET /?code=abc&state=xyz HTTP/1.1"
        ));
        assert!(is_oauth_callback_request(
            "GET /?error=access_denied&state=xyz HTTP/1.1"
        ));
        assert!(is_oauth_callback_request(
            "GET /callback?code=abc&state=xyz HTTP/1.1"
        ));
        assert!(!is_oauth_callback_request("GET / HTTP/1.1"));
        assert!(!is_oauth_callback_request("GET /callback HTTP/1.1"));
        assert!(!is_oauth_callback_request(
            "HEAD /?code=abc&state=xyz HTTP/1.1"
        ));
        assert!(!is_oauth_callback_request("GET /favicon.ico HTTP/1.1"));
        assert!(!is_oauth_callback_request("GET /robots.txt HTTP/1.1"));
        assert!(!is_oauth_callback_request(""));
        assert!(matches!(
            parse_callback_outcome("GET /?error=access_denied HTTP/1.1", "match"),
            CallbackOutcome::InvalidState
        ));
        assert!(matches!(
            parse_callback_outcome("GET /?state=wrong&error=access_denied HTTP/1.1", "match"),
            CallbackOutcome::InvalidState
        ));
        assert!(matches!(
            parse_callback_outcome("GET /?state=match&error=access_denied HTTP/1.1", "match"),
            CallbackOutcome::Denied
        ));
        for path in [
            "state=wrong&code=x",
            "state=match&code=x&code=y",
            "code=x",
            "state=match&error=access_denied",
        ] {
            assert!(callback(&format!("GET /?{path} HTTP/1.1"), "match").is_err());
        }
    }

    #[test]
    fn wall_clock_expiry_detects_sleep_and_short_ttl_keeps_nonzero_window() {
        assert_eq!(safe_ttl_secs(3600), 3510);
        assert_eq!(safe_ttl_secs(60), 30);
        assert_eq!(safe_ttl_secs(0), 0);
        // Simulate laptop suspend: `Instant::now()` barely elapsed, but wall-clock
        // `expires_at` is already in the past.
        let grant = Grant {
            client: DesktopClient {
                client_id: "fixture".into(),
                client_secret: String::new(),
            },
            account: "sleep@example.org".into(),
            issued: Instant::now(),
            expires_at: SystemTime::now() - Duration::from_secs(5),
            tokens: Tokens {
                access_token: "stale".into(),
                refresh_token: Some("refresh".into()),
                expires_in: 3600,
                scope: None,
            },
            store: None,
            pending_save: false,
        };
        assert!(grant.is_expired());
    }
}
