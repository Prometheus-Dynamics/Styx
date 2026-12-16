//! Minimal in-process Orion `Service` implementations for records (`0x10..=0x13`) and actions
//! (`0x30..=0x39`), speaking the exact Orion postcard wire format so integration tests can drive
//! real `orion::provider`, `orion::records`, and `orion::actions` clients against `orion_server`.

use std::collections::BTreeMap;

use orion_server::{
    Admits, Checked, Cx, Delivery, Error, Incoming, Policy, Service, SessionId, Sessions, What,
};
use orion_wire::FrameView;

// Wire message kind constants (orion-wire::kind).
const KIND_PUT: u8 = 0x10;
const KIND_GET: u8 = 0x11;
const KIND_WATCH: u8 = 0x12;
const KIND_CHANGED: u8 = 0x13;

const KIND_ACTION_REGISTER: u8 = 0x30;
const KIND_ACTION_RUN: u8 = 0x31;
const KIND_ACTION_CLAIM: u8 = 0x32;
const KIND_ACTION_RESULT: u8 = 0x34;
const KIND_ACTION_CANCEL: u8 = 0x35;
const KIND_ACTION_REGISTERED: u8 = 0x37;
const KIND_ACTION_STARTED: u8 = 0x39;

// ---------------------------------------------------------------------------
// Minimal postcard codec helpers (varint LEB128 + length-prefixed slices/lists)
// ---------------------------------------------------------------------------

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Result<u8, Error> {
        let (&b, rest) = self.0.split_first().ok_or(Error::Malformed)?;
        self.0 = rest;
        Ok(b)
    }

    fn bool(&mut self) -> Result<bool, Error> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::Malformed),
        }
    }

    fn varint(&mut self) -> Result<u64, Error> {
        let mut out = 0_u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            out |= u64::from(b & 0x7f)
                .checked_shl(shift)
                .ok_or(Error::Malformed)?;
            if b & 0x80 == 0 {
                return Ok(out);
            }
        }
        Err(Error::Malformed)
    }

    fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let len = usize::try_from(self.varint()?).map_err(|_| Error::Malformed)?;
        let (head, rest) = self.0.split_at_checked(len).ok_or(Error::Malformed)?;
        self.0 = rest;
        Ok(head)
    }

    fn str(&mut self) -> Result<&'a str, Error> {
        std::str::from_utf8(self.bytes()?).map_err(|_| Error::Malformed)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

struct Writer(Vec<u8>);

impl Writer {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }

    fn bytes(&mut self, b: &[u8]) {
        self.varint(b.len() as u64);
        self.0.extend_from_slice(b);
    }

    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    fn list(&mut self, items: &[Vec<u8>]) {
        let mut inner = Self::new();
        for item in items {
            inner.bytes(item);
        }
        self.bytes(&inner.0);
    }
}

// ---------------------------------------------------------------------------
// In-process RecordService (PUT / GET / WATCH -> CHANGED)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct StoredRecord {
    class: u8,
    key: String,
    stamp_ms: u64,
    deleted: bool,
    value: Vec<u8>,
}

impl StoredRecord {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(self.class);
        w.str(&self.key);
        // HlcTimestamp { physical_ms: u64, logical: u32, node: u64 }
        w.varint(self.stamp_ms);
        w.varint(0);
        w.varint(1);
        w.bool(self.deleted);
        w.bytes(&self.value);
        w.0
    }
}

#[derive(Default)]
pub struct RecordService {
    records: BTreeMap<(u8, String), StoredRecord>,
    clock: u64,
}

impl RecordService {
    fn send_changed(
        sessions: &mut Sessions,
        to: SessionId,
        request_seq: u16,
        items: &[&StoredRecord],
    ) -> Result<(), Error> {
        let encoded: Vec<Vec<u8>> = items.iter().map(|r| r.encode()).collect();
        let mut w = Writer::new();
        w.varint(u64::from(request_seq));
        w.list(&encoded);
        w.bool(false);
        sessions.send_frame(to, KIND_CHANGED, &w.0, [], Delivery::Must)
    }
}

