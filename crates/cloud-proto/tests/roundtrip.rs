use auri_cloud_proto::*;
use auri_protocol::SessionId;

fn hello() -> Hello {
    Hello {
        version: PROTOCOL_VERSION,
        min_compatible: MIN_COMPATIBLE,
        session: SessionId(42),
        capabilities: 0b101,
    }
}

#[test]
fn hello_roundtrip() {
    let bytes = hello().encode().unwrap();
    assert_eq!(&bytes[..4], b"AURC");
    assert_eq!(Hello::decode(&bytes).unwrap(), hello());
    assert_eq!(Message::decode(&bytes).unwrap(), Message::Hello(hello()));
}

#[test]
fn hello_ack_roundtrip() {
    let m = HelloAck {
        version: PROTOCOL_VERSION,
        min_compatible: MIN_COMPATIBLE,
        accepted: false,
        health: CloudHealthCode::VersionMismatch,
    };
    let bytes = m.encode().unwrap();
    assert_eq!(HelloAck::decode(&bytes).unwrap(), m);
    assert!(matches!(
        Hello::decode(&bytes),
        Err(MessageError::KindMismatch { .. })
    ));
}

#[test]
fn all_messages_roundtrip() {
    let msgs = vec![
        Message::SentenceRecommend(SentenceRecommend {
            session: SessionId(1),
            request_id: 7,
            pinyin: "woaizhongguo".into(),
            left_context: "你好，".into(),
            right_context: "谢谢。".into(),
            max_candidates: 1,
        }),
        Message::Continuation(Continuation {
            session: SessionId(1),
            request_id: 8,
            left_context: "今天天气不错，我们".into(),
            right_context: "".into(),
            task_context: "search".into(),
            max_tokens: 96,
        }),
        Message::Cancel(Cancel {
            session: SessionId(1),
            request_id: 7,
        }),
        Message::CancelSession(CancelSession {
            session: SessionId(1),
        }),
        Message::Health(Health {
            code: CloudHealthCode::RateLimited,
            retry_after_ms: 1500,
        }),
        Message::Response(Response {
            session: SessionId(1),
            request_id: 7,
            candidates: vec![
                CloudCandidate {
                    text: "我爱中国".into(),
                    score_milli: -1200,
                },
                CloudCandidate {
                    text: "我爱中果".into(),
                    score_milli: 300,
                },
            ],
        }),
        Message::Error(ErrorMsg {
            session: SessionId(1),
            request_id: 0,
            code: CloudHealthCode::AuthError,
            detail: "denied".into(),
        }),
    ];
    for m in msgs {
        let b = m.encode().unwrap();
        assert_eq!(Message::decode(&b).unwrap(), m);
    }
}

#[test]
fn oversize_frame_rejected() {
    // Encode side.
    let big = vec![0u8; MAX_FRAME_BYTES + 1];
    assert!(matches!(
        encode_frame(FrameKind::Response, &big),
        Err(FrameError::Oversize { .. })
    ));
    // Exactly at the limit is fine.
    assert!(encode_frame(FrameKind::Response, &big[..MAX_FRAME_BYTES]).is_ok());

    // Decode side: header alone claiming a huge payload is rejected without the payload.
    let mut hdr = Vec::new();
    hdr.extend_from_slice(&MAGIC.to_be_bytes());
    hdr.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    hdr.extend_from_slice(&(FrameKind::Response as u16).to_be_bytes());
    hdr.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(matches!(
        parse_header(&hdr),
        Err(FrameError::Oversize { .. })
    ));
    assert!(matches!(
        decode_frame(&hdr),
        Err(FrameError::Oversize { .. })
    ));

    // Stream assembler rejects on header, before buffering payload.
    let mut asm = FrameAssembler::new();
    asm.feed(&hdr);
    assert!(matches!(asm.next_frame(), Err(FrameError::Oversize { .. })));
    assert_eq!(asm.buffered(), 0);
}

