use super::*;
use crate::daemon::lifecycle_fixture::{test_shared, TempDir};
use std::sync::Barrier;

struct BlockFlush {
    barrier: Arc<Barrier>,
    data: Vec<u8>,
}

impl Write for BlockFlush {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.data.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.barrier.wait();
        self.barrier.wait();
        Ok(())
    }
}

fn blocked_request(shared: &Arc<Shared>, line: &'static str) -> (Arc<Barrier>, std::thread::JoinHandle<Value>) {
    let barrier = Arc::new(Barrier::new(2));
    let shared = shared.clone();
    let mut writer = BlockFlush {
        barrier: barrier.clone(),
        data: Vec::new(),
    };
    let thread = std::thread::spawn(move || {
        serve_lines(line.as_bytes(), &mut writer, &shared, -1, false).unwrap();
        serde_json::from_slice(&writer.data).unwrap()
    });
    barrier.wait();
    (barrier, thread)
}

fn request(shared: &Arc<Shared>, line: &str, worker: bool) -> Value {
    let mut reply = Vec::new();
    serve_lines(line.as_bytes(), &mut reply, shared, -1, worker).unwrap();
    serde_json::from_slice(&reply).unwrap()
}

const SHUTDOWN: &str = r#"{"op":"shutdown"}"#;
const WRITE: &str = r#"{"op":"change_close","workspace":"w"}"#;

#[test]
fn shutdown_closes_admission_before_reply_and_counts_both_flushes() {
    let tmp = TempDir::new("drain");
    let shared = test_shared(&tmp.0).unwrap();
    assert_eq!(request(&shared, SHUTDOWN, true)["ok"], false);
    let (first, accepted) = blocked_request(&shared, WRITE);
    let (second, stopping) = blocked_request(&shared, SHUTDOWN);
    let active = *shared.active_rpcs.0.lock().unwrap();
    let late = request(&shared, WRITE, false);
    second.wait();
    assert_eq!(stopping.join().unwrap()["ok"], true);
    let remaining = *shared.active_rpcs.0.lock().unwrap();
    first.wait();
    assert_eq!(accepted.join().unwrap()["ok"], true);
    assert_eq!(late["error"], "givd is shutting down");
    assert_eq!(active, 2);
    assert_eq!(remaining, 1);
    assert_eq!(*shared.active_rpcs.0.lock().unwrap(), 0);
}

#[test]
fn accepted_rpc_is_counted_until_reply_flush() {
    let tmp = TempDir::new("flush");
    let shared = test_shared(&tmp.0).unwrap();
    let (release, accepted) = blocked_request(&shared, WRITE);
    let active = *shared.active_rpcs.0.lock().unwrap();
    release.wait();
    assert_eq!(accepted.join().unwrap()["ok"], true);
    assert_eq!(active, 1);
    assert_eq!(*shared.active_rpcs.0.lock().unwrap(), 0);
}

#[test]
fn drain_waits_for_a_previously_admitted_request_and_rejects_new_work() {
    let tmp = TempDir::new("close");
    let shared = test_shared(&tmp.0).unwrap();
    let (release, accepted) = blocked_request(&shared, WRITE);
    close_admission(&shared);
    assert!(ActiveRpcGuard::enter(&shared, false).is_none());
    let (tx, rx) = std::sync::mpsc::channel();
    let draining = shared.clone();
    let waiter = std::thread::spawn(move || {
        drain_rpcs(&draining);
        tx.send(()).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    release.wait();
    assert_eq!(accepted.join().unwrap()["ok"], true);
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    waiter.join().unwrap();
}
