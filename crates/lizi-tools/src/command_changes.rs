//! A command may run successfully without permission to replace the user's files.
//! Encode its proposed changes on the blocking worker before asking the user.
use lizi_sandbox::{file_digest, ChangeKind, PendingChange};
use serde_json::{json, Value};
use similar::TextDiff;

fn utf8(data: Option<&[u8]>) -> Option<&str> {
    let text = std::str::from_utf8(data?).ok()?;
    (!text.contains('\0')).then(|| text.strip_prefix('\u{feff}').unwrap_or(text))
}

pub fn command_preview(changes: &[PendingChange]) -> Value {
    let files:Vec<Value>=changes.iter().map(|entry|{
        let path=entry.path.to_string_lossy();
        let kind=match entry.kind {
            ChangeKind::Create=>"create",ChangeKind::Modify=>"modify",
            ChangeKind::Delete=>"delete",ChangeKind::CreateDirectory=>"create_directory",
            ChangeKind::RemoveDirectory=>"remove_directory",
        };
        let (before,after)=(entry.before.as_deref(),entry.after.as_deref());
        let (old,new)=(utf8(before),utf8(after));
        let binary=(before.is_some()&&old.is_none())||(after.is_some()&&new.is_none());
        // Full text is still present when a large diff would be expensive.
        let diff=if !binary && old.unwrap_or("").len()+new.unwrap_or("").len()<=256*1024 {
            TextDiff::configure().timeout(std::time::Duration::from_millis(300))
                .diff_lines(old.unwrap_or(""),new.unwrap_or("")).unified_diff()
                .header(&format!("a/{path}"),&format!("b/{path}")).to_string()
        } else {String::new()};
        json!({"path":path,"kind":kind,"binary":binary,"changed":true,"diff":diff,
          "before":old,"after":new,"before_bytes":before.map(<[u8]>::len),
          "after_bytes":after.map(<[u8]>::len),"before_bom":before.is_some_and(|b|b.starts_with(b"\xef\xbb\xbf")),
          "after_bom":after.is_some_and(|b|b.starts_with(b"\xef\xbb\xbf")),
          "before_sha256":before.map(file_digest),"after_sha256":after.map(file_digest)})
    }).collect();
    json!({"files":files})
}
