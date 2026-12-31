//! 飞书长连接帧 `pbbp2.Frame` 的手写 protobuf 编解码。
//!
//! 不引入 `prost`/`protobuf` crate：帧结构极小（9 个字段 + 嵌套 Header），
//! 手写 LEB128 编解码能让依赖体积与编译时间都保持可控。
//!
//! wire format（`pbbp2.Frame`）：
//! ```text
//! 1  SeqID            varint  u64
//! 2  LogID            varint  u64
//! 3  service          varint  i32   （负数按 10 字节二补编码）
//! 4  method           varint  i32   （0 = Control, 1 = Data）
//! 5  headers          message `pbbp2.Header`（repeated）
//! 6  payload_encoding string
//! 7  payload_type     string
//! 8  payload          bytes
//! 9  LogIDNew         string
//! ```

use anyhow::{anyhow, bail, Context};

/// wire type 0：varint。
const WIRE_VARINT: u8 = 0;
/// wire type 2：length-delimited。
const WIRE_LEN: u8 = 2;

/// 帧头/控制头（`pbbp2.Header`）。
///
/// ```text
/// 1 key   string
/// 2 value string
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
    pub key: String,
    pub value: String,
}

/// 飞书长连接二进制帧（`pbbp2.Frame`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frame {
    pub seq_id: u64,
    pub log_id: u64,
    pub service: i32,
    pub method: i32,
    pub headers: Vec<Header>,
    pub payload_encoding: String,
    pub payload_type: String,
    pub payload: Vec<u8>,
    pub log_id_new: String,
}

/// 控制帧（ping/pong）。
pub const METHOD_CONTROL: i32 = 0;
/// 数据帧（事件/卡片回调）。
pub const METHOD_DATA: i32 = 1;

impl Frame {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        // 按 field 号升序写入，并省略默认值（0 / 空串 / 空 vec），
        // 与 Go SDK 的输出对齐。
        if self.seq_id != 0 {
            write_tag(1, WIRE_VARINT, &mut out);
            write_varint(self.seq_id, &mut out);
        }
        if self.log_id != 0 {
            write_tag(2, WIRE_VARINT, &mut out);
            write_varint(self.log_id, &mut out);
        }
        if self.service != 0 {
            write_tag(3, WIRE_VARINT, &mut out);
            // int32 以 varint 编码；负数走 u64 二补（10 字节）。
            write_varint(self.service as u64, &mut out);
        }
        if self.method != 0 {
            write_tag(4, WIRE_VARINT, &mut out);
            write_varint(self.method as u64, &mut out);
        }
        for header in &self.headers {
            let mut nested = Vec::new();
            header.encode_into(&mut nested);
            write_tag(5, WIRE_LEN, &mut out);
            write_varint(nested.len() as u64, &mut out);
            out.extend_from_slice(&nested);
        }
        if !self.payload_encoding.is_empty() {
            write_tag(6, WIRE_LEN, &mut out);
            write_len_delimited(self.payload_encoding.as_bytes(), &mut out);
        }
        if !self.payload_type.is_empty() {
            write_tag(7, WIRE_LEN, &mut out);
            write_len_delimited(self.payload_type.as_bytes(), &mut out);
        }
        if !self.payload.is_empty() {
            write_tag(8, WIRE_LEN, &mut out);
            write_len_delimited(&self.payload, &mut out);
        }
        if !self.log_id_new.is_empty() {
            write_tag(9, WIRE_LEN, &mut out);
            write_len_delimited(self.log_id_new.as_bytes(), &mut out);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let mut frame = Frame::default();
        let mut pos = 0usize;
        while pos < bytes.len() {
            let tag = read_varint(bytes, &mut pos).context("frame: tag")?;
            let field = tag >> 3;
            let wire = (tag & 0x07) as u8;
            if field == 0 {
                bail!("frame: invalid field number 0");
            }
            match field {
                1 => {
                    expect_wire(field, wire, WIRE_VARINT)?;
                    frame.seq_id = read_varint(bytes, &mut pos).context("frame: seq_id")?;
                }
                2 => {
                    expect_wire(field, wire, WIRE_VARINT)?;
                    frame.log_id = read_varint(bytes, &mut pos).context("frame: log_id")?;
                }
                3 => {
                    expect_wire(field, wire, WIRE_VARINT)?;
                    frame.service = read_varint(bytes, &mut pos).context("frame: service")? as i32;
                }
                4 => {
                    expect_wire(field, wire, WIRE_VARINT)?;
                    frame.method = read_varint(bytes, &mut pos).context("frame: method")? as i32;
                }
                5 => {
                    expect_wire(field, wire, WIRE_LEN)?;
                    let slice = take_len(bytes, &mut pos).context("frame: headers")?;
                    frame
                        .headers
                        .push(Header::decode(slice).context("frame: headers[..]")?);
                }
                6 => {
                    expect_wire(field, wire, WIRE_LEN)?;
                    frame.payload_encoding =
                        read_string(bytes, &mut pos).context("frame: payload_encoding")?;
                }
                7 => {
                    expect_wire(field, wire, WIRE_LEN)?;
                    frame.payload_type =
                        read_string(bytes, &mut pos).context("frame: payload_type")?;
                }
                8 => {
                    expect_wire(field, wire, WIRE_LEN)?;
                    // payload 是 bytes：不校验 UTF-8。
                    frame.payload = take_len(bytes, &mut pos)
                        .context("frame: payload")?
                        .to_vec();
                }
                9 => {
                    expect_wire(field, wire, WIRE_LEN)?;
                    frame.log_id_new = read_string(bytes, &mut pos).context("frame: log_id_new")?;
                }
                // 未知 field 号：按 wire type 跳过（向前兼容）。
                _ => skip_field(bytes, &mut pos, field, wire)?,
            }
        }
        Ok(frame)
    }

