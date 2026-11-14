//! Typed values in game memory.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueType {
    Byte,
    I16,
    I32,
    I64,
    F32,
    F64,
}

impl ValueType {
    pub const ALL: [ValueType; 6] =
        [ValueType::Byte, ValueType::I16, ValueType::I32, ValueType::I64, ValueType::F32, ValueType::F64];

    pub fn size(self) -> usize {
        match self {
            ValueType::Byte => 1,
            ValueType::I16 => 2,
            ValueType::I32 | ValueType::F32 => 4,
            ValueType::I64 | ValueType::F64 => 8,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ValueType::Byte => "Byte",
            ValueType::I16 => "2 Bytes",
            ValueType::I32 => "4 Bytes",
            ValueType::I64 => "8 Bytes",
            ValueType::F32 => "Float",
            ValueType::F64 => "Double",
        }
    }

    /// Cheat Engine's <VariableType> names map 1:1 onto our labels.
    pub fn from_ce(s: &str) -> Option<Self> {
        ValueType::ALL.into_iter().find(|t| t.label().eq_ignore_ascii_case(s.trim()))
    }

    pub fn is_float(self) -> bool {
        matches!(self, ValueType::F32 | ValueType::F64)
    }

    /// Decode little-endian bytes into an f64 for comparisons and display.
    pub fn decode(self, b: &[u8]) -> f64 {
        match self {
            ValueType::Byte => b[0] as f64,
            ValueType::I16 => i16::from_le_bytes([b[0], b[1]]) as f64,
            ValueType::I32 => i32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
            ValueType::I64 => i64::from_le_bytes(b[..8].try_into().unwrap()) as f64,
            ValueType::F32 => f32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
            ValueType::F64 => f64::from_le_bytes(b[..8].try_into().unwrap()),
        }
    }

    pub fn format(self, b: &[u8]) -> String {
        match self {
            ValueType::F32 => format!("{}", f32::from_le_bytes(b[..4].try_into().unwrap())),
            ValueType::F64 => format!("{}", f64::from_le_bytes(b[..8].try_into().unwrap())),
            ValueType::I64 => format!("{}", i64::from_le_bytes(b[..8].try_into().unwrap())),
            _ => format!("{}", self.decode(b) as i64),
        }
    }

    /// Parse user text into little-endian bytes.
    pub fn encode(self, s: &str) -> Option<Vec<u8>> {
        let s = s.trim();
        Some(match self {
            ValueType::Byte => vec![parse_int(s)? as u8],
            ValueType::I16 => (parse_int(s)? as i16).to_le_bytes().to_vec(),
            ValueType::I32 => (parse_int(s)? as i32).to_le_bytes().to_vec(),
            ValueType::I64 => parse_int(s)?.to_le_bytes().to_vec(),
            ValueType::F32 => s.parse::<f32>().ok()?.to_le_bytes().to_vec(),
            ValueType::F64 => s.parse::<f64>().ok()?.to_le_bytes().to_vec(),
        })
    }
}

fn parse_int(s: &str) -> Option<i64> {
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        i64::from_str_radix(h, 16).ok()
    } else {
        s.parse::<i64>().ok().or_else(|| s.parse::<u64>().ok().map(|v| v as i64))
    }
}
