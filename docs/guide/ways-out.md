# Ways out: the camera service and its readers

Frames leave a camera in one of two ways:

- **In process:** a `FrameLease` from the backend's `Capture` (see [cameras.md](cameras.md)).
- **To other processes:** the camera service publishes each camera's frames on a shared ring,
  and any number of readers map the same buffers. No frame is copied on the way.

Everything else in this page is a reader of that ring, or a name for it.

```
camera -> styx-service -> frame socket (styx-socket ring) -> styx_socket::Reader (Rust)
                                                          -> include/styx.h (C)
                                                          -> styxsrc (GStreamer)
                                                          -> PipeWire Video/Source node
                                                          -> styx-daedalus (graph values)
                                                          -> styx.source (plugin in daedalusd)
                                    Orion topic names it  -> discover, then read the ring
                       -> preview topic (small JPEGs over Orion, for a user interface)
        control socket -> styx-control-client, and styx-orion-bridge (styx.* over Orion)
```

## The camera service: `styx-service`

One process per board holds every camera. `styx-service <config.toml>` reads a TOML file. Every
key except `socket_dir` is optional, and unknown keys are errors. Every key, with its default, is
in the doc comment of `crates/out/service/src/config.rs`. A systemd unit with no start limits and
restart always is in `crates/out/service/systemd/styx-service.service`.

- **Which cameras:** `cameras = []` serves every camera found. `force` and `[camera."<id>"]`
  tables pick backends and modes (see [cameras.md](cameras.md)).
- **Failure rule:** a camera that leaves or fails comes back. Its worker retries with a backoff
  that doubles from `backoff_first_ms` and holds at `backoff_cap_ms` (5 to 10 s). A manual `stop`
  ends a camera until a manual `start`. `auto_off_after` is the only automatic off.
- **Closed when unread:** with `close_unread_after_ms` (service-wide, or per camera; 0 there
  keeps that camera running), a camera that no raw or processed socket reader, preview viewer or
  in-process outlet has taken frames from for that long is closed: its sensor stream, ISP and
  replay decode stop, and `list` shows it `idle` (the Orion bridge lists it ready). The first
  reader to connect opens it again: a raw reader is answered at the first frame, a processed one
  once the ISP takes it, so one connect is enough. 3A starts from what it settled on before. It
  starts closed when nobody reads it. A recording (`styx.record.start`) is a reader. A camera
  that fails is retried as ever and closed by this rule once it streams.
- **Shutdown:** SIGTERM and SIGINT stop every receiver, then its sensor, through the Lemnos
  contract. Receiver first is deliberate: stopped sensor first, a board's receiver waited for a
  frame end that never came and pinned its buffers until a reboot (two of two stops); receiver
  first stopped cleanly (two of two). A
  sensor left streaming by a SIGKILL is stopped and started again once at the next start, and
  counted (`recoveries`).
- **Shared PiSP back end (`BE-FAIRNESS`):** when multiple cameras share one physical PiSP back end
  on the same `(lemnos_socket, device)`, the service shares one open `LiveIsp` through
  `BackEndHub` with fair round-robin turns across active cameras and zero wait for paused, stalled,
  or departed peers.
- **Access:** every socket gets `socket_group` and `socket_mode` (default: the service's group,
  `660`), whatever the umask.

### The control socket

A line protocol on `<socket_dir>/control.sock` (the full table is in
`crates/out/service/src/control.rs`):

| Request | Answer |
|---|---|
| `list` | the control socket's mode and group, one `camera <id> ...` line per camera (state, backoff, rates, mode and why, buffers and reserve, ISP state, frame sockets, errors), then one `copy ...` line per copy site |
| `controls <id>` | every control with its range, default, effective value and access |
| `set <id> <control> <value> <frame>` | applies the value from that frame on |
| `getd` / `setd <id> <device-id> ...` | a device control in the device's own units |
| `frame <id>` | the last frame's id, timestamp, exposure and gain |
| `tone <id>` | the transfer the processed frames carry (`unknown`, `linear`, `srgb`, `bt709`, `curve`), how often it changed, and for `curve` its knots `linear:code` on the 16-bit scale |
| `start <id>` / `stop <id>` | the manual on and off |
| `modes <id>` | the sensor's modes: size, bit depth, format and the rate of each mode's shortest frame, the one in force marked `current`. A V4L2 camera lists its node's formats and sizes: a `mode` line per listed size, a `range` line per stepwise or continuous range (see below) |
| `mode <id> <W>x<H>[@fps] [format]` | switches the sensor mode, or a V4L2 node's size, at run time; answered once the new mode's first frame is published |
| `isp <id> [format=<fourcc>] [size=<W>x<H>\|raw] [second=<fourcc>:<W>x<H>\|off] [rotation=0\|90\|180\|270]` | changes the processed outputs at run time; keys left out stay as they are |
| `claim <id> <uid> <name>` / `unclaim <id>` | from root: only the account `<uid>` may change the camera, until the connection that claimed it ends, or `unclaim`, which also puts the camera back to its config (below) |

