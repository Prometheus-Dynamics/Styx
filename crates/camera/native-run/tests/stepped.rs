//! A simulated camera whose frames come as the test asks for them, so a test's result is the same
//! however busy the machine is.
//!
//! In real time the simulated receiver draws each frame on the thread that answers requests, at the
//! sensor's rate. On a busy machine the drawing takes longer than a frame: the thread never catches
//! up, and a request waits past the client's own limit (5 s, `Status(-110)`). Here the receiver
//! reads a clock that only [`next_frame`] moves, by one frame: one is drawn, and then the thread is
//! free.

use std::time::Duration;

use lemnos_camera_sim::{ClockSource, Memory, Pace, Sim, SimBuilder};
use styx_lemnos::Client;
use styx_native_run::{Clock, Lease, Session};

/// The rate the stepped cameras run at: slow, as the driver takes a sensor with no frame for four
/// frame periods of the machine's time for a silent one, and restarts it.
pub const FRAME_RATE_MILLI: u32 = 2_000;

/// How many requests the daemon may answer with what it owes not there: a frame falls due on its
/// next turn, and a sensor settles in some 20 ms. Counted in the daemon's turns and not in time: a
/// daemon that gets no processor time owes nothing.
const TURNS: u32 = 1_000;

/// A simulated camera that streams as [`next_frame`] says.
pub fn builder() -> SimBuilder {
    Sim::builder()
        .pace(Pace::Real)
        .clock(ClockSource::Injected)
        .memory(Memory::Memfd)
}

/// Lets the camera make its next frame, and gives it.
pub fn next_frame<C: Clock>(sim: &Sim, client: &Client, session: &mut Session<'_, C>) -> Lease {
    // A started sensor settles before it streams, and its first frame falls due a frame after that.
    wait_for(
        client,
        || sim.streaming().then_some(()),
        "a streaming sensor",
    );
    let rate = session.frame_rate().expect("started").achieved_milli;
    let period_ns = 1_000_000_000_000 / u64::from(rate);
    // A little over: the rate is a rounded one.
    sim.advance_to(sim.now_ns() + period_ns + 1_000_000);
    let frame = || {
        let frame = session.next_frame(Duration::from_millis(5));
        frame.expect("next_frame")
    };
    wait_for(client, frame, "a frame")
}

/// Waits for what the daemon owes, for so many of its turns.
fn wait_for<T>(client: &Client, mut owed: impl FnMut() -> Option<T>, what: &str) -> T {
    for _ in 0..TURNS {
        if let Some(given) = owed() {
            return given;
        }
        client.health().expect("the daemon answers");
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("the daemon owes {what}");
}
