//! Keep the parent lease until a new sync or version root has its own
//! heartbeat. Only advance after an acknowledged mkdir. On a read failure
//! retry the verification under the same lease, never infer ownership from
//! a directory that appeared after a failed mkdir.
use super::*;
use std::sync::Arc;

// Only intermediate directories are shared between sibling destinations.
// Keep the connection identity (including TLS mode) separate from the URI.
#[derive(Default)]
pub(in crate::engine) struct CreatedParents(HashMap<(String, String), Option<String>>);

#[derive(Default)]
pub(in crate::engine) struct RootCreation(Option<Pending>);

struct Pending {
    guard: Lease,
    suffix: PathBuf,
    confirmed: PathBuf,
    drive_id: Option<String>,
    target_lock_attempted: bool,
}

impl Remote {
    // Unlike intermediate parents, an empty directory selected for
    // recovery must be a new entry even if another writer wins the race.
    pub(in crate::engine) fn restore_empty_dir(&self, dir: &Path, p: &Progress) -> Result<()> {
        ensure!(self.archive_parents(dir)?, "恢复父目录已消失");
        self.validate(dir, None, false, p)?;
        let path = self.path(dir)?;
        self.check_writer()?;
        p.check()?;
        let mut id = None;
        if let Some(peer) = &self.peer {
            peer.mkdir_exclusive(dir)?;
        } else {
            let create = |id: &mut Option<String>| {
                self.with(|client| match client {
                    Client::Drive(drive) => {
                        drive.mkdir_with_receipt(&path, |created| *id = Some(created.to_owned()))
                    }
                    _ => client.mkdir(&path),
                })
            };
            if let Err(err) = create(&mut id) {
                if id.is_none() && retry::is_drive_auth_refreshed(&err) {
                    p.check()?;
                    create(&mut id)?;
                } else {
                    return Err(err);
                }
            }
        }
        ensure!(self.archive_parents(dir)?, "恢复父目录已消失");
        self.verify_created(dir, id.as_deref())?;
        ensure!(self.list(dir, p)?.is_empty(), "恢复目录已被占用");
        self.check_writer()
    }

    pub(super) fn verify_created(&self, dir: &Path, id: Option<&str>) -> Result<()> {
        if let Some(id) = id {
            let path = self.path(dir)?;
            self.with_retry(|client| {
                let Client::Drive(drive) = client else {
                    bail!("远程目录协议已改变")
                };
                ensure!(
                    drive.directory_uncached(&path)? == id,
                    "Drive 新建目录标识已改变"
                );
                Ok(())
            })
        } else {
            ensure!(
                self.stat(dir)?
                    .is_some_and(|s| s.dir && s.extra().link.is_none()),
                "无法确认远程目录创建成功"
            );
            Ok(())
        }
    }
}

impl Pending {
    // A retry may follow a long pause. SFTP lstat on the leaf alone would
    // still follow a replacement link higher up in the newly created path.
    fn verify_parent_chain(&self, created: &CreatedParents, p: &Progress) -> Result<()> {
        let parent = self.guard.server();
        // FreeFileSync does not participate in our heartbeat protocol.
        // Its lock may have appeared during a retry or the leaf handoff.
        parent.check_root(p)?;
        if let Some(id) = created.0.get(&(parent.address.key(), parent.address.uri())) {
            parent.verify_created(Path::new(""), id.as_deref())?;
        }
        let Some(before) = self.confirmed.parent() else {
            return Ok(());
        };
        let mut prefix = parent.address.clone();
        let mut dir = PathBuf::new();
        for component in before.iter() {
            p.check()?;
            dir.push(component);
            prefix.folder = parent.path(&dir)?;
            let id = created
                .0
                .get(&(prefix.key(), prefix.uri()))
                .context("缺少新建远程父目录记录")?;
            parent.verify_created(&dir, id.as_deref())?;
        }
        Ok(())
    }
}

impl RootCreation {
    pub(in crate::engine) fn created_leaf(&self) -> bool {
        self.0.as_ref().is_some_and(|s| s.confirmed == s.suffix)
    }