### Who may change a camera

Whoever may connect may read. `control_users` in the config names the accounts that may also
change cameras, besides root; without it, whoever may connect. The kernel says which account
connected, so there is nothing to pass.

Root can claim a camera for one account. Until the claim ends, only that account may `set`,
`setd`, `mode`, `isp` and `start` it; the others are refused with `err camera <id> is claimed by
<name>`. `stop` and the preview's settings stay open to `control_users`. `list` and `styx.list` say
`claimed_by`. The claim lasts as long as the connection that made it, which may stay idle.
`unclaim` gives the camera back: the mode, the controls, the 3A settings, the processed outputs,
the rotation and the colour are what the config starts it with again, whoever had set them, and
the camera opens again once if any was set. A connection that just ends leaves them as they are, until
an `unclaim` or a claim for another account.

### Run-time mode switches

`mode` names a listed size exactly, and optionally a rate and a format. A rate is taken when the
whole-line frame nearest to it fits the mode, so `@60` runs a mode whose shortest frame gives
59.984.

- **Refusals:** a size, format or rate no listed mode has, a recording served as a camera, and a
  second switch while one is in progress (`is switching`, never queued). Nothing changes on a
  refusal.
- **The switch:** the camera's frame sockets end with `StreamEnd::Reconfigured`, raw and
  processed. The camera opens again in the new mode on the same socket paths, and readers
  connect again. No ring ever holds frames of two formats. A reader tells this end from a stop
  with `ReadError::is_reconfigured()`. A reader built before this end reads it as `Unknown` and
  connects again as well.
- **A mode that does not start** goes back to the mode before. This covers a refused start, and
  no first frame within 2 s plus the mode's frame period. It answers
  `err mode .. did not start: <why>; back on <mode>`. No failure is counted.
- **A camera not streaming** keeps the mode for its next start (`pending`).
- **3A** keeps the controls asked. The loop starts the new mode from what it had settled on,
  converted to the new mode's limits (`aaa=seeded`).
- **Kept until restart:** the mode asked holds through failures and returns. The config file is
  never written.

A consumer that records across a switch uses `styx_record::Segments`. It ends a file at its last
whole frame and opens the next in the new format.

The control socket serves up to 8 connections at once, so other requests are answered while a
switch waits for its first frame.

### V4L2 sizes

A V4L2 camera's `modes` lists its node as the driver gives it (`VIDIOC_ENUM_FMT`,
`VIDIOC_ENUM_FRAMESIZES` and `VIDIOC_ENUM_FRAMEINTERVALS`), probed each time the camera opens:

- a `mode` line per listed size and format, `max_fps` the shortest interval's rate;
- a `range <i> <minW>x<minH> <maxW>x<maxH> step=<sw>x<sh> ..` line per stepwise or continuous
  range (continuous is a step of 1), not expanded into each step, `max_fps` at its smallest size;
- `-` where the driver or the format gives no value: no interval, or a compressed format's bits;
- `current` on the format and size the camera runs.

A client built before reads the `mode` lines it knows and passes over a `range` line or a line
with a `-`. `ControlClient::mode_listing` reads both kinds.

`mode` switches a V4L2 camera the same way as a sensor mode (above): the sockets end as
reconfigured, and the node opens again in the new size. What it takes:

- **A size** listed in the format asked, or on a range's step grid. A format left out keeps the
  one in force. A size inside a range but off its step is refused as such, with the step named.
- **A rate** no faster than the size's `max_fps`. On a range, the driver takes or rounds the rate.
- **The answer** is `switched mode=- size=.. fps=- format=..`. A node has no mode index, and its
  rate is known only once frames are counted (`list` shows it then).

### Run-time output changes

