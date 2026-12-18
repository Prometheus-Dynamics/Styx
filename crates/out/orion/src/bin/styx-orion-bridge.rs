//! `styx-orion-bridge`: mirrors `styx-service` onto Orion (`styx.cameras`, per-camera
//! `styx.<camera>` resources & status topics, and `styx.*` control/mode/ISP/recording actions).
//!
//! Recordings (`styx.record.start`) are files in one recordings directory: `STATE_DIRECTORY`
//! when systemd sets it (its first entry), otherwise `--recordings-dir`. A path outside it,
//! through `..` or a symbolic link, is refused; with neither, nothing is recorded.
//!
//! Runs until SIGTERM or SIGINT. If Orion is unavailable or restarts, retries with capped
//! exponential backoff (`250 ms` to `5 s`) and never gives up.

fn main() -> std::process::ExitCode {
    styx_orion::bridge_cli::run(std::env::args_os().skip(1))
}
