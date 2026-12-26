// SPDX-License-Identifier: AGPL-3.0-or-later

//! Decoding the Arrow IPC body of a query response.

use std::io::Read;

use arrow_ipc::reader::StreamReader;
use chartml_core::data::DataTable;

/// Shown when the response stops before the whole result has arrived. The
/// server ends a result it cannot finish this way, having logged why.
pub const INTERRUPTED: &str = "Query interrupted — the response was incomplete. Please retry.";

/// Read by the Arrow reader only if no end-of-stream marker stops it first.
const PAST_THE_END: [u8; 8] = [0xFF; 8];

/// Decode a whole query result from the bytes of a response body.
///
/// The Arrow reader takes a stream cut between two messages for a shorter
/// result, and a proxy can pass an aborted response on as if it had ended, so
/// the body must finish with the end-of-stream marker.
///
/// # Errors
///
/// [`INTERRUPTED`] for a body that does not read through to that marker,
/// otherwise why it cannot be decoded.
pub fn decode_result(bytes: &[u8]) -> Result<DataTable, String> {
    if !ends_at_marker(bytes) {
        return Err(INTERRUPTED.to_string());
    }
    DataTable::from_ipc_bytes(bytes).map_err(|e| format!("Failed to decode query results: {e}"))
}

/// Whether every batch in `bytes` reads and the reader stops exactly at their
/// end, which only an end-of-stream marker makes it do. Comparing the last
/// bytes would not: batch data can look like the marker.
fn ends_at_marker(bytes: &[u8]) -> bool {
    let mut input = bytes.chain(&PAST_THE_END[..]);
    let read = StreamReader::try_new(&mut input, None)
        .is_ok_and(|mut reader| reader.all(|batch| batch.is_ok()));
    let (unread, past_the_end) = input.get_ref();
    read && unread.is_empty() && past_the_end.len() == PAST_THE_END.len()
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

    /// Batch data can end in the same eight bytes as the end-of-stream marker.
    #[test]
    fn data_that_looks_like_the_end_marker_does_not_count() {
        let lookalike = f64::from_bits(0xFFFF_FFFF);
        let rows: Vec<_> = (0..8)
            .map(|_| HashMap::from([("n".to_string(), serde_json::json!(lookalike))]))
            .collect();
        let body = DataTable::from_rows(&rows).unwrap().to_ipc_bytes().unwrap();
        let cut = &body[..body.len() - 8];
        assert!(cut.ends_with(&body[body.len() - 8..]), "not a lookalike");

        let outcome = decode_result(cut).map(|table| table.num_rows());
        assert_eq!(outcome, Err(INTERRUPTED.to_string()));
    }
}
