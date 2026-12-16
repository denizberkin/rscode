//! The values of src/vs/base/parts/ipc/common/ipc.ts `serialize` and `deserialize`: one type byte, then a VQL length
//! (`writeInt32VQL`, 7 bits a byte, low first) and the bytes, or the elements of an array.

use anyhow::{Context, bail};
use serde_json::Value as Json;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Undefined,
    String(String),
    /// `DataType.Buffer` (a Node buffer) and `DataType.VSBuffer` read back the same.
    Buffer(Vec<u8>),
    Array(Vec<Value>),
    /// `DataType.Object`: anything else, as JSON.
    Object(Json),
    /// `DataType.Int`: a number that `(data | 0) === data` keeps, written unsigned.
    Int(u32),
}

impl Value {
    pub fn str(text: &str) -> Value {
        Value::String(text.to_string())
    }

    /// The value as the JSON it would be in JavaScript, buffers as arrays of bytes.
    pub fn to_json(&self) -> Json {
        match self {
            Value::Undefined => Json::Null,
            Value::String(text) => Json::String(text.clone()),
            Value::Buffer(bytes) => Json::Array(bytes.iter().map(|byte| Json::from(*byte)).collect()),
            Value::Array(items) => Json::Array(items.iter().map(Value::to_json).collect()),
            Value::Object(json) => json.clone(),
            Value::Int(number) => Json::from(*number),
        }
    }
}

const UNDEFINED: u8 = 0;
const STRING: u8 = 1;
const BUFFER: u8 = 2;
const VS_BUFFER: u8 = 3;
const ARRAY: u8 = 4;
const OBJECT: u8 = 5;
const INT: u8 = 6;

fn write_vql(out: &mut Vec<u8>, mut value: u32) {
    if value == 0 {
        out.push(0);
        return;
    }
    while value != 0 {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value > 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

fn write_bytes(out: &mut Vec<u8>, kind: u8, bytes: &[u8]) {
    out.push(kind);
    write_vql(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}

pub fn serialize(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Undefined => out.push(UNDEFINED),
        Value::String(text) => write_bytes(out, STRING, text.as_bytes()),
        Value::Buffer(bytes) => write_bytes(out, VS_BUFFER, bytes),
        Value::Array(items) => {
            out.push(ARRAY);
            write_vql(out, items.len() as u32);
            for item in items {
                serialize(out, item);
            }
        }
        Value::Object(json) => write_bytes(out, OBJECT, json.to_string().as_bytes()),
        Value::Int(number) => {
            out.push(INT);
            write_vql(out, *number);
        }
    }
}

pub struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Reader<'a> {
        Reader { bytes, position: 0 }
    }

    fn take(&mut self, count: usize) -> anyhow::Result<&'a [u8]> {
        let end = self.position.checked_add(count).filter(|end| *end <= self.bytes.len()).context("IPC message ends early")?;
        let slice = &self.bytes[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn vql(&mut self) -> anyhow::Result<u32> {
        let mut value: u32 = 0;
        for shift in (0..35).step_by(7) {
            let byte = self.take(1)?[0];
            value |= u32::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        bail!("IPC length longer than 32 bits")
    }

    pub fn value(&mut self) -> anyhow::Result<Value> {
        let kind = self.take(1)?[0];
        Ok(match kind {
            UNDEFINED => Value::Undefined,
            STRING => {
                let length = self.vql()? as usize;
                Value::String(String::from_utf8(self.take(length)?.to_vec())?)
            }
            BUFFER | VS_BUFFER => {
                let length = self.vql()? as usize;
                Value::Buffer(self.take(length)?.to_vec())
            }
            ARRAY => {
                let length = self.vql()?;
                Value::Array((0..length).map(|_| self.value()).collect::<anyhow::Result<_>>()?)
            }
            OBJECT => {
                let length = self.vql()? as usize;
                Value::Object(serde_json::from_slice(self.take(length)?)?)
            }
            INT => Value::Int(self.vql()?),
            other => bail!("unknown IPC data type {other}"),
        })
    }
}

/// One IPC message: `serialize(header)` then `serialize(body)` (ipc.ts `ChannelClient.send`).
pub fn message(header: &Value, body: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    serialize(&mut out, header);
    serialize(&mut out, body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn values_round_trip() {
        let value = Value::Array(vec![
            Value::Int(100),
            Value::Int(300),
            Value::str("remoteFilesystem"),
            Value::str("readdir"),
            Value::Object(json!({ "scheme": "vscode-remote", "path": "/home" })),
            Value::Buffer(vec![1, 2, 3]),
            Value::Undefined,
        ]);
        let mut bytes = Vec::new();
        serialize(&mut bytes, &value);
        assert_eq!(Reader::new(&bytes).value().unwrap(), value);
    }

    /// ipc.ts `writeInt32VQL`: 300 is 0b10_0101100, written low 7 bits first with the continuation bit.
    #[test]
    fn vql_matches_upstream_bytes() {
        let mut bytes = Vec::new();
        serialize(&mut bytes, &Value::Int(300));
        assert_eq!(bytes, [INT, 0b1010_1100, 0b0000_0010]);
        let mut zero = Vec::new();
        serialize(&mut zero, &Value::Int(0));
        assert_eq!(zero, [INT, 0]);
    }

    #[test]
    fn a_short_message_is_an_error() {
        assert!(Reader::new(&[STRING, 5, b'a']).value().is_err());
    }
}
