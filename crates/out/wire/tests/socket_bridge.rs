//! Integration tests proving `styx-wire` bridges wire frames onto a local `styx-socket`
//! shared-memory ring (`Producer` -> `Reader`) consumed as ordinary `FrameLease`s.

use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

use styx_format::FourCc;
use styx_frame::{BufferSize, COPY_INTO, FramePool};
use styx_socket::{Limits, Producer, ProducerConfig, Reader};
use styx_wire::{
    COPY_WIRE_IN, ChunkHeader, FrameChunks, FrameDescriptor, FrameReceiver, HEADER_LEN,
    SocketBridge,
};

fn connect_pair(producer: &mut Producer<()>) -> Reader {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wire-bridge.sock");
    let listener = UnixListener::bind(&path).expect("bind");
    let client = thread::spawn(move || {
        let stream = UnixStream::connect(&path).expect("connect");
        Reader::connect(stream).expect("handshake")
    });
    let (stream, _) = listener.accept().expect("accept");
    producer
        .accept(
            stream,
            Limits {
                max_held: 2,
                max_hold: None,
            },
        )
        .expect("producer accept");
    client.join().expect("reader thread")
}

#[test]
fn wire_chunks_bridge_directly_onto_socket_ring_for_ordinary_frame_lease_reader() {
    // 172x320 RGB565 BE = 110,080 bytes (14 chunks at 8192-byte Orion serial MTU).
    let desc_rgb = FrameDescriptor::packed(FourCc::RGBR, 172, 320).unwrap();
    let desc_r8 = FrameDescriptor::packed(FourCc::R8, 64, 32).unwrap();

    let mut producer = Producer::new(ProducerConfig {
        payload: desc_rgb.total_len as usize,
        buffers: 4,
        history: 8,
    })
    .expect("producer");
    let mut reader = connect_pair(&mut producer);
    let mut bridge = SocketBridge::new();

    let rgb_bytes: Vec<u8> = (0..desc_rgb.total_len as usize)
        .map(|i| ((i * 29) ^ (i >> 6)) as u8)
        .collect();
    let r8_bytes: Vec<u8> = (0..desc_r8.total_len as usize)
        .map(|i| (i.wrapping_mul(13) + 5) as u8)
        .collect();
    let mut tx_buf = [0_u8; 8192];

    let wire_before = COPY_WIRE_IN.bytes();
    let copy_into_before = COPY_INTO.copies();

    // Publish multi-chunk RGBR frame directly into the socket ring's memfd buffer.
    let mut chunks = FrameChunks::new(101, desc_rgb, &rgb_bytes, tx_buf.len()).unwrap();
    let mut published_seq = None;
    while let Some(res) = chunks.next_into(&mut tx_buf) {
        let n = res.unwrap();
        if let Some(seq) = bridge.push(&mut producer, &tx_buf[..n], 1_111_000).unwrap() {
            assert!(published_seq.is_none());
            published_seq = Some(seq);
        }
    }
    assert!(published_seq.is_some());

    // Reader receives an ordinary FrameLease over the shared-memory ring with zero extra copy.
    let frame = reader
        .next_frame()
        .expect("read")
        .expect("rgb frame present");
    let lease = frame.lease();
    assert_eq!(lease.id(), 101);
    assert_eq!(lease.timestamp_ns(), 1_111_000);
    assert_eq!(lease.format().code, FourCc::RGBR);
    assert_eq!(lease.format().resolution.width.get(), 172);
    assert_eq!(lease.format().resolution.height.get(), 320);
    assert_eq!(lease.layouts()[0].stride, 344);
    assert_eq!(lease.layouts()[0].len, 110_080);

    let shared = lease.share();
    assert_eq!(shared.holders(), 2);
    let received_rgb = frame
        .read(|l| l.read().unwrap().plane(0).unwrap().data.to_vec())
        .expect("not torn");
    assert_eq!(received_rgb, rgb_bytes);
    drop(shared);
    drop(frame);

    // Publish single-chunk R8 frame on the same ring.
    let n = ChunkHeader::single(102, desc_r8)
        .encode_packet(&r8_bytes, &mut tx_buf)
        .unwrap();
    assert_eq!(n, HEADER_LEN + r8_bytes.len());
    bridge
        .push(&mut producer, &tx_buf[..n], 2_222_000)
        .unwrap()
        .expect("single-chunk frame published");

    let frame2 = reader
        .next_frame()
        .expect("read")
        .expect("r8 frame present");
    assert_eq!(frame2.lease().id(), 102);
    assert_eq!(frame2.lease().format().code, FourCc::R8);
    let received_r8 = frame2
        .read(|l| l.read().unwrap().plane(0).unwrap().data.to_vec())
        .expect("not torn");
    assert_eq!(received_r8, r8_bytes);

    // Direct wire -> ring path made zero FrameLease::copy_into copies, and counted all wire bytes.
    assert_eq!(COPY_INTO.copies() - copy_into_before, 0);
    assert!(COPY_WIRE_IN.bytes() - wire_before >= rgb_bytes.len() + r8_bytes.len());
    assert_eq!(bridge.stats().frames_completed, 2);
    assert_eq!(producer.stats().published, 2);
}

