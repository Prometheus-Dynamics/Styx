//! `styx-record`: a recording from the command line.
//!
//! - `styx-record info <file.styxrec>`: the header, the channels with their clocks and sample
//!   counts, the frame count, and how the file ended.
//! - `styx-record export <file.styxrec> <out.mcap> [--uncompressed] [--chunk-size BYTES]`:
//!   MCAP (lz4 chunks by default), then what MCAP could not carry.
//! - `styx-record import <in.mcap> <out.styxrec>`: `styxrec`, then what was not carried.
//!
//! Exit status 0 on success, 1 on a refused or unreadable file, 2 on bad arguments.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    styx_record::cli::run(std::env::args_os().skip(1))
}