    /// 取第一个同名 header 的值。
    pub fn header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.key == key)
            .map(|h| h.value.as_str())
    }

    /// 覆盖同名 key 的第一个 header；不存在则追加（回写 ACK 时追加 `biz_rt`）。
    pub fn set_header(&mut self, key: &str, value: impl Into<String>) {
        let value = value.into();
        match self.headers.iter_mut().find(|h| h.key == key) {
            Some(existing) => existing.value = value,
            None => self.headers.push(Header {
                key: key.to_string(),
                value,
            }),
        }
    }
}

impl Header {
    fn encode_into(&self, out: &mut Vec<u8>) {
        if !self.key.is_empty() {
            write_tag(1, WIRE_LEN, out);
            write_len_delimited(self.key.as_bytes(), out);
        }
        if !self.value.is_empty() {
            write_tag(2, WIRE_LEN, out);
            write_len_delimited(self.value.as_bytes(), out);
        }
    }

    fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let mut header = Header::default();
        let mut pos = 0usize;
        while pos < bytes.len() {
            let tag = read_varint(bytes, &mut pos).context("header: tag")?;
            let field = tag >> 3;
            let wire = (tag & 0x07) as u8;
            if field == 0 {
                bail!("header: invalid field number 0");
            }
            match field {
                1 => {
                    expect_wire(field, wire, WIRE_LEN)?;
                    header.key = read_string(bytes, &mut pos).context("header: key")?;
                }
                2 => {
                    expect_wire(field, wire, WIRE_LEN)?;
                    header.value = read_string(bytes, &mut pos).context("header: value")?;
                }
                _ => skip_field(bytes, &mut pos, field, wire)?,
            }
        }
        Ok(header)
    }
}

/// LEB128 写入 varint。
fn write_varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// 写入 tag：`(field << 3) | wire`。
fn write_tag(field: u32, wire: u8, out: &mut Vec<u8>) {
    write_varint(((field as u64) << 3) | (wire as u64), out);
}

fn write_len_delimited(bytes: &[u8], out: &mut Vec<u8>) {
    write_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

/// LEB128 读取 varint。
///
/// 最多 10 字节（超过即溢出报错），绝不 panic。
fn read_varint(bytes: &[u8], pos: &mut usize) -> anyhow::Result<u64> {
    let mut result = 0u64;
    for i in 0..10u32 {
        let byte = *bytes
            .get(*pos)
            .ok_or_else(|| anyhow!("truncated varint at offset {}", *pos))?;
        *pos += 1;
        if i == 9 {
            // 第 10 个字节只承载最高 1 位，不允许再有续位。
            if byte & 0x80 != 0 {
                bail!("varint longer than 10 bytes");
            }
            result |= ((byte & 0x01) as u64) << 63;
            return Ok(result);
        }
        result |= ((byte & 0x7f) as u64) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok(result);
        }
    }
    bail!("varint longer than 10 bytes")
}