#[test]
fn frame_receiver_lease_publishes_onto_socket_ring() {
    let desc = FrameDescriptor::packed(FourCc::RGBP, 64, 48).unwrap();
    let pool: FramePool = FramePool::host(2, BufferSize::new(desc.total_len as usize, 0)).unwrap();
    let mut receiver = FrameReceiver::new(pool);

    let mut producer = Producer::new(ProducerConfig {
        payload: desc.total_len as usize,
        buffers: 4,
        history: 8,
    })
    .expect("producer");
    let mut reader = connect_pair(&mut producer);

    let frame_bytes: Vec<u8> = (0..desc.total_len as usize)
        .map(|i| ((i * 7) ^ 0x55) as u8)
        .collect();
    let mut chunks = FrameChunks::new(77, desc, &frame_bytes, 1400).unwrap();
    let mut tx_buf = [0_u8; 1400];
    let mut decoded = None;
    while let Some(res) = chunks.next_into(&mut tx_buf) {
        let n = res.unwrap();
        if let Some(lease) = receiver.push(&tx_buf[..n], 7_777_000).unwrap() {
            decoded = Some(lease);
        }
    }
    let decoded = decoded.expect("FrameReceiver decoded lease");

    // Publish the FrameReceiver-produced FrameLease onto the local styx-socket ring.
    SocketBridge::publish_lease(&mut producer, &decoded).expect("publish_lease");

    let ring_frame = reader
        .next_frame()
        .expect("read")
        .expect("published lease visible to reader");
    assert_eq!(ring_frame.lease().id(), 77);
    assert_eq!(ring_frame.lease().timestamp_ns(), 7_777_000);
    assert_eq!(ring_frame.lease().format().code, FourCc::RGBP);
    let out = ring_frame
        .read(|l| l.read().unwrap().plane(0).unwrap().data.to_vec())
        .expect("not torn");
    assert_eq!(out, frame_bytes);
}

#[test]
fn socket_bridge_handles_incomplete_frame_drop_and_reboot() {
    let desc = FrameDescriptor::packed(FourCc::R8, 32, 32).unwrap();
    let mut producer = Producer::new(ProducerConfig {
        payload: desc.total_len as usize,
        buffers: 3,
        history: 4,
    })
    .expect("producer");
    let mut reader = connect_pair(&mut producer);
    let mut bridge = SocketBridge::new();

    let encode_all = |seq: u64, fill: u8| -> Vec<Vec<u8>> {
        let data = vec![fill; 1024];
        FrameChunks::new(seq, desc, &data, HEADER_LEN + 256)
            .unwrap()
            .map(|(h, p)| {
                let mut buf = vec![0_u8; HEADER_LEN + p.len()];
                let n = h.encode_packet(p, &mut buf).unwrap();
                buf.truncate(n);
                buf
            })
            .collect()
    };

    // Start seq 500, drop remaining chunks, then jump to seq 501, then reboot to seq 1.
    let p500 = encode_all(500, 0x10);
    let p501 = encode_all(501, 0x20);
    let p1 = encode_all(1, 0x30);

    assert!(bridge.push(&mut producer, &p500[0], 10).unwrap().is_none());
    for pkt in &p501[..3] {
        assert!(bridge.push(&mut producer, pkt, 20).unwrap().is_none());
    }
    assert!(bridge.push(&mut producer, &p501[3], 21).unwrap().is_some());
    assert_eq!(bridge.stats().incomplete_dropped, 1);

    let f501 = reader.next_frame().unwrap().unwrap();
    assert_eq!(f501.lease().id(), 501);
    drop(f501);

    // Partial seq 502 interrupted by reboot seq 1.
    let p502 = encode_all(502, 0x40);
    assert!(bridge.push(&mut producer, &p502[0], 30).unwrap().is_none());
    for pkt in &p1[..3] {
        assert!(bridge.push(&mut producer, pkt, 40).unwrap().is_none());
    }
    assert!(bridge.push(&mut producer, &p1[3], 41).unwrap().is_some());

    let f1 = reader.next_frame().unwrap().unwrap();
    assert_eq!(f1.lease().id(), 1);
    let bytes = f1
        .read(|l| l.read().unwrap().plane(0).unwrap().data.to_vec())
        .unwrap();
    assert_eq!(bytes, vec![0x30; 1024]);
}
