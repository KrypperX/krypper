use super::*;

#[test]
fn events_are_ordered_and_json_round_trip() {
    let mut emitter = StreamEmitter::new(RecordingSink::default());
    assert_eq!(
        emitter.emit(StreamEvent::ItemStarted {
            item_id: "i".into(),
            kind: ItemKind::Message
        }),
        Ok(1)
    );
    assert_eq!(
        emitter.emit(StreamEvent::TextDelta {
            item_id: "i".into(),
            text: "hello".into()
        }),
        Ok(2)
    );
    let sink = emitter.into_inner();
    assert_eq!(sink.0.len(), 2);
    let json = serde_json::to_string(&sink.0[1]).unwrap();
    assert_eq!(
        serde_json::from_str::<StreamEnvelope>(&json).unwrap(),
        sink.0[1]
    );
}

#[test]
fn process_output_delta_round_trips_correlation_stream_and_raw_bytes() {
    let expected = serde_json::json!({
        "version": 1,
        "sequence": 5,
        "type": "process_output_delta",
        "item_id": "process-item",
        "task_id": "task-1",
        "turn_id": "turn-1",
        "run_id": "e1247645-96b6-44d8-9d40-d2be06b8d923",
        "output_sequence": 3,
        "stream": "stderr",
        "bytes": [0, 255, 10]
    });
    let decoded = serde_json::from_value::<StreamEnvelope>(expected.clone());

    assert!(
        decoded.is_ok(),
        "process output delta should be a supported event: {decoded:?}"
    );
    assert_eq!(serde_json::to_value(decoded.unwrap()).unwrap(), expected);
}

#[test]
fn process_output_observer_maps_supervisor_chunks_and_preserves_run_correlation() {
    use rejentt_sandbox::ProcessOutputObserver;
    use std::ops::ControlFlow;
    use uuid::Uuid;

    let run_id = Uuid::new_v4();
    let task_id = Uuid::new_v4();
    let turn_id = Uuid::new_v4();
    let mut emitter = StreamEmitter::new(RecordingSink::default());
    let mut observer =
        ProcessOutputEventObserver::new(&mut emitter, "item", task_id, turn_id).unwrap();
    assert_eq!(
        observer.on_output(rejentt_sandbox::ProcessOutputChunk {
            run_id,
            sequence: 7,
            stream: ProcessOutputStream::Stderr,
            bytes: &[0, 0xff, b'\n'],
        }),
        ControlFlow::Continue(())
    );
    drop(observer);

    let events = emitter.into_inner().0;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].sequence, 1);
    assert_eq!(
        events[0].event,
        StreamEvent::ProcessOutputDelta {
            item_id: "item".into(),
            task_id: task_id.to_string(),
            turn_id: turn_id.to_string(),
            run_id: run_id.to_string(),
            output_sequence: 7,
            stream: ProcessOutputStream::Stderr,
            bytes: vec![0, 0xff, b'\n'],
        }
    );
}

#[test]
fn failed_process_output_delivery_is_saved_and_stops_observation() {
    use rejentt_sandbox::ProcessOutputObserver;
    use std::ops::ControlFlow;
    use uuid::Uuid;

    let mut emitter = StreamEmitter::new(FailingSink);
    let mut observer =
        ProcessOutputEventObserver::new(&mut emitter, "item", Uuid::new_v4(), Uuid::new_v4())
            .unwrap();
    assert_eq!(
        observer.on_output(rejentt_sandbox::ProcessOutputChunk {
            run_id: Uuid::new_v4(),
            sequence: 1,
            stream: ProcessOutputStream::Stdout,
            bytes: b"output",
        }),
        ControlFlow::Break(())
    );
    assert_eq!(observer.take_error(), Some(EmitError::Sink("disconnected")));
}

#[test]
fn process_output_event_observer_bounds_correlation_metadata() {
    let mut emitter = StreamEmitter::new(RecordingSink::default());
    assert!(ProcessOutputEventObserver::new(
        &mut emitter,
        "x".repeat(MAX_PROCESS_OUTPUT_CORRELATION_ID_BYTES + 1),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
    )
    .is_err());
}
