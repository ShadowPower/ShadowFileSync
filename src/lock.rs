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
