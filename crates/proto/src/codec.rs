//! Framing: `u32 BE length | u8 kind | payload`, `length` counting kind + payload.

use crate::{MAX_MESSAGE_LEN, Message};

#[derive(Debug, PartialEq, Eq)]
pub enum CodecError {
    TooLarge(usize),
    Malformed(String),
}

const KIND_JSON: u8 = 0;

pub fn encode(message: &Message) -> Result<Vec<u8>, CodecError> {
    let json = serde_json::to_vec(message).map_err(|e| CodecError::Malformed(e.to_string()))?;
    let length = json.len() + 1;
    if length > MAX_MESSAGE_LEN {
        return Err(CodecError::TooLarge(length));
    }
    let mut out = Vec::with_capacity(4 + length);
    out.extend_from_slice(&(length as u32).to_be_bytes());
    out.push(KIND_JSON);
    out.extend_from_slice(&json);
    Ok(out)
}

/// Incremental decoder. After an error the stream is out of sync: drop it.
#[derive(Debug, Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    // Fallible and yields `None` for "need more bytes", so not an `Iterator`.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Message>, CodecError> {
        let Some(header) = self.buffer.first_chunk::<4>() else {
            return Ok(None);
        };
        // Checked before waiting for the body, so a huge claim is never buffered.
        let length = u32::from_be_bytes(*header) as usize;
        if length > MAX_MESSAGE_LEN {
            return Err(CodecError::TooLarge(length));
        }
        if length == 0 {
            return Err(CodecError::Malformed("empty frame".into()));
        }
        if self.buffer.len() < 4 + length {
            return Ok(None);
        }
        let kind = self.buffer[4];
        let message = match kind {
            KIND_JSON => serde_json::from_slice(&self.buffer[5..4 + length])
                .map_err(|e| CodecError::Malformed(e.to_string())),
            other => Err(CodecError::Malformed(format!("unknown frame kind {other}"))),
        }?;
        self.buffer.drain(..4 + length);
        Ok(Some(message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Reply, Request};

    #[test]
    fn round_trips_messages_fed_one_byte_at_a_time() {
        let sent = [
            Message::Request {
                id: 7,
                body: Request::Tool {
                    name: "computer_observe".into(),
                    args_json: r#"{"window_id":1}"#.into(),
                },
            },
            Message::Reply {
                id: 7,
                body: Reply::Ok,
            },
        ];
        let mut decoder = Decoder::new();
        let mut got = Vec::new();
        for message in &sent {
            for byte in encode(message).unwrap() {
                decoder.push(&[byte]);
                while let Some(m) = decoder.next().unwrap() {
                    got.push(m);
                }
            }
        }
        assert_eq!(got, sent);
    }

    #[test]
    fn events_round_trip() {
        use crate::{Activity, Event, Frame, NoFrames, Status, WindowInfo};
        let events = [
            Event::Status(Status {
                stopped: true,
                accessibility: true,
                screen_recording: false,
                asking: true,
            }),
            Event::Windows(vec![WindowInfo {
                window_id: 3,
                app: "A".into(),
                bundle_id: "com.a".into(),
                title: "Doc".into(),
            }]),
            Event::Activity(Activity {
                seq: 1,
                at_ms: 2,
                client: "c".into(),
                app: "A".into(),
                window_id: Some(3),
                tool: "computer_click".into(),
                outcome: "unverified".into(),
                at_permille: Some((500, 250)),
                host_alias: None,
            }),
            Event::Frame(Frame {
                window_id: 3,
                seq: 4,
                width: 10,
                height: 20,
                jpeg_base64: "AAAA".into(),
            }),
            Event::NoFrames {
                window_id: 3,
                reason: NoFrames::NotApproved,
            },
        ];
        let mut decoder = Decoder::new();
        for body in events {
            let message = Message::Event { body };
            decoder.push(&encode(&message).unwrap());
            assert_eq!(decoder.next().unwrap(), Some(message));
        }
    }

    #[test]
    fn old_requests_encode_as_before() {
        let message = Message::Request {
            id: 1,
            body: Request::Stop,
        };
        assert_eq!(
            &encode(&message).unwrap()[5..],
            br#"{"Request":{"id":1,"body":"Stop"}}"#
        );
    }

    #[test]
    fn rejects_oversized_length_without_buffering() {
        let mut decoder = Decoder::new();
        decoder.push(&((MAX_MESSAGE_LEN + 1) as u32).to_be_bytes());
        assert_eq!(
            decoder.next(),
            Err(CodecError::TooLarge(MAX_MESSAGE_LEN + 1))
        );
    }

    #[test]
    fn rejects_unknown_kind_and_bad_json() {
        for frame in [&[0u8, 0, 0, 2, 9, b'x'][..], &[0, 0, 0, 2, 0, b'x']] {
            let mut decoder = Decoder::new();
            decoder.push(frame);
            assert!(matches!(decoder.next(), Err(CodecError::Malformed(_))));
        }
        let mut decoder = Decoder::new();
        decoder.push(&[0, 0, 0, 0]);
        assert!(matches!(decoder.next(), Err(CodecError::Malformed(_))));
    }
}