    pub(in crate::engine) fn resume(
        &mut self,
        target: &Arc<Remote>,
        existing: &Path,
        created: &mut CreatedParents,
        lock_directories: bool,
        p: &Progress,
    ) -> Result<Lease> {
        if let Some(state) = &self.0 {
            state.verify_parent_chain(created, p)?;
        } else {
            let (address, suffix) = destination(target.address.clone(), p)?;
            let key = (address.key(), address.uri());
            let previous = created.0.get(&key);
            ensure!(
                !suffix.as_os_str().is_empty()
                    && (Path::new(&key.1) == existing || previous.is_some()),
                "比较后远程目标已改变，请重新比较"
            );
            let parent = Arc::new(Remote::new(address));
            if let Some(location) = target.drive_location.get() {
                parent.drive_location.get_or_init(|| location.clone());
            }
            let guard = if lock_directories {
                parent.wait_root(p)?;
                Lease::hold(parent.clone(), p)?
            } else {
                Lease::unlocked(parent.clone(), p)
            };
            if let Some(id) = previous {
                parent.verify_created(Path::new(""), id.as_deref())?;
            }
            self.0 = Some(Pending {
                guard,
                suffix,
                confirmed: PathBuf::new(),
                drive_id: None,
                target_lock_attempted: false,
            });
        }
        let state = self.0.as_mut().unwrap();
        let parent = state.guard.server();
        loop {
            p.check()?;
            state.guard.verify()?;
            let dir = &state.confirmed;
            if !dir.as_os_str().is_empty() {
                parent.verify_created(dir, state.drive_id.as_deref())?;
                if *dir == state.suffix {
                    break;
                }
                let mut prefix = parent.address.clone();
                prefix.folder = parent.path(dir)?;
                created
                    .0
                    .insert((prefix.key(), prefix.uri()), state.drive_id.clone());
            }
            let name = state
                .suffix
                .strip_prefix(dir)?
                .iter()
                .next()
                .context("远程目录路径无效")?;
            let key = names::key(Path::new(name));
            ensure!(
                !parent
                    .list(dir, p)?
                    .iter()
                    .any(|(n, _)| names::key(Path::new(n)) == key),
                "远程目录已被占用"
            );
            let next = dir.join(name);
            ensure!(parent.stat(&next)?.is_none(), "远程目录已被占用");
            if let Some(peer) = &parent.peer {
                peer.mkdir_exclusive(&next)?;
                state.confirmed = next;
            } else {
                let path = parent.path(&next)?;
                parent.with(|client| {
                    if let Client::Drive(drive) = client {
                        // The POST may succeed even if the following files.list
                        // is interrupted. Keep its exact ID for the next attempt.
                        drive.mkdir_with_receipt(&path, |id| {
                            state.drive_id = Some(id.to_owned());
                            state.confirmed = next;
                        })
                    } else {
                        client.mkdir(&path)?;
                        state.confirmed = next;
                        Ok(())
                    }
                })?;
            }
        }
        let root = Path::new("");
        let target_entries = target.list(root, p)?;
        if state.target_lock_attempted {
            ensure!(
                target_entries.iter().all(|(name, _)| name == lease::LOCK
                    || (target.peer.is_some() && name == ".shadowfilesync")),
                "新建远程目录已被占用"
            );
        } else {
            ensure!(target_entries.is_empty(), "新建远程目录已被占用");
        }
        let lease = if lock_directories {
            state.target_lock_attempted = true;
            Lease::hold(target.clone(), p)?
        } else {
            Lease::unlocked(target.clone(), p)
        };
        state.guard.verify()?;
        state.verify_parent_chain(created, p)?;
        parent.verify_created(&state.confirmed, state.drive_id.as_deref())?;
        ensure!(
            target
                .list(root, p)?
                .iter()
                .all(|(name, _)| name == lease::LOCK
                    || (target.peer.is_some() && name == ".shadowfilesync")),
            "取得写入锁时新建远程目录已被占用"
        );
        lease.verify()?;
        self.0.take();
        Ok(lease)
    }
}
