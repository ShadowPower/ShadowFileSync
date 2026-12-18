//! Like FreeFileSync base/dir_exist_async.h, check independent roots
//! concurrently. A blocked network filesystem call must not hold up
//! cancellation. Workers own only path strings and may never start writes.
use super::*;
use std::sync::{Arc, Mutex, mpsc};

type Found = (PathBuf, Anchor);

fn group(text: &str) -> PathBuf {
    // Do not query a volume to determine the group: that can itself hang.
    let path = Path::new(text);
    #[cfg(windows)]
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        return PathBuf::from(prefix.as_os_str().to_ascii_lowercase());
    }
    // Keep paths on a named volume or conventional mount together.
    let mut parts = path.components();
    match (parts.next(), parts.next()) {
        (Some(Component::RootDir), Some(Component::Normal(first)))
            if ["Volumes", "mnt", "media"]
                .iter()
                .any(|s| first.eq_ignore_ascii_case(s)) =>
        {
            path.components().take(3).collect()
        }
        _ => path.components().take(2).collect(),
    }
}

pub(in crate::engine) fn local(
    job: &Job,
    at: crate::paths::Instant,
    p: &Progress,
) -> Result<HashMap<String, Found>> {
    let paths = job
        .pairs
        .iter()
        .flat_map(|q| [q.left.as_str(), q.right.as_str()])
        .filter(|path| !path.trim().is_empty() && !remote::is_remote(path));
    run(paths, p, move |path| Anchor::locate(path, at))
}

fn run<'a, T: Send + 'static>(
    paths: impl Iterator<Item = &'a str>,
    p: &Progress,
    locate: impl Fn(&str) -> Result<T> + Send + Sync + 'static,
) -> Result<HashMap<String, T>> {
    p.check()?;
    let mut groups = HashMap::<PathBuf, Vec<String>>::new();
    let mut seen = HashSet::new();
    for path in paths {
        if seen.insert(path) {
            groups.entry(group(path)).or_default().push(path.to_owned());
        }
    }
    let count = seen.len();
    let workers = groups.len().min(8);
    let queue = Arc::new(Mutex::new(groups.into_values()));
    let locate = Arc::new(locate);
    let (send, recv) = mpsc::channel();
    for worker in 0..workers {
        let tasks = Arc::downgrade(&queue);
        let send = send.clone();
        let locate = locate.clone();
        std::thread::Builder::new()
            .name("folder-check".into())
            .spawn(move || {
                loop {
                    let Some(batch) = tasks.upgrade().and_then(|q| q.lock_ok().next()) else {
                        return;
                    };
                    for path in batch {
                        if tasks.strong_count() == 0 {
                            return;
                        }
                        if send.send((worker, path.clone(), None)).is_err() {
                            return;
                        }
                        let result = locate(&path);
                        if send.send((worker, path, Some(result))).is_err() {
                            return;
                        }
                    }
                }
            })?;
    }
    drop(send);
    struct Display<'a>(&'a Progress);
    impl Drop for Display<'_> {
        fn drop(&mut self) {
            self.0.checking_root.lock_ok().take();
        }
    }
    let _display = Display(p);
    let mut active = vec![None; workers];
    let mut found = HashMap::with_capacity(count);
    while found.len() < count {
        p.check()?;
        match recv.recv_timeout(Duration::from_millis(100)) {
            Ok((worker, path, None)) => active[worker] = Some(path),
            Ok((worker, path, Some(result))) => {
                active[worker] = None;
                let root = result.with_context(|| format!("无法检查目录 {path}"))?;
                found.insert(path, root);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                *p.checking_root.lock_ok() = active.iter().flatten().next().cloned();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("目录检查线程意外停止"),
        }
    }
    p.check()?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_group_same_mount_and_run_other_mounts_concurrently() {
        let (tx, rx) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let task = std::thread::spawn(move || {
            run(
                [
                    "/Volumes/A/one",
                    "/Volumes/A/two",
                    "/Volumes/B/one",
                    "/Volumes/A/one",
                ]
                .into_iter(),
                &Progress::default(),
                move |path| {
                    tx.send(path.to_owned()).unwrap();
                    if path == "/Volumes/A/one" {
                        wait.lock().unwrap().recv_timeout(Duration::from_secs(5))?;
                    }
                    Ok(())
                },
            )
        });
        let mut first = [
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ];
        first.sort();
        assert_eq!(first, ["/Volumes/A/one", "/Volumes/B/one"]);
        release.send(()).unwrap();
        assert_eq!(task.join().unwrap().unwrap().len(), 3);
        assert_eq!(rx.into_iter().collect::<Vec<_>>(), ["/Volumes/A/two"]);
    }

    #[test]
    fn cancellation_detaches_blocked_probe_and_discards_queued_checks() {
        let p = Arc::new(Progress::default());
        let progress = p.clone();
        let (tx, rx) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let task = std::thread::spawn(move || {
            run(
                ["/mnt/a/first", "/mnt/a/second"].into_iter(),
                &progress,
                move |path| {
                    tx.send(path.to_owned()).unwrap();
                    wait.lock().unwrap().recv_timeout(Duration::from_secs(5))?;
                    Ok(())
                },
            )
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "/mnt/a/first"
        );
        let start = std::time::Instant::now();
        while p.checking_root.lock().unwrap().is_none() && start.elapsed() < Duration::from_secs(2)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            p.checking_root.lock().unwrap().as_deref(),
            Some("/mnt/a/first")
        );
        p.cancel.store(true, Relaxed);
        assert!(
            task.join()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("取消")
        );
        assert!(p.checking_root.lock().unwrap().is_none());
        release.send(()).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
