# Styx

A media system: cameras in, frames out, with image processing and codecs in between. Native first,
on [Lemnos](https://github.com/Prometheus-Dynamics/Lemnos) drivers with Styx's own 3A and ISP, and
libcamera, V4L2 and FFmpeg for coverage.

This is the `next` branch, the live line. Start with [`docs/design.md`](docs/design.md) and
[`AGENTS.md`](AGENTS.md).

Using it: the user guide is [`docs/guide/`](docs/guide/README.md): every camera backend, ISP and
way out, the tools, what has run on real hardware, and what `next` replaces on `dev`.

## Licence

Copyright (C) 2026 Mathias Petersen.

Styx is free software: you can redistribute it and/or modify it under the terms of the GNU General
Public License as published by the Free Software Foundation, either version 2 of the License, or
(at your option) any later version. It is distributed without any warranty. The full text is in
[`LICENSE`](LICENSE).

Third-party code keeps its own licence: the crates under `vendor/`, and the files that carry
their own notice (the 3A algorithms ported from Raspberry Pi's libcamera IPA and the H.264 tables,
both BSD-2-Clause).
