// SPDX-License-Identifier: AGPL-3.0-or-later

//! Decoding the Arrow IPC body of a query response.

use chartml_core::data::DataTable;

/// Shown when the response stops before the whole result has arrived. The
/// server ends a result it cannot finish this way, having logged why.
pub const INTERRUPTED: &str = "Query interrupted — the response was incomplete. Please retry.";

/// The end-of-stream marker of an Arrow IPC stream. Every successful response
/// finishes with it.
const END_OF_STREAM: [u8; 8] = [0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0];

/// Decode a whole query result from the bytes of a response body.
///
/// The Arrow reader takes a stream cut between two messages for a shorter
/// result, so the body must finish with the end-of-stream marker: a proxy can
/// pass an aborted response on as if it had ended.
///
/// # Errors
///
/// [`INTERRUPTED`] for an incomplete body, otherwise why it cannot be decoded.
pub fn decode_result(bytes: &[u8]) -> Result<DataTable, String> {
    if !bytes.ends_with(&END_OF_STREAM) {
        return Err(INTERRUPTED.to_string());
    }
    DataTable::from_ipc_bytes(bytes).map_err(|e| format!("Failed to decode query results: {e}"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn response_body() -> Vec<u8> {
        let row = |n: u32| HashMap::from([("n".to_string(), serde_json::json!(n))]);
        DataTable::from_rows(&[row(1), row(2)])
            .unwrap()
            .to_ipc_bytes()
            .unwrap()
    }

    /// The bytes of the schema message alone: its 8-byte prefix and metadata.
    fn schema_length(body: &[u8]) -> usize {
        8 + u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize
    }

    #[test]
    fn a_whole_body_is_decoded() {
        assert_eq!(decode_result(&response_body()).unwrap().num_rows(), 2);
    }

    #[test]
    fn a_body_cut_off_anywhere_is_an_interrupted_query() {
        let body = response_body();
        let cuts = [
            ("after the schema", schema_length(&body)),
            ("before the end marker", body.len() - 8),
            ("inside a message", body.len() - 20),
            ("before anything", 0),
        ];
        for (place, length) in cuts {
            let outcome = decode_result(&body[..length]).map(|table| table.num_rows());
            assert_eq!(outcome, Err(INTERRUPTED.to_string()), "cut {place}");
        }
    }
}
