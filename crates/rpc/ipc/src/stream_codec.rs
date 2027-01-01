// Copyright (c) 2015-2017 Parity Technologies Limited
//
// Permission is hereby granted, free of charge, to any
// person obtaining a copy of this software and associated
// documentation files (the "Software"), to deal in the
// Software without restriction, including without
// limitation the rights to use, copy, modify, merge,
// publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software
// is furnished to do so, subject to the following
// conditions:
//
// The above copyright notice and this permission notice
// shall be included in all copies or substantial portions
// of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
// ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
// TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
// PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
// SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
// OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
// IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

// This basis of this file has been taken from the deprecated jsonrpc codebase:
// https://github.com/paritytech/jsonrpc

use bytes::{Buf, BufMut, BytesMut};
use std::{io, str};

/// Separator for enveloping messages in streaming codecs
#[derive(Debug, Clone)]
pub enum Separator {
    /// No envelope is expected between messages. Decoder will try to figure out
    /// message boundaries by accumulating incoming bytes until valid JSON is formed.
    /// Encoder will send messages without any boundaries between requests.
    Empty,
    /// Byte is used as a sentinel between messages
    Byte(u8),
}

impl Default for Separator {
    fn default() -> Self {
        Self::Byte(b'\n')
    }
}

/// Stream codec for streaming protocols (ipc, tcp)
#[derive(Debug)]
pub struct StreamCodec {
    incoming_separator: Separator,
    outgoing_separator: Separator,
    max_length: usize,
    /// The first `max_length + 1` bytes of the message being skipped.
    truncated: Option<BytesMut>,
    scan: ScanState,
}

impl StreamCodec {
    /// Default codec with streaming input data. Input can be both enveloped and not.
    pub fn stream_incoming() -> Self {
        Self::new(Separator::Empty, Default::default())
    }

    /// New custom stream codec
    pub const fn new(incoming_separator: Separator, outgoing_separator: Separator) -> Self {
        Self {
            incoming_separator,
            outgoing_separator,
            max_length: usize::MAX,
            truncated: None,
            scan: ScanState::new(),
        }
    }

    /// Truncates messages longer than `max_length` bytes to `max_length + 1` bytes, so the
    /// reader can reject them without buffering the whole message.
    pub const fn with_max_length(mut self, max_length: usize) -> Self {
        self.max_length = max_length;
        self
    }

    /// Starts skipping the message at the start of `buf`, keeping its first bytes.
    fn truncate(&mut self, buf: &mut BytesMut) {
        self.truncated = Some(buf.split_to(self.max_length + 1));
        buf.clear();
    }
}

impl Default for StreamCodec {
    fn default() -> Self {
        Self::new(Default::default(), Default::default())
    }
}

/// Scan state of the [`Separator::Empty`] decoder, carried across `decode` calls so bytes
/// scanned by a previous call are not scanned again.
///
/// Indices refer to the current read buffer and must be reset whenever bytes are consumed from
/// it.
#[derive(Debug)]
struct ScanState {
    depth: usize,
    in_str: bool,
    is_escaped: bool,
    start_idx: usize,
    whitespaces: usize,
    cursor: usize,
}

impl ScanState {
    const fn new() -> Self {
        Self { depth: 0, in_str: false, is_escaped: false, start_idx: 0, whitespaces: 0, cursor: 0 }
    }
}

impl Default for ScanState {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
const fn is_whitespace(byte: u8) -> bool {
    matches!(byte, 0x0D | 0x0A | 0x20 | 0x09)
}

/// Converts the start of a truncated message, which may end inside a UTF-8 sequence.
///
/// The reader rejects the message by its length alone, so non-ASCII bytes are replaced with `?`
/// in place, which keeps the length.
fn lossy(truncated: BytesMut) -> String {
    String::from_utf8(truncated.into()).unwrap_or_else(|err| {
        let mut bytes = err.into_bytes();
        bytes.iter_mut().filter(|b| !b.is_ascii()).for_each(|b| *b = b'?');
        String::from_utf8(bytes).expect("ASCII is valid UTF-8")
    })
}

impl tokio_util::codec::Decoder for StreamCodec {
    type Item = String;
    type Error = io::Error;

