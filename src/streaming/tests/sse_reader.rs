use super::*;

#[test]
fn sse_decoder_ignores_unknown_fields_and_resets_between_events() {
    let mut decoder = SseDecoder::new(1024);
    let frames = decoder
        .push(b"id: 7\nretry: 1000\nevent: first\ndata: one\n\ndata: two\n\n")
        .unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].event.as_deref(), Some("first"));
    assert_eq!(frames[0].data, "one");
    assert_eq!(frames[1].event, None);
    assert_eq!(frames[1].data, "two");
    assert_eq!(decoder.finish(), Ok(()));
}

#[test]
fn sse_reader_delivers_frames_without_waiting_for_eof() {
    let mut reader = std::io::Cursor::new(b"data: first\n\ndata: second\n\n".to_vec());
    let mut seen = Vec::new();
    let result = consume_sse(&mut reader, 1024, |frame| {
        seen.push(frame.data);
        Ok::<(), ()>(())
    });
    assert!(result.is_ok());
    assert_eq!(seen, vec!["first", "second"]);
}

#[test]
fn sse_reader_propagates_consumer_cancellation() {
    let mut reader = std::io::Cursor::new(b"data: first\n\ndata: second\n\n".to_vec());
    let result = consume_sse(&mut reader, 1024, |_| Err("cancelled"));
    assert!(matches!(result, Err(SseReadError::Consumer("cancelled"))));
}

#[test]
fn sse_reader_rejects_truncated_frame_at_eof() {
    let mut input = std::io::Cursor::new(b"event: content_block_delta\ndata: {\"delta\":".to_vec());
    let result = consume_sse(&mut input, 1024, |_frame| Ok::<_, ()>(()));
    assert!(matches!(
        result,
        Err(SseReadError::Decode(SseDecodeError::TruncatedFrame))
    ));
}

#[test]
fn sse_reader_accepts_complete_frame_at_eof() {
    let mut input = std::io::Cursor::new(b"data: ok\n\n".to_vec());
    let mut frames = Vec::new();
    consume_sse(&mut input, 1024, |frame| {
        frames.push(frame);
        Ok::<_, ()>(())
    })
    .expect("complete stream");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "ok");
}

#[test]
fn sse_reader_rejects_cumulative_bytes_over_limit_across_small_events() {
    let input = b"data: x\n\n".repeat(32);
    let mut reader = std::io::Cursor::new(input);
    let mut delivered = 0;
    let result = consume_sse(&mut reader, 64, |_| {
        delivered += 1;
        Ok::<(), ()>(())
    });

    assert!(matches!(result, Err(SseReadError::StreamTooLarge)));
    assert_eq!(delivered, 0);
}

#[test]
fn sse_reader_rejects_excessive_empty_and_heartbeat_frames() {
    let input = b":\n\n".repeat(crate::contracts::sse::MAX_SSE_FRAME_COUNT + 1);
    let mut reader = std::io::Cursor::new(input);
    let result = consume_sse(&mut reader, 2 * 1024 * 1024, |_| Ok::<(), ()>(()));

    assert!(matches!(result, Err(SseReadError::TooManyFrames)));
}

#[test]
fn sse_reader_delivers_the_last_allowed_frame_but_not_the_overflow_frame() {
    let mut input = b": heartbeat\n\n".repeat(crate::contracts::sse::MAX_SSE_FRAME_COUNT - 1);
    input.extend_from_slice(b"data: last allowed\n\n");
    let last_allowed_end = input.len();
    input.extend_from_slice(b"data: overflow\n\n");

    for capacity in [17, 4096] {
        for (wire, overflow) in [(&input[..last_allowed_end], false), (&input[..], true)] {
            let mut reader = ReadInChunks {
                reader: std::io::Cursor::new(wire),
                capacity,
            };
            let mut seen = Vec::new();
            let result = consume_sse(&mut reader, 2 * 1024 * 1024, |frame| {
                seen.push(frame.data);
                Ok::<_, ()>(())
            });
            if overflow {
                assert!(matches!(result, Err(SseReadError::TooManyFrames)));
            } else {
                result.expect("the exact frame limit is permitted");
            }
            assert_eq!(seen, ["last allowed"]);
        }
    }
}

#[test]
fn sse_reader_accepts_a_long_stream_within_both_limits() {
    let input = b"data: x\n\n".repeat(20_000);
    let mut reader = std::io::Cursor::new(input);
    let mut delivered = 0;
    consume_sse(&mut reader, 2 * 1024 * 1024, |_| {
        delivered += 1;
        Ok::<(), ()>(())
    })
    .expect("long stream remains within byte and frame limits");

    assert_eq!(delivered, 20_000);
}

#[test]
fn sse_decoder_limits_each_frame_not_the_entire_read_chunk() {
    let mut decoder = SseDecoder::new(9);
    let frames = decoder.push(b"data: a\n\ndata: b\n\n").unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].data, "a");
    assert_eq!(frames[1].data, "b");
}

