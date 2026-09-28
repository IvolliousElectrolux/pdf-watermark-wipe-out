//! 按提取时记下的操作下标改内容流. 同一条流只改一次.

use std::collections::HashMap;

use lopdf::{
    content::{Content, Operation},
    Document, Object, ObjectId,
};

use crate::model::{Edit, EditMode, StreamKey};

pub fn apply(doc: &mut Document, edits: &[Edit]) -> Result<(), String> {
    let mut groups: HashMap<StreamKey, Vec<Edit>> = HashMap::new();
    for edit in edits {
        groups.entry(edit.key).or_default().push(*edit);
    }
    for (key, group) in groups {
        apply_group(doc, key, &group)?;
    }
    Ok(())
}

fn apply_group(doc: &mut Document, key: StreamKey, edits: &[Edit]) -> Result<(), String> {
    let (mut ops, write_back) = match key {
        StreamKey::Stream(num, gen) => {
            let id = (num, gen);
            let bytes = stream_bytes(doc, id)?;
            let content = Content::decode(&bytes).map_err(|e| e.to_string())?;
            (content.operations, WriteBack::Stream(id))
        }
        StreamKey::Page(num, gen) => {
            let id = (num, gen);
            let bytes = doc.get_page_content(id).map_err(|e| e.to_string())?;
            let content = Content::decode(&bytes).map_err(|e| e.to_string())?;
            (content.operations, WriteBack::Page(id))
        }
    };

    let mut drops = Vec::new();
    for edit in edits {
        let Some(op) = ops.get_mut(edit.op as usize) else {
            continue;
        };
        match edit.mode {
            EditMode::BlankText => blank_text(op),
            EditMode::EndPath => {
                op.operator = "n".to_string();
                op.operands.clear();
            }
            EditMode::Drop => drops.push(edit.op as usize),
        }
    }
    drops.sort_unstable();
    drops.dedup();
    for index in drops.into_iter().rev() {
        if index < ops.len() {
            ops.remove(index);
        }
    }

    let bytes = Content { operations: ops }
        .encode()
        .map_err(|e| e.to_string())?;
    match write_back {
        WriteBack::Stream(id) => {
            let obj = doc.get_object_mut(id).map_err(|e| e.to_string())?;
            let stream = obj.as_stream_mut().map_err(|e| e.to_string())?;
            stream.set_plain_content(bytes);
            let _ = stream.compress();
        }
        WriteBack::Page(id) => {
            doc.change_page_content(id, bytes)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

enum WriteBack {
    Stream(ObjectId),
    Page(ObjectId),
}

fn stream_bytes(doc: &Document, id: ObjectId) -> Result<Vec<u8>, String> {
    let obj = doc.get_object(id).map_err(|e| e.to_string())?;
    let stream = obj.as_stream().map_err(|e| e.to_string())?;
    stream.get_plain_content().map_err(|e| e.to_string())
}

fn blank_text(op: &mut Operation) {
    match op.operator.as_str() {
        "Tj" | "'" => {
            if op.operator == "'" {
                op.operator = "T*".to_string();
                op.operands.clear();
            } else {
                op.operands = vec![Object::string_literal("")];
            }
        }
        "\"" => {
            op.operator = "T*".to_string();
            op.operands.clear();
        }
        "TJ" => {
            op.operands = vec![Object::Array(vec![Object::string_literal("")])];
        }
        _ => {}
    }
}