    fn decode(&mut self, buf: &mut BytesMut) -> io::Result<Option<Self::Item>> {
        if let Separator::Byte(separator) = self.incoming_separator {
            if let Some(i) = buf.as_ref().iter().position(|&b| b == separator) {
                let line = buf.split_to(i);
                buf.advance(1);
                if let Some(truncated) = self.truncated.take() {
                    return Ok(Some(lossy(truncated)))
                }

                match str::from_utf8(line.as_ref()) {
                    Ok(s) => Ok(Some(s.to_string())),
                    Err(_) => Err(io::Error::other("invalid UTF-8")),
                }
            } else {
                if self.truncated.is_some() {
                    buf.clear();
                } else if buf.len() > self.max_length {
                    self.truncate(buf);
                }
                Ok(None)
            }
        } else {
            // resume scanning at the byte the previous call stopped at
            while self.scan.cursor < buf.len() {
                let idx = self.scan.cursor;
                let byte = buf[idx];
                let mut stray = false;

                if (byte == b'{' || byte == b'[') && !self.scan.in_str {
                    if self.scan.depth == 0 {
                        self.scan.start_idx = idx;
                    }
                    self.scan.depth += 1;
                } else if (byte == b'}' || byte == b']') && !self.scan.in_str {
                    if self.scan.depth == 0 {
                        // Without an opening bracket this ends a malformed message, which the
                        // reader rejects. The next message starts after it.
                        stray = true;
                    } else {
                        self.scan.depth -= 1;
                    }
                } else if byte == b'"' && !self.scan.is_escaped {
                    self.scan.in_str = !self.scan.in_str;
                } else if is_whitespace(byte) {
                    self.scan.whitespaces += 1;
                }
                self.scan.is_escaped = byte == b'\\' && !self.scan.is_escaped && self.scan.in_str;

                if self.scan.depth == 0 &&
                    let Some(truncated) = self.truncated.take()
                {
                    self.scan = ScanState::new();
                    buf.advance(idx + 1);
                    return Ok(Some(lossy(truncated)))
                }
                if stray ||
                    (self.scan.depth == 0 &&
                        idx != self.scan.start_idx &&
                        idx - self.scan.start_idx + 1 > self.scan.whitespaces)
                {
                    let start = self.scan.start_idx;
                    let end = idx + 1;
                    // reset before advancing the buffer because the stored indices go stale
                    self.scan = ScanState::new();
                    if start > 0 {
                        buf.advance(start);
                    }
                    let bts = buf.split_to(end - start);
                    // Skip invalid UTF-8 and keep scanning, the rest of the buffer may hold more
                    // messages.
                    match String::from_utf8(bts.into()) {
                        Ok(msg) => return Ok(Some(msg)),
                        Err(_) => continue,
                    }
                }

                self.scan.cursor += 1;
            }

            // Keep at most `max_length` bytes buffered between calls.
            if self.truncated.is_some() {
                buf.clear();
                self.scan.cursor = 0;
            } else if buf.len() > self.max_length {
                if self.scan.depth == 0 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"))
                }
                // The bytes before an open value are never part of a message.
                buf.advance(self.scan.start_idx);
                self.scan.cursor -= self.scan.start_idx;
                self.scan.start_idx = 0;
                if buf.len() > self.max_length {
                    self.truncate(buf);
                    self.scan.cursor = 0;
                }
            }
            Ok(None)
        }
    }
}

impl tokio_util::codec::Encoder<String> for StreamCodec {
    type Error = io::Error;

