// SPDX-License-Identifier: AGPL-3.0-or-later
use crate::{DispatchCertainty as D, Error, ErrorKind as K};
use serde_json::Value;

pub(crate) fn messages(body: &[u8], complete: bool) -> Result<Vec<Value>, Error> {
    let text =
        std::str::from_utf8(body).map_err(|_| Error::new(K::Protocol, D::ResponseReceived))?;
    let normalized = text.replace("\r\n", "\n");
    let mut messages = Vec::new();
    let mut frames = normalized.split("\n\n").peekable();
    while let Some(frame) = frames.next() {
        if frames.peek().is_none() && !complete {
            break;
        }
        let data: Vec<_> = frame
            .lines()
            .filter_map(|line| {
                line.strip_prefix("data:")
                    .map(|s| s.strip_prefix(' ').unwrap_or(s))
            })
            .collect();
        if data.is_empty() {
            continue;
        }
        messages.push(
            serde_json::from_str(&data.join("\n"))
                .map_err(|_| Error::new(K::Protocol, D::ResponseReceived))?,
        );
    }
    Ok(messages)
}

/// Where the last complete frame ends, looking only at what arrived since
/// `searched` bytes, so a long stream is scanned once.
pub(crate) fn complete_prefix(body: &[u8], searched: usize) -> Option<usize> {
    // A frame's blank line may straddle two chunks.
    let from = searched.saturating_sub(3);
    let tail = &body[from..];
    tail.windows(2)
        .enumerate()
        .filter_map(|(i, w)| (w == b"\n\n").then_some(from + i + 2))
        .chain(
            tail.windows(4)
                .enumerate()
                .filter_map(|(i, w)| (w == b"\r\n\r\n").then_some(from + i + 4)),
        )
        .max()
}
