//! Slow `services.lock` waits log one WARN per contention episode.

use super::logging_tests::EventRecorder;
use super::*;
use std::sync::{Arc, Barrier};

fn slow_wait_warnings(recorder: &EventRecorder) -> Vec<HashMap<String, String>> {
    recorder
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|fields| {
            fields.get("level").map(String::as_str) == Some("WARN")
                && fields
                    .get("message")
                    .is_some_and(|message| message.contains("after slow wait"))
        })
        .cloned()
        .collect()
}

#[test]
fn slow_waits_in_one_contention_episode_log_one_warn() {
    let dir = tempfile::tempdir().unwrap();
    let registry = FileRegistry::new(dir.path()).unwrap();
    let lock = dir.path().join(REGISTRY_LOCK_FILE);

    let recorder = EventRecorder::default();
    let dispatch = tracing::Dispatch::new(recorder.clone());
    tracing::dispatcher::with_default(&dispatch, || {
        for _ in 0..5 {
            registry.log_lock_wait(Duration::from_millis(300), &lock);
        }
    });

    let warnings = slow_wait_warnings(&recorder);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(
        warnings[0].get("merged_slow_waits").map(String::as_str),
        Some("0")
    );
}

#[test]
fn concurrent_slow_lock_waits_share_one_warn() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(
        FileRegistry::new_with_lock_policy(
            dir.path(),
            Duration::from_secs(10),
            Duration::from_millis(1),
        )
        .unwrap(),
    );
    let mut keys = Vec::new();
    for port in 19100..19103 {
        let entry = ServiceEntry::new("maya", "127.0.0.1", port);
        keys.push(entry.key());
        registry.register(entry).unwrap();
    }
    // Another process's write transaction, holding `services.lock`.
    let holder = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.path().join(REGISTRY_LOCK_FILE))
        .unwrap();
    FileExt::lock(&holder).unwrap();

    let recorder = EventRecorder::default();
    let dispatch = tracing::Dispatch::new(recorder.clone());
    let started = Arc::new(Barrier::new(keys.len() + 1));
    let writers: Vec<_> = keys
        .into_iter()
        .map(|key| {
            let registry = Arc::clone(&registry);
            let dispatch = dispatch.clone();
            let started = Arc::clone(&started);
            std::thread::spawn(move || {
                started.wait();
                tracing::dispatcher::with_default(&dispatch, || {
                    assert!(registry.heartbeat(&key).unwrap());
                });
            })
        })
        .collect();
    started.wait();
    std::thread::sleep(Duration::from_millis(400));
    FileExt::unlock(&holder).unwrap();
    for writer in writers {
        writer.join().unwrap();
    }

    let warnings = slow_wait_warnings(&recorder);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}
