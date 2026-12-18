//! Orion as the discovery and reach for a Styx frame ring.
//!
//! The frames never go through Orion. A camera service runs a `styx_socket::Producer` on a Unix
//! socket; its frames are the ring's entries. Orion's part is the name: with the `orion` feature,
//! [`advertise`] declares an Orion topic whose one sample is an [`Advert`] (the socket path, the
//! format, the pool's shape), and [`discover`] finds that topic by name and returns it, so a
//! reader connects to the producer's socket and reads the same ring with no copy.
//!
//! With the `orion` feature, [`publish`] goes further: it adopts the producer's own ring and pool
//! as an Orion buffer topic, so Orion's subscribers are handed the same objects. See
//! [`Published`] for what is wired and what is not yet.
//!
//! - Orion carries the record as opaque bytes and reads none of it. It keeps no frame.
//! - A reader that discovers a ring connects to the producer directly. Orion is not in the
//!   path of any frame.
//! - Reach: a socket is on one board. A ring on another board needs a carrier Orion does not
//!   have yet.
//!
//! The record codec ([`Advert`]) is always built. With the `orion` feature (off by default),
//! [`advertise`] and [`discover`] build on all platforms; connecting to a ring socket and adopting
//! a ring as an Orion buffer topic are Linux only, like the ring itself.

mod advert;

pub use advert::{Advert, AdvertError, MAX_LEN, MAX_SOCKET, VERSION};

#[cfg(all(target_os = "linux", feature = "orion"))]
mod adopt;
#[cfg(feature = "control")]
pub mod bridge_cli;
#[cfg(all(target_os = "linux", feature = "control"))]
pub mod control;
#[cfg(all(target_os = "linux", feature = "orion"))]
mod meta;
#[cfg(all(target_os = "linux", feature = "orion"))]
mod reader;
#[cfg(feature = "orion")]
mod topic;

#[cfg(all(target_os = "linux", feature = "orion"))]
pub use adopt::{Published, publish};
#[cfg(all(target_os = "linux", feature = "orion"))]
pub use reader::{OrionFrame, Subscription, subscribe};
#[cfg(feature = "orion")]
pub use topic::{Advertisement, Discovered, OrionError, advertise, discover};