/// 读取 `len` 前缀的字节切片，越界报错。
fn take_len<'a>(bytes: &'a [u8], pos: &mut usize) -> anyhow::Result<&'a [u8]> {
    let len = read_varint(bytes, pos)?;
    let len = usize::try_from(len).map_err(|_| anyhow!("length prefix overflow: {len}"))?;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| anyhow!("length prefix overflow at offset {pos}"))?;
    let slice = bytes
        .get(*pos..end)
        .ok_or_else(|| anyhow!("truncated length-delimited field: need {len} bytes at {pos}"))?;
    *pos = end;
    Ok(slice)
}

fn read_string(bytes: &[u8], pos: &mut usize) -> anyhow::Result<String> {
    let slice = take_len(bytes, pos)?;
    String::from_utf8(slice.to_vec()).map_err(|e| anyhow!("invalid utf-8 string: {e}"))
}

fn expect_wire(field: u64, actual: u8, expected: u8) -> anyhow::Result<()> {
    if actual != expected {
        bail!("field {field}: unexpected wire type {actual}, expected {expected}");
    }
    Ok(())
}

/// 跳过未知字段。wire type 0/2 按长度读取，1/5 按定长跳过，3/4（group）报错。
fn skip_field(bytes: &[u8], pos: &mut usize, field: u64, wire: u8) -> anyhow::Result<()> {
    match wire {
        0 => {
            read_varint(bytes, pos)?;
            Ok(())
        }
        1 => {
            advance(bytes, pos, 8)?;
            Ok(())
        }
        2 => {
            let len = read_varint(bytes, pos)?;
            let len =
                usize::try_from(len).map_err(|_| anyhow!("field {field}: length overflow"))?;
            advance(bytes, pos, len)?;
            Ok(())
        }
        5 => {
            advance(bytes, pos, 4)?;
            Ok(())
        }
        wire @ (3 | 4) => bail!("field {field}: unsupported group wire type {wire}"),
        wire @ (6 | 7) => bail!("field {field}: invalid wire type {wire}"),
        wire => bail!("field {field}: unsupported wire type {wire}"),
    }
}

