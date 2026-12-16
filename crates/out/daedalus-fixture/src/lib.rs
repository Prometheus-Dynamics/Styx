//! A Daedalus plugin of nodes that take Styx frames. Built as a library (`cdylib`), it is a plugin
//! a host loads from a file, with its own copy of `styx-daedalus`: it reads a frame the host made
//! through the frame's handle (`styx:frame`), never through the host's types. The tests in this
//! crate load it and check that a frame crosses into a plugin's node and back as it is.
//!
//! Without the `daedalus` feature the library is empty.

#[cfg(feature = "daedalus")]
mod nodes;

#[cfg(feature = "daedalus")]
pub use nodes::NODES;
