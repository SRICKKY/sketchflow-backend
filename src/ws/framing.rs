//! 1-byte frame prefixes shared with the browser sync layer.
//! `0x01` SyncStep1, `0x02` SyncStep2, `0x03` Update, `0x04` Awareness.
//! Anything else is not a Yjs document update and must not be persisted.

pub const SYNC_STEP_1: u8 = 0x01;
pub const SYNC_STEP_2: u8 = 0x02;
pub const UPDATE: u8 = 0x03;
pub const AWARENESS: u8 = 0x04;

pub fn encode_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(1 + payload.len());
    frame.push(kind);
    frame.extend_from_slice(payload);
    frame
}

pub fn decode_frame(bytes: &[u8]) -> Option<(u8, &[u8])> {
    let (kind, payload) = bytes.split_first()?;
    if !matches!(*kind, SYNC_STEP_1 | SYNC_STEP_2 | UPDATE | AWARENESS) {
        return None;
    }
    Some((*kind, payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let frame = encode_frame(UPDATE, &[9, 8]);
        assert_eq!(decode_frame(&frame), Some((UPDATE, &[9, 8][..])));
        assert_eq!(decode_frame(&[0x05, 1]), None);
        assert_eq!(decode_frame(&[]), None);
    }
}
