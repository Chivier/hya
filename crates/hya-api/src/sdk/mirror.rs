use std::collections::{BTreeMap, HashMap, HashSet};

use crate::v2::{self as pb, part_info::Kind as PK, stream_event::Payload as P};
use serde_json::Value;

#[derive(Default)]
pub struct SessionMirror {
    msgs: BTreeMap<String, pb::MessageInfo>,
    durable: HashSet<String>,
    lost: HashSet<String>,
    seeded: HashMap<String, usize>,
    exts: BTreeMap<String, Value>,
    ext_evs: Vec<pb::ExtensionEvent>,
    pub last_seq: u64,
}

macro_rules! cp {
    ($d:expr, $s:expr; $($f:ident),+ $(,)?) => { $(if !$s.$f.is_empty() { $d.$f.clone_from(&$s.$f); })+ };
}

impl SessionMirror {
    #[must_use]
    pub fn from_messages(messages: Vec<pb::MessageInfo>, last_seq: u64) -> Self {
        let mut m = Self {
            last_seq,
            ..Self::default()
        };
        for msg in messages {
            for p in &msg.parts {
                let pend = matches!(&p.kind, Some(PK::ToolCall(t)) if t.state == pb::ToolExecutionState::Pending as i32 && t.input_json.is_empty());
                (if pend { &mut m.lost } else { &mut m.durable }).insert(p.id.clone());
                if matches!(&p.kind, Some(PK::Text(t)) if !t.text.is_empty())
                    || matches!(&p.kind, Some(PK::Reasoning(r)) if !r.text.is_empty())
                {
                    m.seeded.insert(p.id.clone(), 0);
                }
            }
            m.msgs.insert(msg.id.clone(), msg);
        }
        m
    }

    #[must_use]
    pub fn from_session(s: &pb::SessionInfo, messages: Vec<pb::MessageInfo>) -> Self {
        let mut m = Self::from_messages(messages, s.last_seq);
        m.seed_extensions(s.extensions.as_ref());
        m
    }

    pub fn seed_extensions(&mut self, ext: Option<&crate::protobuf::Struct>) {
        self.exts.clear();
        if let Some(Ok(Value::Object(map))) = ext.map(serde_json::to_value) {
            self.exts.extend(map);
        }
    }

    #[must_use]
    pub fn extensions(&self) -> &BTreeMap<String, Value> {
        &self.exts
    }
    #[must_use]
    pub fn extension(&self, b: &str) -> Option<&Value> {
        self.exts.get(b)
    }
    #[must_use]
    pub fn extension_events(&self) -> &[pb::ExtensionEvent] {
        &self.ext_evs
    }
    #[must_use]
    pub fn message(&self, id: &str) -> Option<&pb::MessageInfo> {
        self.msgs.get(id)
    }
    #[must_use]
    pub fn messages(&self) -> Vec<&pb::MessageInfo> {
        self.msgs.values().collect()
    }

    fn part_mut(&mut self, msg: &str, id: &str) -> Option<&mut PK> {
        let parts = &mut self.msgs.get_mut(msg)?.parts;
        parts.iter_mut().find(|p| p.id == id)?.kind.as_mut()
    }

    fn text_mut(&mut self, msg: &str, id: &str) -> Option<&mut String> {
        match self.part_mut(msg, id)? {
            PK::Text(t) => Some(&mut t.text),
            PK::Reasoning(r) => Some(&mut r.text),
            PK::ToolCall(t) => Some(&mut t.input_json),
            _ => None,
        }
    }

    fn mark_dur(&mut self, id: &str) {
        self.durable.insert(id.into());
        self.lost.remove(id);
    }

    pub fn apply(&mut self, frame: &pb::StreamFrame) -> bool {
        match &frame.frame {
            Some(pb::stream_frame::Frame::Resync(r)) => {
                for p in self.msgs.values_mut().flat_map(|m| &mut m.parts) {
                    if !self.durable.contains(&p.id) {
                        self.lost.insert(p.id.clone());
                        if let Some(PK::ToolCall(t)) = &mut p.kind {
                            t.input_json.clear();
                        }
                    }
                }
                self.last_seq = r.last_seq;
                true
            }
            Some(pb::stream_frame::Frame::Event(ev)) => {
                if ev.seq != 0 {
                    if ev.seq <= self.last_seq {
                        return false;
                    }
                    self.last_seq = ev.seq;
                }
                if matches!(ev.payload, Some(P::SessionReverted(_))) {
                    return true;
                }
                self.apply_event(ev);
                false
            }
            None => false,
        }
    }