    fn encode(&mut self, msg: String, buf: &mut BytesMut) -> io::Result<()> {
        match self.outgoing_separator {
            Separator::Byte(separator) => {
                buf.reserve(msg.len() + 1);
                buf.extend_from_slice(msg.as_bytes());
                buf.put_u8(separator);
            }
            Separator::Empty => buf.extend_from_slice(msg.as_bytes()),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BufMut;
    use rand::{rngs::StdRng, RngCore, SeedableRng};
    use tokio_util::codec::Decoder;

    #[test]
    fn simple_encode() {
        let mut buf = BytesMut::with_capacity(2048);
        buf.put_slice(b"{ test: 1 }{ test: 2 }{ test: 3 }");

        let mut codec = StreamCodec::stream_incoming();

        let request = codec
            .decode(&mut buf)
            .expect("There should be no error in simple test")
            .expect("There should be at least one request in simple test");

        assert_eq!(request, "{ test: 1 }");
    }

    #[test]
    fn escape() {
        let mut buf = BytesMut::with_capacity(2048);
        buf.put_slice(br#"{ test: "\"\\" }{ test: "\ " }{ test: "\}" }[ test: "\]" ]"#);

        let mut codec = StreamCodec::stream_incoming();

        let request = codec
            .decode(&mut buf)
            .expect("There should be no error in first escape test")
            .expect("There should be a request in first escape test");

        assert_eq!(request, r#"{ test: "\"\\" }"#);

        let request2 = codec
            .decode(&mut buf)
            .expect("There should be no error in 2nd escape test")
            .expect("There should be a request in 2nd escape test");
        assert_eq!(request2, r#"{ test: "\ " }"#);

        let request3 = codec
            .decode(&mut buf)
            .expect("There should be no error in 3rd escape test")
            .expect("There should be a request in 3rd escape test");
        assert_eq!(request3, r#"{ test: "\}" }"#);

        let request4 = codec
            .decode(&mut buf)
            .expect("There should be no error in 4th escape test")
            .expect("There should be a request in 4th escape test");
        assert_eq!(request4, r#"[ test: "\]" ]"#);
    }

    #[test]
    fn whitespace() {
        let mut buf = BytesMut::with_capacity(2048);
        buf.put_slice(b"{ test: 1 }\n\n\n\n{ test: 2 }\n\r{\n test: 3 }  ");

        let mut codec = StreamCodec::stream_incoming();

        let request = codec
            .decode(&mut buf)
            .expect("There should be no error in first whitespace test")
            .expect("There should be a request in first whitespace test");

        assert_eq!(request, "{ test: 1 }");

        let request2 = codec
            .decode(&mut buf)
            .expect("There should be no error in first 2nd test")
            .expect("There should be a request in 2nd whitespace test");
        assert_eq!(request2, "{ test: 2 }");

        let request3 = codec
            .decode(&mut buf)
            .expect("There should be no error in first 3rd test")
            .expect("There should be a request in 3rd whitespace test");
        assert_eq!(request3, "{\n test: 3 }");

        let request4 = codec.decode(&mut buf).expect("There should be no error in first 4th test");
        assert!(
            request4.is_none(),
            "There should be no 4th request because it contains only whitespaces"
        );
    }

    #[test]
    fn fragmented_encode() {
        let mut buf = BytesMut::with_capacity(2048);
        buf.put_slice(b"{ test: 1 }{ test: 2 }{ tes");

        let mut codec = StreamCodec::stream_incoming();

        let request = codec
            .decode(&mut buf)
            .expect("There should be no error in first fragmented test")
            .expect("There should be at least one request in first fragmented test");
        assert_eq!(request, "{ test: 1 }");
        codec
            .decode(&mut buf)
            .expect("There should be no error in second fragmented test")
            .expect("There should be at least one request in second fragmented test");
        assert_eq!(String::from_utf8(buf.as_ref().to_vec()).unwrap(), "{ tes");

        buf.put_slice(b"t: 3 }");
        let request = codec
            .decode(&mut buf)
            .expect("There should be no error in third fragmented test")
            .expect("There should be at least one request in third fragmented test");
        assert_eq!(request, "{ test: 3 }");
    }

    #[test]
    fn huge() {
        let request = r#"{
			"jsonrpc":"2.0",
			"method":"say_hello",
			"params": [
				42,
				0,
				{
					"from":"0xb60e8dd61c5d32be8058bb8eb970870f07233155",
					"gas":"0x2dc6c0",
					"data":"0x606060405260003411156010576002565b6001805433600160a060020a0319918216811790925560028054909116909117905561291f806100406000396000f3606060405236156100e55760e060020a600035046304029f2381146100ed5780630a1273621461015f57806317c1dd87146102335780631f9ea25d14610271578063266fa0e91461029357806349593f5314610429578063569aa0d8146104fc57806359a4669f14610673578063647a4d5f14610759578063656104f5146108095780636e9febfe1461082b57806370de8c6e1461090d57806371bde852146109ed5780638f30435d14610ab4578063916dbc1714610da35780639f5a7cd414610eef578063c91540f614610fe6578063eae99e1c146110b5578063fedc2a281461115a575b61122d610002565b61122d6004808035906020019082018035906020019191908080601f01602080910402602001604051908101604052809392919081815260200183838082843750949650509335935050604435915050606435600154600090600160a060020a03908116339091161461233357610002565b61122f6004808035906020019082018035906020019191908080601f016020809104026020016040519081016040528093929190818152602001838380828437509496505093359350506044359150506064355b60006000600060005086604051808280519060200190808383829060006004602084601f0104600f02600301f1509050019150509081526020016040518091039020600050905042816005016000508560ff1660028110156100025760040201835060010154604060020a90046001604060020a0316116115df576115d6565b6112416004355b604080516001604060020a038316408152606060020a33600160a060020a031602602082015290519081900360340190205b919050565b61122d600435600254600160a060020a0390811633909116146128e357610002565b61125e6004808035906020019082018035906020019191908080601f01602080910402602001604051908101604052809392919081815260200183838082843750949650509335935050505060006000600060006000600060005087604051808280519060200190808383829060006004602084601f0104600f02600301f1509050019150509081526020016040518091039020600050905080600001600050600087600160a060020a0316815260200190815260200160002060005060000160059054906101000a90046001604060020a03169450845080600001600050600087600160a060020a03168152602001908152602001600020600050600001600d9054906101000a90046001604060020a03169350835080600001600050600087600160a060020a0316815260200190815260200160002060005060000160009054906101000a900460ff169250825080600001600050600087600160a060020a0316815260200190815260200160002060005060000160019054906101000a900463ffffffff16915081505092959194509250565b61122d6004808035906020019082018035906020019191908080601f01602080910402602001604051908101604052809392919081815260200183838082843750949650509335935050604435915050606435608435600060006000600060005088604051808280519060200190808383829060006004602084601f0104600f02600301f15090500191505090815260200160405180910390206000509250346000141515611c0e5760405133600160a060020a0316908290349082818181858883f193505050501515611c1a57610002565b6112996004808035906020019082018035906020019191908080601f01602080910402602001604051908101604052809392919081815260200183838082843750949650509335935050604435915050600060006000600060006000600060006000508a604051808280519060200190808383829060006004602084601f0104600f02600301f15090500191505090815260200160405180910390206000509050806001016000508960ff16600281101561000257600160a060020a038a168452828101600101602052604084205463ffffffff1698506002811015610002576040842054606060020a90046001604060020a031697506002811015610002576040842054640100000000900463ffffffff169650600281101561000257604084206001015495506002811015610002576040842054604060020a900463ffffffff169450600281101561000257505060409091205495999498509296509094509260a060020a90046001604060020a0316919050565b61122d6004808035906020019082018035906020019191908080601f016020809104026020016040519081016040528093929190818152602001838380828437509496505050505050506000600060005082604051808280519060200190808383829060006004602084601f0104600f02600301f15090500191505090815260200160405180910390206000509050348160050160005082600d0160009054906101000a900460ff1660ff16600281101561000257600402830160070180546001608060020a0381169093016001608060020a03199390931692909217909155505b5050565b6112e26004808035906020019082018035906020019191908080601f01602080910003423423094734987103498712093847102938740192387401349857109487501938475"
				}
			]
		}"#;

        let mut buf = BytesMut::with_capacity(65536);
        buf.put_slice(request.as_bytes());

        let mut codec = StreamCodec::stream_incoming();

        let parsed_request = codec
            .decode(&mut buf)
            .expect("There should be no error in huge test")
            .expect("There should be at least one request huge test");
        assert_eq!(request, parsed_request);
    }

    #[test]
    fn simple_line_codec() {
        let mut buf = BytesMut::with_capacity(2048);
        buf.put_slice(b"{ test: 1 }\n{ test: 2 }\n{ test: 3 }");

        let mut codec = StreamCodec::default();

        let request = codec
            .decode(&mut buf)
            .expect("There should be no error in simple test")
            .expect("There should be at least one request in simple test");
        let request2 = codec
            .decode(&mut buf)
            .expect("There should be no error in simple test")
            .expect("There should be at least one request in simple test");

        assert_eq!(request, "{ test: 1 }");
        assert_eq!(request2, "{ test: 2 }");
    }

    #[test]
    fn serde_json_accepts_whitespace_wrapped_json() {
        let json = "   { \"key\": \"value\" }   ";

        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Obj {
            key: String,
        }

        let parsed: Result<Obj, _> = serde_json::from_str(json);
        assert!(parsed.is_ok(), "serde_json should accept whitespace-wrapped JSON");
        assert_eq!(parsed.unwrap(), Obj { key: "value".into() });
    }

    /// Multiple messages fed one byte at a time.
    #[test]
    fn pipelined_messages_byte_by_byte() {
        let payload = br#"{"a":1}{"b":2}{"c":3}"#;
        let mut buf = BytesMut::with_capacity(256);
        let mut codec = StreamCodec::stream_incoming();
        let mut decoded = Vec::new();

        for byte in payload {
            buf.put_u8(*byte);
            while let Some(m) = codec.decode(&mut buf).unwrap() {
                decoded.push(m);
            }
        }

        assert_eq!(decoded, vec![r#"{"a":1}"#, r#"{"b":2}"#, r#"{"c":3}"#]);
        assert!(buf.is_empty());
    }

    /// The stateless `Separator::Empty` decode loop that `ScanState` replaced, kept as the
    /// reference implementation for the differential tests below.
    ///
    /// Messages with invalid UTF-8 are skipped.
    struct ReferenceDecoder;

    impl Decoder for ReferenceDecoder {
        type Item = String;
        type Error = io::Error;

        fn decode(&mut self, buf: &mut BytesMut) -> io::Result<Option<Self::Item>> {
            let mut depth = 0usize;
            let mut in_str = false;
            let mut is_escaped = false;
            let mut start_idx = 0usize;
            let mut whitespaces = 0usize;

            for idx in 0..buf.as_ref().len() {
                let byte = buf.as_ref()[idx];
                let stray = depth == 0 && !in_str && matches!(byte, b'}' | b']');

                if (byte == b'{' || byte == b'[') && !in_str {
                    if depth == 0 {
                        start_idx = idx;
                    }
                    depth += 1;
                } else if (byte == b'}' || byte == b']') && !in_str {
                    depth = depth.saturating_sub(1);
                } else if byte == b'"' && !is_escaped {
                    in_str = !in_str;
                } else if is_whitespace(byte) {
                    whitespaces += 1;
                }
                is_escaped = byte == b'\\' && !is_escaped && in_str;

                if stray || (depth == 0 && idx != start_idx && idx - start_idx + 1 > whitespaces) {
                    if start_idx > 0 {
                        buf.advance(start_idx);
                    }
                    let bts = buf.split_to(idx + 1 - start_idx);
                    return match String::from_utf8(bts.into()) {
                        Ok(msg) => Ok(Some(msg)),
                        Err(_) => self.decode(buf),
                    }
                }
            }
            Ok(None)
        }
    }

    /// Feeds the same bytes with the same chunk boundaries to the codec and the reference
    /// decoder and returns the decode results of both. Asserts that both consume the same bytes.
    fn drain_both(bytes: &[u8], chunks: &[usize]) -> (Vec<Option<String>>, Vec<Option<String>>) {
        let mut ours = StreamCodec::stream_incoming();
        let mut theirs = ReferenceDecoder;

        let mut buf_ours = BytesMut::with_capacity(bytes.len() + 16);
        let mut buf_theirs = BytesMut::with_capacity(bytes.len() + 16);
        let mut out_ours = Vec::new();
        let mut out_theirs = Vec::new();

        let mut cur = 0usize;
        for &c in chunks {
            let end = cur.saturating_add(c.max(1)).min(bytes.len());
            if cur == end {
                break;
            }
            buf_ours.put_slice(&bytes[cur..end]);
            buf_theirs.put_slice(&bytes[cur..end]);
            loop {
                let a = ours.decode(&mut buf_ours).unwrap();
                let b = theirs.decode(&mut buf_theirs).unwrap();
                out_ours.push(a.clone());
                out_theirs.push(b.clone());
                if a.is_none() && b.is_none() {
                    break;
                }
            }
            cur = end;
        }
        if cur < bytes.len() {
            buf_ours.put_slice(&bytes[cur..]);
            buf_theirs.put_slice(&bytes[cur..]);
            loop {
                let a = ours.decode(&mut buf_ours).unwrap();
                let b = theirs.decode(&mut buf_theirs).unwrap();
                out_ours.push(a.clone());
                out_theirs.push(b.clone());
                if a.is_none() && b.is_none() {
                    break;
                }
            }
        }

        assert_eq!(buf_ours, buf_theirs, "residual buffers diverged");

        (out_ours, out_theirs)
    }

    /// Hand-picked adversarial inputs under several chunk schedules.
    #[test]
    fn differential_curated_corpus() {
        let inputs: &[&[u8]] = &[
            b"",
            b"{}",
            b"[]",
            b"{}{}",
            br#"{"a":1}"#,
            br#"{"a":1}{"b":2}"#,
            b"   {}   ",
            b"   { }   ",
            b"   {\n}\n   ",
            br#"{"a":"\""}"#,
            br#"{"a":"\\"}"#,
            br#"{"a":"\\\""}"#,
            b"{\xff}",
            b"{\xff}{\"a\":1}",
            b"]{}",
            b"}{}",
            b"]{}{}",
            b"}{}{}",
            b"][{}",
            b"abc",
            b"a",
            b"\n\n\n",
            br#"{"\":1}"#,
            br#"{"escaped":"line\nline"}"#,
            b"{[]}",
            b"[{}]",
            b"[{},{},{}]",
        ];
        let chunk_variants: &[&[usize]] =
            &[&[usize::MAX], &[1], &[2], &[3], &[5], &[7], &[1, 3, 2, 7, 1, 4]];

        for input in inputs {
            for chunks in chunk_variants {
                let (ours, theirs) = drain_both(input, chunks);
                assert_eq!(
                    ours,
                    theirs,
                    "differential mismatch on {:?} with chunks {:?}",
                    std::str::from_utf8(input).unwrap_or("<non-utf8>"),
                    chunks
                );
            }
        }
    }

    /// Random byte sequences over a JSON-heavy alphabet under random chunk schedules.
    #[test]
    fn differential_random_bytes() {
        const SEQUENCES: usize = 200;
        const SCHEDULES: usize = 5;
        const MAX_LEN: usize = 128;

        let mut rng = StdRng::seed_from_u64(0x00CC_2259_C0DE_C0DE);
        let alphabet: &[u8] = b"{}[]\":,\\ \n \t a1{}[]\"";

        for seq in 0..SEQUENCES {
            let len = 1 + (rng.next_u32() as usize % MAX_LEN);
            let mut bytes = Vec::with_capacity(len);
            for _ in 0..len {
                let b = alphabet[rng.next_u32() as usize % alphabet.len()];
                bytes.push(b);
            }
            for sched in 0..SCHEDULES {
                let mut chunks = Vec::new();
                let mut remaining = len;
                while remaining > 0 {
                    let c = 1 + (rng.next_u32() as usize % remaining.min(16));
                    chunks.push(c);
                    remaining -= c;
                }
                let (ours, theirs) = drain_both(&bytes, &chunks);
                assert_eq!(
                    ours, theirs,
                    "differential mismatch on seq={} sched={} bytes={:?}",
                    seq, sched, bytes
                );
            }
        }
    }

    /// Randomly chunked well-formed JSON-RPC envelopes.
    #[test]
    fn differential_random_wellformed_json_rpc() {
        let mut rng = StdRng::seed_from_u64(0x00DE_C0DE_C002_2259);
        for _ in 0..20 {
            let str_len = 500 + (rng.next_u32() as usize % 4096);
            let filler: String = (0..str_len)
                .map(|_| {
                    let b = rng.next_u32() as u8 & 0x7F;
                    // printable ASCII without quotes or backslashes
                    if b < 0x20 || b == b'"' || b == b'\\' {
                        b'a'
                    } else {
                        b
                    }
                })
                .map(|b| b as char)
                .collect();
            let msg = format!(
                r#"{{"jsonrpc":"2.0","method":"engine_test","params":["{}"],"id":1}}"#,
                filler
            );
            let bytes = msg.as_bytes();

            let mut chunks = Vec::new();
            let mut remaining = bytes.len();
            while remaining > 0 {
                let c = 1 + (rng.next_u32() as usize % remaining.min(64));
                chunks.push(c);
                remaining -= c;
            }

            let (ours, theirs) = drain_both(bytes, &chunks);
            assert_eq!(ours, theirs, "differential mismatch on well-formed JSON-RPC");
            assert!(
                ours.iter().any(|o| o.is_some()),
                "well-formed message should decode to at least one frame"
            );
        }
    }

    #[test]
    fn max_length() {
        let mut codec = StreamCodec::stream_incoming().with_max_length(8);
        let mut buf = BytesMut::from(&br#"{"a":1}  {"b":"#[..]);
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), r#"{"a":1}"#);
        assert!(codec.decode(&mut buf).unwrap().is_none());
        buf.put_slice(br#""long","c":["#);
        assert!(codec.decode(&mut buf).unwrap().is_none());
        buf.put_slice(br#"]}{"d":2}"#);
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), r#"{"b":"lon"#);
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), r#"{"d":2}"#);
        assert!(buf.is_empty());

        let mut buf = BytesMut::from(&br#"      {"a":"#[..]);
        assert!(codec.decode(&mut buf).unwrap().is_none());
        assert_eq!(buf, br#"{"a":"#[..]);
        buf.put_slice(b"1}");
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), r#"{"a":1}"#);

        let mut buf = BytesMut::from(&b"          "[..]);
        assert_eq!(codec.decode(&mut buf).unwrap_err().kind(), io::ErrorKind::InvalidData);

        let mut codec = StreamCodec::stream_incoming().with_max_length(8);
        let mut buf = BytesMut::from(&b"}{\"a\":\"aaa"[..]);
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), "}");
        assert!(codec.decode(&mut buf).unwrap().is_none());
        buf.put_slice(b"\"}");
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), r#"{"a":"aaa"#);

        let mut codec = StreamCodec::default().with_max_length(4);
        let mut buf = BytesMut::from(&b"abcd\nabcdef"[..]);
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), "abcd");
        assert!(codec.decode(&mut buf).unwrap().is_none());
        buf.put_slice(b"gh\nij\n");
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), "abcde");
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), "ij");

        let mut buf = BytesMut::from(&b"\xff\xffcd\xe2\x82\xacgh"[..]);
        assert!(codec.decode(&mut buf).unwrap().is_none());
        buf.put_slice(b"\n");
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap(), "??cd?");
    }

    /// Random input under random chunk schedules never leaves more than `max_length` bytes
    /// buffered between calls, in either framing mode.
    #[test]
    fn max_length_bounds_buffer() {
        const MAX_CHUNK: usize = 16;

        let mut rng = StdRng::seed_from_u64(0x00B0_0B5E_C0DE_C0DE);
        let alphabet: &[u8] = b"{}[]\":,\\ \n\t a1\xff";

        for _ in 0..200 {
            let max_length = 1 + rng.next_u32() as usize % 16;
            let mut codec = if rng.next_u32() % 2 == 0 {
                StreamCodec::stream_incoming()
            } else {
                StreamCodec::default()
            }
            .with_max_length(max_length);
            let mut buf = BytesMut::new();

            'input: for _ in 0..rng.next_u32() % 64 {
                for _ in 0..1 + rng.next_u32() as usize % MAX_CHUNK {
                    buf.put_u8(alphabet[rng.next_u32() as usize % alphabet.len()]);
                }
                loop {
                    match codec.decode(&mut buf) {
                        Ok(Some(msg)) => assert!(msg.len() <= max_length + MAX_CHUNK),
                        Ok(None) => break,
                        Err(_) => break 'input,
                    }
                }
                assert!(buf.len() <= max_length, "{} bytes buffered", buf.len());
            }
        }
    }

    /// Decodes `input` fed in chunks of `chunk_size` bytes and asserts that no bytes remain.
    fn decode_all(input: &str, chunk_size: usize) -> Vec<String> {
        let mut codec = StreamCodec::stream_incoming();
        let mut buf = BytesMut::new();
        let mut frames = Vec::new();
        for chunk in input.as_bytes().chunks(chunk_size) {
            buf.put_slice(chunk);
            while let Some(frame) = codec.decode(&mut buf).unwrap() {
                frames.push(frame);
            }
        }
        assert!(buf.is_empty(), "{buf:?} left after {input:?}");
        frames
    }

    /// A closing bracket without an opening one ends its own frame, which the server rejects, and
    /// the frames after it are intact.
    #[test]
    fn stray_closing_bracket() {
        for chunk_size in [usize::MAX, 1] {
            assert_eq!(
                decode_all(r#"}{"id":1}{"id":2}"#, chunk_size),
                ["}", r#"{"id":1}"#, r#"{"id":2}"#]
            );
            assert_eq!(
                decode_all("{\"id\":1}\n]\n{\"id\":2}", chunk_size),
                [r#"{"id":1}"#, "\n]", r#"{"id":2}"#]
            );
        }
    }
}