impl Service for RecordService {
    fn kinds(&self) -> &'static [u8] {
        &[KIND_PUT, KIND_GET, KIND_WATCH]
    }

    fn asks<'a>(&self, frame: &FrameView<'a>) -> Result<(What<'a>, Policy), Error> {
        let what = if frame.kind() == KIND_PUT {
            What::Write("records")
        } else {
            What::Read("records")
        };
        Ok((what, Policy::new(Admits::ANYONE).without_grant()))
    }

    fn handle(&mut self, request: Checked<Incoming<'_>>, cx: &mut Cx<'_>) -> Result<(), Error> {
        let incoming = request.get();
        let (from, seq) = (cx.from(), cx.request_seq());
        let mut r = Reader(incoming.frame().payload());
        match incoming.kind() {
            KIND_PUT => {
                let list_bytes = r.bytes()?;
                let mut lr = Reader(list_bytes);
                let mut stored = Vec::new();
                while !lr.is_empty() {
                    let elem = lr.bytes()?;
                    let mut er = Reader(elem);
                    let class = er.u8()?;
                    let key = er.str()?.to_owned();
                    let _ms = er.varint()?;
                    let _log = er.varint()?;
                    let _node = er.varint()?;
                    let deleted = er.bool()?;
                    let value = er.bytes()?.to_vec();
                    self.clock += 1;
                    let rec = StoredRecord {
                        class,
                        key: key.clone(),
                        stamp_ms: self.clock,
                        deleted,
                        value,
                    };
                    self.records.insert((class, key), rec.clone());
                    stored.push(rec);
                }
                let refs: Vec<&StoredRecord> = stored.iter().collect();
                Self::send_changed(cx.sessions(), from, seq, &refs)
            }
            KIND_GET => {
                let class = r.u8()?;
                let prefix = r.str()?;
                let refs: Vec<&StoredRecord> = self
                    .records
                    .values()
                    .filter(|rec| rec.class == class && !rec.deleted && rec.key.starts_with(prefix))
                    .collect();
                Self::send_changed(cx.sessions(), from, seq, &refs)
            }
            _ => Self::send_changed(cx.sessions(), from, seq, &[]),
        }
    }

    fn quiet(&mut self, _session: SessionId, _quiet_ms: u64, _sessions: &mut Sessions) {}
}

// ---------------------------------------------------------------------------
// In-process ActionService (REGISTER / RUN / CLAIM / RESULT / CANCEL)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ActionTarget {
    variant: u8,
    name: String,
}

impl ActionTarget {
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        let variant = r.u8()?;
        let name = r.str()?.to_owned();
        Ok(Self { variant, name })
    }

    fn encode(&self, w: &mut Writer) {
        w.u8(self.variant);
        w.str(&self.name);
    }
}

struct InFlight {
    caller: SessionId,
    caller_call: u64,
    provider: SessionId,
    action: String,
}

#[derive(Default)]
pub struct ActionService {
    registered: BTreeMap<(String, ActionTarget), SessionId>,
    in_flight: BTreeMap<u64, InFlight>,
    next_call: u64,
}

