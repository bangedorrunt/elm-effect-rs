//! File-backed log across real restarts. Each test uses its own file under the
//! system temp dir, so tests run in parallel without sharing state.

use std::fs;
use std::path::PathBuf;

use elm_effect_journal::durable_log::{AppendError, DurableLog, FileLog, Offset, SCHEMA_VERSION};

fn envelope(producer: &str, epoch: u64, seq: u64, payload: &str) -> String {
    format!(
        "{{\"v\":{SCHEMA_VERSION},\"producer\":{{\"producer_id\":\"{producer}\",\"epoch\":{epoch},\"seq\":{seq}}},\"payload\":{payload}}}"
    )
}

/// A unique path per test run, removed at the end of each test.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "elm-file-log-{name}-{}-{nanos}.jsonl",
            std::process::id()
        ));
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_file(self.0.with_extension("compacting"));
        let mut lock = self.0.as_os_str().to_owned();
        lock.push(".lock");
        let _ = fs::remove_file(PathBuf::from(lock));
    }
}

#[test]
fn a_second_writer_is_refused_until_the_first_handle_closes() {
    let scratch = Scratch::new("one-writer");
    let first = FileLog::open(&scratch.0).unwrap();
    let refused = FileLog::open(&scratch.0).expect_err("two writers splice records");
    assert!(
        format!("{refused}").contains("already open by another writer"),
        "the refusal names the fence: {refused}"
    );
    drop(first);
    FileLog::open(&scratch.0).expect("the fence is released with the handle");
}

