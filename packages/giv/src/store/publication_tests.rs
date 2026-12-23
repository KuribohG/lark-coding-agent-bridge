use super::*;

thread_local! {
    static BEFORE_CACHE_INSERT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

pub(super) fn before_cache_insert() {
    if let Some(pause) = BEFORE_CACHE_INSERT.take() {
        pause();
    }
}

#[test]
fn delayed_cache_fill_cannot_resurrect_a_collected_oid() {
    use std::sync::mpsc::channel;
    use std::time::Duration;

    let dir = std::env::temp_dir().join(format!("giv-gc-cache-{}", crate::meta::unique_suffix()));
    let store = ObjectStore::open(&dir, None).unwrap();
    let oid = store.write_blob(b"detached").unwrap();
    store.compact(None, 0).unwrap();
    let (ready, captured) = channel();
    let (resume, wait) = channel();
    let limit = Duration::from_secs(10);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            BEFORE_CACHE_INSERT.set(Some(Box::new(move || {
                ready.send(()).unwrap();
                wait.recv_timeout(limit).unwrap();
            })));
            store.read_raw(&oid).unwrap()
        });
        captured.recv_timeout(limit).unwrap();
        store.compact(Some(&HashSet::new()), 0).unwrap();
        resume.send(()).unwrap();
        assert_eq!(reader.join().unwrap().1, b"detached");
    });
    let found = store.resolve_oid_prefix(&oid.to_string()).unwrap();
    drop(store);
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(found, None, "a new publisher must use the current index");
}
