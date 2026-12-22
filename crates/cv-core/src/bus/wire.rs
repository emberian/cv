//! Framing: one JSON value per line, at most [`MAX_LINE`] bytes, on every connection of the bus.

use std::io::{self, BufRead, BufReader, Read};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Request, Response, Who, MAX_LINE};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Request(Request),
    Response(Response),
    Signal(Signal),
}

/// Everything on the wire that is neither an operation nor the hub's answer to one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    /// A place's first line to a client.
    Hello {
        /// The protocol it speaks. A client of another one asks it nothing.
        #[serde(default)]
        v: u32,
        place: String,
        /// Every name that this machine goes by, as far as the place knows.
        #[serde(default)]
        places: Vec<String>,
        /// The hub database it is linked to, or was last.
        db: Option<String>,
        /// What it has promised to deliver and cannot deliver there: how much, and the first of it.
        #[serde(default)]
        kept: Vec<Kept>,
        #[serde(default)]
        kept_count: usize,
    },
    /// Answer once the count of run `hub` has passed `after`, or another run counts.
    Watch {
        id: u64,
        after: u64,
        hub: String,
    },
    Tick {
        id: u64,
        at: u64,
        hub: String,
    },
    /// The place keeps operation `id` and will send it when the hub is back.
    Spooled {
        id: u64,
    },
    /// Operation `id` has no answer. `reason` says what is known about it.
    Failed {
        id: u64,
        reason: String,
    },
}

/// An operation that a place keeps and cannot deliver to the hub it is linked to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    pub who: Option<Who>,
    pub said_at: Option<i64>,
    /// The beginning of what was said.
    pub text: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0} bytes is over the {MAX_LINE} byte limit of one line")]
pub struct TooLong(pub usize);

/// A line that is not a frame, with the id it asked under if that much could be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct Unreadable {
    pub id: Option<u64>,
    pub reason: String,
}

impl Frame {
    pub fn encode(&self) -> Result<Vec<u8>, TooLong> {
        let line = match self {
            Frame::Request(request) => serde_json::to_vec(request),
            Frame::Response(response) => serde_json::to_vec(response),
            Frame::Signal(signal) => serde_json::to_vec(signal),
        };
        let mut line = line.expect("wire types have string keys and finite numbers");
        if line.len() > MAX_LINE {
            return Err(TooLong(line.len()));
        }
        line.push(b'\n');
        Ok(line)
    }

    pub fn decode(line: &[u8]) -> Result<Self, Unreadable> {
        let value: Value = serde_json::from_slice(line).map_err(|error| Unreadable {
            id: None,
            reason: format!("not a line of the bus ({error}): {}", start_of(line)),
        })?;
        let id = value.get("id").and_then(Value::as_u64);
        let has = |key| value.get(key).is_some();
        let frame = if has("op") {
            serde_json::from_value(value).map(Frame::Request)
        } else if has("ok") || has("refused") {
            serde_json::from_value(value).map(Frame::Response)
        } else {
            serde_json::from_value(value).map(Frame::Signal)
        };
        frame.map_err(|error| Unreadable {
            id,
            reason: format!("this cv does not understand {} ({error})", start_of(line)),
        })
    }
}

fn start_of(line: &[u8]) -> String {
    String::from_utf8_lossy(line).chars().take(120).collect()
}

/// Reads lines, keeping an unfinished one across a read timeout.
pub struct Lines<R> {
    from: BufReader<R>,
    line: Vec<u8>,
}

impl<R: Read> Lines<R> {
    pub fn new(from: R) -> Self {
        Self {
            from: BufReader::new(from),
            line: Vec::new(),
        }
    }

    pub fn get_ref(&self) -> &R {
        self.from.get_ref()
    }

    /// The next line without its newline. `None` is the end; a line cut off by it was never sent.
    pub fn next_line(&mut self) -> io::Result<Option<Vec<u8>>> {
        let room = MAX_LINE + 1 - self.line.len();
        (&mut self.from).take(room as u64).read_until(b'\n', &mut self.line)?;
        if self.line.last() == Some(&b'\n') {
            self.line.pop();
            return Ok(Some(std::mem::take(&mut self.line)));
        }
        if self.line.len() > MAX_LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("a line is longer than {MAX_LINE} bytes"),
            ));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Op, Outcome, Refusal, Reply, PROTOCOL};
    use super::*;

    #[test]
    fn every_kind_of_frame_reads_back_as_written() {
        let frames = [
            Frame::Request(Request {
                v: PROTOCOL,
                id: 3,
                place: "mac".into(),
                home: "a:/b".into(),
                op_id: "a".into(),
                spooled: true,
                said_at: Some(5),
                op: Op::Overview {
                    channel: None,
                    ended: false,
                },
            }),
            Frame::Response(Response {
                id: 3,
                outcome: Outcome::Ok(Reply::Checked { live: true }),
            }),
            Frame::Response(Response {
                id: 4,
                outcome: Outcome::Refused(Refusal::NotYourAsk { ask: 9 }),
            }),
            Frame::Signal(Signal::Hello {
                v: PROTOCOL,
                place: "mac".into(),
                places: vec!["mac".into()],
                db: None,
                kept: Vec::new(),
                kept_count: 0,
            }),
            Frame::Signal(Signal::Tick {
                id: 7,
                at: 42,
                hub: "run".into(),
            }),
            Frame::Signal(Signal::Failed {
                id: 7,
                reason: "two\nlines".into(),
            }),
        ];
        for frame in frames {
            let line = frame.encode().unwrap();
            assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
            assert_eq!(Frame::decode(&line).unwrap(), frame);
        }
        let watch = br#"{"watch": {"id": 7, "after": 41, "hub": "run"}}"#;
        assert!(matches!(
            Frame::decode(watch),
            Ok(Frame::Signal(Signal::Watch { after: 41, .. }))
        ));
    }

    #[test]
    fn a_newer_operation_is_named_by_its_id() {
        let unread = Frame::decode(br#"{"v":9,"id":8,"place":"p","op_id":"x","op":{"op":"dance"}}"#).unwrap_err();
        assert_eq!(unread.id, Some(8));
        assert!(unread.reason.contains("dance"), "{unread}");
        assert_eq!(Frame::decode(b"Welcome to hbox!").unwrap_err().id, None);
    }

    #[test]
    fn a_line_may_be_exactly_the_limit_and_no_longer() {
        let mut bytes = vec![b'x'; MAX_LINE];
        bytes.extend(b"\nnext\n");
        let mut lines = Lines::new(&bytes[..]);
        assert_eq!(lines.next_line().unwrap().unwrap().len(), MAX_LINE);
        assert_eq!(lines.next_line().unwrap().unwrap(), b"next");
        assert_eq!(lines.next_line().unwrap(), None);
        let mut lines = Lines::new(io::repeat(b'x'));
        assert_eq!(lines.next_line().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_line_cut_off_by_the_end_is_not_a_line() {
        assert_eq!(Lines::new(&br#"{"whole":"json"}"#[..]).next_line().unwrap(), None);
    }
}