impl Service for ActionService {
    fn kinds(&self) -> &'static [u8] {
        &[
            KIND_ACTION_REGISTER,
            KIND_ACTION_RUN,
            KIND_ACTION_RESULT,
            KIND_ACTION_CANCEL,
        ]
    }

    fn asks<'a>(&self, _frame: &FrameView<'a>) -> Result<(What<'a>, Policy), Error> {
        Ok((
            What::Write("actions"),
            Policy::new(Admits::ANYONE).without_grant(),
        ))
    }

    fn handle(&mut self, request: Checked<Incoming<'_>>, cx: &mut Cx<'_>) -> Result<(), Error> {
        let incoming = request.get();
        let (from, seq) = (cx.from(), cx.request_seq());
        let mut r = Reader(incoming.frame().payload());
        match incoming.kind() {
            KIND_ACTION_REGISTER => {
                let name = r.str()?.to_owned();
                let target = ActionTarget::decode(&mut r)?;
                self.registered.insert((name, target), from);
                let mut w = Writer::new();
                w.varint(u64::from(seq));
                cx.sessions()
                    .send_frame(from, KIND_ACTION_REGISTERED, &w.0, [], Delivery::Must)
            }
            KIND_ACTION_RUN => {
                let caller_call = r.varint()?;
                let name = r.str()?.to_owned();
                let target = ActionTarget::decode(&mut r)?;
                let args = r.bytes()?.to_vec();
                let deadline_ms = r.varint()?;
                let detached = r.bool()?;
                let Some(&provider) = self.registered.get(&(name.clone(), target.clone())) else {
                    return cx.refuse(Error::NotFound, "action not registered");
                };
                self.next_call += 1;
                let router_call = self.next_call;
                self.in_flight.insert(
                    router_call,
                    InFlight {
                        caller: from,
                        caller_call,
                        provider,
                        action: name.clone(),
                    },
                );
                // Tell the caller the run started with a unique handle (instance = 1).
                let mut started = Writer::new();
                started.varint(caller_call);
                started.varint(1);
                started.varint(router_call);
                started.str(&name);
                cx.sessions().send_frame(
                    from,
                    KIND_ACTION_STARTED,
                    &started.0,
                    [],
                    Delivery::Must,
                )?;
                // Hand the claim to the provider.
                let mut claim = Writer::new();
                claim.varint(router_call);
                claim.str(&name);
                target.encode(&mut claim);
                claim.bytes(&args);
                claim.varint(deadline_ms);
                claim.str("local:0");
                claim.varint(u64::from(from.0));
                claim.bool(detached);
                claim.bool(false);
                cx.sessions()
                    .send_frame(provider, KIND_ACTION_CLAIM, &claim.0, [], Delivery::Must)
            }
            KIND_ACTION_RESULT => {
                let router_call = r.varint()?;
                let outcome = r.u8()?;
                let output = r.bytes()?.to_vec();
                let detail = r.str()?.to_owned();
                let code = if r.is_empty() {
                    0
                } else {
                    u32::try_from(r.varint()?).unwrap_or(0)
                };
                if let Some(flight) = self.in_flight.remove(&router_call) {
                    let mut out = Writer::new();
                    out.varint(flight.caller_call);
                    out.u8(outcome);
                    out.bytes(&output);
                    out.str(&detail);
                    out.varint(u64::from(code));
                    out.varint(1);
                    out.varint(router_call);
                    out.str(&flight.action);
                    let _ = cx.sessions().send_frame(
                        flight.caller,
                        KIND_ACTION_RESULT,
                        &out.0,
                        [],
                        Delivery::Must,
                    );
                }
                Ok(())
            }
            KIND_ACTION_CANCEL => {
                let caller_call = r.varint()?;
                if let Some((&router_call, flight)) = self
                    .in_flight
                    .iter()
                    .find(|(_, f)| f.caller == from && f.caller_call == caller_call)
                {
                    let mut cancel = Writer::new();
                    cancel.varint(router_call);
                    cancel.u8(1); // Asked
                    let _ = cx.sessions().send_frame(
                        flight.provider,
                        KIND_ACTION_CANCEL,
                        &cancel.0,
                        [],
                        Delivery::Must,
                    );
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn closed(&mut self, session: SessionId, _sessions: &mut Sessions) {
        self.registered.retain(|_, owner| *owner != session);
    }

    fn quiet(&mut self, _session: SessionId, _quiet_ms: u64, _sessions: &mut Sessions) {}
}
