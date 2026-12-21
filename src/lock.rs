//! Close alone does not release flock while a duplicate handle is still
//! open (for example between fork and exec of a desktop helper).
use std::fs::File;

pub struct Exclusive(File);

impl Exclusive {
    pub fn open(path: &std::path::Path) -> std::io::Result<Self> {
        let mut opts = File::options();
        opts.read(true).write(true).create(true).truncate(false);
        let file = crate::safety::open_nofollow(path, &mut opts)?;
        Ok(Self::acquire(file)?)
    }

    pub fn open_wait(
        path: &std::path::Path,
        timeout: std::time::Duration,
    ) -> std::io::Result<Self> {
        let mut opts = File::options();
        opts.read(true).write(true).create(true).truncate(false);
        let file = crate::safety::open_nofollow(path, &mut opts)?;
        let deadline = std::time::Instant::now() + timeout;
        let mut delay = std::time::Duration::from_millis(10);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self(file)),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(std::time::Duration::from_millis(50));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    pub fn acquire(file: File) -> Result<Self, std::fs::TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for Exclusive {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[test]
#[cfg(target_os = "linux")]
fn release_is_not_delayed_by_an_inherited_descriptor() {
    let temp = tempfile::NamedTempFile::new().unwrap();
    let owner = temp.reopen().unwrap();
    let _inherited = owner.try_clone().unwrap();
    let lease = Exclusive::acquire(owner).unwrap();
    assert!(Exclusive::acquire(temp.reopen().unwrap()).is_err());
    drop(lease);
    let _next = Exclusive::acquire(temp.reopen().unwrap()).unwrap();
}

#[test]
fn open_wait_succeeds_after_holder_releases() {
    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join("meta.lock");
    let first = Exclusive::open(&lock_path).unwrap();
    let p2 = lock_path.clone();
    let waiter = std::thread::spawn(move || {
        Exclusive::open_wait(&p2, std::time::Duration::from_secs(2)).is_ok()
    });
    std::thread::sleep(std::time::Duration::from_millis(60));
    drop(first);
    assert!(waiter.join().unwrap());
}