#[test]
fn bad_headers_and_payloads() {
    let good = hello().encode().unwrap();
    let mut bad = good.clone();
    bad[0] ^= 0xff;
    assert!(matches!(decode_frame(&bad), Err(FrameError::BadMagic(_))));
    let mut bad = good.clone();
    bad[5] = 9;
    assert!(matches!(
        decode_frame(&bad),
        Err(FrameError::UnsupportedVersion(9))
    ));
    let mut bad = good.clone();
    bad[7] = 99;
    assert!(matches!(
        decode_frame(&bad),
        Err(FrameError::UnknownKind(99))
    ));
    assert!(matches!(
        decode_frame(&good[..good.len() - 1]),
        Err(FrameError::Truncated { .. })
    ));
    let mut long = good.clone();
    long.push(0);
    assert!(matches!(decode_frame(&long), Err(FrameError::Trailing(1))));

    // Lying string length inside a valid frame -> Truncated, no huge alloc.
    let mut p = Vec::new();
    p.extend_from_slice(&1u64.to_be_bytes());
    p.extend_from_slice(&1u64.to_be_bytes());
    p.extend_from_slice(&1u16.to_be_bytes());
    p.extend_from_slice(&u32::MAX.to_be_bytes());
    let f = encode_frame(FrameKind::SentenceRecommend, &p).unwrap();
    assert_eq!(SentenceRecommend::decode(&f), Err(MessageError::Truncated));
}

#[test]
fn memory_duplex_loopback_cancel_and_recommend() {
    let (mut rt, mut helper) = MemoryDuplex::pair();
    assert_eq!(helper.try_recv_frame().unwrap(), None);

    let rec = SentenceRecommend {
        session: SessionId(9),
        request_id: 1,
        pinyin: "nihao".into(),
        left_context: String::new(),
        right_context: String::new(),
        max_candidates: 5,
    };
    let cancel = Cancel {
        session: SessionId(9),
        request_id: 1,
    };
    rt.send_frame(&rec.encode().unwrap()).unwrap();
    rt.send_frame(&cancel.encode().unwrap()).unwrap();

    // FIFO order.
    let a = helper.try_recv_frame().unwrap().unwrap();
    let b = helper.try_recv_frame().unwrap().unwrap();
    assert_eq!(SentenceRecommend::decode(&a).unwrap(), rec);
    assert_eq!(Cancel::decode(&b).unwrap(), cancel);
    assert_eq!(helper.try_recv_frame().unwrap(), None);

    // Reverse direction.
    let resp = Response {
        session: SessionId(9),
        request_id: 1,
        candidates: vec![],
    };
    helper.send_frame(&resp.encode().unwrap()).unwrap();
    assert_eq!(
        Response::decode(&rt.try_recv_frame().unwrap().unwrap()).unwrap(),
        resp
    );

    // Close semantics: queued frames drain, then Closed.
    rt.send_frame(&cancel.encode().unwrap()).unwrap();
    drop(rt);
    assert!(helper.try_recv_frame().unwrap().is_some());
    assert_eq!(helper.try_recv_frame(), Err(TransportError::Closed));
    assert_eq!(helper.send_frame(&[0]), Err(TransportError::Closed));
}

#[test]
fn memory_duplex_backpressure_and_size() {
    let (mut a, _b) = MemoryDuplex::pair_with_capacity(1);
    a.send_frame(&[1]).unwrap();
    assert_eq!(a.send_frame(&[2]), Err(TransportError::Full));
    let huge = vec![0u8; HEADER_LEN + MAX_FRAME_BYTES + 1];
    assert!(matches!(
        a.send_frame(&huge),
        Err(TransportError::FrameTooLarge { .. })
    ));
}

#[test]
fn secure_buffer_consume_and_shrink() {
    let mut b = SecureBuffer::new();
    b.extend_from_slice(&vec![0xAB; 40 * 1024]);
    assert!(b.capacity() > SHRINK_THRESHOLD);
    b.consume(40 * 1024 - 10);
    assert_eq!(b.as_slice(), &[0xAB; 10]);
    assert!(b.capacity() <= SHRINK_THRESHOLD);
    b.consume(100);
    assert!(b.is_empty());
}

#[test]
fn assembler_handles_split_and_coalesced_frames() {
    let f1 = hello().encode().unwrap();
    let f2 = Cancel {
        session: SessionId(1),
        request_id: 2,
    }
    .encode()
    .unwrap();
    let mut all = f1.clone();
    all.extend_from_slice(&f2);
    let mut asm = FrameAssembler::new();
    let mut out = Vec::new();
    for chunk in all.chunks(5) {
        asm.feed(chunk);
        while let Some(f) = asm.next_frame().unwrap() {
            out.push(f.kind);
        }
    }
    assert_eq!(out, vec![FrameKind::Hello, FrameKind::Cancel]);
    assert_eq!(asm.buffered(), 0);
}

