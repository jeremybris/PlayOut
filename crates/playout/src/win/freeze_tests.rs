use std::sync::mpsc;

use super::*;

/// A thread that works without end is read while it works, and goes on afterwards.
#[test]
fn a_busy_thread_is_read_and_goes_on() {
    static ROUNDS: AtomicU64 = AtomicU64::new(0);
    static STOP: AtomicU32 = AtomicU32::new(0);
    let (sender, id) = mpsc::channel();
    let busy = std::thread::spawn(move || {
        // SAFETY: no arguments.
        sender.send(unsafe { GetCurrentThreadId() }).unwrap();
        while STOP.load(Ordering::SeqCst) == 0 {
            // Large blocks: the lock of the heap is often held when the thread is stopped.
            for size in [40, 5_000, 70_000, 700_000] {
                std::hint::black_box(Vec::<u8>::with_capacity(size));
            }
            ROUNDS.fetch_add(1, Ordering::SeqCst);
        }
    });
    let id = id.recv().unwrap();
    for _ in 0..2_000 {
        let frames = stack_of(id).expect("a stack");
        assert!(frames.len() > 3, "{frames:?}");
        // All the way up: every thread starts in ntdll.
        let outermost = place(*frames.last().unwrap());
        assert!(
            outermost.starts_with("ntdll.dll"),
            "{:?}",
            frames.iter().map(|f| place(*f)).collect::<Vec<_>>()
        );
    }
    let before = ROUNDS.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(100));
    assert!(ROUNDS.load(Ordering::SeqCst) > before);
    assert!(cpu_time(id).unwrap() > Duration::ZERO);
    STOP.store(1, Ordering::SeqCst);
    busy.join().unwrap();
}

#[test]
fn a_long_log_starts_again() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("freeze.log");
    append_to(&file, "one\n").unwrap();
    append_to(&file, "two\n").unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");
    std::fs::write(&file, vec![b'x'; MAX_LOG_BYTES as usize + 1]).unwrap();
    append_to(&file, "three\n").unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "three\n");
    assert!(dir.path().join("freeze.old.log").exists());
}
