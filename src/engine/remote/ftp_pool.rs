//! Coordinate FTP control slots across roots on one server. Only the owning
//! Remote may reuse an authenticated client. Never hold a pool mutex over I/O.
use super::*;
use std::sync::{Arc, Condvar, Weak};
use std::time::Instant;

type Clients = Mutex<Vec<(Client, Instant)>>;
pub(super) type Idle = Arc<Clients>;
type Hosts = HashMap<(String, u16), Weak<Quota>>;
static HOSTS: LazyLock<Mutex<Hosts>> = LazyLock::new(Default::default);

#[derive(Default)]
struct State {
    active: usize,
    limit: Option<usize>,
    next: u64,
    head: u64,
    pools: Vec<Weak<Clients>>,
}

#[derive(Default)]
pub(super) struct Quota {
    state: Mutex<State>,
    available: Condvar,
}

thread_local! {
    static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) struct Slot<'a>(&'a Quota);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        HELD.set(HELD.get() - 1);
        self.0.state.lock_ok().active -= 1;
        self.0.available.notify_all();
    }
}

// An inner operation cannot wait for a slot held by the outer reader.
#[derive(Debug)]
pub(super) struct Busy;
impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FTP 服务器限制同时连接数")
    }
}
impl std::error::Error for Busy {}

fn refused(e: &anyhow::Error) -> bool {
    let Some(suppaftp::FtpError::UnexpectedResponse(reply)) = e.downcast_ref() else {
        return false;
    };
    if reply.status == Status::NotAvailable {
        return true;
    }
    // Some servers enforce their session cap at USER/PASS. A normal 530
    // is an authentication failure and must be returned immediately.
    if reply.status != Status::NotLoggedIn {
        return false;
    }
    let body = String::from_utf8_lossy(&reply.body).to_ascii_lowercase();
    !body.contains("fail")
        && !body.contains("attempt")
        && !body.contains("password")
        && (body.contains("too many")
            || body.contains("maximum")
            || body.contains("limit exceeded"))
        && ["connection", "session", "login", "user"]
            .iter()
            .any(|s| body.contains(s))
}

impl Quota {
    pub(super) fn for_server(address: &Address, idle: &Idle) -> Arc<Self> {
        let key = (address.host.to_ascii_lowercase(), address.port);
        let mut hosts = HOSTS.lock_ok();
        hosts.retain(|_, host| host.strong_count() != 0);
        let host = hosts.entry(key).or_default();
        let quota = host.upgrade().unwrap_or_else(|| {
            let quota = Arc::new(Self::default());
            *host = Arc::downgrade(&quota);
            quota
        });
        let mut state = quota.state.lock_ok();
        state.pools.retain(|p| p.strong_count() != 0);
        state.pools.push(Arc::downgrade(idle));
        drop(state);
        quota
    }

    pub(super) fn can_stream_pair(&self) -> bool {
        let state = self.state.lock_ok();
        state
            .limit
            .is_none_or(|limit| state.active + 2 <= limit && state.head == state.next)
    }

    fn enter(&self) -> Result<Slot<'_>> {
        let mut state = self.state.lock_ok();
        let full = |s: &State| s.limit.is_some_and(|n| s.active >= n);
        if HELD.get() != 0 && (full(&state) || state.next != state.head) {
            return Err(Busy.into());
        }
        // A heartbeat must not starve behind a stream of short metadata calls.
        let ticket = state.next;
        state.next = state.next.wrapping_add(1);
        while ticket != state.head || full(&state) {
            state = self
                .available
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        state.head = state.head.wrapping_add(1);
        state.active += 1;
        if state.head != state.next && !full(&state) {
            self.available.notify_all();
        }
        HELD.set(HELD.get() + 1);
        Ok(Slot(self))
    }

    pub(super) fn checkout(
        &self,
        idle: &Idle,
        mut open: impl FnMut() -> Result<Client>,
    ) -> Result<(Slot<'_>, Client)> {
        let mut attempts = 0;
        loop {
            let slot = self.enter()?;
            // An authenticated socket is private to its root. Once the
            // server limit is known, free a spare from a different root
            // before opening a socket that would exceed that limit.
            let spare = {
                let state = self.state.lock_ok();
                if state.limit.is_some_and(|n| n <= state.active) && idle.lock_ok().is_empty() {
                    state
                        .pools
                        .iter()
                        .filter_map(Weak::upgrade)
                        .filter(|other| !Arc::ptr_eq(other, idle))
                        .find_map(|other| other.lock_ok().pop())
                } else {
                    None
                }
            };
            if let Some((Client::Ftp(mut ftp), _)) = spare {
                let _ = ftp.quit();
            }
            let error = match open() {
                Ok(client) => return Ok((slot, client)),
                Err(e) if refused(&e) => e,
                Err(e) => return Err(e),
            };
            // Only a connection attempt has failed. No file command has run.
            let mut state = self.state.lock_ok();
            let spare = state
                .pools
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|other| !Arc::ptr_eq(other, idle))
                .find_map(|other| other.lock_ok().pop());
            let other = state.active - 1;
            let retiring = spare.is_none() && other == 0 && idle.lock_ok().is_empty();
            if retiring && (attempts >= 3 || state.limit.is_none() && attempts == 0) {
                return Err(error);
            }
            state.limit = Some(state.limit.unwrap_or(usize::MAX).min(other.max(1)));
            drop(state);
            if let Some((Client::Ftp(mut ftp), _)) = spare {
                // Ask the server to release this idle slot before reconnecting.
                let _ = ftp.quit();
            } else if retiring {
                // Some servers remove a closed control socket from their
                // connection counts on a later event-loop tick.
                std::thread::sleep(Duration::from_millis(10 << attempts));
            }
            drop(slot);
            if HELD.get() != 0 {
                return Err(Busy.into());
            }
            attempts += 1;
            if attempts >= 10 {
                return Err(error);
            }
        }
    }
}

#[test]
fn capacity_errors_are_distinct_from_bad_logins() {
    let reply = |status, body: &[u8]| {
        anyhow::Error::new(suppaftp::FtpError::UnexpectedResponse(
            suppaftp::types::Response {
                status,
                body: body.to_vec(),
            },
        ))
        .context("FTP")
    };
    assert!(refused(&reply(
        Status::NotAvailable,
        b"421 Too many connections"
    )));
    assert!(refused(&reply(
        Status::NotLoggedIn,
        b"530 Maximum number of sessions"
    )));
    assert!(!refused(&reply(
        Status::NotLoggedIn,
        b"530 Login incorrect"
    )));
    assert!(!refused(&reply(
        Status::NotLoggedIn,
        b"530 Too many failed login attempts"
    )));
}

#[test]
fn nested_ftp_reader_never_waits_for_its_own_slot() {
    let pool = Quota::default();
    pool.state.lock_ok().limit = Some(1);
    let first = pool.enter().unwrap();
    assert!(pool.enter().is_err_and(|e| e.is::<Busy>()));
    drop(first);
    drop(pool.enter().unwrap());
    assert_eq!(pool.state.lock_ok().active, 0);
}