#[test]
fn protocol_v2_layout_is_incompatible_with_v1() {
    assert_eq!(PROTOCOL_VERSION, 2);
    assert_eq!(MIN_COMPATIBLE, 2);
    // A v1 header is refused before any payload is looked at.
    let mut v1 = hello().encode().unwrap();
    v1[4..6].copy_from_slice(&1u16.to_be_bytes());
    assert!(matches!(
        decode_frame(&v1),
        Err(FrameError::UnsupportedVersion(1))
    ));
}

#[test]
fn sentence_recommend_carries_right_context_in_wire_order() {
    let m = SentenceRecommend {
        session: SessionId(3),
        request_id: 4,
        pinyin: "ni".into(),
        left_context: "L".into(),
        right_context: "R".into(),
        max_candidates: 1,
    };
    let f = decode_frame(&m.encode().unwrap()).unwrap();
    let mut want = Vec::new();
    want.extend_from_slice(&3u64.to_be_bytes());
    want.extend_from_slice(&4u64.to_be_bytes());
    want.extend_from_slice(&1u16.to_be_bytes());
    for s in ["ni", "L", "R"] {
        want.extend_from_slice(&(s.len() as u32).to_be_bytes());
        want.extend_from_slice(s.as_bytes());
    }
    assert_eq!(f.payload, want);
    // A v1-shaped payload (no right_context) is truncated, never silently accepted.
    let mut old = want.clone();
    old.truncate(old.len() - 5);
    let f = encode_frame(FrameKind::SentenceRecommend, &old).unwrap();
    assert_eq!(SentenceRecommend::decode(&f), Err(MessageError::Truncated));
}

#[test]
fn continuation_wire_order_empty_task_context_and_truncation() {
    let m = Continuation {
        session: SessionId(5),
        request_id: 6,
        left_context: "L".into(),
        right_context: "R".into(),
        task_context: String::new(),
        max_tokens: 64,
    };
    let f = decode_frame(&m.encode().unwrap()).unwrap();
    let mut want = Vec::new();
    want.extend_from_slice(&5u64.to_be_bytes());
    want.extend_from_slice(&6u64.to_be_bytes());
    want.extend_from_slice(&64u16.to_be_bytes());
    for s in ["L", "R", ""] {
        want.extend_from_slice(&(s.len() as u32).to_be_bytes());
        want.extend_from_slice(s.as_bytes());
    }
    assert_eq!(f.payload, want);
    assert_eq!(Continuation::decode(&m.encode().unwrap()).unwrap(), m);

    // Missing task_context string → Truncated.
    let short = encode_frame(FrameKind::Continuation, &want[..want.len() - 4]).unwrap();
    assert_eq!(Continuation::decode(&short), Err(MessageError::Truncated));
    // Trailing garbage → rejected.
    let mut long = want.clone();
    long.push(0);
    let long = encode_frame(FrameKind::Continuation, &long).unwrap();
    assert_eq!(Continuation::decode(&long), Err(MessageError::Trailing(1)));
    // Bad UTF-8 in the new field.
    let mut bad = want[..want.len() - 4].to_vec();
    bad.extend_from_slice(&1u32.to_be_bytes());
    bad.push(0xff);
    let bad = encode_frame(FrameKind::Continuation, &bad).unwrap();
    assert_eq!(Continuation::decode(&bad), Err(MessageError::BadUtf8));
}

#[test]
fn text_bearing_requests_never_debug_print_user_text() {
    let rec = SentenceRecommend {
        session: SessionId(1),
        request_id: 1,
        pinyin: "SECRETPY".into(),
        left_context: "SECRETLEFT".into(),
        right_context: "SECRETRIGHT".into(),
        max_candidates: 1,
    };
    let cont = Continuation {
        session: SessionId(1),
        request_id: 2,
        left_context: "SECRETLEFT".into(),
        right_context: "SECRETRIGHT".into(),
        task_context: "SECRETTASK".into(),
        max_tokens: 8,
    };
    for dbg in [format!("{rec:?}"), format!("{cont:?}")] {
        assert!(!dbg.contains("SECRET"), "{dbg}");
    }
}
