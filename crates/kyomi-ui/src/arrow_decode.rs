// SPDX-License-Identifier: AGPL-3.0-or-later

//! Decoding the Arrow IPC body of a query response.

use std::io::Read;

use arrow_ipc::reader::StreamReader;
use chartml_core::data::DataTable;

/// Shown when the response stops before the whole result has arrived and does
/// not say why.
pub const INTERRUPTED: &str = "Query interrupted — the response was incomplete. Please retry.";

/// What opens an Arrow IPC message, and so the error trailer.
const CONTINUATION: [u8; 4] = [0xFF; 4];

/// The trailer a server ends a body with to say why the query failed after its
/// response had started: `error`, a `{"error": "..."}` object, framed like an
/// Arrow message and written where the next message would start.
///
/// The frame makes an Arrow reader that does not know the trailer reject it;
/// bare JSON would be read as the length of an enormous message.
pub fn error_trailer(error: &serde_json::Value) -> Vec<u8> {
    let json = error.to_string().into_bytes();
    let length = i32::try_from(json.len()).unwrap_or(i32::MAX);
    [&CONTINUATION[..], &length.to_le_bytes(), &json].concat()
}

/// The message of the error trailer that ends `bytes`, if one does.
///
/// Steps from message to message by their stated lengths, so that nothing
/// inside a batch can be taken for a trailer.
fn trailer_message(bytes: &[u8]) -> Option<String> {
    let mut rest = bytes;
    loop {
        let framed = rest.strip_prefix(&CONTINUATION[..])?;
        let (length, framed) = framed.split_first_chunk::<4>()?;
        let length = usize::try_from(i32::from_le_bytes(*length)).ok()?;
        let (header, after) = framed.split_at_checked(length)?;
        match arrow_ipc::root_as_message(header) {
            Ok(message) => {
                let body = usize::try_from(message.bodyLength()).ok()?;
                rest = after.get(body..)?;
            }
            Err(_) if after.is_empty() => {
                let trailer: serde_json::Value = serde_json::from_slice(header).ok()?;
                return trailer.get("error")?.as_str().map(str::to_string);
            }
            Err(_) => return None,
        }
    }
}

/// Read by the Arrow reader only if no end-of-stream marker stops it first.
const PAST_THE_END: [u8; 8] = [0xFF; 8];

/// Decode a whole query result from the bytes of a response body.
///
/// The Arrow reader takes a stream cut between two messages for a shorter
/// result, and a proxy can pass an aborted response on as if it had ended, so
/// the body must finish with the end-of-stream marker.
///
/// A query that failed after the response started leaves an [`error_trailer`]
/// in the marker's place.
///
/// # Errors
///
/// The server's message for a body ending in a trailer, [`INTERRUPTED`] for
/// any other that does not read through to the marker, otherwise why it cannot
/// be decoded.
pub fn decode_result(bytes: &[u8]) -> Result<DataTable, String> {
    if !ends_at_marker(bytes) {
        return Err(trailer_message(bytes).unwrap_or_else(|| INTERRUPTED.to_string()));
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

    fn failed_body(start: &[u8]) -> Vec<u8> {
        let trailer = error_trailer(&serde_json::json!({ "error": "Column 'x' cannot be shown" }));
        [start, &trailer].concat()
    }

    #[test]
    fn a_trailer_gives_the_server_message() {
        let body = response_body();
        for start in [schema_length(&body), body.len() - 8] {
            let outcome = decode_result(&failed_body(&body[..start])).map(|table| table.num_rows());
            assert_eq!(outcome, Err("Column 'x' cannot be shown".to_string()));
        }
    }

    #[test]
    fn a_trailer_cut_off_anywhere_is_an_interrupted_query() {
        let body = response_body();
        let start = body.len() - 8;
        let failed = failed_body(&body[..start]);
        for length in start..failed.len() {
            let outcome = decode_result(&failed[..length]).map(|table| table.num_rows());
            assert_eq!(outcome, Err(INTERRUPTED.to_string()), "cut at {length}");
        }
    }

    #[test]
    fn a_trailer_anywhere_but_the_end_does_not_count() {
        let body = response_body();
        let mut failed = failed_body(&body[..body.len() - 8]);
        failed.push(0);
        let outcome = decode_result(&failed).map(|table| table.num_rows());
        assert_eq!(outcome, Err(INTERRUPTED.to_string()));
    }

    #[test]
    fn data_that_looks_like_a_trailer_does_not_count() {
        let trailer = error_trailer(&serde_json::json!({ "error": "x" }));
        let text = String::from_utf8_lossy(&trailer).into_owned();
        let row = HashMap::from([("n".to_string(), serde_json::json!(text))]);
        let whole = DataTable::from_rows(&[row]).unwrap().to_ipc_bytes().unwrap();
        assert_eq!(decode_result(&whole).unwrap().num_rows(), 1);

        // The same text in a batch of a body that was cut off after it.
        let cut = &whole[..whole.len() - 8];
        let outcome = decode_result(cut).map(|table| table.num_rows());
        assert_eq!(outcome, Err(INTERRUPTED.to_string()));
    }

    /// Browser apps from before the end-marker check read a body with this
    /// alone, and must not take a failed result for a short one.
    #[test]
    fn the_arrow_reader_rejects_a_trailer() {
        let body = response_body();
        for start in [schema_length(&body), body.len() - 8] {
            assert!(DataTable::from_ipc_bytes(&failed_body(&body[..start])).is_err());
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
