//! One local counting method for requests, pages, summaries and resident data.
//! It is an estimate, not a tokenizer or a capacity guarantee.
use serde::Serialize;

pub(crate) const METHOD: &str = "utf8_json_bytes_div3_fixed_budget_v2";

pub(crate) fn estimate_bytes(bytes: usize) -> u64 {
    bytes.div_ceil(3) as u64
}

pub(crate) fn estimate<T: Serialize + ?Sized>(value: &T) -> Result<u64, serde_json::Error> {
    serde_json::to_vec(value).map(|bytes| estimate_bytes(bytes.len()))
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct Usage {
    pub(crate) estimated_tokens: u64,
    pub(crate) bytes: usize,
    pub(crate) limit_tokens: u64,
    pub(crate) limit_bytes: usize,
}

impl Usage {
    pub(crate) fn measure<T: Serialize + ?Sized>(
        value: &T,
        limit_tokens: u64,
        limit_bytes: usize,
    ) -> Result<Self, serde_json::Error> {
        let bytes = serde_json::to_vec(value)?.len();
        Ok(Self {
            estimated_tokens: estimate_bytes(bytes),
            bytes,
            limit_tokens,
            limit_bytes,
        })
    }

    pub(crate) fn exceeded(&self) -> bool {
        self.estimated_tokens > self.limit_tokens || self.bytes > self.limit_bytes
    }
}
