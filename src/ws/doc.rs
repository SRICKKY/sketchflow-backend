use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{Doc, ReadTxn, StateVector, Transact, Update};

pub fn encode_state_vector(doc: &Doc) -> Vec<u8> {
    doc.transact().state_vector().encode_v1()
}

pub fn encode_update_since(doc: &Doc, since: &[u8]) -> Result<Vec<u8>, String> {
    let state_vector = if since.is_empty() {
        StateVector::default()
    } else {
        StateVector::decode_v1(since).map_err(|error| error.to_string())?
    };
    Ok(doc.transact().encode_state_as_update_v1(&state_vector))
}

pub fn encode_full_state(doc: &Doc) -> Vec<u8> {
    doc.transact()
        .encode_state_as_update_v1(&StateVector::default())
}

pub fn apply_doc_update(doc: &Doc, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let update = Update::decode_v1(bytes).map_err(|error| error.to_string())?;
    doc.transact_mut()
        .apply_update(update)
        .map_err(|error| error.to_string())
}

pub fn doc_from_snapshot(bytes: Option<&[u8]>) -> Result<Doc, String> {
    let doc = Doc::new();
    if let Some(bytes) = bytes {
        apply_doc_update(&doc, bytes)?;
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::Map;

    #[test]
    fn concurrent_edits_merge() {
        let left = Doc::new();
        let right = Doc::new();
        let left_map = left.get_or_insert_map("elements");
        let right_map = right.get_or_insert_map("elements");
        {
            let mut txn = left.transact_mut();
            left_map.insert(&mut txn, "title", "board");
        }
        apply_doc_update(&right, &encode_full_state(&left)).unwrap();

        let left_vector = encode_state_vector(&left);
        let right_vector = encode_state_vector(&right);
        {
            let mut txn = left.transact_mut();
            left_map.insert(&mut txn, "x", 40_i64);
        }
        {
            let mut txn = right.transact_mut();
            right_map.insert(&mut txn, "fill", "blue");
        }
        apply_doc_update(&right, &encode_update_since(&left, &right_vector).unwrap()).unwrap();
        apply_doc_update(&left, &encode_update_since(&right, &left_vector).unwrap()).unwrap();

        let txn = left.transact();
        assert_eq!(left_map.get(&txn, "x").unwrap().to_string(&txn), "40");
        assert_eq!(left_map.get(&txn, "fill").unwrap().to_string(&txn), "blue");
        let right_txn = right.transact();
        assert_eq!(right_map.get(&right_txn, "x").unwrap().to_string(&right_txn), "40");
        assert_eq!(
            right_map.get(&right_txn, "fill").unwrap().to_string(&right_txn),
            "blue"
        );
    }
}