fn advance(bytes: &[u8], pos: &mut usize, len: usize) -> anyhow::Result<()> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| anyhow!("length overflow at offset {pos}"))?;
    if end > bytes.len() {
        bail!("truncated field: need {len} bytes at {pos}");
    }
    *pos = end;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrips_with_all_fields() {
        let frame = Frame {
            seq_id: 42,
            log_id: 7,
            service: 3,
            method: METHOD_DATA,
            headers: vec![
                Header {
                    key: "type".into(),
                    value: "event".into(),
                },
                Header {
                    key: "message_id".into(),
                    value: "msg-1".into(),
                },
                Header {
                    key: "sum".into(),
                    value: "2".into(),
                },
                Header {
                    key: "seq".into(),
                    value: "1".into(),
                },
            ],
            payload_encoding: "json".into(),
            payload_type: "event".into(),
            payload: br#"{"schema":"2.0","header":{"event_type":"im.message.receive_v1"}}"#
                .to_vec(),
            log_id_new: "log-new".into(),
        };
        let bytes = frame.encode();
        let back = Frame::decode(&bytes).expect("decode");
        assert_eq!(back, frame);
    }

    #[test]
    fn control_frame_ping_roundtrips_and_is_distinguishable() {
        let ping = Frame {
            method: METHOD_CONTROL,
            service: 11,
            headers: vec![Header {
                key: "type".into(),
                value: "ping".into(),
            }],
            ..Default::default()
        };
        let back = Frame::decode(&ping.encode()).unwrap();
        assert_eq!(back.method, METHOD_CONTROL);
        assert_eq!(back.header("type"), Some("ping"));
        assert!(back.payload.is_empty());
    }

    #[test]
    fn unknown_field_wire_types_are_skipped_not_errors() {
        // 手工追加字段号 100 的 varint（wire type 0）与字段号 101 的 length-delimited
        let mut bytes = Frame {
            seq_id: 1,
            method: METHOD_DATA,
            ..Default::default()
        }
        .encode();
        bytes.extend_from_slice(&[0xa0, 0x06, 0x2a]); // field 100, wire 0, value 42
        bytes.extend_from_slice(&[0xaa, 0x06, 0x02, 0xff, 0xfe]); // field 101, wire 2, len 2
        let back = Frame::decode(&bytes).expect("unknown fields skipped");
        assert_eq!(back.seq_id, 1);
        assert_eq!(back.method, METHOD_DATA);
    }

    #[test]
    fn truncated_input_is_an_error_not_a_panic() {
        let bytes = Frame {
            seq_id: 9,
            method: METHOD_DATA,
            payload: vec![1, 2, 3],
            ..Default::default()
        }
        .encode();
        assert!(Frame::decode(&bytes[..bytes.len() - 2]).is_err());
    }

    #[test]
    fn negative_int32_service_and_method_roundtrip_as_ten_byte_varints() {
        // int32 以 varint 编码：负数走 u64 二补（10 字节）。
        let frame = Frame {
            service: -1,
            method: -2,
            ..Default::default()
        };
        let bytes = frame.encode();
        let back = Frame::decode(&bytes).expect("decode negative int32");
        assert_eq!(back.service, -1);
        assert_eq!(back.method, -2);
        // -1 的 varint 载荷就是 10 字节 0xff…0x01
        assert!(bytes
            .windows(10)
            .any(|w| w[..9] == [0xff; 9] && w[9] == 0x01));
    }

    #[test]
    fn default_valued_fields_are_omitted_from_the_wire() {
        // 与 Go SDK 对齐：0 / 空串 / 空 vec 不写。
        assert!(Frame::default().encode().is_empty());
        let only_seq = Frame {
            seq_id: 1,
            ..Default::default()
        };
        assert_eq!(only_seq.encode(), vec![0x08, 0x01]);
    }

    #[test]
    fn unknown_fixed_width_and_group_wire_types_are_handled_per_spec() {
        // field 100 wire 1（64-bit 定长）→ 跳 8 字节
        let mut bytes = Frame {
            seq_id: 5,
            ..Default::default()
        }
        .encode();
        bytes.extend_from_slice(&[0xa1, 0x06, 1, 2, 3, 4, 5, 6, 7, 8]);
        // field 101 wire 5（32-bit 定长）→ 跳 4 字节
        bytes.extend_from_slice(&[0xad, 0x06, 1, 2, 3, 4]);
        assert_eq!(Frame::decode(&bytes).unwrap().seq_id, 5);

        // wire 3/4（group，已废弃）→ 报错而不是 panic
        let mut group = Frame {
            seq_id: 5,
            ..Default::default()
        }
        .encode();
        group.extend_from_slice(&[0xa3, 0x06]); // field 100, wire 3
        assert!(Frame::decode(&group).is_err());
    }

    #[test]
    fn overlong_varint_and_bad_utf8_are_errors_while_payload_bytes_are_not_validated() {
        // 11 字节 varint（续位不停）→ 报错
        let mut overlong = vec![0x08];
        overlong.extend_from_slice(&[0x80; 11]);
        assert!(Frame::decode(&overlong).is_err());

        // 字符串字段含非法 UTF-8 → 报错
        let bad_string = vec![0x32, 0x02, 0xff, 0xfe]; // field 6 (payload_encoding), len 2
        assert!(Frame::decode(&bad_string).is_err());

        // payload 是 bytes：非法 UTF-8 也要能往返
        let frame = Frame {
            payload: vec![0xff, 0xfe, 0x00, 0x80],
            ..Default::default()
        };
        assert_eq!(
            Frame::decode(&frame.encode()).unwrap().payload,
            frame.payload
        );
    }

    #[test]
    fn header_helpers_read_the_first_match_and_overwrite_in_place() {
        let mut frame = Frame {
            headers: vec![
                Header {
                    key: "type".into(),
                    value: "event".into(),
                },
                Header {
                    key: "dup".into(),
                    value: "first".into(),
                },
                Header {
                    key: "dup".into(),
                    value: "second".into(),
                },
            ],
            ..Default::default()
        };
        assert_eq!(frame.header("dup"), Some("first"));
        assert_eq!(frame.header("missing"), None);

        // 覆盖同名 key 的第一个，不新增条目
        frame.set_header("dup", "replaced");
        assert_eq!(frame.header("dup"), Some("replaced"));
        assert_eq!(frame.headers.len(), 3);
        assert_eq!(frame.headers[2].value, "second");

        // 不存在则追加（回写 ACK 时追加 biz_rt）
        frame.set_header("biz_rt", "12");
        assert_eq!(frame.header("biz_rt"), Some("12"));
        assert_eq!(frame.headers.len(), 4);
    }
}
