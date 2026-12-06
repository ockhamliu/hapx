// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! JSONL persistence: line framing, half-written tails and resume.
//!
//! The record shapes themselves are round-tripped in the library tests; this
//! file exercises the file boundary a crashed run leaves behind.

use std::io::Write;

use hapx_debug::jsonl::{
    self, Envelope, JsonlWriter, OutputTarget, Record, SessionRecord, ShardRecord,
};

fn session(index: u32, event: &str) -> Record {
    Record::Session(Box::new(SessionRecord {
        envelope: Envelope::default(),
        run_id: "run-1".to_owned(),
        server: "hapx".to_owned(),
        session: index,
        event: event.to_owned(),
        at_ms: f64::from(index) * 10.0,
        duration_ms: Some(1.5),
        pid: Some(42),
        command: None,
        exit_code: None,
        reason: None,
        message: None,
    }))
}

#[test]
fn every_line_is_a_complete_tagged_object_and_survives_a_reload() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("report.jsonl");
    {
        let mut writer = JsonlWriter::create(OutputTarget::File(path.clone())).unwrap();
        writer.write(&session(1, "spawn")).unwrap();
        writer.write(&session(1, "initialize")).unwrap();
        writer.write(&session(1, "ready")).unwrap();
        assert_eq!(writer.lines_written(), 3);
    }
    let loaded = jsonl::load(&path).unwrap();
    assert_eq!(loaded.complete_lines, 3);
    assert_eq!(loaded.truncated_tail_bytes, 0);
    assert_eq!(loaded.records.len(), 3);
    for record in &loaded.records {
        match record {
            Record::Session(session) => {
                assert_eq!(session.envelope.schema, jsonl::SCHEMA);
                assert_eq!(session.envelope.schema_version, jsonl::SCHEMA_VERSION);
                assert_eq!(session.server, "hapx");
            }
            other => panic!("expected a session record, got {other:?}"),
        }
    }
}

#[test]
fn a_half_written_tail_is_ignored_then_truncated_before_append() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("report.jsonl");
    {
        let mut writer = JsonlWriter::create(OutputTarget::File(path.clone())).unwrap();
        writer.write(&session(1, "spawn")).unwrap();
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(br#"{"schema":"hapx-debug/lsp","schemaVersion":1,"type":"fragment"#)
        .unwrap();
    drop(file);

    let (mut writer, state) = jsonl::open_resume(&path).unwrap();
    assert!(state.truncated_tail_bytes > 0);
    assert_eq!(state.completed.len(), 0);
    writer.write(&session(1, "exit")).unwrap();
    drop(writer);

    let loaded = jsonl::load(&path).unwrap();
    assert_eq!(loaded.records.len(), 2);
    assert_eq!(loaded.truncated_tail_bytes, 0);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.ends_with('\n'));
    assert!(
        !text.contains(r#""type":"fragment"#),
        "the fragment is gone"
    );
}

#[test]
fn a_complete_corrupt_line_is_refused_rather_than_silently_skipped() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("report.jsonl");
    std::fs::write(&path, "not json\n").unwrap();
    let error = jsonl::load(&path).unwrap_err();
    assert!(format!("{error:#}").contains("line 1"));
}

#[test]
fn shard_coordinates_are_serializable_and_reassemble_the_ordinal_space() {
    let shard = ShardRecord { index: 2, count: 3 };
    let value = serde_json::to_value(shard).unwrap();
    assert_eq!(value, serde_json::json!({ "index": 2, "count": 3 }));
    let decoded: ShardRecord = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, shard);
    let owned: Vec<u64> = (0..9).filter(|ordinal| shard.contains(*ordinal)).collect();
    assert_eq!(owned, [1, 4, 7]);
    assert_eq!(
        serde_json::to_value(shard).unwrap()["index"],
        serde_json::json!(2)
    );
}
