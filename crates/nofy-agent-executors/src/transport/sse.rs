use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Frame {
    pub event: String,
    pub data: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeError {
    FrameLimit,
    InvalidUtf8,
}

/// Raw-byte SSE framing keeps split UTF-8 and CRLF intact across arbitrary HTTP
/// chunks. When bounded, both the unfinished line and all bytes belonging to an
/// unfinished event (including comments) count against one cap.
pub(crate) struct Decoder {
    line: Vec<u8>,
    data: Vec<u8>,
    event: String,
    first: bool,
    after_cr: bool,
    size: usize,
    cap: Option<usize>,
}

impl Decoder {
    pub(crate) fn bounded(cap: usize) -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            event: String::new(),
            first: true,
            after_cr: false,
            size: 0,
            cap: Some(cap),
        }
    }

    pub(crate) fn unbounded() -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            event: String::new(),
            first: true,
            after_cr: false,
            size: 0,
            cap: None,
        }
    }

    pub(crate) fn push_byte(&mut self, byte: u8) -> Result<Option<Frame>, DecodeError> {
        if self.after_cr {
            self.after_cr = false;
            if byte == b'\n' {
                return Ok(None);
            }
        }
        if let Some(cap) = self.cap {
            self.size = self.size.checked_add(1).ok_or(DecodeError::FrameLimit)?;
            if self.size > cap {
                return Err(DecodeError::FrameLimit);
            }
        }
        if byte == b'\r' || byte == b'\n' {
            self.after_cr = byte == b'\r';
            return self.finish_line();
        }
        self.line.push(byte);
        Ok(None)
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<Frame>, DecodeError> {
        let mut frames = Vec::new();
        for &byte in bytes {
            if let Some(frame) = self.push_byte(byte)? {
                frames.push(frame);
            }
        }
        Ok(frames)
    }

    fn finish_line(&mut self) -> Result<Option<Frame>, DecodeError> {
        let bytes = std::mem::take(&mut self.line);
        let mut line = std::str::from_utf8(&bytes).map_err(|_| DecodeError::InvalidUtf8)?;
        if self.first {
            self.first = false;
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
        }
        if line.is_empty() {
            self.size = 0;
            if self.data.is_empty() {
                self.event.clear();
                return Ok(None);
            }
            self.data.pop();
            let data = String::from_utf8(std::mem::take(&mut self.data))
                .map_err(|_| DecodeError::InvalidUtf8)?;
            return Ok(Some(Frame {
                event: std::mem::take(&mut self.event),
                data,
            }));
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        let (name, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match name {
            "event" => self.event = value.to_owned(),
            "data" => {
                self.data.extend_from_slice(value.as_bytes());
                self.data.push(b'\n');
            }
            _ => {}
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_bom_multiline_comments_and_all_newlines() {
        let mut decoder = Decoder::bounded(128);
        let frames = "\u{feff}: comment\r\nevent: text\rdata: 中\r\ndata: 文\n\rdata:\n\n"
            .as_bytes()
            .iter()
            .filter_map(|b| decoder.push_byte(*b).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].event, "text");
        assert_eq!(frames[0].data, "中\n文");
        assert_eq!(frames[1].event, "");
        assert_eq!(frames[1].data, "");
    }

    #[test]
    fn split_utf8_and_crlf_across_single_byte_chunks() {
        let mut decoder = Decoder::unbounded();
        let payload = "\u{feff}event: message\r\ndata: {\"text\":\"你好\"}\r\n\r\n";
        let mut frames = Vec::new();
        for chunk in payload.as_bytes().chunks(1) {
            frames.extend(decoder.push(chunk).unwrap());
        }
        assert_eq!(
            frames,
            vec![Frame {
                event: "message".into(),
                data: "{\"text\":\"你好\"}".into(),
            }]
        );
    }

    #[test]
    fn unfinished_lines_comments_and_whole_events_are_bounded() {
        for input in [
            "data: abcdefghijkl",
            ": comment comment",
            "data: a\ndata: b\ndata: c\n",
        ] {
            let mut decoder = Decoder::bounded(16);
            assert!(
                input
                    .bytes()
                    .any(|b| decoder.push_byte(b) == Err(DecodeError::FrameLimit)),
                "{input:?}"
            );
        }
    }

    #[test]
    fn invalid_utf8_and_event_reset_without_data_are_handled() {
        let mut decoder = Decoder::unbounded();
        assert_eq!(decoder.push(b"\xff\n"), Err(DecodeError::InvalidUtf8));

        let mut decoder = Decoder::unbounded();
        let frames = decoder.push(b"event: ignored\n\ndata: next\n\n").unwrap();
        assert_eq!(
            frames,
            vec![Frame {
                event: String::new(),
                data: "next".into(),
            }]
        );
    }
}