    fn apply_event(&mut self, ev: &pb::StreamEvent) {
        let Some(payload) = &ev.payload else { return };
        let dur = ev.seq != 0;
        match payload {
            P::MessageStarted(s) => {
                let m = self.msgs.entry(s.message.clone()).or_default();
                (m.id, m.role) = (s.message.clone(), s.role);
                cp!(m, s; agent, model);
                if m.session.is_empty() {
                    m.session.clone_from(&ev.session);
                }
                if m.time_created.is_none() {
                    m.time_created.clone_from(&ev.time_recorded);
                }
                m.time_updated.clone_from(&ev.time_recorded);
            }
            P::MessageFinished(f) => {
                if let Some(m) = self.msgs.get_mut(&f.message) {
                    (m.finish, m.finish_cause) = (f.finish, f.cause);
                    m.time_updated.clone_from(&ev.time_recorded);
                }
            }
            P::PartStarted(s) => {
                if dur && s.kind != "tool_call" {
                    self.durable.insert(s.part.clone());
                }
                if let Some(m) = self.msgs.get_mut(&s.message)
                    && !m.parts.iter().any(|p| p.id == s.part)
                {
                    let kind = match s.kind.as_str() {
                        "text" => Some(PK::Text(Default::default())),
                        "reasoning" => Some(PK::Reasoning(Default::default())),
                        "tool_call" => Some(PK::ToolCall(pb::ToolCallPart {
                            tool: s.tool.clone(),
                            call_id: s.call_id.clone(),
                            state: pb::ToolExecutionState::Pending as i32,
                            ..Default::default()
                        })),
                        _ => None,
                    };
                    m.parts.push(pb::PartInfo {
                        id: s.part.clone(),
                        kind,
                    });
                }
            }
            P::PartAppended(a) if dur => {
                let seeded = self.seeded.get(&a.part).copied();
                let Some(t) = self.text_mut(&a.message, &a.part) else {
                    return;
                };
                if let Some(off) = seeded {
                    if a.text_delta.is_empty() {
                        return;
                    }
                    if t.get(off..)
                        .is_some_and(|rem| rem.starts_with(&a.text_delta))
                    {
                        let next = off + a.text_delta.len();
                        let done = next == t.len();
                        if done {
                            self.seeded.remove(&a.part);
                        } else if let Some(slot) = self.seeded.get_mut(&a.part) {
                            *slot = next;
                        }
                        return;
                    }
                    t.push_str(&a.text_delta);
                    self.seeded.remove(&a.part);
                } else {
                    t.push_str(&a.text_delta);
                }
            }
            P::PartAppended(a)
                if !self.durable.contains(&a.part) && !self.lost.contains(&a.part) =>
            {
                if let Some(t) = self.text_mut(&a.message, &a.part) {
                    t.push_str(&a.text_delta);
                }
            }
            P::PartCompleted(c) if dur => {
                self.seeded.remove(&c.part);
            }
            P::PartReplaced(r) => {
                if dur {
                    self.mark_dur(&r.part);
                }
                self.seeded.remove(&r.part);
                if let Some(t) = self.text_mut(&r.message, &r.part) {
                    t.clone_from(&r.text);
                }
            }
            P::PartsAdded(a) => {
                if let Some(m) = self.msgs.get_mut(&a.message) {
                    for p in &a.parts {
                        if !m.parts.iter().any(|x| x.id == p.id) {
                            m.parts.push(p.clone());
                        }
                    }
                }
            }
            P::PartDeleted(d) => {
                if let Some(m) = self.msgs.get_mut(&d.message) {
                    m.parts.retain(|p| p.id != d.part);
                }
                self.durable.remove(&d.part);
                self.lost.remove(&d.part);
                self.seeded.remove(&d.part);
            }
            P::ToolStateChanged(c) => {
                if dur && !c.input_json.is_empty() {
                    self.mark_dur(&c.part);
                }
                if let Some(PK::ToolCall(t)) = self.part_mut(&c.message, &c.part) {
                    t.state = c.state;
                    cp!(t, c; call_id, tool, input_json, output_json, error_code, error_message, error_json);
                    if c.duration_ms != 0 {
                        t.duration_ms = c.duration_ms;
                    }
                }
            }
            P::ExtensionEvent(ext) => self.ext_evs.push(ext.clone()),
            P::ErrorReported(e) => {
                if let Some(m) = self.msgs.get_mut(&e.message) {
                    m.error = Some(pb::MessageError {
                        code: e.code.clone(),
                        message: e.error_message.clone(),
                    });
                }
            }
            _ => {}
        }
    }
}