`isp` changes a camera's processed outputs: output 0's format (`format=`) and size (`size=`,
`raw` for the sensor's), output 1 (`second=<fourcc>:<W>x<H>`, or `off`) and the clockwise turn of
both (`rotation=`, also the control `rotation`). Keys left out keep the outputs in force.

- **Checked first:** the ISP in force must make the outputs. The back end's library takes the
  geometry, the soft ISP makes full or half size, and each output has a layout. A second output
  larger than the first is refused too. A refusal is `err isp: <why>; nothing changed (<outputs>
  in force)`. Also refused: a camera with no processed stream (`isp` not set), and a change while
  a switch or another change is in progress (`is switching`).
- **The change:** only the processed sockets end, with `StreamEnd::Reconfigured`. The raw socket
  and its readers never see it. The back end keeps its session, and its outputs are set on the
  open ISP. The answer is `isp-changed output0=.. output1=.. generation=<g0>[,<g1>]
  aaa=<kept|off>` then `ok`.
- **3A** is untouched: the loop, the controls asked and the ISP settings carry on (`aaa=kept`).
- **A processed stream not running** keeps the outputs for its next start (`pending`).
- **Kept until restart:** the outputs asked hold through failures and mode switches. The config
  file is never written.

`list` shows the outputs in force (`isp_out0=`, `isp_out1=`), whether they were asked at run
time (`isp_out_asked=`), and the changes that took effect (`isp_changes=`). From Rust,
`ControlClient::set_isp_outputs` sends the request and parses the answer.

### The frame sockets

Each camera's `list` line names its frame socket (`socket=`, under `<socket_dir>/cameras/`), and its processed sockets when
`isp` is set (`isp0_socket=`, `isp1_socket=`, see [isp.md](isp.md#isp-in-the-camera-service)).
The service publishes the camera's own pool, so the frames readers get are the buffers the camera
filled.

## The ring: `styx-socket`

The rest of the system reads frames through this ring.

- **Handshake:** a reader connects to the socket once and gets the pool's buffers, the ring and a
  doorbell. After that each frame is one ring entry: identity, format, planes and metadata, as
  bytes. Buffers are memfds or dma-bufs. A dma-buf frame keeps its descriptor, so a GPU can
  import it.
- **Where a reader starts:** `Reader::connect` starts at the newest frame (`Start::Newest`);
  `connect_with(Start::NextNew)` starts with the next one published.
- **The producer never waits:** with no free buffer a frame is dropped and counted. A reader too
  slow for the ring's history loses frames, and counts them as skipped.
- **How many frames you may hold:** ask `Reader::hold_room()`. It is the number of frames older
  than the newest that all the readers of the ring may hold between them:
  `buffers - hardware_reserve - 1`. A USB camera with Styx's defaults has eight buffers and keeps
  four, so the number is **3**. A frame is held for as long as anything keeps its `Frame`: a
  queue, a slow encoder, a copy of the handle in another thread.
- **What happens past that:** the ring's window of recent frames shrinks first. If that is not
  enough, the reader holding the oldest frame is cut off: its next read gives
  `ReadError::Ended(ConsumerFault)`, and `Reader::why` says the number. It must drop its frames
  and connect again. A reader that is cut off over and over loses frames each time and looks like
  a camera with a low frame rate. The camera's status says who it was (`cut_reader=`).
- **Limits:** `Limits` caps the buffers one reader may hold and for how long.
- **Torn reads:** a reader cut off while it uses a frame's bytes may see the buffer reused under
  it. `Frame::read` re-checks the buffer after the use and returns `Torn` instead of the value,
  and `Frame::check` checks at a hand-off.
- **A reader that dies** loses its holds at once, and its buffers come back.
- **A service that dies**, killed or not, ends its readers' streams: they connect again.

The status line per camera shows the window and the cuts: `keep=`, `kept=`, `buffers=`,
`reserve=`, `reserve_cuts=` and `bound_unmet=`. `cut_reader=<ring>:<pid>:<held>/<room>:<name>` is
the last reader cut off: `raw:4120:4/3:java` held four frames older than the newest where three
may be held.

## C: `styx-capi`

`include/styx.h` (version 1.0) gives cameras, controls and frames to C, in one of two ways, with
the same handles and calls:

- **In process** (`styx_source_local`): opens native cameras through `styx-select` on a Lemnos
  daemon.
- **Over the service** (`styx_source_service`): uses the control socket for lists and controls,
  and each camera's frame socket for frames. Planes are read where the producer wrote them.

Each call returns a status, frames are borrowed until released, and no panic crosses the
boundary. A frame socket that cuts the caller off ends the camera with `STYX_E_STOPPED`; the caller
opens it again. A torn read is `STYX_E_TORN`. In-process libcamera and V4L2 cameras are not
opened by this path; the service serves them.

## GStreamer: `styxsrc` (`styx-gst`, feature `gstreamer`)

```
GST_PLUGIN_PATH=<dir> gst-launch-1.0 styxsrc socket=<the camera's socket= path> ! ...
```

- **No copy:** each frame's memory is the frame's own memory, read-only or a dma-buf. The frame
  goes back to the producer when GStreamer frees that memory.
- **Reconnects:** with a backoff of 250 ms doubling to 5 s.
- **Formats:** MJPG frames are `image/jpeg`. A frame GStreamer has no caps name for here is
  dropped and counted.

**GPU elements downstream** must keep the buffer until their GPU read has finished. Styx cannot
see their GPU work, and on some drivers (V3D) nothing waits for the GPU on an imported dma-buf.
Waiting on the dma-buf's fence before the frame goes back is queued (GST-RELEASE-FENCE).

## PipeWire: `styx-pipewire` (feature `pipewire`)

A `Video/Source` node whose buffers are the producer's memfds, so `pipewiresrc`, browsers and the
portal get frames with no copy. Buffer `i` is ring buffer `i`. A frame is held until PipeWire
gives it back.

The node stays up while its producer is gone, and renegotiates when the producer returns with new
buffers. A frame whose consumer still holds its buffer is released and counted busy: the producer
never waits.

## Orion: `styx-orion` (feature `orion`)

Orion names a ring and never carries a frame:

- `advertise` declares an Orion topic whose one sample says where the socket is, the format and
  the pool's shape.
- `discover` finds that topic by name, and the reader then connects to the producer's socket
  directly.
- `publish` adopts the producer's own ring and pool as an Orion buffer topic, so Orion's
  subscribers hold the same buffers. A subscriber holding a frame the reserve needs is cut off and
  told (`OrionError::CutOff`). Its held frame then reads as torn.

A socket is on one board; a ring on another board needs a carrier Orion does not have yet.
`Advert`, `advertise`, and `discover` also build on Windows and macOS; Unix ring sockets and
`publish` are Linux-only.

### Controls over Orion: `styx-orion-bridge` (feature `control`)

A user interface talks over Orion, so the bridge mirrors the service's control socket there. It
is a client of that socket (`--control-socket`, default `/run/styx/control.sock`), not a second
source of truth:

- **Resources and topics:** each camera is a `styx.camera` resource named `styx.<camera>`, with a
  status topic; `styx.cameras` lists them.
- **Actions:** `styx.list`, `styx.controls`, `styx.set_control`, `styx.modes`,
  `styx.switch_mode`, `styx.set_isp_outputs`, `styx.set_preview`, `styx.set_phase`,
  `styx.start`, `styx.stop`, and recording to a `.styxrec` file with `styx.record.start`,
  `styx.record.stop` and `styx.record.status`.
- **`styx.set_phase`** takes `{camera, reference_ns, period_ns}` (the grid `reference_ns + k ×
  period_ns` in the board's `CLOCK_MONOTONIC`) or `{camera}` for off. It is refused (`unsupported`)
  unless the camera's config has `phase_lock = true`. The status topic's `phase` (`off`,
  `slewing`, `locked`), `phase_err_us` and `phase_nudges` say how the lock stands. A native camera
  steps single frames by whole lines (at most 16 a frame) until each frame's exposure middle is on
  the grid; two boards given one grid in their own clocks take their pictures together.
- **`styx.set_control`** takes `{camera, name, value, frame?}` or `{camera, id, value, frame?}`
  (a device control). `value` is `{"kind": "bool"|"int"|"float"|"text"|"auto", "value": ..}` or
  a bare JSON value; the old `{camera, kind: "named", name, value: "<text>"}` still reads. The
  value set reads back from `styx.controls` (`value=`). Cameras with a processed stream also list
  `rotation` (`0|90|180|270`) and `colour` (`colour|mono`).
- **`styx.record.start`** takes `{camera, stream?: "raw"|"isp0"|"isp1", path, queue_bytes?,
  max_seconds?, max_bytes?}`. The file is in the bridge's recordings folder (`StateDirectory=`, or
  `--recordings-dir`; none, nothing is recorded), written behind the camera on its own thread. It
  stops by itself after `max_seconds` of the frames' own time, or before its frames' bytes would
  pass `max_bytes`; `styx.record.status` then says `ended: "max_seconds"` or `"max_bytes"`. It
  plays back as is as a `replay` camera. Each camera's `styx.list` entry carries its `label`, the
  exposure in force (`exposure_applied`, µs, beside `gain_applied`) and,
  for a repeating replay, `replay_frames`.
- **Failure rule:** when Orion is away or restarts, the bridge retries with a backoff of 250 ms
  to 5 s and never gives up.

`ControlBridgeClient` is the Rust caller's side of the same actions.

## Daedalus: `styx-daedalus` (feature `daedalus`)

A frame is the `styx:frame` value of a Daedalus graph: the frame's buffer, held until the graph
drops the value, and its dma-buf, which Daedalus moves without reading.

- **In process:** make a `StyxFrame` from a `FrameLease` and hand it to the graph as a host input.
- **Out of process:** `next_value` and `latest_value` take ring frames from a
  `styx_socket::Reader` as `styx:frame` values.
- **Paired secondary output (`isp_second`, `P3`):** `StyxFrame::from_lease_with_second` and
  `from_ring_with_second` attach an `isp1` companion read via `StyxFrame::second()` (zero-alloc
  in-build clone; `styx:frame_second` v1 foreign interface across plugins). `PairedFeed` pairs
  `isp0` and `isp1` sockets by frame id with independent ring holds, keeps at most one unmatched
  `isp1` frame, never waits, and counts `paired` / `second_missing` / `unpaired` in `PairedStats`.
  `styx-service` publishes output 1 before output 0 so `isp1` is ready when `isp0` arrives.
- **In a loaded plugin:** a plugin built apart (a library the host loads from a file) takes the
  same value: its nodes read the frame through its handle where the host's pool put it, and a
  frame it gives back is the host's own, never a copy. List the type on the plugin's backend with
  `with_plugin_frames(PluginBackend::new(plugin, 0))`. A node given a handle that is not a
  `styx:frame` of its version (an older Styx's frame) faults, naming both, and the host goes on.

The planner imports the dma-buf into a GPU device in place where the device lists that move
(for paired frames, GPU nodes import `isp0` only).

### In `daedalusd`: the source plugin (`styx-daedalus-source`)

`libstyx_daedalus_source.so` (crate `styx-daedalus-source`, feature `daedalus`) is the plugin a
stock `daedalusd` loads to get a camera into a graph with no pixel copy and no allocation per
frame:

- `styx.source` connects to a camera's frame socket (`socket`, and `second_socket` for the paired
  `isp1` stream) and gives `styx:frame` values. It reconnects with a capped backoff when the
  service starts late, restarts, or ends the stream for a mode or output change.
- `styx.second` takes the paired `isp1` frame out of a `styx.source` frame.

The plugin declares `styx:frame` itself, so a host lists nothing for it, in any load order with
other plugins.

## Small boards: `styx-wire` and the MCU kernels

A microcontroller board shares no memory with a PC, so its frames cross a byte link (a serial
port, or an Orion bytes topic) in chunks. This is the one way out that copies pixels, by design,
and it counts the copy:

- **Board side (`no_std`, no allocation):** `FrameDescriptor`, `ChunkHeader` and `FrameChunks`
  write a fixed 40-byte little-endian header and a chunk of the frame into a buffer the caller
  gives; `StaticFrameAssembler` puts incoming packets together in a caller's framebuffer.
- **PC side (feature `frame`):** `FrameReceiver` and `WireAssembler` put the chunks together in a
  `FramePool` made once and give an ordinary `FrameLease`. Each copy is counted
  (`COPY_WIRE_IN`). Feature `socket` (Linux) adds `SocketBridge` onto a `styx-socket` ring.
- The carrier reads none of the bytes.

`styx_simd::mcu` and `styx_simd::isp` hold the `no_std` kernels those boards run: packed YUV and
RGB565 conversion, downscaling, statistics and drawing, with no allocation. The firmware that
uses them lives in HeliOS `boards/`.

## Several cameras: `styx-group`

`Grouper` takes frames from up to `N` cameras on one clock and hands out groups whose timestamps
lie within a tolerance. It is `no_std` + `alloc`.

- **Bounded:** a fixed depth per camera and per output. Everything past it is dropped, counted by
  reason, and never copied.
- **Anchors:** the oldest pending frame (`Nearest`), or the slowest camera's (`Slowest`, so a
  60 fps camera paired with a 30 fps one gives every other frame).
- **Policies:** `Strict` (every camera), `Partial` (what arrived by the deadline), and `Latest`
  (the newest complete group).

The grouper reads no clock; the caller passes the times.
