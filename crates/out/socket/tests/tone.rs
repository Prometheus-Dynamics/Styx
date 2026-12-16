//! A frame's tone curve: each frame carries the stamp of the curve in force when it was
//! published, and gets the curve only while the producer's state page still carries that one.
//! A curve sent after a frame was made is never handed to it.

use std::os::unix::net::UnixStream;
use std::thread;
use std::time::Duration;

use shm_ring::SampleTime;
use styx_format::{FourCc, MediaFormat, Resolution, ToneCurve};
use styx_frame::{FrameEntry, packed_layouts};
use styx_socket::{Frame, Limits, Producer, ProducerConfig, Reader};

fn connected() -> (Producer, Reader) {
    let mut producer = Producer::new(ProducerConfig {
        payload: 4096,
        buffers: 6,
        history: 8,
    })
    .expect("a producer");
    let (ours, theirs) = UnixStream::pair().expect("a socket pair");
    let reader = thread::spawn(move || Reader::connect(theirs).expect("a reader"));
    producer.accept(ours, Limits::default()).expect("accepted");
    (producer, reader.join().expect("the reader thread"))
}

fn publish(producer: &mut Producer, id: u64) {
    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(64, 32).unwrap());
    let layouts = packed_layouts(FourCc::GREY, 64, 32, None, None).unwrap();
    let entry = FrameEntry::new(id, SampleTime::now().as_nanos(), format, layouts);
    let lease = producer.begin(entry).expect("a free buffer");
    producer.publish(lease).expect("published");
}

fn take(reader: &mut Reader) -> Frame {
    for _ in 0..500 {
        if let Some(frame) = reader.next_frame().expect("the stream stays up") {
            return frame;
        }
        let _ = reader.wait(Some(Duration::from_millis(10)));
    }
    panic!("no frame");
}

fn curve(mid: u16) -> ToneCurve {
    ToneCurve::new(&[[0, 0], [16384, mid], [65535, 65535]]).expect("a curve")
}

#[test]
fn a_frame_gets_the_curve_it_was_made_with_and_never_one_sent_after_it() {
    let (mut producer, mut reader) = connected();
    let (a, b, c) = (curve(30_000), curve(40_000), curve(50_000));

    publish(&mut producer, 1);
    producer.set_tone(Some(&a));
    publish(&mut producer, 2);
    producer.set_tone(Some(&b));
    publish(&mut producer, 3);

    let before = take(&mut reader);
    assert_eq!(
        (before.lease().id(), before.tone()),
        (1, None),
        "made before any curve"
    );
    let made_with_a = take(&mut reader);
    assert_eq!(made_with_a.lease().id(), 2);
    assert_eq!(
        made_with_a.tone(),
        None,
        "b was sent after frame 2 was made"
    );
    assert_eq!(reader.tone(), Some(b), "the page carries b");
    let made_with_b = take(&mut reader);
    assert_eq!(made_with_b.tone(), Some(b));
    assert_ne!(made_with_b.tone_seq(), made_with_a.tone_seq());

    // A curve sent while a frame is held takes the curve from it.
    producer.set_tone(Some(&c));
    assert_eq!(
        made_with_b.tone(),
        None,
        "c was sent after frame 3 was made"
    );
    publish(&mut producer, 4);
    let made_with_c = take(&mut reader);
    assert_eq!(made_with_c.tone(), Some(c));

    producer.set_tone(None);
    publish(&mut producer, 5);
    assert_eq!(take(&mut reader).tone(), None, "no curve now");
}
