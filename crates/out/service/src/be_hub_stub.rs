//! Stub PiSP back-end hub when `styx-service` is built without the `pisp` feature.
#![allow(dead_code)]

#[derive(Debug)]
pub(crate) struct BackEndHub;

impl BackEndHub {
    pub(crate) fn new(_clock: ()) -> Self {
        Self
    }

    pub(crate) fn stale_names(&self) -> Vec<String> {
        Vec::new()
    }

    pub(crate) fn close_idle(&self) {}
}