#[test]
fn records_and_offsets_survive_reopen() {
    let scratch = Scratch::new("reopen");
    let first;
    {
        let log = FileLog::open(&scratch.0).unwrap();
        first = log.append_json(&envelope("p", 0, 0, r#"{"a":1}"#)).unwrap();
        log.append_json(&envelope("p", 0, 1, r#"{"b":2}"#)).unwrap();
    }
    let log = FileLog::open(&scratch.0).unwrap();
    let readings = log.read_from(&Offset::Start).unwrap();
    assert_eq!(readings.len(), 2, "both records come back after a restart");
    assert_eq!(readings[0].0, first, "offsets are the same after a restart");
    assert_eq!(readings[0].1, r#"{"a":1}"#);
    assert_eq!(readings[1].1, r#"{"b":2}"#);
    // The next append continues the sequence and mints a later offset.
    let third = log.append_json(&envelope("p", 0, 2, r#"{"c":3}"#)).unwrap();
    assert!(readings[1].0 != third);
}

#[test]
fn fencing_state_survives_reopen() {
    let scratch = Scratch::new("fence");
    {
        let log = FileLog::open(&scratch.0).unwrap();
        log.append_json(&envelope("p", 1, 0, "1")).unwrap();
    }
    let log = FileLog::open(&scratch.0).unwrap();
    assert_eq!(
        log.append_json(&envelope("p", 0, 1, "2")),
        Err(AppendError::StaleEpoch {
            producer: "p".into(),
            sent: 0,
            current: 1
        }),
        "a restart does not reopen an old epoch"
    );
    assert_eq!(
        log.append_json(&envelope("p", 1, 5, "2")),
        Err(AppendError::SeqGap {
            got: 5,
            last: Some(0)
        }),
        "the sequence resumes where it stopped"
    );
    // The same triple with the same bytes still dedupes across the restart.
    assert!(log.append_json(&envelope("p", 1, 0, "1")).is_ok());
    assert_eq!(log.read_from(&Offset::Start).unwrap().len(), 1);
}

#[test]
fn torn_tail_is_discarded_and_the_retry_is_accepted() {
    let scratch = Scratch::new("torn");
    {
        let log = FileLog::open(&scratch.0).unwrap();
        log.append_json(&envelope("p", 0, 0, "1")).unwrap();
    }
    // Simulate a crash mid-write: a partial line with no newline.
    let mut text = fs::read_to_string(&scratch.0).unwrap();
    text.push_str("{\"offset\":\"000000000000000000");
    fs::write(&scratch.0, text).unwrap();

    let log = FileLog::open(&scratch.0).unwrap();
    assert_eq!(
        log.read_from(&Offset::Start).unwrap().len(),
        1,
        "the torn line is gone"
    );
    // That append never returned Ok, so its seq is free for the retry.
    assert!(log.append_json(&envelope("p", 0, 1, "2")).is_ok());
}

#[test]
fn corrupt_complete_line_fails_the_open() {
    let scratch = Scratch::new("corrupt");
    fs::write(&scratch.0, "not json at all\n").unwrap();
    let err = FileLog::open(&scratch.0).unwrap_err();
    assert!(
        matches!(err, AppendError::Storage(ref m) if m.contains("line 1")),
        "{err:?}"
    );
}

#[test]
fn compaction_rewrites_the_file_and_keeps_offsets() {
    let scratch = Scratch::new("compact");
    let keep_from;
    {
        let log = FileLog::open(&scratch.0).unwrap();
        log.append_json(&envelope("p", 0, 0, "1")).unwrap();
        log.append_json(&envelope("p", 0, 1, "2")).unwrap();
        keep_from = log.append_json(&envelope("p", 0, 2, "3")).unwrap();
        assert_eq!(log.compact_before(&keep_from).unwrap(), 2);
    }
    let log = FileLog::open(&scratch.0).unwrap();
    let readings = log.read_from(&Offset::Start).unwrap();
    assert_eq!(readings.len(), 1, "only the kept record is in the file");
    assert_eq!(
        readings[0].0, keep_from,
        "its offset is unchanged by compaction"
    );
    assert_eq!(
        fs::read_to_string(&scratch.0).unwrap().lines().count(),
        2,
        "checkpoint line plus the kept record"
    );
    // The checkpoint keeps the sequence history, so the next seq is accepted
    // and a retry of an old seq is still a duplicate after its record is
    // gone (PROTOCOL.md §5.2.1: any `seq <= lastSeq`). It answers the
    // producer's newest offset, since its own record was compacted away.
    assert_eq!(
        log.append_json(&envelope("p", 0, 1, "5")),
        Ok(keep_from.clone())
    );
    assert_eq!(
        log.read_from(&Offset::Start).unwrap().len(),
        1,
        "nothing appended"
    );
    assert!(log.append_json(&envelope("p", 0, 3, "4")).is_ok());
}

/// PROTOCOL.md §5.2.1 and §5.3: a retry of the closing append is a duplicate
/// even after compaction dropped its record and the log was reopened.
#[test]
fn a_compacted_closing_append_still_dedupes_after_reopen() {
    let scratch = Scratch::new("compact-close");
    let closed_at;
    {
        let log = FileLog::open(&scratch.0).unwrap();
        log.append_json(&envelope("p", 0, 0, "1")).unwrap();
        closed_at = log
            .append_json_and_close(&envelope("p", 0, 1, "2"))
            .unwrap();
        let Offset::At(raw) = &closed_at else {
            panic!("minted offset")
        };
        let past = Offset::At(format!("{:020}", raw.parse::<u64>().unwrap() + 1));
        // Nothing is minted past the closing append, so compact before it.
        assert!(log.compact_before(&past).is_err());
        assert_eq!(log.compact_before(&closed_at).unwrap(), 1);
    }
    let log = FileLog::open(&scratch.0).unwrap();
    assert!(log.is_closed());
    assert_eq!(
        log.append_json_and_close(&envelope("p", 0, 1, "2")),
        Ok(closed_at),
        "the closing triple dedupes"
    );
    assert_eq!(
        log.append_json(&envelope("p", 0, 0, "1")),
        Err(AppendError::Closed),
        "an earlier triple on a closed stream is refused"
    );
}

/// PROTOCOL.md §5.2.1: an append-and-close whose triple the log already
/// accepted is a duplicate. The reference server answers 204 before it
/// applies the close, so the stream stays open.
#[test]
fn a_duplicate_append_and_close_leaves_an_open_stream_open() {
    let scratch = Scratch::new("dup-close");
    let log = FileLog::open(&scratch.0).unwrap();
    let first = log.append_json(&envelope("p", 0, 0, "1")).unwrap();
    assert_eq!(
        log.append_json_and_close(&envelope("p", 0, 0, "1")),
        Ok(first)
    );
    assert!(!log.is_closed(), "a duplicate does not close the stream");
    assert!(log.append_json(&envelope("p", 0, 1, "2")).is_ok());
    drop(log);
    assert!(!FileLog::open(&scratch.0).unwrap().is_closed());
}