#[test]
fn sse_decoder_resets_after_invalid_utf8() {
    let mut decoder = SseDecoder::new(32);
    assert_eq!(
        decoder.push(b"data: \xff\n"),
        Err(SseDecodeError::InvalidUtf8)
    );
    let frames = decoder.push(b"data: ok\n\n").unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "ok");
}

#[test]
fn sse_reader_stops_at_consumer_disconnect_before_a_corrupt_later_frame() {
    let input = b"data: first\n\ndata: \xff\n\n";
    for capacity in [1, input.len()] {
        let mut reader = ReadInChunks {
            reader: std::io::Cursor::new(input),
            capacity,
        };
        let mut seen = Vec::new();
        let result = consume_sse(&mut reader, 1024, |event| {
            seen.push(event.data);
            Err("disconnected")
        });
        assert!(matches!(
            result,
            Err(SseReadError::Consumer("disconnected"))
        ));
        assert_eq!(seen, ["first"]);
    }
}

#[test]
fn sse_reader_delivers_valid_prefix_but_still_rejects_corrupt_frame() {
    let input = b"data: first\n\ndata: \xff\n\n";
    for capacity in [1, input.len()] {
        let mut reader = ReadInChunks {
            reader: std::io::Cursor::new(input),
            capacity,
        };
        let mut seen = Vec::new();
        let result = consume_sse(&mut reader, 1024, |event| {
            seen.push(event.data);
            Ok::<_, ()>(())
        });
        assert!(matches!(
            result,
            Err(SseReadError::Decode(SseDecodeError::InvalidUtf8))
        ));
        assert_eq!(seen, ["first"]);
    }
}

struct ReadInChunks<R> {
    reader: R,
    capacity: usize,
}

impl<R: std::io::Read> std::io::Read for ReadInChunks<R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        let len = output.len().min(self.capacity);
        self.reader.read(&mut output[..len])
    }
}

#[test]
fn sse_reader_strips_only_one_leading_bom_across_read_boundaries() {
    let input = b"\xef\xbb\xbfevent: first\r\ndata: ready\r\n\r\n\xef\xbb\xbfdata: ignored\ndata: \xef\xbb\xbfpreserved\n\n";
    let expected = [
        SseFrame {
            event: Some("first".into()),
            data: "ready".into(),
        },
        SseFrame {
            event: None,
            data: "\u{feff}preserved".into(),
        },
    ];
    for capacity in [1, 2, input.len()] {
        let mut reader = ReadInChunks {
            reader: std::io::Cursor::new(input),
            capacity,
        };
        let mut frames = Vec::new();
        consume_sse(&mut reader, input.len(), |frame| {
            frames.push(frame);
            Ok::<_, ()>(())
        })
        .unwrap();
        assert_eq!(frames, expected);
    }

    let mut decoder = SseDecoder::new(64);
    let frames = decoder
        .push(b"\xef\xbb\xbf\xef\xbb\xbfdata: ignored\ndata: after\n\n")
        .unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "after");
    assert_eq!(decoder.finish(), Ok(()));
}

#[test]
fn sse_bom_still_counts_toward_wire_byte_limits() {
    let input = b"\xef\xbb\xbfdata: x\n\n";
    let mut decoder = SseDecoder::new(input.len() - 1);
    assert_eq!(decoder.push(input), Err(SseDecodeError::FrameTooLarge));
    let mut reader = std::io::Cursor::new(input);
    assert!(matches!(
        consume_sse(&mut reader, input.len() - 1, |_: SseFrame| Ok::<_, ()>(())),
        Err(SseReadError::StreamTooLarge)
    ));
}

#[test]
fn sse_bom_only_is_empty_but_a_partial_bom_is_truncated() {
    let mut decoder = SseDecoder::new(3);
    assert!(decoder.push(b"\xef\xbb").unwrap().is_empty());
    assert_eq!(decoder.finish(), Err(SseDecodeError::TruncatedFrame));
    assert!(decoder.push(b"\xbf").unwrap().is_empty());
    assert_eq!(decoder.finish(), Ok(()));
}

#[test]
fn sse_reader_applies_existing_utf8_validation_to_heartbeat_comments() {
    for input in [
        b": heartbeat \xff\ndata: not-delivered\n\n".as_slice(),
        b"\xef\xbb\xbf: heartbeat \xff\ndata: not-delivered\n\n",
    ] {
        for capacity in [1, input.len()] {
            let mut reader = ReadInChunks {
                reader: std::io::Cursor::new(input),
                capacity,
            };
            let mut delivered = 0;
            let result = consume_sse(&mut reader, 1024, |_: SseFrame| {
                delivered += 1;
                Ok::<_, ()>(())
            });
            assert!(matches!(
                result,
                Err(SseReadError::Decode(SseDecodeError::InvalidUtf8))
            ));
            assert_eq!(delivered, 0);
        }
    }
    let mut decoder = SseDecoder::new(64);
    let frames = decoder
        .push("\u{feff}: heartbeat café\r\ndata: ok\r\n\r\n".as_bytes())
        .unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "ok");
}
